//! WebView2 宿主与 Win32 窗口封装。
//!
//! 基于 `webview2-com 0.39.1` 官方 `examples/sample.rs` 的最小实现：
//! - `WebView2Loader.dll` 由 `webview2-com` 链接/系统运行时提供（机器已安装 WebView2 Runtime）。
//! - 所有 COM 调用（环境/控制器创建、ExecuteScript、Cookie 读取）都必须在创建窗口的
//!   同一个 UI 线程（STA）执行；等待异步结果时使用 `webview2_com::wait_with_pump` 泵消息。
//! - `WebHost::create` 要求调用线程尚未以不兼容模式初始化 COM；内部执行
//!   `CoInitializeEx(None, COINIT_APARTMENTTHREADED)`。

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;

use webview2_com::Microsoft::Web::WebView2::Win32::*;
use webview2_com::{
    take_pwstr, CoreWebView2EnvironmentOptions, CreateCoreWebView2ControllerCompletedHandler,
    CreateCoreWebView2EnvironmentCompletedHandler, ExecuteScriptCompletedHandler,
    GetCookiesCompletedHandler,
};
use windows::core::{w, Interface, HSTRING, PCWSTR};
use windows::Win32::Foundation::{E_POINTER, HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::UpdateWindow;
use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{SetProcessDpiAwareness, PROCESS_PER_MONITOR_DPI_AWARE};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetClientRect, PeekMessageW,
    PostQuitMessage, RegisterClassW, ShowWindow, TranslateMessage, MSG, PM_REMOVE, SW_SHOW,
    WM_CLOSE, WM_DESTROY, WM_QUIT, WNDCLASSW, WS_OVERLAPPEDWINDOW,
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
}

impl std::fmt::Display for WebError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WebError::Timeout => write!(f, "timeout"),
            WebError::Closed => write!(f, "window closed"),
            WebError::WebView2(e) => write!(f, "webview2: {e}"),
            WebError::Windows(e) => write!(f, "windows: {e}"),
            WebError::Json(e) => write!(f, "json: {e}"),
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

/// WebView2 宿主：持有控制器与 WebView 实例（必须在 UI 线程上使用）。
pub struct WebHost {
    controller: ICoreWebView2Controller,
    webview: ICoreWebView2,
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

        // 2. 创建 WebView2 环境（指定独立 user data folder）。
        let environment: ICoreWebView2Environment = {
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
                .ok_or_else(|| WebError::Windows(windows::core::Error::from(E_POINTER)))?
        };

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

        Ok(WebHost {
            controller,
            webview,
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

    /// 读取 `https://www.douyin.com` 的 Cookie（名称与值）。
    pub fn cookies(&self) -> Result<Vec<(String, String)>, WebError> {
        // CookieManager 位于 ICoreWebView2_2 上。
        let webview2: ICoreWebView2_2 = self.webview.cast()?;
        let manager = unsafe { webview2.CookieManager()? };
        let uri = HSTRING::from("https://www.douyin.com");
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
                    let cookie = unsafe { list.GetValueAtIndex(i)? };
                    let mut name = windows::core::PWSTR::null();
                    let mut value = windows::core::PWSTR::null();
                    unsafe {
                        cookie.Name(&mut name)?;
                        cookie.Value(&mut value)?;
                    }
                    out.push((take_pwstr(name), take_pwstr(value)));
                }
                tx.send(out)
                    .map_err(|_| windows::core::Error::from(E_POINTER))?;
                Ok(())
            }),
        )?;
        rx.recv()
            .map_err(|_| WebError::WebView2(webview2_com::Error::SendError))
    }

    /// 关闭控制器，销毁 WebView2 浏览器进程关联。
    pub fn close(&self) {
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
static WINDOW_CLOSED: AtomicBool = AtomicBool::new(false);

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
        WINDOW_CLOSED.store(false, Ordering::SeqCst);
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
        Ok(hwnd)
    }
}

/// 显示并刷新窗口。
pub(crate) fn show_window(hwnd: HWND) {
    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = UpdateWindow(hwnd);
    }
}

/// 销毁窗口（触发 `WM_DESTROY` 与 `WM_QUIT`），并清空残留消息队列。
pub(crate) fn destroy_window(hwnd: HWND) {
    unsafe {
        let _ = DestroyWindow(hwnd);
    }
    while pump_messages() {}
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

/// 窗口是否已被关闭/销毁。
pub(crate) fn window_closed() -> bool {
    WINDOW_CLOSED.load(Ordering::SeqCst)
}

extern "system" fn window_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_CLOSE => {
                let _ = DestroyWindow(hwnd);
                LRESULT(0)
            }
            WM_DESTROY => {
                WINDOW_CLOSED.store(true, Ordering::SeqCst);
                PostQuitMessage(0);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}
