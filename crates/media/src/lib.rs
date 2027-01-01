//! mydouyin-media：播放内核与本地媒体代理。
//!
//! 负责 Windows Media Foundation + D3D11 硬件解码与音频输出、本地回环 HTTP 代理
//! （附加 Referer/UA、HLS 改写、主备 CDN 预检与容灾、直播流）。

#[cfg(windows)]
pub mod audio;

pub mod codec;

#[cfg(windows)]
pub mod mf;

pub mod perf;

#[cfg(windows)]
pub mod player;

pub mod proxy;
