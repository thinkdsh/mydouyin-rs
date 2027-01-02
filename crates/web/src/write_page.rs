//! 隐藏签名页宿主：专用 STA 线程 + 异步 JS 桥，实现 `mydouyin_api::web::WebPage`。
//!
//! - 线程内按需创建 800x900 窗口（WebView2 保持可见渲染、外层 HWND 隐藏，避免 0x0/不可见页
//!   节流安全 SDK 与 rAF），直接加载完整抖音页 `/user/self`（`user_data_dir` 共享环境，拦截视频流），
//!   等待完整签名就绪条件稳定 500ms；
//! - 闲置 10 秒自动销毁宿主与窗口，下一条命令到来时重建；
//! - `execute_script` 不会等待 Promise，因此异步 JS 通过 `window.__mdEval` 标记轮询桥接；
//! - 可见验证窗（`open_verify_page`）在同一 STA 线程上使用共享环境创建第二个控制器，
//!   关闭/超时后销毁，不影响已存在的隐藏签名页宿主。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use mydouyin_api::web::{
    build_verify_probe_js, passport_verify_js, verify_probe_passed, VerifyFlowMode,
    VerifyFlowResult, WebPage, WebPageError, CAPTCHA_STATE_JS, VERIFY_LAYOUT_JS,
};
use serde::Deserialize;
use windows::Win32::Foundation::HWND;

use crate::controller::{self, WebCookie, WebError, WebHost};
use crate::sign_page::parse_inner_json;

const IDLE_TIMEOUT: Duration = Duration::from_secs(10);
const READY_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_VERIFY_TIMEOUT: Duration = Duration::from_secs(180);
const POLL_INTERVAL: Duration = Duration::from_millis(100);
const TICK: Duration = Duration::from_millis(20);
const CLOSE_WAIT: Duration = Duration::from_secs(5);
/// 宿主就绪预算中的 WebView2 创建/窗口初始化开销余量（覆盖 `ensure_ready` 轮询
/// `READY_TIMEOUT` 之外的 `WebHost::create` 与导航准备耗时，防止调用方先于命令超时）。
const WEBVIEW_INIT_MARGIN: Duration = Duration::from_secs(15);
/// 可见验证窗口关闭后的清理预算（关闭 WebView2 控制器并销毁窗口）。
const VERIFY_CLEANUP_MARGIN: Duration = Duration::from_secs(10);

/// 签名页完整就绪条件（与参考实现 `waitForSigningJS` 一致）：页面完成、bdms/DTraitSDK
/// 存在且 ucSecureConsumerSDK 就绪（存在时），并稳定 500ms。
const SIGN_PAGE_READY_JS: &str = r#"(() => {
  const sdk = window.ucSecureConsumerSDK;
  const st = sdk && typeof sdk.getStatus === 'function' && sdk.getStatus();
  // 现代抖音 securitySDK 接管时 ucSecureConsumerSDK 固定 'skipped'；DOM 非 loading 即可。
  const ucOk = !st || st.state === 'ready' || (st.state === 'skipped' && typeof window.securitySDK === 'object');
  const ok = document.readyState !== 'loading' && location.origin === 'https://www.douyin.com' &&
             !window.__mdSignPage && !!window.bdms && !!window.DTraitSDK && ucOk;
  if (ok) {
    if (!window.__mdSigningSince) window.__mdSigningSince = Date.now();
    return JSON.stringify({ ready: Date.now() - window.__mdSigningSince >= 500, lightweight: false });
  }
  window.__mdSigningSince = 0;
  const lightweight = !!window.__mdSignPage && !window.DTraitSDK;
  return JSON.stringify({ ready: false, lightweight });
})()"#;

/// 页面读取 JS（移植参考实现 `pageFetch` 的等待与验证码 DOM 轮询）。
/// 占位符 `__URL__` 由 Rust 侧替换为 JSON 字符串字面量。
const PAGE_GET_JS: &str = r##"const url = __URL__;
for (const start = Date.now(); document.readyState === "loading" || !window.bdms;) {
  if (Date.now() - start >= 8000) throw new Error("抖音网页还没准备好，请稍后重试");
  await new Promise(resolve => setTimeout(resolve, 100));
}
const capEl = document.getElementById("captcha_container");
const capBefore = capEl ? capEl.childElementCount : 0;
const bodyBefore = document.body ? document.body.childElementCount : 0;
const hasCaptcha = () => {
  if (capEl && capEl.childElementCount > capBefore) return "capEl";
  if (window.__mdSignPage && document.body && document.body.childElementCount > bodyBefore) {
    for (let i = bodyBefore; i < document.body.children.length; i++) {
      const tag = document.body.children[i].tagName;
      if (tag !== "SCRIPT" && tag !== "STYLE" && tag !== "LINK") return "signBody";
    }
  }
  const m = document.querySelector(".captcha_verify_container, .vc-captcha-verify-container, #secsdk-captcha-drag-wrapper, iframe[src*='/verifycenter/captcha/'], #vc_captcha_wrapper");
  if (m) return "sel";
  if ([...document.querySelectorAll("#uc-second-verify *, .second-verify-mask, [class*='second_verify_mask'], [class*='face_auth_mask'], .vc-second-valid-container, .vc-second-valid-mask")].some(el => {
    const r = el.getBoundingClientRect();
    return r.width > 0 && r.height > 0 && getComputedStyle(el).visibility === "visible";
  })) return "secondVerify";
  return "";
};
return await new Promise((resolve, reject) => {
  let done = false;
  const finish = (v) => {
    if (done) return;
    done = true;
    clearInterval(iv);
    clearTimeout(to);
    resolve(v);
  };
  const iv = setInterval(() => {
    const reason = hasCaptcha();
    if (reason) finish({ http: 200, text: "", verify: true, verifyHeader: "", why: "captcha:" + reason });
  }, 200);
  const to = setTimeout(() => finish({ http: 200, text: "", verify: true, verifyHeader: "", why: "timeout" }), 10000);
  fetch(url, { method: "GET", credentials: "include" }).then(async (r) => {
    const text = await r.text();
    finish({ http: r.status, text, verify: false, verifyHeader: r.headers.get("x-vc-bdturing-parameters") || "" });
  }).catch((e) => {
    if (!done) {
      done = true;
      clearInterval(iv);
      clearTimeout(to);
      reject(e);
    }
  });
});"##;

/// 自增的异步求值标记 ID。
static NEXT_EVAL_ID: AtomicU64 = AtomicU64::new(1);

enum Cmd {
    Eval {
        js: String,
        timeout: Duration,
        reply: Sender<Result<String, WebPageError>>,
    },
    Prepare {
        reply: Sender<Result<(), WebPageError>>,
    },
    PageGet {
        path_and_query: String,
        timeout: Duration,
        reply: Sender<Result<Vec<u8>, WebPageError>>,
    },
    OpenVerify {
        url: Option<String>,
        timeout: Duration,
        reply: Sender<Result<(), WebPageError>>,
    },
    VerifyFlow {
        mode: VerifyFlowMode,
        timeout: Duration,
        reply: Sender<Result<VerifyFlowResult, WebPageError>>,
    },
    Cookies {
        reply: Sender<Result<Vec<(String, String)>, WebPageError>>,
    },
    WriteCookies {
        cookies: Vec<(String, String)>,
        reply: Sender<Result<(), WebPageError>>,
    },
    Close {
        reply: Sender<()>,
    },
}

/// 命令信封：携带调用方绝对截止时间与取消标记。
///
/// 所有命令在一条 STA 线程串行执行，排在慢命令（或最长 180s 的验证流程）后面的命令
/// 会在队列里消耗调用方预算。调用方超时后必须把 `cancelled` 置位，出队时若已取消或
/// 超过截止时间则直接跳过不执行——尤其是写 `Eval`，绝不能出现“调用方已报超时，
/// 页面稍后仍把写请求发出去”的情况（`Close` 永远执行，确保宿主可关闭）。
struct Envelope {
    cmd: Cmd,
    deadline: Instant,
    cancelled: Arc<AtomicBool>,
}

fn should_skip_envelope(
    cmd: &Cmd,
    deadline: Instant,
    cancelled: &AtomicBool,
    now: Instant,
) -> bool {
    if matches!(cmd, Cmd::Close { .. }) {
        return false;
    }
    cancelled.load(Ordering::SeqCst) || now >= deadline
}

fn cmd_kind(cmd: &Cmd) -> &'static str {
    match cmd {
        Cmd::Eval { .. } => "eval",
        Cmd::Prepare { .. } => "prepare",
        Cmd::PageGet { .. } => "page_get",
        Cmd::OpenVerify { .. } => "open_verify",
        Cmd::VerifyFlow { .. } => "verify_flow",
        Cmd::Cookies { .. } => "cookies",
        Cmd::WriteCookies { .. } => "write_cookies",
        Cmd::Close { .. } => "close",
    }
}

