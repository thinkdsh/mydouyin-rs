//! WebView2 宿主与 Win32 窗口封装。
//!
//! 基于 `webview2-com 0.39.1` 官方 `examples/sample.rs` 的最小实现：
//! - `WebView2Loader.dll` 由 `webview2-com` 链接/系统运行时提供（机器已安装 WebView2 Runtime）。
//! - 所有 COM 调用（环境/控制器创建、ExecuteScript、Cookie 读取）都必须在创建窗口的
//!   同一个 UI 线程（STA）执行；等待异步结果时使用 `webview2_com::wait_with_pump` 泵消息。
//! - `WebHost::create` 要求调用线程尚未以不兼容模式初始化 COM；内部执行
//!   `CoInitializeEx(None, COINIT_APARTMENTTHREADED)`。

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Mutex, OnceLock};

use webview2_com::Microsoft::Web::WebView2::Win32::*;
use webview2_com::{
    take_pwstr, CoreWebView2EnvironmentOptions, CreateCoreWebView2ControllerCompletedHandler,
    CreateCoreWebView2EnvironmentCompletedHandler, ExecuteScriptCompletedHandler,
    GetCookiesCompletedHandler,
};
use windows::core::{implement, w, Interface, HSTRING, PCWSTR};
use windows::Win32::Foundation::{E_POINTER, HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::UpdateWindow;
use windows::Win32::System::Com::{CoInitializeEx, IStream, COINIT_APARTMENTTHREADED};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{SetProcessDpiAwareness, PROCESS_PER_MONITOR_DPI_AWARE};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetClientRect, PeekMessageW,
    PostQuitMessage, RegisterClassW, SetForegroundWindow, ShowWindow, TranslateMessage, MSG,
    PM_REMOVE, SW_HIDE, SW_SHOW, WM_CLOSE, WM_DESTROY, WM_QUIT, WNDCLASSW, WS_OVERLAPPEDWINDOW,
};

/// 宿主 WebView2 相关错误。
#[derive(Debug)]
pub enum WebError {
    /// 等待登录/页面就绪超时。
    Timeout,
    /// 登录窗口被用户关闭。
    Closed,
    /// WebView2 COM 回调/等待失败。
    WebView2(webview2_com::Error),
    /// Win32 / windows-rs 调用失败。
    Windows(windows::core::Error),
    /// 页面脚本返回的 JSON 解析失败。
    Json(serde_json::Error),
    /// 线程/文件系统 I/O 失败（如创建签名页 STA 线程）。
    Io(std::io::Error),
}

impl std::fmt::Display for WebError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WebError::Timeout => write!(f, "timeout"),
            WebError::Closed => write!(f, "window closed"),
            WebError::WebView2(e) => write!(f, "webview2: {e}"),
            WebError::Windows(e) => write!(f, "windows: {e}"),
            WebError::Json(e) => write!(f, "json: {e}"),
            WebError::Io(e) => write!(f, "io: {e}"),
        }
    }
}

impl std::error::Error for WebError {}

impl From<webview2_com::Error> for WebError {
    fn from(e: webview2_com::Error) -> Self {
        WebError::WebView2(e)
    }
}

impl From<windows::core::Error> for WebError {
    fn from(e: windows::core::Error) -> Self {
        WebError::Windows(e)
    }
}

impl From<serde_json::Error> for WebError {
    fn from(e: serde_json::Error) -> Self {
        WebError::Json(e)
    }
}

impl From<std::io::Error> for WebError {
    fn from(e: std::io::Error) -> Self {
        WebError::Io(e)
    }
}

/// Cookie 读取/写入使用的抖音源。
const DOUYIN_ORIGIN: &str = "https://www.douyin.com";
/// 写宿主源（用于清理旧的 host-only 登录副本）。
const WRITE_HOST_ORIGIN: &str = "https://www-hj.douyin.com";

