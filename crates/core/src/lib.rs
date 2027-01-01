//! mydouyin-core：领域模型与业务服务。
//!
//! 负责信息流/搜索/评论/直播/私信/播放会话的编排、账号与登录态协调、
//! 本地存储（SQLite）、设置、日志与诊断导出。

#[cfg(windows)]
pub mod secure;

pub mod accounts;
pub mod comments;
pub mod cookies;
pub mod history;
pub mod images;
pub mod paths;
pub mod runtime;
pub mod settings;
pub mod update;
pub mod verify;
pub mod write;