/// 每账号一个的写签名页宿主（线程安全，命令在专用 STA 线程串行执行）。
pub struct WritePageHost {
    cmd_tx: Mutex<Option<Sender<Envelope>>>,
    join: Mutex<Option<JoinHandle<()>>>,
    user_data_dir: PathBuf,
}

impl WritePageHost {
    /// 启动专用 STA 线程；线程内按需创建隐藏 0x0 窗口 + 不可见 WebView2（同一
    /// `user_data_dir` 共享环境），闲置 10s 销毁，下一条命令重建。
    pub fn start(user_data_dir: PathBuf) -> Result<Arc<Self>, WebError> {
        let (tx, rx) = mpsc::channel::<Envelope>();
        let dir = user_data_dir.clone();
        let join = thread::Builder::new()
            .name("mydouyin-write-page".to_string())
            .spawn(move || run_loop(rx, dir))?;
        Ok(Arc::new(Self {
            cmd_tx: Mutex::new(Some(tx)),
            join: Mutex::new(Some(join)),
            user_data_dir,
        }))
    }

    /// 该宿主使用的 WebView2 user data 目录。
    pub fn user_data_dir(&self) -> &Path {
        &self.user_data_dir
    }

    fn send(&self, env: Envelope) -> Result<(), WebPageError> {
        let guard = self.cmd_tx.lock().unwrap_or_else(|e| e.into_inner());
        match guard.as_ref() {
            Some(tx) => tx.send(env).map_err(|_| WebPageError::Closed),
            None => Err(WebPageError::Closed),
        }
    }

    fn request<T>(
        &self,
        wait: Duration,
        build: impl FnOnce(Sender<Result<T, WebPageError>>) -> Cmd,
    ) -> Result<T, WebPageError> {
        let (reply, rx) = mpsc::channel();
        let cancelled = Arc::new(AtomicBool::new(false));
        let deadline = Instant::now() + wait;
        self.send(Envelope {
            cmd: build(reply),
            deadline,
            cancelled: cancelled.clone(),
        })?;
        match rx.recv_timeout(wait) {
            Ok(res) => res,
            Err(RecvTimeoutError::Timeout) => {
                cancelled.store(true, Ordering::SeqCst);
                Err(WebPageError::Timeout)
            }
            Err(RecvTimeoutError::Disconnected) => {
                cancelled.store(true, Ordering::SeqCst);
                Err(WebPageError::Closed)
            }
        }
    }

    /// 发送 Close 并等待 STA 线程清理退出（有界等待，超时则分离线程，不阻塞调用方）。
    pub fn close(&self) {
        self.close_with_wait(Some(CLOSE_WAIT));
    }

    /// 发送 Close 并阻塞等待 STA 线程真正退出（仅供后台线程调用）。
    ///
    /// 若 STA 线程正在运行可见验证窗口（最长 180s），此调用会等待其结束/超时后再退出，
    /// 保证同一 `user_data_dir` 不会在旧宿主仍存活时被重新创建。
    pub fn close_and_join(&self) {
        self.close_with_wait(None);
    }

    /// 仅发送 Close 命令后立刻返回，不等待 STA 线程退出/join。
    ///
    /// 供后台关闭线程无法创建时的兜底路径使用（避免在 core 线程阻塞等待）。
    pub fn request_close_no_wait(&self) {
        let tx = self.cmd_tx.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(tx) = tx {
            let (reply, _rx) = mpsc::channel();
            let _ = tx.send(Envelope {
                cmd: Cmd::Close { reply },
                deadline: Instant::now() + MAX_VERIFY_TIMEOUT + CLOSE_WAIT,
                cancelled: Arc::new(AtomicBool::new(false)),
            });
        }
    }

    fn close_with_wait(&self, wait: Option<Duration>) {
        let tx = self.cmd_tx.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(tx) = tx {
            let (reply, rx) = mpsc::channel();
            let env = Envelope {
                cmd: Cmd::Close { reply },
                deadline: Instant::now() + MAX_VERIFY_TIMEOUT + CLOSE_WAIT,
                cancelled: Arc::new(AtomicBool::new(false)),
            };
            if tx.send(env).is_ok() {
                match wait {
                    Some(limit) => {
                        let _ = rx.recv_timeout(limit);
                    }
                    None => {
                        let _ = rx.recv();
                    }
                }
            }
        }
        let handle = self.join.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(handle) = handle {
            match wait {
                Some(limit) => {
                    let deadline = Instant::now() + limit;
                    while !handle.is_finished() && Instant::now() < deadline {
                        thread::sleep(Duration::from_millis(10));
                    }
                    if handle.is_finished() {
                        let _ = handle.join();
                    }
                }
                None => {
                    let _ = handle.join();
                }
            }
        }
    }
}

impl Drop for WritePageHost {
    fn drop(&mut self) {
        self.close();
    }
}

/// 宿主就绪预算：`READY_TIMEOUT`（签名页轮询/等待） + `WEBVIEW_INIT_MARGIN`
/// （WebView2 创建与窗口初始化开销）。所有可能触发宿主的命令等待上限都必须覆盖它，
/// 否则调用方会在命令仍在执行时超时，导致写操作重试重复提交或 Cookie 同步误报超时。
fn host_ready_budget() -> Duration {
    READY_TIMEOUT.saturating_add(WEBVIEW_INIT_MARGIN)
}

/// eval 命令等待上限：JS 自身超时 + 宿主就绪/创建预算（`Eval` 先 `ensure_ready()` 再求值）。
fn eval_wait(timeout: Duration) -> Duration {
    timeout.saturating_add(host_ready_budget())
}

/// prepare 命令等待上限（需重建隐藏宿主并等待签名页就绪）。
fn prepare_wait() -> Duration {
    host_ready_budget()
}

/// page_get 命令等待上限：读取超时 + 可能的重建宿主预算（`ensure_ready` + WebView2 创建）。
fn page_get_wait(timeout: Duration) -> Duration {
    timeout.saturating_add(host_ready_budget())
}

/// open_verify / verify_flow 命令等待上限：窗口超时（上限 180s）+ 关闭/销毁窗口的清理预算。
fn open_verify_wait(timeout: Duration) -> Duration {
    timeout
        .min(MAX_VERIFY_TIMEOUT)
        .saturating_add(VERIFY_CLEANUP_MARGIN)
}

fn verify_flow_wait(timeout: Duration) -> Duration {
    open_verify_wait(timeout)
}

/// Cookie 读写命令等待上限：覆盖按需创建 WebView2 宿主（`ensure_webview`）的开销。
fn cookie_wait() -> Duration {
    host_ready_budget()
}

impl WebPage for WritePageHost {
    fn eval_js(&self, js: &str, timeout: Duration) -> Result<String, WebPageError> {
        self.request(eval_wait(timeout), |reply| Cmd::Eval {
            js: js.to_string(),
            timeout,
            reply,
        })
    }

    fn prepare_write(&self) -> Result<(), WebPageError> {
        self.request(prepare_wait(), |reply| Cmd::Prepare { reply })
    }

    fn page_get(&self, path_and_query: &str, timeout: Duration) -> Result<Vec<u8>, WebPageError> {
        self.request(page_get_wait(timeout), |reply| Cmd::PageGet {
            path_and_query: path_and_query.to_string(),
            timeout,
            reply,
        })
    }

    fn open_verify_page(&self, url: Option<&str>, timeout: Duration) -> Result<(), WebPageError> {
        let url = url.map(str::to_string);
        self.request(open_verify_wait(timeout), |reply| Cmd::OpenVerify {
            url,
            timeout,
            reply,
        })
    }

    fn run_verify_flow(
        &self,
        mode: &VerifyFlowMode,
        timeout: Duration,
    ) -> Result<VerifyFlowResult, WebPageError> {
        let mode = mode.clone();
        self.request(verify_flow_wait(timeout), |reply| Cmd::VerifyFlow {
            mode,
            timeout,
            reply,
        })
    }

    fn cookies(&self) -> Result<Vec<(String, String)>, WebPageError> {
        self.request(cookie_wait(), |reply| Cmd::Cookies { reply })
    }

    fn write_cookies(&self, cookies: &[(String, String)]) -> Result<(), WebPageError> {
        let cookies = cookies.to_vec();
        self.request(cookie_wait(), |reply| Cmd::WriteCookies { cookies, reply })
    }

    fn close(&self) {
        WritePageHost::close(self);
    }
}