thread_local! {
    /// 当前线程内按 `user_data_dir` 缓存的 WebView2 环境。
    ///
    /// STA 线程亲和不变式：`ICoreWebView2Environment` 及其创建的控制器/WebView 只能在
    /// 创建它们并初始化 STA 的线程上使用，因此缓存必须是 thread-local，绝不放 static
    /// 跨线程共享。这样 `WritePageHost` 的专用 STA 线程可在其隐藏签名页宿主与可见验证窗
    /// 之间复用同一环境（同一浏览器进程/配置目录），而登录/签名页探针线程各自创建并使用
    /// 自己的环境。线程退出时由 thread-local 析构函数在所属线程上释放引用。
    static ENV_CACHE: RefCell<HashMap<PathBuf, ICoreWebView2Environment>> =
        RefCell::new(HashMap::new());
}

fn env_cache_key(user_data_dir: &Path) -> PathBuf {
    if std::fs::create_dir_all(user_data_dir).is_ok() {
        std::fs::canonicalize(user_data_dir).unwrap_or_else(|_| user_data_dir.to_path_buf())
    } else {
        user_data_dir.to_path_buf()
    }
}

fn create_environment(user_data_dir: &Path) -> Result<ICoreWebView2Environment, WebError> {
    let (tx, rx) = mpsc::channel();
    let dir = HSTRING::from(user_data_dir.to_string_lossy().as_ref());
    CreateCoreWebView2EnvironmentCompletedHandler::wait_for_async_operation(
        Box::new(move |handler| unsafe {
            let options: ICoreWebView2EnvironmentOptions =
                CoreWebView2EnvironmentOptions::default().into();
            CreateCoreWebView2EnvironmentWithOptions(None, &dir, Some(&options), &handler)
                .map_err(webview2_com::Error::WindowsError)
        }),
        Box::new(move |error_code, environment| {
            error_code?;
            tx.send(environment)
                .map_err(|_| windows::core::Error::from(E_POINTER))?;
            Ok(())
        }),
    )?;
    rx.recv()
        .map_err(|_| WebError::WebView2(webview2_com::Error::SendError))?
        .ok_or_else(|| WebError::Windows(windows::core::Error::from(E_POINTER)))
}

fn environment_for(user_data_dir: &Path) -> Result<ICoreWebView2Environment, WebError> {
    let key = env_cache_key(user_data_dir);
    if let Some(env) = ENV_CACHE.with(|cache| cache.borrow().get(&key).cloned()) {
        return Ok(env);
    }
    // 仅在调用线程（已初始化 STA）上创建，并只缓存到同一线程的 thread-local 中。
    let environment = create_environment(user_data_dir)?;
    ENV_CACHE.with(|cache| {
        cache
            .borrow_mut()
            .entry(key)
            .or_insert_with(|| environment.clone());
    });
    Ok(environment)
}

fn collect_cookies(
    manager: &ICoreWebView2CookieManager,
    uri: &str,
) -> Result<Vec<ICoreWebView2Cookie>, WebError> {
    let uri = HSTRING::from(uri);
    let manager = manager.clone();
    let (tx, rx) = mpsc::channel();
    GetCookiesCompletedHandler::wait_for_async_operation(
        Box::new(move |handler| unsafe {
            manager
                .GetCookies(&uri, &handler)
                .map_err(webview2_com::Error::WindowsError)
        }),
        Box::new(move |error_code, list| {
            error_code?;
            let list = list.ok_or_else(|| windows::core::Error::from(E_POINTER))?;
            let mut count = 0u32;
            unsafe {
                list.Count(&mut count)?;
            }
            let mut out = Vec::with_capacity(count as usize);
            for i in 0..count {
                out.push(unsafe { list.GetValueAtIndex(i)? });
            }
            tx.send(out)
                .map_err(|_| windows::core::Error::from(E_POINTER))?;
            Ok(())
        }),
    )?;
    rx.recv()
        .map_err(|_| WebError::WebView2(webview2_com::Error::SendError))
}

/// 带域信息的 WebView2 Cookie（用于写宿主 Cookie 迁移；手写 Debug 脱敏值）。
#[derive(Clone, PartialEq)]
pub struct WebCookie {
    pub name: String,
    pub value: String,
    pub domain: String,
    pub path: String,
    /// Unix 秒；`<= 0` 表示会话 Cookie。
    pub expires: f64,
    pub secure: bool,
    pub http_only: bool,
}

