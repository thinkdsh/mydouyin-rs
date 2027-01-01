//! 本地回环 HTTP 媒体代理：只监听 127.0.0.1，向上游注入 Referer/UA、透传 Range，
//! 并在连接失败、响应头阶段超时（预检超时）、403/410/5xx 时回退到备用上游 CDN。
//!
//! 响应头阶段由带短总超时的预检请求界定（上游接受 TCP 却不发响应头时也能在限定时间内
//! 切换到备用上游）；选定上游后的流式响应体不设总时长限制，慢速大文件不会被截断。

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use reqwest::blocking::Client;
use reqwest::Method;

use crate::mf::MediaError;

pub const PROXY_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/130.0.0.0 Safari/537.36";

/// 路由表容量上限：仅当路由数达到上限时淘汰最小 id（最旧）条目。
const MAX_ROUTES: usize = 256;

/// 错误体/日志展示用上游地址：去掉 query（避免输出签名 CDN URL 的 `sign`/`biz_sign` 等）。
fn safe_upstream(u: &str) -> &str {
    u.split('?').next().unwrap_or(u)
}

const UPSTREAM_CONNECT_TIMEOUT: Duration = Duration::from_secs(8);
/// 默认上游响应头预检超时（≤5s，保证响应头阶段卡死时能及时回退）。
const DEFAULT_PROBE_TIMEOUT: Duration = Duration::from_secs(4);

#[derive(Debug, Clone)]
pub struct ProxyRoute {
    pub upstreams: Vec<String>,
    pub referer: String,
}

pub struct MediaProxy {
    addr: SocketAddr,
    routes: Arc<Mutex<HashMap<u64, Arc<ProxyRoute>>>>,
    stop: Arc<AtomicBool>,
    next_id: AtomicU64,
}

impl MediaProxy {
    pub fn start() -> Result<Self, MediaError> {
        Self::start_with_probe_timeout(DEFAULT_PROBE_TIMEOUT)
    }

    /// 同 [`MediaProxy::start`]，但可自定义上游响应头阶段预检超时（测试中可设得很小）。
    pub fn start_with_probe_timeout(probe_timeout: Duration) -> Result<Self, MediaError> {
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .map_err(|e| MediaError::Msg(format!("proxy bind: {e}")))?;
        listener
            .set_nonblocking(true)
            .map_err(|e| MediaError::Msg(format!("proxy nonblocking: {e}")))?;
        let addr = listener
            .local_addr()
            .map_err(|e| MediaError::Msg(e.to_string()))?;
        let routes: Arc<Mutex<HashMap<u64, Arc<ProxyRoute>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let routes_bg = routes.clone();
        let stop_bg = stop.clone();
        thread::spawn(move || {
            // 预检客户端带总超时：只用于确认上游能在限定时间内返回响应头。
            // 上游接受 TCP 却不发响应头时在这里超时并回退，不会拖住处理线程。
            let probe_client = Client::builder()
                .connect_timeout(probe_timeout)
                .timeout(probe_timeout)
                .build()
                .expect("proxy probe reqwest client");
            // 流式客户端不设总时长：响应体传输（慢 CDN / 大 1080p）不被截断；
            // 连接阶段仍有 connect_timeout，响应头阶段由上面的预检负责。
            let client = Client::builder()
                .connect_timeout(UPSTREAM_CONNECT_TIMEOUT)
                .build()
                .expect("proxy reqwest client");
            while !stop_bg.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        // Windows 上 accept 出的 socket 会继承监听 socket 的非阻塞模式，
                        // 必须显式切回阻塞，否则回环写入会以 WSAEWOULDBLOCK 中断大文件传输。
                        let _ = stream.set_nonblocking(false);
                        let routes = routes_bg.clone();
                        let client = client.clone();
                        let probe_client = probe_client.clone();
                        thread::spawn(move || {
                            let _ = handle_conn(stream, &routes, &client, &probe_client);
                        });
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => thread::sleep(Duration::from_millis(50)),
                }
            }
        });
        Ok(Self {
            addr,
            routes,
            stop,
            next_id: AtomicU64::new(1),
        })
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn local_url(&self, upstreams: Vec<String>, referer: &str) -> String {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let mut routes = self.routes.lock().unwrap();
        // 仅在路由数达到上限（>= 256）时淘汰最小 id（最旧）条目，保证表大小不超过 256。
        if routes.len() >= MAX_ROUTES {
            if let Some(oldest) = routes.keys().min().copied() {
                routes.remove(&oldest);
            }
        }
        routes.insert(
            id,
            Arc::new(ProxyRoute {
                upstreams,
                referer: referer.to_string(),
            }),
        );
        format!("http://{}/m/{}", self.addr, id)
    }
}