fn run_loop(rx: mpsc::Receiver<Envelope>, user_data_dir: PathBuf) {
    let mut state = HostState::new(user_data_dir);
    loop {
        match rx.recv_timeout(IDLE_TIMEOUT) {
            Ok(env) => {
                let Envelope {
                    cmd,
                    deadline,
                    cancelled,
                } = env;
                let now = Instant::now();
                let kind = cmd_kind(&cmd);
                if should_skip_envelope(&cmd, deadline, &cancelled, now) {
                    eprintln!("page_cmd_skip kind={kind} reason=expired");
                    continue;
                }
                let exec_start = Instant::now();
                if !handle_cmd(&mut state, cmd, deadline) {
                    break;
                }
                let exec_ms = exec_start.elapsed().as_millis();
                if exec_ms >= 8000 {
                    eprintln!("page_cmd_slow kind={kind} exec_ms={exec_ms}");
                }
            }
            Err(RecvTimeoutError::Timeout) => {
                // 闲置销毁（隐藏窗口 + WebView2），线程继续等待下一条命令并重建。
                state.shutdown();
            }
            Err(RecvTimeoutError::Disconnected) => {
                state.shutdown();
                break;
            }
        }
    }
}

fn remaining_until(deadline: Instant, now: Instant) -> Option<Duration> {
    deadline
        .checked_duration_since(now)
        .filter(|d| !d.is_zero())
}

/// 就绪阶段预算：比 `host_ready_budget()` 少 2s 余量，保证就绪+后续 Cookie/回包在调用方
/// `recv_timeout` 前完成，不再出现调用方超时后命令仍在跑、随后又把写请求发出的情况。
fn ready_exec_budget() -> Duration {
    host_ready_budget().saturating_sub(Duration::from_secs(2))
}

fn handle_cmd(state: &mut HostState, cmd: Cmd, deadline: Instant) -> bool {
    match cmd {
        Cmd::Close { reply } => {
            state.shutdown();
            let _ = reply.send(());
            return false;
        }
        Cmd::Prepare { reply } => {
            let res = match remaining_until(deadline, Instant::now()) {
                Some(_) => {
                    let ready_deadline = deadline.min(Instant::now() + ready_exec_budget());
                    state.ensure_write_ready(ready_deadline).and_then(|()| {
                        if remaining_until(deadline, Instant::now()).is_none() {
                            return Err(WebPageError::Timeout);
                        }
                        state.prepare_douyin_write_cookies()
                    })
                }
                None => Err(WebPageError::Timeout),
            };
            let _ = reply.send(res);
        }
        Cmd::Eval { js, timeout, reply } => {
            let res = match remaining_until(deadline, Instant::now()) {
                Some(_) => {
                    // 给 JS 求值预留完整 `timeout`：就绪最多用到 `deadline - timeout`，
                    // 剩余不足 `timeout` 时不启动写 JS（避免截短预算超时后页内 fetch 仍落库）。
                    let ready_deadline = deadline
                        .checked_sub(timeout)
                        .unwrap_or(deadline)
                        .min(Instant::now() + ready_exec_budget());
                    state.ensure_eval_page(ready_deadline).and_then(|()| {
                        match remaining_until(deadline, Instant::now()) {
                            Some(left) if left >= timeout => state.eval(&js, timeout),
                            _ => Err(WebPageError::Timeout),
                        }
                    })
                }
                None => Err(WebPageError::Timeout),
            };
            let _ = reply.send(res);
        }
        Cmd::PageGet {
            path_and_query,
            timeout,
            reply,
        } => {
            let res = match remaining_until(deadline, Instant::now()) {
                Some(left) => state.page_get(&path_and_query, timeout.min(left), deadline),
                None => Err(WebPageError::Timeout),
            };
            let _ = reply.send(res);
        }
        Cmd::OpenVerify {
            url,
            timeout,
            reply,
        } => {
            let res = match remaining_until(deadline, Instant::now()) {
                Some(left) => state.open_verify(url.as_deref(), timeout.min(left)),
                None => Err(WebPageError::Timeout),
            };
            let _ = reply.send(res);
        }
        Cmd::VerifyFlow {
            mode,
            timeout,
            reply,
        } => {
            let res = match remaining_until(deadline, Instant::now()) {
                Some(left) => state.run_verify_flow(&mode, timeout.min(left)),
                None => Err(WebPageError::Timeout),
            };
            let _ = reply.send(res);
        }
        Cmd::Cookies { reply } => {
            let res = if remaining_until(deadline, Instant::now()).is_some() {
                state.cookies_impl()
            } else {
                Err(WebPageError::Timeout)
            };
            let _ = reply.send(res);
        }
        Cmd::WriteCookies { cookies, reply } => {
            let res = if remaining_until(deadline, Instant::now()).is_some() {
                state.write_cookies_impl(&cookies)
            } else {
                Err(WebPageError::Timeout)
            };
            let _ = reply.send(res);
        }
    }
    true
}

struct HostState {
    user_data_dir: PathBuf,
    host: Option<WebHost>,
    window: Option<HWND>,
    /// 当前宿主是否已满足签名页完整就绪条件。
    ready: bool,
    /// 只读 `page_get` 与 Captcha 验证共用的完整抖音首页（平时隐藏窗口保留页面）。
    read_host: Option<WebHost>,
    read_window: Option<HWND>,
}

impl HostState {
    fn new(user_data_dir: PathBuf) -> Self {
        Self {
            user_data_dir,
            host: None,
            window: None,
            ready: false,
            read_host: None,
            read_window: None,
        }
    }

    fn shutdown(&mut self) {
        if let Some(host) = self.host.take() {
            host.close();
        }
        if let Some(hwnd) = self.window.take() {
            controller::destroy_window(hwnd);
        }
        self.close_read_host();
        self.ready = false;
    }

    fn close_read_host(&mut self) {
        if let Some(host) = self.read_host.take() {
            host.close();
        }
        if let Some(hwnd) = self.read_window.take() {
            controller::destroy_window(hwnd);
        }
    }

    /// 仅创建隐藏外层窗口与 WebView2（不等待签名页就绪），供 Cookie 读写与写签名使用。
    ///
    /// 外层 HWND 创建后立即隐藏，但 WebView2 `IsVisible=true` 且视口为 800x900：
    /// 0x0 + `IsVisible=false` 会触发 Chromium 定时器/RAF 节流并让 `DTraitSDK` 等安全脚本迟迟不就绪。
    fn ensure_webview(&mut self) -> Result<(), WebPageError> {
        if self.host.is_some() {
            return Ok(());
        }
        controller::set_dpi_awareness();
        let hwnd = controller::create_window("mydouyin-rs sign", 800, 900)
            .map_err(|e| WebPageError::Unavailable(format!("创建签名页窗口失败：{e}")))?;
        let host = match WebHost::create(hwnd, &self.user_data_dir, true) {
            Ok(host) => host,
            Err(e) => {
                controller::destroy_window(hwnd);
                return Err(WebPageError::Unavailable(format!(
                    "创建签名页 WebView2 失败：{e}"
                )));
            }
        };
        controller::hide_window(hwnd);
        self.host = Some(host);
        self.window = Some(hwnd);
        self.ready = false;
        Ok(())
    }

    /// 当前宿主是否已停留在完整 douyin.com 页面文档（非 about:blank/跨源/轻量注入页）。
    fn on_douyin_page(&self) -> bool {
        let (Some(host), Some(hwnd)) = (self.host.as_ref(), self.window) else {
            return false;
        };
        if controller::window_closed_handle(hwnd) {
            return false;
        }
        host.execute_script("location.origin === 'https://www.douyin.com' && !window.__mdSignPage")
            .map(|raw| parse_js_bool(&raw))
            .unwrap_or(false)
    }

    /// 写操作前置就绪：直接加载完整抖音页 `/user/self`（参考 Go `douyinHome`，线上抖音
    /// 已退役独立 ucSecureConsumerSDK，写页不经过 robots.txt 静态 HTML 中转）。
    /// 已就绪且仍在 douyin.com 完整页时直接复用，绝不因单次探测失败销毁宿主。
    fn ensure_write_ready(&mut self, budget_deadline: Instant) -> Result<(), WebPageError> {
        if self.ready && self.on_douyin_page() {
            return Ok(());
        }
        self.ensure_webview()?;
        if !self.on_douyin_page() {
            // 每次进入未就绪分支只导航一次；后续轮询不重置导航，给足页面连续加载时间。
            if let Some(host) = self.host.as_ref() {
                host.navigate("https://www.douyin.com/user/self")
                    .map_err(|e| WebPageError::Unavailable(format!("加载签名页失败：{e}")))?;
            }
        }
        self.wait_sign_page_ready(budget_deadline)?;
        self.ready = true;
        Ok(())
    }