impl std::fmt::Debug for WebCookie {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WebCookie")
            .field("name", &self.name)
            .field("value_len", &self.value.len())
            .field("domain", &self.domain)
            .field("path", &self.path)
            .finish()
    }
}

/// WebView2 宿主：持有控制器与 WebView 实例（必须在 UI 线程上使用）。
/// 账号 Cookie 推入 WebView2 时使用的持久过期时间（30 天）。
fn cookie_name_is_sensitive(name: &str) -> bool {
    matches!(
        name,
        "sessionid"
            | "sessionid_ss"
            | "sid_tt"
            | "sid_guard"
            | "sid_ucp_v1"
            | "ssid_ucp_v1"
            | "session_tlb_tag"
            | "passport_mfa_token"
            | "passport_auth_mix_state"
            | "passport_assist_user"
            | "x_tt_token"
    )
}

fn persist_cookie_expiry() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
        + 30.0 * 24.0 * 3600.0
}

/// 拦截隐藏/辅助 WebView2 里的视频与音频流（移植 Go `douyinWebRules`）：
/// 不拦截时 `<video>` 拉流会把 `document.readyState` 长时间卡在 `interactive`，
/// 导致写签名页一直等不到 `complete`。只拦 `media` 资源与视频/直播流域名，
/// 不影响脚本、XHR、二维码与验证码图片。
#[implement(ICoreWebView2WebResourceRequestedEventHandler)]
struct MediaBlockHandler {
    env: ICoreWebView2Environment,
}

impl ICoreWebView2WebResourceRequestedEventHandler_Impl for MediaBlockHandler_Impl {
    fn Invoke(
        &self,
        _sender: windows::core::Ref<ICoreWebView2>,
        args: windows::core::Ref<ICoreWebView2WebResourceRequestedEventArgs>,
    ) -> windows::core::Result<()> {
        let Some(args) = args.as_ref() else {
            return Ok(());
        };
        unsafe {
            let empty: Option<&IStream> = None;
            let response = self.env.CreateWebResourceResponse(
                empty,
                403,
                w!("Blocked"),
                w!("Content-Type: text/plain"),
            )?;
            args.SetResponse(&response)
        }
    }
}

pub struct WebHost {
    controller: ICoreWebView2Controller,
    webview: ICoreWebView2,
    media_block_token: std::cell::Cell<Option<i64>>,
}

impl WebHost {
    /// 在 `parent_hwnd` 上创建 WebView2 环境、控制器与 WebView。
    ///
    /// `user_data_dir` 按账号隔离；`visible=false` 时控制器不可见（用于隐藏签名页）。
    pub fn create(
        parent_hwnd: HWND,
        user_data_dir: &Path,
        visible: bool,
    ) -> Result<WebHost, WebError> {
        // 1. STA COM 初始化（已初始化时 S_FALSE / RPC_E_CHANGED_MODE 均忽略）。
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok();
        }

        // 2. 取（或创建）按 user data folder 缓存的 WebView2 环境。
        let environment = environment_for(user_data_dir)?;
        let env_for_block = environment.clone();

        // 3. 创建控制器（绑定到父窗口）。
        let controller: ICoreWebView2Controller = {
            let (tx, rx) = mpsc::channel();
            CreateCoreWebView2ControllerCompletedHandler::wait_for_async_operation(
                Box::new(move |handler| unsafe {
                    environment
                        .CreateCoreWebView2Controller(parent_hwnd, &handler)
                        .map_err(webview2_com::Error::WindowsError)
                }),
                Box::new(move |error_code, controller| {
                    error_code?;
                    tx.send(controller)
                        .map_err(|_| windows::core::Error::from(E_POINTER))?;
                    Ok(())
                }),
            )?;
            rx.recv()
                .map_err(|_| WebError::WebView2(webview2_com::Error::SendError))?
                .ok_or_else(|| WebError::Windows(windows::core::Error::from(E_POINTER)))?
        };

