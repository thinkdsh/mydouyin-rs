//! 本地回环 HTTP 媒体代理：只监听 127.0.0.1，向上游注入 Referer/UA、透传 Range，
//! 并在 403/410/5xx/超时时回退到备用上游 CDN。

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
            // 流式响应体不应受总时长限制（reqwest blocking 的 `.timeout()` 会覆盖响应体传输，
            // 慢 CDN / 大 1080p 条目超过 30s 会被中途截断）；上游仅靠 connect_timeout 在死/黑洞地址时回退，
            // 传输中途停滞由客户端 / MF 侧与 OS TCP 处理。
            let client = Client::builder()
                .connect_timeout(Duration::from_secs(8))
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
                        thread::spawn(move || {
                            let _ = handle_conn(stream, &routes, &client);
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
        self.routes.lock().unwrap().insert(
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
        let method = if is_head { Method::HEAD } else { Method::GET };
        let mut rb = client
            .request(method, upstream)
            .header("User-Agent", PROXY_UA)
            .header("Referer", route.referer.as_str())
            .header("Accept", "*/*");
        if let Some(r) = &range {
            rb = rb.header("Range", r.as_str());
        }
        let resp = match rb.send() {
            Ok(r) => r,
            Err(e) => {
                last_err = format!("{upstream}: {e}");
                continue;
            }
        };
        let status = resp.status();
        let code = status.as_u16();
        if code == 403 || code == 410 || code >= 500 {
            last_err = format!("{upstream}: http {code}");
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
}