    /// Eval 前置：已有完整 douyin.com 页面文档时直接在该页执行（写 JS 自带 waitForSigningJS，
    /// passport 续接 JS 需要在当前隐藏页原样重发）；无页面时才加载完整写页。
    fn ensure_eval_page(&mut self, budget_deadline: Instant) -> Result<(), WebPageError> {
        if self.on_douyin_page() {
            return Ok(());
        }
        self.ensure_write_ready(budget_deadline)
    }

    /// 只读兜底页（page_get）与 Captcha 验证共用的完整抖音页（douyinHome `/user/self`）。
    ///
    /// 与参考实现一致使用 `/user/self`：不播放视频所以能到达 `readyState=complete`（首页 `/`
    /// 的 `<video>` 长拉流会把 readyState 卡在 interactive）；同时必须是真实完整页文档，
    /// 不能用 `document.write` 注入的 `__mdSignPage` 轻量页。验证通过后仅隐藏外层窗口保留本页，
    /// 紧接着的 `page_get` 通过 `read_page_usable` 直接在同一文档上执行（对应 Go `KeepReplyPage`）。
    fn ensure_read_page(&mut self, cmd_deadline: Instant) -> Result<(), WebPageError> {
        if self.read_page_usable() {
            return Ok(());
        }
        self.close_read_host();
        controller::set_dpi_awareness();
        let hwnd = controller::create_window("mydouyin-rs read", 800, 900)
            .map_err(|e| WebPageError::Unavailable(format!("创建只读页窗口失败：{e}")))?;
        // WebView2 自身保持 visible=true，避免 Chromium 后台定时器/网络节流；外层 HWND 隐藏即可。
        let host = match WebHost::create(hwnd, &self.user_data_dir, true) {
            Ok(host) => host,
            Err(e) => {
                controller::destroy_window(hwnd);
                return Err(WebPageError::Unavailable(format!(
                    "创建只读页 WebView2 失败：{e}"
                )));
            }
        };
        self.read_host = Some(host);
        self.read_window = Some(hwnd);
        let ready_deadline = cmd_deadline.min(Instant::now() + Duration::from_secs(25));
        let mut last_err = WebPageError::Unavailable("只读抖音页未就绪".to_string());
        for attempt in 0..2u8 {
            let Some(total_left) = remaining_until(ready_deadline, Instant::now()) else {
                break;
            };
            if let Some(host) = self.read_host.as_ref() {
                if let Err(e) = host.navigate("https://www.douyin.com/user/self") {
                    last_err = WebPageError::Unavailable(format!("加载只读抖音页失败：{e}"));
                    continue;
                }
            }
            let slice = if attempt == 0 {
                total_left.min(Duration::from_secs(10))
            } else {
                total_left
            };
            match self.wait_read_page_ready(slice) {
                Ok(()) => return Ok(()),
                Err(WebPageError::Closed) => {
                    self.close_read_host();
                    return Err(WebPageError::Closed);
                }
                Err(e) => last_err = e,
            }
        }
        self.close_read_host();
        Err(last_err)
    }

    fn read_page_usable(&self) -> bool {
        const USABLE_JS: &str = "location.origin === 'https://www.douyin.com' && document.readyState !== 'loading' && typeof window.bdms === 'object' && !window.__mdSignPage";
        let (Some(host), Some(hwnd)) = (self.read_host.as_ref(), self.read_window) else {
            return false;
        };
        if controller::window_closed_handle(hwnd) {
            return false;
        }
        host.execute_script(USABLE_JS)
            .map(|raw| parse_js_bool(&raw))
            .unwrap_or(false)
    }