        let mut rect = RECT::default();
        unsafe {
            let _ = GetClientRect(parent_hwnd, &mut rect);
            controller.SetBounds(rect)?;
            controller.SetIsVisible(visible)?;
        }

        // 4. 取得 ICoreWebView2。
        let webview = unsafe { controller.CoreWebView2()? };

        if !visible {
            // 隐藏探针不需要右键菜单与 DevTools。
            unsafe {
                if let Ok(settings) = webview.Settings() {
                    let _ = settings.SetAreDefaultContextMenusEnabled(false);
                    let _ = settings.SetAreDevToolsEnabled(false);
                }
            }
        }

        // 网络层拦截视频/音频流（Go ContentRules 等价）；过滤器已限定范围，回调里全部 403 拒绝。
        let media_block_token = unsafe {
            let mut token: i64 = 0;
            let filters_ok = webview
                .AddWebResourceRequestedFilter(w!("*"), COREWEBVIEW2_WEB_RESOURCE_CONTEXT_MEDIA)
                .is_ok()
                && webview
                    .AddWebResourceRequestedFilter(
                        w!("*douyinvod.com*"),
                        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL,
                    )
                    .is_ok()
                && webview
                    .AddWebResourceRequestedFilter(
                        w!("*://pull-*/*"),
                        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL,
                    )
                    .is_ok();
            if filters_ok {
                let handler: ICoreWebView2WebResourceRequestedEventHandler =
                    MediaBlockHandler { env: env_for_block }.into();
                if webview
                    .add_WebResourceRequested(&handler, &mut token)
                    .is_ok()
                {
                    Some(token)
                } else {
                    None
                }
            } else {
                None
            }
        };

