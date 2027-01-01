//! mydouyin-api：抖音 Web 客户端。
//!
//! 负责 HTTP 请求与公共参数、`a_bogus` 签名、Cookie / ticket guard / 匿名设备标识管理、
//! 各接口请求与解析（视频、用户、评论、直播、私信 IM）。

pub mod auth;
pub mod client;
pub mod comment;
pub mod danmaku;
pub mod detail;
pub mod device;
pub mod feed;
pub mod http;
pub mod sign;
pub mod upload;
pub mod web;
pub mod write_ops;