    fn wait_read_page_ready(&self, budget: Duration) -> Result<(), WebPageError> {
        // 与参考实现 fullPageCheckJS 一致：完整 douyinHome、bdms 对象、非 __mdSignPage、
        // 非零视口；完整安全 SDK 迟迟未齐时按 Go `fullPageSDKWait`（4s）走 bdms-only 兜底。
        const READ_READY_JS: &str = r#"(() => {
            if (location.origin !== "https://www.douyin.com" || document.readyState === "loading") return "wait";
            if (window.__mdSignPage || typeof window.bdms !== "object") return "wait";
            if (innerWidth <= 0 || innerHeight <= 0) return "wait";
            if ((typeof window.securitySDK === "object" && typeof window.DTraitSDK !== "undefined") || typeof window.ucSecureConsumerSDK === "object" || typeof window.DTraitSDK === "object") return "ready";
            return "bdms-only";
        })()"#;
        let host = self
            .read_host
            .as_ref()
            .ok_or_else(|| WebPageError::Unavailable("只读页宿主未创建".to_string()))?;
        let hwnd = self
            .read_window
            .ok_or_else(|| WebPageError::Unavailable("只读页窗口未创建".to_string()))?;
        let deadline = Instant::now() + budget;
        let mut bdms_ready_since: Option<Instant> = None;
        let mut last_diag = String::new();
        loop {
            let _ = controller::pump_messages();
            if controller::window_closed_handle(hwnd) {
                return Err(WebPageError::Closed);
            }
            if Instant::now() >= deadline {
                if let Ok(d) = host.execute_script("JSON.stringify({o:location.origin,rs:document.readyState,b:typeof window.bdms,t:typeof window.DTraitSDK,w:innerWidth,h:innerHeight,md:!!window.__mdSignPage})") {
                    if let Some(v) = parse_inner_json(&d) {
                        last_diag = v.to_string();
                    }
                }
                return Err(WebPageError::Unavailable(format!(
                    "只读抖音页未就绪（{last_diag}）"
                )));
            }
            if let Ok(raw) = host.execute_script(READ_READY_JS) {
                let state = parse_js_string(&raw)
                    .unwrap_or_else(|| raw.trim().trim_matches('"').to_string());
                match state.as_str() {
                    "ready" => return Ok(()),
                    "bdms-only" => {
                        let since = bdms_ready_since.get_or_insert_with(Instant::now);
                        if since.elapsed() >= Duration::from_secs(4) {
                            return Ok(());
                        }
                    }
                    _ => bdms_ready_since = None,
                }
            }
            thread::sleep(Duration::from_millis(150));
        }
    }

    fn read_eval(&self, js: &str, timeout: Duration) -> Result<String, WebPageError> {
        let host = self.read_host.as_ref().ok_or(WebPageError::Closed)?;
        let hwnd = self.read_window.ok_or(WebPageError::Closed)?;
        eval_async(host, hwnd, js, timeout)
    }

    /// 在只读页上跑 Captcha 验证循环；验证通过后只隐藏窗口不销毁页面，
    /// 供紧接着的重试 `page_get` 在同一页面继续执行（与参考实现 passVerification 一致）。
    fn run_captcha_on_read_page(
        &mut self,
        probe_path_query: &str,
        deadline: Instant,
    ) -> Result<VerifyFlowResult, WebPageError> {
        self.ensure_read_page(deadline)?;
        let Some(hwnd) = self.read_window else {
            return Err(WebPageError::Closed);
        };
        let res = match self.read_host.as_ref() {
            Some(host) => {
                controller::show_window(hwnd);
                captcha_loop_on(host, hwnd, probe_path_query, deadline)
            }
            None => Err(WebPageError::Closed),
        };
        if controller::window_closed_handle(hwnd) {
            self.close_read_host();
        } else {
            controller::hide_window(hwnd);
        }
        res
    }

    /// 纯轮询等待当前宿主文档满足完整签名就绪条件（`SIGN_PAGE_READY_JS` + 500ms 稳定），
    /// 不在内部重复导航，避免重置页面加载与安全 SDK 初始化进度。就绪后做一次指针/静音预热
    /// （对应 Go `pointerWarmJS` 与写脚本前的媒体暂停）。
    fn wait_sign_page_ready(&self, budget_deadline: Instant) -> Result<(), WebPageError> {
        const WARM_JS: &str = r#"(() => {
            try {
                document.querySelectorAll("video,audio").forEach(m => { m.muted = true; try { m.pause(); } catch (_) {} });
                window.__mdPointerSeen = true;
                document.dispatchEvent(new MouseEvent("mousemove", { clientX: Math.max(1, Math.round(innerWidth / 2)), clientY: Math.max(1, Math.round(innerHeight / 2)), bubbles: true }));
            } catch (_) {}
            return true;
        })()"#;
        let host = self
            .host
            .as_ref()
            .ok_or_else(|| WebPageError::Unavailable("签名页宿主未创建".to_string()))?;
        let hwnd = self
            .window
            .ok_or_else(|| WebPageError::Unavailable("签名页窗口未创建".to_string()))?;
        loop {
            let _ = controller::pump_messages();
            if controller::window_closed_handle(hwnd) {
                return Err(WebPageError::Closed);
            }
            if remaining_until(budget_deadline, Instant::now()).is_none() {
                return Err(WebPageError::Unavailable("签名页未就绪".to_string()));
            }
            if let Ok(raw) = host.execute_script(SIGN_PAGE_READY_JS) {
                if let Some(state) = parse_inner_json(&raw) {
                    if state.get("ready").and_then(|v| v.as_bool()) == Some(true) {
                        let _ = host.execute_script(WARM_JS);
                        return Ok(());
                    }
                }
            }
            thread::sleep(Duration::from_millis(150));
        }
    }

    fn eval(&self, js: &str, timeout: Duration) -> Result<String, WebPageError> {
        let host = self.host.as_ref().ok_or(WebPageError::Closed)?;
        let hwnd = self.window.ok_or(WebPageError::Closed)?;
        eval_async(host, hwnd, js, timeout)
    }

    fn page_get(
        &mut self,
        path_and_query: &str,
        timeout: Duration,
        cmd_deadline: Instant,
    ) -> Result<Vec<u8>, WebPageError> {
        self.ensure_read_page(cmd_deadline)?;
        let js = build_page_get_js(path_and_query)?;
        let left = remaining_until(cmd_deadline, Instant::now()).ok_or(WebPageError::Timeout)?;
        let res = self.read_eval(&js, timeout.min(left));
        if self
            .read_window
            .is_some_and(controller::window_closed_handle)
        {
            self.close_read_host();
        }
        let raw = res?;
        let reply: PageGetReply = serde_json::from_str(&raw)
            .map_err(|e| WebPageError::BadReply(format!("页面读取回复解析失败：{e}")))?;
        classify_page_reply(reply)
    }

    fn cookies_impl(&mut self) -> Result<Vec<(String, String)>, WebPageError> {
        self.ensure_webview()?;
        let host = self.host.as_ref().ok_or(WebPageError::Closed)?;
        host.cookies().map_err(|e| map_web_error(e, self.window))
    }

    fn write_cookies_impl(&mut self, cookies: &[(String, String)]) -> Result<(), WebPageError> {
        self.ensure_webview()?;
        let host = self.host.as_ref().ok_or(WebPageError::Closed)?;
        host.write_cookies(cookies)
            .map_err(|e| map_web_error(e, self.window))
    }

    /// 移植 Go `PrepareDouyinWrite`：把仅存在于 `www.douyin.com` 的登录 Cookie
    /// 复制给 `www-hj.douyin.com`（写宿主）。只读取当前 WebView Cookie，不打印值。
    fn prepare_douyin_write_cookies(&mut self) -> Result<(), WebPageError> {
        let host = self.host.as_ref().ok_or(WebPageError::Closed)?;
        let www = host
            .cookies_for("https://www.douyin.com/")
            .map_err(|e| WebPageError::Unavailable(format!("读取抖音网页 Cookie 失败：{e}")))?;
        let write = host
            .cookies_for("https://www-hj.douyin.com/")
            .map_err(|e| WebPageError::Unavailable(format!("读取抖音写宿主 Cookie 失败：{e}")))?;
        let mut all = www;
        all.extend(write);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0);
        let pending = plan_write_host_cookies(&all, now).map_err(|e| match e {
            WriteCookieError::NeedLogin => WebPageError::Unavailable(
                "抖音网页登录已失效，请重新扫码登录或导入 Cookie".to_string(),
            ),
            WriteCookieError::Conflict => {
                WebPageError::Unavailable("无法确认抖音网页登录状态，请稍后重试".to_string())
            }
        })?;
        for cookie in &pending {
            host.add_cookie(cookie)
                .map_err(|e| WebPageError::Unavailable(format!("同步写宿主 Cookie 失败：{e}")))?;
        }
        Ok(())
    }

    /// 可见验证流程（参考 Go PassportVerifyJS / runVerificationLoop）。
    fn run_verify_flow(
        &mut self,
        mode: &VerifyFlowMode,
        timeout: Duration,
    ) -> Result<VerifyFlowResult, WebPageError> {
        let timeout = timeout.min(MAX_VERIFY_TIMEOUT);
        let deadline = Instant::now() + timeout;
        match mode {
            VerifyFlowMode::Passport { decision } => {
                run_passport_flow(&self.user_data_dir, decision, deadline)
            }
            VerifyFlowMode::Captcha { probe_path_query } => {
                self.run_captcha_on_read_page(probe_path_query, deadline)
            }
        }
    }

    /// 在同一 STA 线程上创建可见验证窗口（共享 `user_data_dir` 环境），直到窗口关闭
    /// 或超时（最长 180s）后销毁；已存在的隐藏签名页宿主保持不变。
    fn open_verify(&mut self, url: Option<&str>, timeout: Duration) -> Result<(), WebPageError> {
        // 总超时从进入函数开始计时（含窗口/WebView2 创建与导航），与 wrapper 的等待上限一致。
        let timeout = timeout.min(MAX_VERIFY_TIMEOUT);
        let deadline = Instant::now() + timeout;
        controller::set_dpi_awareness();
        let hwnd = controller::create_window("mydouyin-rs 验证", 800, 900)
            .map_err(|e| WebPageError::Unavailable(format!("创建验证窗口失败：{e}")))?;
        controller::show_window(hwnd);
        let host = match WebHost::create(hwnd, &self.user_data_dir, true) {
            Ok(host) => host,
            Err(e) => {
                controller::destroy_window(hwnd);
                return Err(WebPageError::Unavailable(format!(
                    "创建验证页 WebView2 失败：{e}"
                )));
            }
        };
        let target = url.unwrap_or("https://www.douyin.com/");
        if let Err(e) = host.navigate(target) {
            host.close();
            controller::destroy_window(hwnd);
            return Err(WebPageError::Js(e.to_string()));
        }

        // 只有用户关闭窗口才算验证完成（Ok）；到达截止时间视为超时（Timeout），调用方
        // 不得将其当作验证通过继续自动重发。
        let timed_out = loop {
            let _ = controller::pump_messages();
            if controller::window_closed_handle(hwnd) {
                break false;
            }
            if Instant::now() >= deadline {
                break true;
            }
            thread::sleep(TICK);
        };
        host.close();
        controller::destroy_window(hwnd);
        if timed_out {
            Err(WebPageError::Timeout)
        } else {
            Ok(())
        }
    }
}

// ---------------------------------------------------------------------------
// 写宿主 Cookie 迁移（移植 Go PrepareDouyinWrite）
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WriteCookieError {
    NeedLogin,
    Conflict,
}

fn douyin_write_cookie(name: &str) -> bool {
    matches!(
        name,
        "sessionid"
            | "sessionid_ss"
            | "sid_tt"
            | "sid_guard"
            | "passport_csrf_token"
            | "passport_csrf_token_default"
    )
}

/// 纯逻辑：根据所有 douyin 域 Cookie 计算需要补充到 `www-hj.douyin.com` 的 host-only
/// Cookie（对应 Go `PrepareDouyinWrite`）。返回 `NeedLogin`（缺 sessionid）或 `Conflict`
/// （www/shared/write 的 sessionid 不一致）。不记录/输出任何值。
fn plan_write_host_cookies(
    cookies: &[WebCookie],
    now_unix: f64,
) -> Result<Vec<WebCookie>, WriteCookieError> {
    use std::collections::HashMap;
    let mut www: HashMap<String, &WebCookie> = HashMap::new();
    let mut shared: HashMap<String, String> = HashMap::new();
    let mut write: HashMap<String, String> = HashMap::new();
    for ck in cookies {
        if !douyin_write_cookie(&ck.name)
            || ck.value.is_empty()
            || (!ck.path.is_empty() && ck.path != "/")
        {
            continue;
        }
        if ck.expires > 0.0 && ck.expires <= now_unix {
            continue;
        }
        let domain = ck.domain.trim_start_matches('.').to_ascii_lowercase();
        match domain.as_str() {
            "www.douyin.com" => {
                www.insert(ck.name.clone(), ck);
            }
            "douyin.com" => {
                shared.insert(ck.name.clone(), ck.value.clone());
            }
            "www-hj.douyin.com" => {
                write.insert(ck.name.clone(), ck.value.clone());
            }
            _ => {}
        }
    }
    let login = shared
        .get("sessionid")
        .filter(|v| !v.is_empty())
        .cloned()
        .or_else(|| www.get("sessionid").map(|c| c.value.clone()))
        .unwrap_or_default();
    if login.is_empty() {
        return Err(WriteCookieError::NeedLogin);
    }
    for other in [
        www.get("sessionid").map(|c| c.value.as_str()).unwrap_or(""),
        write.get("sessionid").map(String::as_str).unwrap_or(""),
    ] {
        if !other.is_empty() && other != login {
            return Err(WriteCookieError::Conflict);
        }
    }
    let mut pending = Vec::new();
    for (name, ck) in www {
        if shared.get(&name).is_some_and(|v| !v.is_empty())
            || write.get(&name).is_some_and(|v| !v.is_empty())
        {
            continue;
        }
        pending.push(WebCookie {
            name: name.clone(),
            value: ck.value.clone(),
            domain: "www-hj.douyin.com".to_string(),
            path: "/".to_string(),
            expires: ck.expires,
            secure: true,
            http_only: ck.http_only || !name.starts_with("passport_csrf_"),
        });
    }
    Ok(pending)
}