        Ok(WebHost {
            controller,
            webview,
            media_block_token: std::cell::Cell::new(media_block_token),
        })
    }

    /// 导航到指定 URL（异步；需要调用方继续泵消息等待加载）。
    pub fn navigate(&self, url: &str) -> Result<(), WebError> {
        let url = HSTRING::from(url);
        unsafe {
            self.webview.Navigate(&url)?;
        }
        Ok(())
    }

    /// 在页面主世界执行脚本并返回 WebView2 返回的 JSON 字符串。
    ///
    /// 注意：WebView2 的 `ExecuteScript` 不会等待 Promise（async IIFE 会得到 `"{}"`），
    /// 需要异步结果的脚本应自行把结果写入 `window` 全局变量再轮询读取。
    pub fn execute_script(&self, js: &str) -> Result<String, WebError> {
        let (tx, rx) = mpsc::channel();
        let webview = self.webview.clone();
        let script = HSTRING::from(js);
        ExecuteScriptCompletedHandler::wait_for_async_operation(
            Box::new(move |handler| unsafe {
                webview
                    .ExecuteScript(&script, &handler)
                    .map_err(webview2_com::Error::WindowsError)
            }),
            Box::new(move |error_code, result| {
                error_code?;
                tx.send(result)
                    .map_err(|_| windows::core::Error::from(E_POINTER))?;
                Ok(())
            }),
        )?;
        rx.recv()
            .map_err(|_| WebError::WebView2(webview2_com::Error::SendError))
    }

    fn cookie_manager(&self) -> Result<ICoreWebView2CookieManager, WebError> {
        // CookieManager 位于 ICoreWebView2_2 上。
        let webview2: ICoreWebView2_2 = self.webview.cast()?;
        Ok(unsafe { webview2.CookieManager()? })
    }

    /// 读取发送到指定 URI 的 Cookie 及域/路径/过期/属性（不打印值）。
    pub fn cookies_for(&self, uri: &str) -> Result<Vec<WebCookie>, WebError> {
        let manager = self.cookie_manager()?;
        let cookies = collect_cookies(&manager, uri)?;
        let mut out = Vec::with_capacity(cookies.len());
        for cookie in cookies {
            let mut name = windows::core::PWSTR::null();
            let mut value = windows::core::PWSTR::null();
            let mut domain = windows::core::PWSTR::null();
            let mut path = windows::core::PWSTR::null();
            let mut expires = 0.0f64;
            let mut http_only = windows::core::BOOL(0);
            let mut secure = windows::core::BOOL(0);
            unsafe {
                cookie.Name(&mut name)?;
                cookie.Value(&mut value)?;
                cookie.Domain(&mut domain)?;
                cookie.Path(&mut path)?;
                cookie.Expires(&mut expires)?;
                cookie.IsHttpOnly(&mut http_only)?;
                cookie.IsSecure(&mut secure)?;
            }
            out.push(WebCookie {
                name: take_pwstr(name),
                value: take_pwstr(value),
                domain: take_pwstr(domain),
                path: take_pwstr(path),
                expires,
                secure: secure.as_bool(),
                http_only: http_only.as_bool(),
            });
        }
        Ok(out)
    }

    /// 新建并写入一条 Cookie（不删除其它同名 Cookie；调用方负责域/路径与冲突判定）。
    pub fn add_cookie(&self, cookie: &WebCookie) -> Result<(), WebError> {
        let manager = self.cookie_manager()?;
        let name = HSTRING::from(cookie.name.as_str());
        let value = HSTRING::from(cookie.value.as_str());
        let domain = HSTRING::from(cookie.domain.as_str());
        let path = HSTRING::from(cookie.path.as_str());
        let new_cookie = unsafe { manager.CreateCookie(&name, &value, &domain, &path)? };
        unsafe {
            new_cookie.SetIsSecure(cookie.secure)?;
            new_cookie.SetIsHttpOnly(cookie.http_only)?;
            if cookie.expires > 0.0 && cookie.expires.is_finite() {
                let _ = new_cookie.SetExpires(cookie.expires);
            } else {
                let _ = new_cookie.SetExpires(persist_cookie_expiry());
            }
            manager.AddOrUpdateCookie(&new_cookie)?;
        }
        Ok(())
    }

    /// 读取 `https://www.douyin.com` 的 Cookie（名称与值）。
    pub fn cookies(&self) -> Result<Vec<(String, String)>, WebError> {
        let manager = self.cookie_manager()?;
        let cookies = collect_cookies(&manager, DOUYIN_ORIGIN)?;
        let mut out = Vec::with_capacity(cookies.len());
        for cookie in cookies {
            let mut name = windows::core::PWSTR::null();
            let mut value = windows::core::PWSTR::null();
            unsafe {
                cookie.Name(&mut name)?;
                cookie.Value(&mut value)?;
            }
            out.push((take_pwstr(name), take_pwstr(value)));
        }
        Ok(out)
    }

    /// 替换写入 `https://www.douyin.com` 下的 Cookie。
    ///
    /// 先完成全部新 Cookie 的创建与属性设置（HttpOnly+Secure），任一失败即返回错误且
    /// 不改动现有 Cookie；全部预创建成功后再删除同名旧 Cookie（避免 HttpOnly 标记差异
    /// 导致旧值残留并产生同名重复），最后 `AddOrUpdateCookie` 写回全部新 Cookie。
    pub fn write_cookies(&self, cookies: &[(String, String)]) -> Result<(), WebError> {
        let manager = self.cookie_manager()?;
        let wanted: HashSet<&str> = cookies.iter().map(|(name, _)| name.as_str()).collect();

        // 1. 预创建所有新 Cookie：失败时旧 Cookie 尚未被删除，不丢失会话。
        // WebView2 的会话 Cookie（无 Expires）在宿主重建/闲置销毁后可能丢失；这里给
        // 从账号存储推入的 Cookie 统一设置持久过期时间，服务端失效仍由后续接口校验兜底。
        let domain = HSTRING::from(".douyin.com");
        let path = HSTRING::from("/");
        let persist_until = persist_cookie_expiry();
        let mut prepared = Vec::with_capacity(cookies.len());
        for (name, value) in cookies {
            let http_only = cookie_name_is_sensitive(name.as_str());
            let name = HSTRING::from(name.as_str());
            let value = HSTRING::from(value.as_str());
            let cookie = unsafe { manager.CreateCookie(&name, &value, &domain, &path)? };
            unsafe {
                cookie.SetIsHttpOnly(http_only)?;
                cookie.SetIsSecure(true)?;
                let _ = cookie.SetExpires(persist_until);
            }
            prepared.push(cookie);
        }

        // 2. 删除同名旧 douyin Cookie（先删后写，避免旧属性残留）。
        for cookie in collect_cookies(&manager, DOUYIN_ORIGIN)? {
            let mut name = windows::core::PWSTR::null();
            unsafe {
                cookie.Name(&mut name)?;
            }
            let name = take_pwstr(name);
            if wanted.contains(name.as_str()) {
                unsafe {
                    manager.DeleteCookie(&cookie)?;
                }
            }
        }
        // 2b. 清理写宿主（www-hj.douyin.com）上旧的 host-only 登录副本，避免账号更新/续期
        // 后残留旧 sessionid 与共享域新值冲突（写宿主副本由 prepare_write 按需重建）。
        for cookie in collect_cookies(&manager, WRITE_HOST_ORIGIN)? {
            let mut name = windows::core::PWSTR::null();
            let mut domain = windows::core::PWSTR::null();
            unsafe {
                cookie.Name(&mut name)?;
                cookie.Domain(&mut domain)?;
            }
            let name = take_pwstr(name);
            let domain = take_pwstr(domain);
            let is_write_host_only = domain
                .trim_start_matches('.')
                .eq_ignore_ascii_case("www-hj.douyin.com")
                && !domain.starts_with('.');
            if is_write_host_only && wanted.contains(name.as_str()) {
                unsafe {
                    manager.DeleteCookie(&cookie)?;
                }
            }
        }

        // 3. 写回已预创建的新 Cookie。
        for cookie in &prepared {
            unsafe {
                manager.AddOrUpdateCookie(cookie)?;
            }
        }
        Ok(())
    }

    /// 关闭控制器，销毁 WebView2 浏览器进程关联。
    pub fn close(&self) {
        if let Some(token) = self.media_block_token.take() {
            unsafe {
                let _ = self.webview.remove_WebResourceRequested(token);
            }
        }
        unsafe {
            let _ = self.controller.Close();
        }
    }
}