impl Drop for MediaProxy {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

struct RequestHead {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
}

fn read_request_head(stream: &mut TcpStream) -> std::io::Result<RequestHead> {
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    let mut buf = Vec::new();
    let mut tmp = [0u8; 1024];
    loop {
        let n = stream.read(&mut tmp)?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
        if buf.windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
        if buf.len() > 32 * 1024 {
            break;
        }
    }
    let text = String::from_utf8_lossy(&buf);
    let mut lines = text.split("\r\n");
    let first = lines.next().unwrap_or("");
    let mut parts = first.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let target = parts.next().unwrap_or("").to_string();
    let path = target.split('?').next().unwrap_or("").to_string();
    let mut headers = Vec::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.push((k.trim().to_ascii_lowercase(), v.trim().to_string()));
        }
    }
    Ok(RequestHead {
        method,
        path,
        headers,
    })
}

fn find_header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(k, _)| k == name)
        .map(|(_, v)| v.as_str())
}

fn write_simple(stream: &mut TcpStream, status: &str, body: &str) {
    let _ = write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nContent-Type: text/plain\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
}

fn handle_conn(
    mut stream: TcpStream,
    routes: &Mutex<HashMap<u64, Arc<ProxyRoute>>>,
    client: &Client,
    probe_client: &Client,
) -> std::io::Result<()> {
    let req = read_request_head(&mut stream)?;
    if req.method != "GET" && req.method != "HEAD" {
        write_simple(&mut stream, "405 Method Not Allowed", "only GET/HEAD");
        return Ok(());
    }
    let id = match req
        .path
        .strip_prefix("/m/")
        .and_then(|s| s.parse::<u64>().ok())
    {
        Some(id) => id,
        None => {
            write_simple(&mut stream, "404 Not Found", "unknown route");
            return Ok(());
        }
    };
    let route = match routes.lock().unwrap().get(&id).cloned() {
        Some(r) => r,
        None => {
            write_simple(&mut stream, "404 Not Found", "unknown route");
            return Ok(());
        }
    };
    let range = find_header(&req.headers, "range").map(str::to_string);
    let is_head = req.method == "HEAD";
    let mut last_err = String::from("no upstream");
    for upstream in &route.upstreams {
        let build = |client: &Client| {
            let method = if is_head { Method::HEAD } else { Method::GET };
            let mut rb = client
                .request(method, upstream)
                .header("User-Agent", PROXY_UA)
                .header("Referer", route.referer.as_str())
                .header("Accept", "*/*");
            if let Some(r) = &range {
                rb = rb.header("Range", r.as_str());
            }
            rb
        };
        // 响应头阶段预检：带短总超时的客户端发送同样的请求头（含 Range），
        // 只等待并检查响应头；上游接受 TCP 但不发响应头时在此超时并回退。
        match build(probe_client).send() {
            Ok(probe) => {
                let code = probe.status().as_u16();
                if code == 403 || code == 410 || code >= 500 {
                    last_err = format!("{}: http {code}", safe_upstream(upstream));
                    continue;
                }
                // 丢弃预检响应与连接，不读取响应体。
                drop(probe);
            }
            Err(e) => {
                last_err = format!("{}: {}", safe_upstream(upstream), e.without_url());
                continue;
            }
        }
        // 选定上游后用无总时长限制的客户端发起真正的流式请求。
        let resp = match build(client).send() {
            Ok(r) => r,
            Err(e) => {
                last_err = format!("{}: {}", safe_upstream(upstream), e.without_url());
                continue;
            }
        };
        let status = resp.status();
        let code = status.as_u16();
        if code == 403 || code == 410 || code >= 500 {
            last_err = format!("{}: http {code}", safe_upstream(upstream));
            continue;
        }
        let mut head = format!(
            "HTTP/1.1 {code} {}\r\n",
            status.canonical_reason().unwrap_or("")
        );
        for (name, value) in resp.headers() {
            let lname = name.as_str().to_ascii_lowercase();
            if matches!(
                lname.as_str(),
                "content-type"
                    | "content-length"
                    | "content-range"
                    | "accept-ranges"
                    | "cache-control"
            ) {
                if let Ok(v) = value.to_str() {
                    head.push_str(&format!("{name}: {v}\r\n"));
                }
            }
        }
        head.push_str("Connection: close\r\n\r\n");
        stream.write_all(head.as_bytes())?;
        if !is_head {
            let mut resp = resp;
            std::io::copy(&mut resp, &mut stream)?;
        }
        return Ok(());
    }
    write_simple(&mut stream, "502 Bad Gateway", &last_err);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    fn spawn_upstream(
        status: &'static str,
        headers: &'static str,
        body: &'static [u8],
        seen: Option<mpsc::Sender<String>>,
    ) -> String {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        thread::spawn(move || {
            for _ in 0..4 {
                let Ok((mut s, _)) = listener.accept() else {
                    break;
                };
                let mut buf = [0u8; 4096];
                let n = s.read(&mut buf).unwrap_or(0);
                if let Some(tx) = &seen {
                    let _ = tx.send(String::from_utf8_lossy(&buf[..n]).to_string());
                }
                let reply = format!(
                    "HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = s.write_all(reply.as_bytes());
                let _ = s.write_all(body);
            }
        });
        format!("http://{addr}/upstream.mp4")
    }

    #[test]
    fn injects_headers_and_falls_back_on_403() {
        let (tx, rx) = mpsc::channel();
        let primary = spawn_upstream("403 Forbidden", "", b"", None);
        let backup = spawn_upstream(
            "206 Partial Content",
            "Content-Range: bytes 0-4/10\r\nAccept-Ranges: bytes\r\nContent-Type: video/mp4\r\n",
            b"VIDEO",
            Some(tx),
        );
        let proxy = MediaProxy::start().unwrap();
        let url = proxy.local_url(vec![primary, backup], "https://www.douyin.com/");
        let client = Client::builder().no_proxy().build().unwrap();
        let resp = client
            .get(&url)
            .header("Range", "bytes=0-4")
            .send()
            .unwrap();
        assert_eq!(resp.status().as_u16(), 206);
        assert_eq!(resp.bytes().unwrap().as_ref(), b"VIDEO");
        let seen = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(seen.contains("GET /upstream.mp4 HTTP/1.1"));
        // hyper 以 HTTP/1.1 小写头名发包（头部名大小写不敏感），故这里按小写匹配。
        let seen_lower = seen.to_ascii_lowercase();
        assert!(seen_lower.contains("referer: https://www.douyin.com/"));
        assert!(seen_lower.contains("user-agent: mozilla/5.0"));
        assert!(seen_lower.contains("range: bytes=0-4"));
    }

    #[test]
    fn error_body_redacts_upstream_query() {
        // 上游返回 403，URL 带签名查询串：502 错误体必须去掉 query，不得泄露 sign/biz_sign 值。
        let base = spawn_upstream("403 Forbidden", "", b"", None);
        let upstream = format!("{base}?sign=SECRETSIGN&biz_sign=SECRETBIZ&signature=SECRETSIG");
        let proxy = MediaProxy::start().unwrap();
        let url = proxy.local_url(vec![upstream], "https://www.douyin.com/");
        let client = Client::builder().no_proxy().build().unwrap();
        let resp = client.get(&url).send().unwrap();
        assert_eq!(resp.status().as_u16(), 502);
        let body = resp.text().unwrap();
        assert!(body.contains("/upstream.mp4: http 403"), "body={body}");
        assert!(!body.contains('?'), "query must be stripped: {body}");
        assert!(!body.contains("SECRET"), "signature values leaked: {body}");
        assert!(!body.contains("sign="), "sign param leaked: {body}");
        assert_eq!(safe_upstream("https://a/b?x=1"), "https://a/b");
        assert_eq!(safe_upstream("https://a/b"), "https://a/b");
    }

    #[test]
    fn routes_are_capped_and_evict_oldest() {
        let proxy = MediaProxy::start().unwrap();
        for _ in 0..MAX_ROUTES {
            let _ = proxy.local_url(
                vec!["http://127.0.0.1:9/x".into()],
                "https://www.douyin.com/",
            );
        }
        assert_eq!(proxy.routes.lock().unwrap().len(), MAX_ROUTES);
        assert!(proxy.routes.lock().unwrap().contains_key(&1));

        // 达到上限后再插入：淘汰最小 id（1），总数仍为 256。
        let _ = proxy.local_url(
            vec!["http://127.0.0.1:9/x".into()],
            "https://www.douyin.com/",
        );
        {
            let routes = proxy.routes.lock().unwrap();
            assert_eq!(routes.len(), MAX_ROUTES);
            assert!(!routes.contains_key(&1), "oldest route must be evicted");
            assert!(routes.contains_key(&2));
            assert!(routes.contains_key(&(MAX_ROUTES as u64 + 1)));
        }
        // 被淘汰路由的本地地址返回 404。
        let client = Client::builder().no_proxy().build().unwrap();
        let resp = client
            .get(format!("http://{}/m/1", proxy.addr()))
            .send()
            .unwrap();
        assert_eq!(resp.status().as_u16(), 404);
    }

    /// 接受 TCP 连接但永不发送响应头的上游（响应头阶段卡死）。
    fn spawn_stalling_upstream() -> String {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        thread::spawn(move || {
            let mut held = Vec::new();
            for _ in 0..8 {
                match listener.accept() {
                    Ok((s, _)) => held.push(s),
                    Err(_) => break,
                }
            }
        });
        format!("http://{addr}/stalled.mp4")
    }

    #[test]
    fn fails_over_when_primary_stalls_before_headers() {
        let primary = spawn_stalling_upstream();
        let backup = spawn_upstream(
            "206 Partial Content",
            "Content-Range: bytes 0-4/10\r\nAccept-Ranges: bytes\r\nContent-Type: video/mp4\r\n",
            b"VIDEO",
            None,
        );
        let proxy = MediaProxy::start_with_probe_timeout(Duration::from_millis(400)).unwrap();
        let url = proxy.local_url(vec![primary, backup], "https://www.douyin.com/");
        let client = Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        let start = std::time::Instant::now();
        let resp = client
            .get(&url)
            .header("Range", "bytes=0-4")
            .send()
            .unwrap();
        assert_eq!(resp.status().as_u16(), 206);
        assert_eq!(resp.bytes().unwrap().as_ref(), b"VIDEO");
        assert!(
            start.elapsed() < Duration::from_secs(3),
            "failover to backup took {:?}",
            start.elapsed()
        );
    }
}