// ---------------------------------------------------------------------------
// 可见验证页面
// ---------------------------------------------------------------------------

struct VisiblePage {
    host: WebHost,
    hwnd: HWND,
}

impl VisiblePage {
    fn open(user_data_dir: &Path, title: &str) -> Result<Self, WebPageError> {
        controller::set_dpi_awareness();
        let hwnd = controller::create_window(title, 800, 900)
            .map_err(|e| WebPageError::Unavailable(format!("创建验证窗口失败：{e}")))?;
        controller::show_window(hwnd);
        let host = match WebHost::create(hwnd, user_data_dir, true) {
            Ok(host) => host,
            Err(e) => {
                controller::destroy_window(hwnd);
                return Err(WebPageError::Unavailable(format!(
                    "创建验证页 WebView2 失败：{e}"
                )));
            }
        };
        let page = Self { host, hwnd };
        if let Err(e) = page.navigate_home() {
            page.close();
            return Err(e);
        }
        Ok(page)
    }

    fn navigate_home(&self) -> Result<(), WebPageError> {
        // 先打页面标记再导航：新文档加载后标记消失，`wait_laid_out` 据此确认是
        // 重新加载后的页面而不是旧文档（尤其 Passport stalled 重载重试时）。
        let _ = self.host.execute_script("window.__mdNavMark = 1; true;");
        self.host
            .navigate("https://www.douyin.com/")
            .map_err(|e| WebPageError::Js(e.to_string()))
    }

    /// 等待可见页面完成布局（`innerWidth>0 && innerHeight>0 && readyState==='complete'`）。
    fn wait_laid_out(&self, deadline: Instant) -> Result<(), WebPageError> {
        loop {
            let _ = controller::pump_messages();
            if controller::window_closed_handle(self.hwnd) {
                return Err(WebPageError::Closed);
            }
            if Instant::now() >= deadline {
                return Err(WebPageError::Timeout);
            }
            if let Ok(raw) = self.host.execute_script(VERIFY_LAYOUT_JS) {
                if parse_js_bool(&raw) {
                    return Ok(());
                }
            }
            thread::sleep(POLL_INTERVAL);
        }
    }

    fn close(self) {
        self.host.close();
        controller::destroy_window(self.hwnd);
    }
}

fn parse_js_bool(raw: &str) -> bool {
    match serde_json::from_str::<serde_json::Value>(raw.trim()) {
        Ok(serde_json::Value::Bool(b)) => b,
        Ok(serde_json::Value::String(s)) => s == "true",
        _ => raw.trim() == "true",
    }
}

fn parse_js_string(raw: &str) -> Option<String> {
    serde_json::from_str::<String>(raw.trim()).ok().or_else(|| {
        serde_json::from_str::<serde_json::Value>(raw.trim())
            .ok()
            .and_then(|v| v.as_str().map(str::to_string))
    })
}

#[derive(Default, Deserialize)]
struct PassportReply {
    #[serde(default)]
    state: String,
    #[serde(default)]
    message: String,
}

#[derive(Default, Deserialize)]
struct ProbeReply {
    #[serde(default)]
    status: u16,
    #[serde(default, rename = "verifyHeader")]
    verify_header: String,
    #[serde(default)]
    text: String,
}

const MSG_PASSPORT_FAILED: &str = "抖音身份验证未通过或已取消";
const MSG_PASSPORT_UNAVAILABLE: &str = "抖音身份验证组件不可用，请稍后重试";
const MSG_PASSPORT_STALLED: &str = "抖音的身份验证没有出现，可在抖音 App 里完成验证后再试";

/// Passport 身份验证：在可见抖音页运行 `PassportVerifyJS`；`stalled` 时重载页面重试
/// （最多 2 次重试，参考 Go `showPassportVerify`）。不把关闭窗口当作通过。
fn run_passport_flow(
    user_data_dir: &Path,
    decision: &str,
    deadline: Instant,
) -> Result<VerifyFlowResult, WebPageError> {
    let vp = VisiblePage::open(user_data_dir, "mydouyin-rs 验证")?;
    let res = (|| -> Result<VerifyFlowResult, WebPageError> {
        for attempt in 0..=2u8 {
            if attempt > 0 {
                vp.navigate_home()?;
            }
            vp.wait_laid_out(deadline)?;
            let remaining = deadline
                .checked_duration_since(Instant::now())
                .ok_or(WebPageError::Timeout)?;
            let js = passport_verify_js(decision);
            let raw = match eval_async(&vp.host, vp.hwnd, &js, remaining) {
                Ok(raw) => raw,
                Err(WebPageError::Closed) => return Err(WebPageError::Closed),
                Err(WebPageError::Timeout) => return Err(WebPageError::Timeout),
                Err(e) => {
                    if attempt == 2 {
                        return Err(e);
                    }
                    continue;
                }
            };
            let reply: PassportReply = serde_json::from_str(&raw).unwrap_or_default();
            match reply.state.as_str() {
                "passed" => {
                    return Ok(VerifyFlowResult {
                        passed: true,
                        message: None,
                    })
                }
                "stalled" => {
                    if attempt == 2 {
                        return Ok(VerifyFlowResult {
                            passed: false,
                            message: Some(MSG_PASSPORT_STALLED.to_string()),
                        });
                    }
                }
                "failed" => {
                    let msg = if reply.message.trim().is_empty() {
                        MSG_PASSPORT_FAILED.to_string()
                    } else {
                        format!("{MSG_PASSPORT_FAILED}（{}）", reply.message.trim())
                    };
                    return Ok(VerifyFlowResult {
                        passed: false,
                        message: Some(msg),
                    });
                }
                _ => {
                    return Ok(VerifyFlowResult {
                        passed: false,
                        message: Some(MSG_PASSPORT_UNAVAILABLE.to_string()),
                    });
                }
            }
        }
        Ok(VerifyFlowResult {
            passed: false,
            message: Some(MSG_PASSPORT_STALLED.to_string()),
        })
    })();
    vp.close();
    res
}

/// Captcha 验证码兜底：在指定（已显示）的抖音页上轮询 `CaptchaStateJS`；页面没有验证码时
/// 探测被扣留读取（`verify_probe_passed`），只有返回真实非验证 JSON 才算通过。
/// 不负责开关窗口：窗口的显示与隐藏/销毁由调用方管理。
fn captcha_loop_on(
    host: &WebHost,
    hwnd: HWND,
    probe_path_query: &str,
    deadline: Instant,
) -> Result<VerifyFlowResult, WebPageError> {
    wait_host_laid_out(host, hwnd, deadline)?;
    {
        let probe_js = build_verify_probe_js(probe_path_query);
        let mut saw_captcha = false;
        let mut next_probe: Option<Instant> = None;
        loop {
            let _ = controller::pump_messages();
            if controller::window_closed_handle(hwnd) {
                return Err(WebPageError::Closed);
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(WebPageError::Timeout);
            }
            let remaining = deadline.saturating_duration_since(now);
            let state = match eval_async(
                host,
                hwnd,
                CAPTCHA_STATE_JS,
                remaining.min(Duration::from_secs(4)),
            ) {
                Ok(raw) => parse_js_string(&raw).unwrap_or_else(|| "unknown".to_string()),
                Err(WebPageError::Closed) => return Err(WebPageError::Closed),
                Err(WebPageError::Timeout) => {
                    if Instant::now() >= deadline {
                        return Err(WebPageError::Timeout);
                    }
                    "unknown".to_string()
                }
                Err(_) => "unknown".to_string(),
            };
            if state == "shown" || state == "hidden" {
                saw_captcha = true;
                next_probe = None;
            }
            let now = Instant::now();
            let should_probe =
                state == "none" && (saw_captcha || next_probe.is_none_or(|t| now >= t));
            if should_probe {
                let remaining = deadline.saturating_duration_since(now);
                if remaining.is_zero() {
                    return Err(WebPageError::Timeout);
                }
                saw_captcha = false;
                let probe = eval_async(
                    host,
                    hwnd,
                    &probe_js,
                    remaining.min(Duration::from_secs(15)),
                );
                let passed = match probe {
                    Ok(raw) => {
                        let reply: ProbeReply = serde_json::from_str(&raw).unwrap_or_default();
                        verify_probe_passed(reply.status, &reply.verify_header, &reply.text)
                    }
                    Err(WebPageError::Closed) => return Err(WebPageError::Closed),
                    Err(WebPageError::Timeout) => {
                        if Instant::now() >= deadline {
                            return Err(WebPageError::Timeout);
                        }
                        false
                    }
                    Err(_) => false,
                };
                if passed {
                    return Ok(VerifyFlowResult {
                        passed: true,
                        message: None,
                    });
                }
                next_probe = Some(Instant::now() + Duration::from_secs(2));
            }
            let wake = Instant::now() + Duration::from_millis(500);
            while Instant::now() < wake {
                let _ = controller::pump_messages();
                if controller::window_closed_handle(hwnd) {
                    return Err(WebPageError::Closed);
                }
                if Instant::now() >= deadline {
                    return Err(WebPageError::Timeout);
                }
                thread::sleep(TICK);
            }
        }
    }
}