impl Drop for WebHost {
    fn drop(&mut self) {
        self.close();
    }
}

// ---------------------------------------------------------------------------
// Win32 窗口辅助（登录可见窗 / 隐藏签名页窗共用）
// ---------------------------------------------------------------------------

/// `CreateWindowExW` 使用的窗口类名。
const HOST_CLASS: PCWSTR = w!("MydouyinWebHost");

static CLASS_REGISTERED: AtomicBool = AtomicBool::new(false);

/// 每窗口关闭状态表（键为 HWND 原始句柄值）。
///
/// 不使用单个全局标志：同一进程内可能有登录窗、隐藏签名页窗、验证窗同时/先后存在
/// （不同线程或同一 STA 线程），一个窗口销毁不得把其它窗口误判为已关闭，创建新窗口
/// 也不得清除已有窗口的真实关闭状态。
#[derive(Default)]
struct ClosedWindows(HashMap<isize, bool>);

impl ClosedWindows {
    /// 登记新窗口为未关闭（同句柄复用时重置旧状态）。
    fn register(&mut self, hwnd_raw: isize) {
        self.0.insert(hwnd_raw, false);
    }

    /// 仅标记指定窗口为已关闭。
    fn mark_closed(&mut self, hwnd_raw: isize) {
        self.0.insert(hwnd_raw, true);
    }

    /// 查询指定窗口是否已关闭；未知句柄视为未关闭。
    fn is_closed(&self, hwnd_raw: isize) -> bool {
        self.0.get(&hwnd_raw).copied().unwrap_or(false)
    }

    /// 移除已销毁窗口的表项，避免长期运行进程表无限增长。
    fn forget(&mut self, hwnd_raw: isize) {
        self.0.remove(&hwnd_raw);
    }
}

static CLOSED_WINDOWS: OnceLock<Mutex<ClosedWindows>> = OnceLock::new();

