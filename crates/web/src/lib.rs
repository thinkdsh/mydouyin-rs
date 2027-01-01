//! mydouyin-web：WebView2 桥接。
//!
//! 负责按账号隔离的 WebView2 会话、登录页与扫码状态读取、隐藏签名页（加载抖音官方
//! 安全脚本）与写操作 JS 模板、验证页与页面 Cookie 读写。

pub mod controller;
pub mod login;
pub mod sign_page;
#[cfg(windows)]
pub mod write_page;

pub use controller::WebError;
#[cfg(windows)]
pub use write_page::WritePageHost;