fn wait_host_laid_out(host: &WebHost, hwnd: HWND, deadline: Instant) -> Result<(), WebPageError> {
    loop {
        let _ = controller::pump_messages();
        if controller::window_closed_handle(hwnd) {
            return Err(WebPageError::Closed);
        }
        if Instant::now() >= deadline {
            return Err(WebPageError::Timeout);
        }
        if let Ok(raw) = host.execute_script(VERIFY_LAYOUT_JS) {
            if parse_js_bool(&raw) {
                return Ok(());
            }
        }
        thread::sleep(POLL_INTERVAL);
    }
}

fn map_web_error(e: WebError, hwnd: Option<HWND>) -> WebPageError {
    if let Some(hwnd) = hwnd {
        if controller::window_closed_handle(hwnd) {
            return WebPageError::Closed;
        }
    }
    WebPageError::Js(e.to_string())
}

/// 把异步 IIFE 函数体包装为「启动 + 写 `window.__mdEval` 标记」脚本。
fn build_eval_wrapper(id: u64, js_body: &str) -> String {
    format!(
        "(function(){{ const id = {id}; \
         if (!window.__mdEval || window.__mdEval.id <= id) window.__mdEval = {{ id, done: false, ok: false, value: null, error: '' }}; \
         (async () => {{ try {{ const v = await (async () => {{ {js_body} }})(); \
           if (!window.__mdEval || window.__mdEval.id <= id) window.__mdEval = {{ id, done: true, ok: true, value: JSON.stringify(v === undefined ? null : v), error: '' }}; }} \
         catch (e) {{ if (!window.__mdEval || window.__mdEval.id <= id) window.__mdEval = {{ id, done: true, ok: false, value: null, error: String(e) }}; }} }})(); \
         return 'started'; }})()"
    )
}

/// 执行异步 JS 并返回 `JSON.stringify(value)` 文本（`execute_script` 不等待 Promise）。
fn eval_async(
    host: &WebHost,
    hwnd: HWND,
    js_body: &str,
    timeout: Duration,
) -> Result<String, WebPageError> {
    let id = NEXT_EVAL_ID.fetch_add(1, Ordering::Relaxed);
    let wrapped = build_eval_wrapper(id, js_body);
    host.execute_script(&wrapped)
        .map_err(|e| map_web_error(e, Some(hwnd)))?;
    let poll_js = format!(
        "JSON.stringify(window.__mdEval && window.__mdEval.id === {id} ? window.__mdEval : null)"
    );
    let deadline = Instant::now() + timeout;
    loop {
        let _ = controller::pump_messages();
        if controller::window_closed_handle(hwnd) {
            return Err(WebPageError::Closed);
        }
        if Instant::now() >= deadline {
            return Err(WebPageError::Timeout);
        }
        let raw = host
            .execute_script(&poll_js)
            .map_err(|e| map_web_error(e, Some(hwnd)))?;
        if let Some(state) = parse_inner_json(&raw) {
            if state.get("done").and_then(|v| v.as_bool()) == Some(true) {
                if state.get("ok").and_then(|v| v.as_bool()) == Some(true) {
                    return Ok(state
                        .get("value")
                        .and_then(|v| v.as_str())
                        .unwrap_or("null")
                        .to_string());
                }
                return Err(WebPageError::Js(
                    state
                        .get("error")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string(),
                ));
            }
        }
        thread::sleep(TICK);
    }
}

#[derive(Debug, Default, Deserialize)]
struct PageGetReply {
    #[serde(default)]
    http: u16,
    #[serde(default)]
    text: String,
    #[serde(default)]
    verify: bool,
    #[serde(default, rename = "verifyHeader")]
    verify_header: String,
}

fn build_page_get_js(path_and_query: &str) -> Result<String, WebPageError> {
    let url = format!("https://www.douyin.com{path_and_query}");
    let url_json = serde_json::to_string(&url)
        .map_err(|e| WebPageError::BadReply(format!("页面地址序列化失败：{e}")))?;
    Ok(PAGE_GET_JS.replacen("__URL__", &url_json, 1))
}