fn closed_windows() -> &'static Mutex<ClosedWindows> {
    CLOSED_WINDOWS.get_or_init(|| Mutex::new(ClosedWindows::default()))
}

/// 设置进程 DPI 感知（已设置过时忽略失败）。
pub(crate) fn set_dpi_awareness() {
    unsafe {
        let _ = SetProcessDpiAwareness(PROCESS_PER_MONITOR_DPI_AWARE);
    }
}

/// 创建宿主窗口（初始隐藏；可见窗口由调用方随后 `show_window`）。
pub(crate) fn create_window(title: &str, width: i32, height: i32) -> Result<HWND, WebError> {
    unsafe {
        if !CLASS_REGISTERED.swap(true, Ordering::SeqCst) {
            let window_class = WNDCLASSW {
                lpfnWndProc: Some(window_proc),
                lpszClassName: HOST_CLASS,
                ..Default::default()
            };
            RegisterClassW(&window_class);
        }
        let title = HSTRING::from(title);
        let hwnd = CreateWindowExW(
            Default::default(),
            HOST_CLASS,
            &title,
            WS_OVERLAPPEDWINDOW,
            0,
            0,
            width,
            height,
            None,
            None,
            GetModuleHandleW(None).ok().map(|h| HINSTANCE(h.0)),
            None,
        )?;
        // 只登记本窗口为未关闭，不影响其它窗口的关闭状态。
        closed_windows()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .register(hwnd.0 as isize);
        Ok(hwnd)
    }
}

/// 显示并刷新窗口。
pub(crate) fn show_window(hwnd: HWND) {
    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = UpdateWindow(hwnd);
        let _ = SetForegroundWindow(hwnd);
    }
}

/// 隐藏外层窗口但保留 WebView2 页面存活（验证通过后留在同一页面继续读取）。
pub(crate) fn hide_window(hwnd: HWND) {
    unsafe {
        let _ = ShowWindow(hwnd, SW_HIDE);
    }
}

/// 销毁窗口（触发 `WM_DESTROY` 与 `WM_QUIT`），并清空残留消息队列。
pub(crate) fn destroy_window(hwnd: HWND) {
    unsafe {
        let _ = DestroyWindow(hwnd);
    }
    while pump_messages() {}
    closed_windows()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .forget(hwnd.0 as isize);
}

/// 泵出当前线程所有待处理窗口消息；返回 `true` 表示遇到 `WM_QUIT`（窗口关闭）。
pub(crate) fn pump_messages() -> bool {
    let mut msg = MSG::default();
    unsafe {
        while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
            if msg.message == WM_QUIT {
                return true;
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    false
}

/// 指定窗口是否已被关闭/销毁（按各自 HWND 查询，同线程/跨线程多窗口互不干扰）。
pub(crate) fn window_closed_handle(hwnd: HWND) -> bool {
    closed_windows()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .is_closed(hwnd.0 as isize)
}

extern "system" fn window_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_CLOSE => {
                let _ = DestroyWindow(hwnd);
                LRESULT(0)
            }
            WM_DESTROY => {
                // 只标记被销毁的这个窗口；其它窗口的关闭状态保持不变。
                closed_windows()
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .mark_closed(hwnd.0 as isize);
                PostQuitMessage(0);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closed_windows_tracks_each_handle_independently() {
        let mut map = ClosedWindows::default();
        map.register(0x100);
        map.register(0x200);
        assert!(!map.is_closed(0x100));
        assert!(!map.is_closed(0x200));

        // 一个窗口销毁只标记自身，不影响另一个窗口。
        map.mark_closed(0x100);
        assert!(map.is_closed(0x100));
        assert!(!map.is_closed(0x200));

        // 同句柄创建新窗口会重置关闭状态；未知句柄视为未关闭。
        map.register(0x100);
        assert!(!map.is_closed(0x100));
        assert!(!map.is_closed(0x300));

        // 销毁清理后不再保留该窗口的关闭标记。
        map.mark_closed(0x200);
        map.forget(0x200);
        assert!(!map.is_closed(0x200));
    }
}