fn classify_page_reply(reply: PageGetReply) -> Result<Vec<u8>, WebPageError> {
    if reply.verify || !reply.verify_header.trim().is_empty() {
        return Err(WebPageError::Verify);
    }
    if reply.http != 200 {
        return Err(WebPageError::Js(format!("page HTTP {}", reply.http)));
    }
    if reply.text.is_empty() {
        return Err(WebPageError::Verify);
    }
    Ok(reply.text.into_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sign_page_ready_js_checks_full_readiness_condition() {
        assert!(SIGN_PAGE_READY_JS.contains("document.readyState !== 'loading'"));
        assert!(SIGN_PAGE_READY_JS.contains("window.bdms"));
        assert!(SIGN_PAGE_READY_JS.contains("window.DTraitSDK"));
        assert!(SIGN_PAGE_READY_JS.contains("ucSecureConsumerSDK"));
        assert!(SIGN_PAGE_READY_JS.contains("st.state === 'ready'"));
        assert!(SIGN_PAGE_READY_JS.contains("st.state === 'skipped'"));
        assert!(SIGN_PAGE_READY_JS.contains("window.securitySDK"));
        assert!(SIGN_PAGE_READY_JS.contains("__mdSigningSince"));
        assert!(SIGN_PAGE_READY_JS.contains(">= 500"));
    }

    #[test]
    fn eval_wrapper_embeds_id_body_and_marker_contract() {
        let js = build_eval_wrapper(42, "return { ok: true };");
        assert!(js.contains("const id = 42;"));
        assert!(js.contains("window.__mdEval ="));
        assert!(js.contains("return { ok: true };"));
        assert!(js.contains("JSON.stringify(v === undefined ? null : v)"));
        assert!(js.contains("catch (e)"));
        assert!(js.contains("return 'started';"));
    }

    #[test]
    fn page_get_js_embeds_url_and_guards() {
        let path = "/aweme/v1/web/tab/feed/?device_platform=webapp&aid=6383";
        let js = build_page_get_js(path).unwrap();
        assert!(js.contains(
            "const url = \"https://www.douyin.com/aweme/v1/web/tab/feed/?device_platform=webapp&aid=6383\";"
        ));
        assert!(js.contains("document.readyState === \"loading\" || !window.bdms"));
        assert!(js.contains("Date.now() - start >= 8000"));
        assert!(js.contains("captcha_container"));
        assert!(js.contains("verifyHeader"));
        assert!(js.contains("x-vc-bdturing-parameters"));
        assert!(js.contains("setTimeout"));
        assert!(js.contains("10000"));
        assert!(js.contains("credentials: \"include\""));
        assert!(!js.contains("__URL__"));
    }

    #[test]
    fn expired_or_cancelled_envelope_is_skipped_except_close() {
        let now = Instant::now();
        let cancelled = AtomicBool::new(false);
        let (tx_c, _rx_c) = mpsc::channel();
        let (tx_p, _rx_p) = mpsc::channel();
        let close = Cmd::Close { reply: tx_c };
        let prepare = Cmd::Prepare { reply: tx_p };
        // 未取消且未过期：执行
        assert!(!should_skip_envelope(
            &prepare,
            now + Duration::from_secs(5),
            &cancelled,
            now
        ));
        // 已过期：跳过（写 Eval / Prepare 不再在调用方超时后补执行）
        assert!(should_skip_envelope(&prepare, now, &cancelled, now));
        assert!(should_skip_envelope(
            &prepare,
            now + Duration::from_secs(1),
            &cancelled,
            now + Duration::from_secs(2)
        ));
        // 已取消（调用方 recv_timeout 触发后）：跳过
        cancelled.store(true, Ordering::SeqCst);
        assert!(should_skip_envelope(
            &prepare,
            now + Duration::from_secs(60),
            &cancelled,
            now
        ));
        // Close 永不被跳过，保证宿主可关闭退出
        assert!(!should_skip_envelope(&close, now, &cancelled, now));
    }

    #[test]
    fn remaining_until_never_exceeds_deadline() {
        let now = Instant::now();
        assert_eq!(remaining_until(now, now), None);
        assert_eq!(remaining_until(now - Duration::from_secs(1), now), None);
        assert_eq!(
            remaining_until(now + Duration::from_secs(3), now),
            Some(Duration::from_secs(3))
        );
        assert!(ready_exec_budget() < host_ready_budget());
    }

    #[test]
    fn command_wait_budgets_are_bounded() {
        // 宿主就绪预算必须覆盖 READY_TIMEOUT(20s) + WebView2 创建/窗口开销余量(15s)。
        assert_eq!(host_ready_budget(), Duration::from_secs(35));
        assert!(host_ready_budget() > READY_TIMEOUT);
        // eval：命令内先 ensure_ready()（最长 host_ready_budget）再 eval(timeout)，
        // 等待上限必须 >= timeout + host_ready_budget，否则调用方先超时、重试重复写。
        assert_eq!(eval_wait(Duration::from_secs(30)), Duration::from_secs(65));
        assert_eq!(eval_wait(Duration::from_secs(60)), Duration::from_secs(95));
        assert_eq!(
            eval_wait(Duration::from_secs(30)),
            Duration::from_secs(30) + host_ready_budget()
        );
        // Cookie 读写命令需按需创建 WebView2，等待上限 >= 20s。
        assert_eq!(cookie_wait(), Duration::from_secs(35));
        assert!(cookie_wait() >= Duration::from_secs(20));
        assert_eq!(prepare_wait(), Duration::from_secs(35));
        // page_get 的等待上限包含读取超时与宿主就绪预算，仍然远小于验证窗口 180s。
        let pg = page_get_wait(Duration::from_secs(20));
        assert_eq!(pg, Duration::from_secs(55));
        assert!(pg >= Duration::from_secs(20) + host_ready_budget());
        assert!(pg < Duration::from_secs(60));
        // open_verify 按 180s 截断 + 关闭清理预算（>=10s），覆盖超时后的窗口销毁。
        assert_eq!(
            open_verify_wait(Duration::from_secs(300)),
            Duration::from_secs(190)
        );
        assert_eq!(
            open_verify_wait(Duration::from_secs(30)),
            Duration::from_secs(40)
        );
        assert_eq!(
            open_verify_wait(Duration::from_secs(30)),
            Duration::from_secs(30) + VERIFY_CLEANUP_MARGIN
        );
        assert!(VERIFY_CLEANUP_MARGIN >= Duration::from_secs(10));
    }

    #[test]
    fn eval_wrapper_guards_against_stale_completion_clobber() {
        let js = build_eval_wrapper(7, "return 1;");
        // 启动与完成（成功/失败）都只在当前标记不更新时写入，旧异步求值晚到不能覆盖新标记。
        let guards = js.matches("window.__mdEval.id <= id").count();
        assert_eq!(guards, 3, "start + ok + error paths must guard by id: {js}");
        assert!(js.contains("if (!window.__mdEval || window.__mdEval.id <= id)"));
    }

    #[test]
    fn write_host_cookie_plan_copies_www_session_and_respects_existing() {
        use std::time::{SystemTime, UNIX_EPOCH};
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0);
        let ck = |name: &str, value: &str, domain: &str, path: &str, http_only: bool| WebCookie {
            name: name.into(),
            value: value.into(),
            domain: domain.into(),
            path: path.into(),
            expires: -1.0,
            secure: true,
            http_only,
        };
        let cookies = vec![
            ck("sessionid", "sess", "www.douyin.com", "/", false),
            ck("sessionid_ss", "ss", ".www.douyin.com", "/", true),
            ck("sid_guard", "guard", "douyin.com", "/", true),
            ck("passport_csrf_token", "csrf", "www.douyin.com", "/", true),
            ck(
                "passport_csrf_token_default",
                "csrf2",
                "www.douyin.com",
                "/",
                false,
            ),
            ck("sid_tt", "tt", "www-hj.douyin.com", "/", true),
            ck("unrelated", "x", "www.douyin.com", "/", true),
            ck("badpath", "x", "www.douyin.com", "/a", true),
        ];
        let pending = plan_write_host_cookies(&cookies, now).expect("plan");
        let mut names: Vec<String> = pending.iter().map(|c| c.name.clone()).collect();
        names.sort();
        // 已有 shared/write 的 sid_guard/sid_tt 不重复；仅复制 www host-only 的登录 Cookie。
        assert_eq!(
            names,
            vec![
                "passport_csrf_token",
                "passport_csrf_token_default",
                "sessionid",
                "sessionid_ss"
            ]
        );
        for c in &pending {
            assert_eq!(c.domain, "www-hj.douyin.com");
            assert_eq!(c.path, "/");
            assert!(c.secure);
        }
        let by = |n: &str| pending.iter().find(|c| c.name == n).unwrap();
        assert!(by("sessionid").http_only);
        assert!(by("sessionid_ss").http_only);
        // passport_csrf_* 允许非 HttpOnly（保留源标记，源为 true 时仍为 true）。
        assert!(by("passport_csrf_token").http_only);
        assert!(!by("passport_csrf_token_default").http_only);
    }

    #[test]
    fn write_host_cookie_plan_requires_login_and_rejects_conflict() {
        use std::time::{SystemTime, UNIX_EPOCH};
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0);
        let mk = |name: &str, value: &str, domain: &str| WebCookie {
            name: name.into(),
            value: value.into(),
            domain: domain.into(),
            path: "/".into(),
            expires: -1.0,
            secure: false,
            http_only: false,
        };
        // 缺 sessionid → NeedLogin。
        assert_eq!(
            plan_write_host_cookies(&[mk("ttwid", "t", "www.douyin.com")], now),
            Err(WriteCookieError::NeedLogin)
        );
        // shared 与 write 的 sessionid 冲突 → Conflict。
        assert_eq!(
            plan_write_host_cookies(
                &[
                    mk("sessionid", "a", "douyin.com"),
                    mk("sessionid", "b", "www-hj.douyin.com")
                ],
                now
            ),
            Err(WriteCookieError::Conflict)
        );
        assert_eq!(
            plan_write_host_cookies(
                &[
                    mk("sessionid", "a", "douyin.com"),
                    mk("sessionid", "b", "www.douyin.com")
                ],
                now
            ),
            Err(WriteCookieError::Conflict)
        );
        // 一致时无需复制（shared 已覆盖子域）。
        assert!(
            plan_write_host_cookies(&[mk("sessionid", "a", "douyin.com")], now)
                .unwrap()
                .is_empty()
        );
        // 过期 Cookie 被忽略，只剩其它 → NeedLogin。
        let mut expired = mk("sessionid", "a", "www.douyin.com");
        expired.expires = now - 10.0;
        assert_eq!(
            plan_write_host_cookies(&[expired], now),
            Err(WriteCookieError::NeedLogin)
        );
    }

    #[test]
    fn classify_page_reply_maps_verify_http_and_success() {
        // 成功读取。
        let ok = classify_page_reply(PageGetReply {
            http: 200,
            text: "{\"status_code\":0}".to_string(),
            verify: false,
            verify_header: String::new(),
        })
        .unwrap();
        assert_eq!(ok, b"{\"status_code\":0}");

        // captcha/verify 标记 → Verify。
        assert!(matches!(
            classify_page_reply(PageGetReply {
                http: 200,
                text: String::new(),
                verify: true,
                verify_header: String::new(),
            }),
            Err(WebPageError::Verify)
        ));

        // 验证头非空（即使有文本）→ Verify。
        assert!(matches!(
            classify_page_reply(PageGetReply {
                http: 200,
                text: "{}".to_string(),
                verify: false,
                verify_header: "{\"verify\":1}".to_string(),
            }),
            Err(WebPageError::Verify)
        ));

        // HTTP 200 但空文本 → Verify。
        assert!(matches!(
            classify_page_reply(PageGetReply {
                http: 200,
                text: String::new(),
                verify: false,
                verify_header: "  ".to_string(),
            }),
            Err(WebPageError::Verify)
        ));

        // 非 200 → Js("page HTTP N")（含空文本）。
        let err = classify_page_reply(PageGetReply {
            http: 403,
            text: String::new(),
            verify: false,
            verify_header: String::new(),
        })
        .unwrap_err();
        assert!(matches!(err, WebPageError::Js(msg) if msg == "page HTTP 403"));
    }
}
