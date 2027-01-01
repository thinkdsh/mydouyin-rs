# M0 基础设施实现计划（按风险排序）

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 满足 M0 四个出口条件：匿名刷出推荐流、硬解播放一条 1080p 视频（含音频）、扫码登录并加密保存 Cookie、伪造更新清单被拒绝。

**Architecture:** 在现有 workspace 骨架与两个已验证 spike（`a_bogus` 对拍、MF+D3D11 硬解上屏）之上，按风险从高到低补齐四块基础能力：`mydouyin-api` 的 HTTP/匿名 ttwid/推荐流读取；`mydouyin-media` 的本地回环代理与音频播放；`mydouyin-web` + `mydouyin-core` 的 WebView2 登录/Cookie/DPAPI 持久化与隐藏签名页原型；`mydouyin-core` 的 Ed25519 更新清单签名/验签。最后用最小探针程序与 CI 收口。

**Tech Stack:** Rust stable MSVC；`reqwest 0.13.6`（blocking + rustls/native-tls）；`windows 0.101`（Media Foundation / D3D11 / WASAPI / DPAPI）；`eframe 0.38.1` + `wgpu 30`；`webview2-com 0.39.1`（配套 `windows 0.62`，放在 `mydouyin-web`）；`ed25519-dalek 3.0.0`；`sha2 0.11.3`。

**Spec:** [docs/requirements.md](../../requirements.md)（v0.1.0，重点 §4.1 / §4.2 / §4.8 / §5 / §6 / §8 M0）

**已完成前置（commit `7da0f75`）：**
- `crates/api/src/sign/`：`a_bogus` Rust 实现，SM3 标准向量、3 条浏览器真实签名、151 条 Go 参考实现生成的随机向量全部对拍通过。
- `crates/media/src/mf.rs`：D3D11 + `IMFDXGIDeviceManager` + `IMFSourceReader` 硬解原型，支持本地文件、NV12→RGBA、纹理补齐高度裁剪；`examples/mf_egui_spike.rs` 已能解码并在 egui 窗口截图。已知事实：请求 `RGB32` 失败后会回落到 `NV12`；暂未做音频、HTTP 流与零拷贝共享纹理。

## Global Constraints

以下约束适用于本计划所有任务，逐条来自需求文档：

- 目标平台：Windows 10 19045+ 与 Windows 11 x64；Rust stable MSVC 工具链（当前 `rustc 1.101.0`）。
- 不引入 FFmpeg / Electron / Tauri Web UI / Node 运行时。
- 数据读取：`https://www.douyin.com`，统一带 Web 公共 query 与 Chrome UA，每次读取附加 `verifyFp`/`fp`、`msToken`、`a_bogus`；请求头带 `Referer: https://www.douyin.com/`、UA、Cookie。
- 未登录时自动注册匿名 `ttwid` 并缓存（过期/被拒自动重注册），匿名身份跨启动稳定。
- 写操作永不从 Rust 直接带 Cookie 发出，只走已登录 WebView2 页面由官方脚本签名（M0 只做签名页最小原型，不实现写操作）。
- WebView2 仅用于登录、签名页、验证页；每个账号独立 user data folder。
- 敏感数据（Cookie、signature guard、账号列表）用 Windows DPAPI（绑定当前用户）加密落盘；数据目录不得出现明文 `sessionid`。
- 零遥测、零上报；日志与诊断不得输出 Cookie/session/token 值（探针只能打印长度或名字）。
- 更新清单使用 Ed25519 验签 + 文件 SHA-256 校验；无内置公钥的本地开发构建不参与自动更新。
- 本地回环代理只监听 `127.0.0.1`，不向第三方发送任何数据。
- 验证命令固定：迭代时 `cargo test -p <crate>` 与 `cargo check --workspace`；收尾时 `cargo fmt --all -- --check`、`cargo test --workspace`。每个任务单次独立 commit；push 只在用户明确要求时执行。

## 风险排序总览

| 顺序 | 风险 | 为什么排这个位置 | 对应任务 | 失败后果 / 决策点 |
| --- | --- | --- | --- | --- |
| R1 | 抖音读取链路 TLS/HTTP2 指纹被风控（403 空响应 / 无 JSON） | 决定整个“Rust 直连读取”是否成立；若不成立要提前引入页面 `pageGet` 兜底，架构与排期都会变 | Task 1 | 三种 HTTP 配置全部失败则暂停 Task 3 验收，先做 Task 4 的隐藏签名页并加页面读取兜底 |
| R2 | 1080p 端到端播放：回环代理 + MF HTTP 流 + 音频输出 | 硬解上屏已验证，但代理容灾、HTTP Range 流式读取、WASAPI 音频与同步都是未验证模块；直接决定 M0 出口 | Task 2、Task 3 | 音频无法稳定输出则 M0 记录降级为“视频硬解+静音”，音频缺陷单列进 M1 首位 |
| R3 | WebView2 登录 / Cookie 提取 / DPAPI / 隐藏签名页 | COM 回调整合、页面登录态判定、按账号隔离目录容易踩坑；但参考实现有完整脚本可复用 | Task 4 | 登录页无法自动化取 Cookie 时，M0 退回“手工导出 Cookie 导入”作为兜底验收 |
| R4 | 更新清单 Ed25519 签名与验签 | 纯逻辑、无外部依赖，风险最低，但 M0 必须有 | Task 5 | 无外部阻塞 |
| R5 | 集成收口、CI、M0 证据报告 | 收尾工作，依赖前四项 | Task 6 | — |

---

## Task 1: HTTP 传输与指纹验证 + 匿名 ttwid + 推荐流读取（R1）

**Files:**
- Modify `crates/api/Cargo.toml`
- Create `crates/api/src/http.rs`（`HttpProfile`、`ApiError`）
- Create `crates/api/src/device.rs`（匿名 `ttwid` 注册与缓存）
- Create `crates/api/src/client.rs`（`DouyinClient`、公共参数、`verifyFp`/`msToken`/`a_bogus` 拼装、GET/POST）
- Create `crates/api/src/feed.rs`（推荐流解析、`is_ads` 过滤、主/备播放地址选择）
- Modify `crates/api/src/lib.rs`（导出 `pub mod client; pub mod device; pub mod feed; pub mod http;`）
- Create `crates/api/examples/feed_probe.rs`（真实网络探针，支持 `--profile`、`--print-url`）
- Create `docs/spikes/http-profile.md`（记录三种配置实测结果）

**Interfaces:**
- Consumes: `crate::sign::abogus::Signer`（已有 `Signer::new(ua)`、`sign(&mut self, query, body)`）。
- Produces:
  - `http::HttpProfile { RustlsH2, RustlsH1, NativeTlsH1 }`，`HttpProfile::parse(&str) -> Option<Self>`，`HttpProfile::build(self) -> reqwest::blocking::Client`
  - `http::ApiError`（`Http`/`Status`/`Empty`/`Verify`/`NotJson`/`StatusCode`/`Json`/`Other`）
  - `device::Device { ttwid: String, expires_unix: i64 }`、`device::register_anonymous(&Client) -> Result<Device, ApiError>`、`device::load_cached(dir, now_unix) -> Option<Device>`、`device::save_cached(dir, &Device) -> Result<(), ApiError>`、`device::parse_ttwid_set_cookie(&str) -> Option<(String, Option<i64>)>`
  - `client::{UA, BASE_QUERY, DouyinClient}`，`DouyinClient::new(profile, config_dir)`、`get_raw(&mut self, path, extra) -> Result<Vec<u8>, ApiError>`、`cookie_header(&self) -> &str`、`set_cookies(&mut self, cookie: impl Into<String>)`
  - `client::build_signed_query(extra: &str, cookie_header: &str, signer: &mut Signer, body: &str) -> String`
  - `feed::FeedItem { id, desc, author, play_url, backup_urls, duration_ms, width, height }`、`feed::parse_feed(&[u8]) -> Result<Vec<FeedItem>, ApiError>`

- [ ] **Step 1: 更新 `crates/api/Cargo.toml` 依赖**

```toml
[dependencies]
reqwest = { version = "0.13.6", default-features = false, features = [
    "blocking",
    "rustls",
    "native-tls",
    "http2",
    "gzip",
    "brotli",
    "deflate",
] }
serde = { version = "1", features = ["derive"] }
serde_json = "1"

[dev-dependencies]
serde_json = "1"
```

- [ ] **Step 2: 编写 `crates/api/src/http.rs`**

```rust
use std::fmt;
use std::time::Duration;

use reqwest::blocking::Client;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HttpProfile {
    RustlsH2,
    RustlsH1,
    NativeTlsH1,
}

impl HttpProfile {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "rustls-h2" => Some(Self::RustlsH2),
            "rustls-h1" => Some(Self::RustlsH1),
            "native-h1" => Some(Self::NativeTlsH1),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::RustlsH2 => "rustls-h2",
            Self::RustlsH1 => "rustls-h1",
            Self::NativeTlsH1 => "native-h1",
        }
    }

    pub fn build(self) -> Client {
        let b = Client::builder()
            .connect_timeout(Duration::from_secs(8))
            .timeout(Duration::from_secs(15));
        let b = match self {
            Self::RustlsH2 => b.use_rustls_tls(),
            Self::RustlsH1 => b.use_rustls_tls().http1_only(),
            Self::NativeTlsH1 => b.use_native_tls().http1_only(),
        };
        b.build().expect("build reqwest blocking client")
    }
}

#[derive(Debug)]
pub enum ApiError {
    Http(reqwest::Error),
    Status { path: String, status: u16 },
    Empty { path: String },
    Verify { path: String },
    NotJson { path: String },
    StatusCode { path: String, code: i64 },
    Json(serde_json::Error),
    Other(String),
}

impl fmt::Display for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ApiError::Http(e) => write!(f, "http error: {e}"),
            ApiError::Status { path, status } => write!(f, "{path}: http {status}"),
            ApiError::Empty { path } => write!(f, "{path}: empty reply"),
            ApiError::Verify { path } => write!(f, "{path}: pending verification"),
            ApiError::NotJson { path } => write!(f, "{path}: reply is not JSON"),
            ApiError::StatusCode { path, code } => write!(f, "{path}: status_code {code}"),
            ApiError::Json(e) => write!(f, "json error: {e}"),
            ApiError::Other(m) => write!(f, "{m}"),
        }
    }
}

impl std::error::Error for ApiError {}

impl From<reqwest::Error> for ApiError {
    fn from(e: reqwest::Error) -> Self {
        ApiError::Http(e)
    }
}

impl From<serde_json::Error> for ApiError {
    fn from(e: serde_json::Error) -> Self {
        ApiError::Json(e)
    }
}
```

- [ ] **Step 3: 编写 `crates/api/src/device.rs`（含 3 个单元测试）**

```rust
use std::fs;
use std::path::{Path, PathBuf};

use reqwest::blocking::Client;
use serde::{Deserialize, Serialize};

use crate::http::ApiError;

const REGISTER_URL: &str = "https://ttwid.bytedance.com/ttwid/union/register/";
const REGISTER_BODY: &str = r#"{"region":"cn","aid":1768,"needFid":false,"service":"www.ixigua.com","migrate_info":{"ticket":"","source":"node"},"cbUrlProtocol":"https","union":true}"#;
const DEFAULT_TTL_SECS: i64 = 30 * 24 * 3600;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Device {
    pub ttwid: String,
    pub expires_unix: i64,
}

pub fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn cache_path(dir: &Path) -> PathBuf {
    dir.join("device.json")
}

pub fn load_cached(dir: &Path, now_unix: i64) -> Option<Device> {
    let raw = fs::read(cache_path(dir)).ok()?;
    let dev: Device = serde_json::from_slice(&raw).ok()?;
    if dev.ttwid.is_empty() || dev.expires_unix - now_unix <= 24 * 3600 {
        return None;
    }
    Some(dev)
}

pub fn save_cached(dir: &Path, dev: &Device) -> Result<(), ApiError> {
    fs::create_dir_all(dir).map_err(|e| ApiError::Other(format!("mkdir device: {e}")))?;
    let raw = serde_json::to_vec_pretty(dev)?;
    fs::write(cache_path(dir), raw).map_err(|e| ApiError::Other(format!("write device.json: {e}")))
}

/// 从一条 Set-Cookie 值中解析 ttwid 与 Max-Age（秒）。
pub fn parse_ttwid_set_cookie(value: &str) -> Option<(String, Option<i64>)> {
    let mut parts = value.split(';');
    let first = parts.next()?.trim();
    let (name, val) = first.split_once('=')?;
    if name.trim() != "ttwid" || val.is_empty() {
        return None;
    }
    let mut max_age = None;
    for attr in parts {
        if let Some((k, v)) = attr.trim().split_once('=') {
            if k.trim().eq_ignore_ascii_case("max-age") {
                max_age = v.trim().parse::<i64>().ok();
            }
        }
    }
    Some((val.trim().to_string(), max_age))
}

pub fn register_anonymous(client: &Client) -> Result<Device, ApiError> {
    let resp = client
        .post(REGISTER_URL)
        .header("Content-Type", "application/json")
        .body(REGISTER_BODY)
        .send()
        .map_err(ApiError::Http)?;
    let status = resp.status();
    if !status.is_success() {
        return Err(ApiError::Status {
            path: "ttwid/register".into(),
            status: status.as_u16(),
        });
    }
    let now = now_unix();
    for raw in resp.headers().get_all("set-cookie") {
        if let Ok(s) = raw.to_str() {
            if let Some((ttwid, max_age)) = parse_ttwid_set_cookie(s) {
                return Ok(Device {
                    ttwid,
                    expires_unix: now + max_age.unwrap_or(DEFAULT_TTL_SECS),
                });
            }
        }
    }
    Err(ApiError::Other("ttwid register: no ttwid in Set-Cookie".into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ttwid_cookie() {
        let v = "ttwid=1%7CabcDEF; Path=/; Domain=.bytedance.com; Max-Age=31536000; HttpOnly";
        assert_eq!(
            parse_ttwid_set_cookie(v),
            Some(("1%7CabcDEF".to_string(), Some(31536000)))
        );
        assert_eq!(parse_ttwid_set_cookie("sessionid=x; Path=/"), None);
        assert_eq!(parse_ttwid_set_cookie("ttwid=; Path=/"), None);
    }

    #[test]
    fn cached_device_roundtrip_and_expiry() {
        let dir = std::env::temp_dir().join(format!("mydouyin-device-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let dev = Device {
            ttwid: "ttwid-value".into(),
            expires_unix: 2_000_000_000,
        };
        save_cached(&dir, &dev).unwrap();
        assert_eq!(load_cached(&dir, 1_900_000_000), Some(dev.clone()));
        assert_eq!(load_cached(&dir, 2_000_000_000 - 3600), None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_bad_cache_json() {
        let dir = std::env::temp_dir().join(format!("mydouyin-device-bad-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        fs::write(cache_path(&dir), b"not json").unwrap();
        assert_eq!(load_cached(&dir, 0), None);
        let _ = fs::remove_dir_all(&dir);
    }
}
```

- [ ] **Step 4: 编写 `crates/api/src/client.rs`（含查询拼装测试）**

```rust
use std::sync::atomic::{AtomicU64, Ordering};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use reqwest::blocking::Client;

use crate::device;
use crate::http::{ApiError, HttpProfile};
use crate::sign::abogus::Signer;

pub const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/130.0.0.0 Safari/537.36";
pub const BASE_QUERY: &str = "device_platform=webapp&aid=6383&channel=channel_pc_web&pc_client_type=1&version_code=190500&version_name=19.5.0&cookie_enabled=true&screen_width=1920&screen_height=1080&browser_language=zh-CN&browser_platform=Win32&browser_name=Chrome&browser_version=130.0.0.0&browser_online=true&engine_name=Blink&engine_version=130.0.0.0&os_name=Windows&os_version=10&cpu_core_num=8&device_memory=8&platform=PC";
const ALNUM: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
const TOKEN_SET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

static RNG_COUNTER: AtomicU64 = AtomicU64::new(1);

fn random_bytes(n: usize, set: &[u8]) -> String {
    let mut state = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(1)
        ^ (RNG_COUNTER.fetch_add(1, Ordering::Relaxed) << 32);
    let mut out = String::with_capacity(n);
    for _ in 0..n {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        out.push(set[(state % set.len() as u64) as usize] as char);
    }
    out
}

fn base36(mut v: u64) -> String {
    if v == 0 {
        return "0".into();
    }
    let mut digits = Vec::new();
    while v > 0 {
        let d = (v % 36) as u8;
        digits.push(if d < 10 { b'0' + d } else { b'a' + d - 10 });
        v /= 36;
    }
    digits.reverse();
    String::from_utf8(digits).unwrap()
}

fn gen_verify_fp(now_ms: u128) -> String {
    format!(
        "verify_{}_{}_{}_{}_{}_{}",
        base36(now_ms as u64),
        random_bytes(8, ALNUM),
        random_bytes(4, ALNUM),
        random_bytes(4, ALNUM),
        random_bytes(4, ALNUM),
        random_bytes(12, ALNUM),
    )
}

fn cookie_value(header: &str, name: &str) -> Option<String> {
    header.split(';').find_map(|part| {
        let (k, v) = part.trim().split_once('=')?;
        if k.trim() == name && !v.trim().is_empty() {
            Some(v.trim().to_string())
        } else {
            None
        }
    })
}

/// 与 Go `url.QueryEscape` 一致：仅保留 RFC 3986 unreserved 字符。
pub fn query_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 2);
    for &b in s.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

pub fn build_signed_query(
    extra: &str,
    cookie_header: &str,
    signer: &mut Signer,
    body: &str,
) -> String {
    let mut q = String::from(BASE_QUERY);
    let fp = cookie_value(cookie_header, "verifyFp").unwrap_or_else(|| {
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        gen_verify_fp(now_ms)
    });
    q.push_str("&verifyFp=");
    q.push_str(&query_escape(&fp));
    q.push_str("&fp=");
    q.push_str(&query_escape(&fp));
    if !extra.is_empty() {
        q.push('&');
        q.push_str(extra);
    }
    let ms = cookie_value(cookie_header, "msToken")
        .unwrap_or_else(|| random_bytes(107, TOKEN_SET));
    q.push_str("&msToken=");
    q.push_str(&query_escape(&ms));
    let sig = signer.sign(&q, body);
    q.push_str("&a_bogus=");
    q.push_str(&query_escape(&sig));
    q
}

pub struct DouyinClient {
    http: Client,
    profile: HttpProfile,
    signer: Signer,
    cookies: String,
    config_dir: PathBuf,
}

impl DouyinClient {
    pub fn new(profile: HttpProfile, config_dir: impl Into<PathBuf>) -> Self {
        Self {
            http: profile.build(),
            profile,
            signer: Signer::new(UA),
            cookies: String::new(),
            config_dir: config_dir.into(),
        }
    }

    pub fn profile(&self) -> HttpProfile {
        self.profile
    }

    pub fn cookie_header(&self) -> &str {
        &self.cookies
    }

    pub fn set_cookies(&mut self, cookie: impl Into<String>) {
        self.cookies = cookie.into();
    }

    pub fn ensure_anonymous(&mut self) -> Result<(), ApiError> {
        if !self.cookies.is_empty() {
            return Ok(());
        }
        if let Some(dev) = device::load_cached(&self.config_dir, device::now_unix()) {
            self.cookies = format!("ttwid={}", dev.ttwid);
            return Ok(());
        }
        let dev = device::register_anonymous(&self.http)?;
        let _ = device::save_cached(&self.config_dir, &dev);
        self.cookies = format!("ttwid={}", dev.ttwid);
        Ok(())
    }

    pub fn get_raw(&mut self, path: &str, extra: &str) -> Result<Vec<u8>, ApiError> {
        self.call("GET", path, extra, "")
    }

    pub fn call(
        &mut self,
        method: &str,
        path: &str,
        extra: &str,
        body: &str,
    ) -> Result<Vec<u8>, ApiError> {
        self.ensure_anonymous()?;
        let q = build_signed_query(extra, &self.cookies, &mut self.signer, body);
        let url = format!("https://www.douyin.com{path}?{q}");
        let mut req = match method {
            "GET" => self.http.get(&url),
            "POST" => self
                .http
                .post(&url)
                .header("Content-Type", "application/x-www-form-urlencoded; charset=UTF-8")
                .body(body.to_string()),
            other => return Err(ApiError::Other(format!("unsupported method {other}"))),
        };
        req = req
            .header("User-Agent", UA)
            .header("Referer", "https://www.douyin.com/");
        if !self.cookies.is_empty() {
            req = req.header("Cookie", self.cookies.clone());
        }
        let resp = req.send().map_err(ApiError::Http)?;
        let status = resp.status();
        if status.as_u16() == 403 {
            return Err(ApiError::Status {
                path: path.into(),
                status: 403,
            });
        }
        if !status.is_success() {
            return Err(ApiError::Status {
                path: path.into(),
                status: status.as_u16(),
            });
        }
        if resp
            .headers()
            .get("x-vc-bdturing-parameters")
            .is_some()
        {
            return Err(ApiError::Verify { path: path.into() });
        }
        let bytes = resp.bytes().map_err(ApiError::Http)?.to_vec();
        if bytes.is_empty() {
            return Err(ApiError::Empty { path: path.into() });
        }
        Ok(bytes)
    }

    pub fn get_json(&mut self, path: &str, extra: &str) -> Result<serde_json::Value, ApiError> {
        let bytes = self.get_raw(path, extra)?;
        let v: serde_json::Value = serde_json::from_slice(&bytes).map_err(|_| ApiError::NotJson {
            path: path.into(),
        })?;
        Ok(v)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_contains_all_required_params_and_encoded_signature() {
        let mut signer = Signer::with_browser_info(UA, "1920|947|1920|1032|1920|1032|1920|1080|Win32");
        let q = build_signed_query("count=10&pull_type=0", "ttwid=abc", &mut signer, "");
        assert!(q.starts_with(BASE_QUERY));
        assert!(q.contains("&verifyFp=verify_"));
        assert!(q.contains("&fp=verify_"));
        assert!(q.contains("&count=10&pull_type=0"));
        assert!(q.contains("&msToken="));
        let sig_part = q.split("&a_bogus=").nth(1).unwrap();
        assert!(sig_part.len() >= 150);
        assert!(!sig_part.contains('/') && !sig_part.contains('+') && !sig_part.contains('='));
    }

    #[test]
    fn cookie_values_are_reused_for_fp_and_mstoken() {
        let mut signer = Signer::with_browser_info(UA, "1920|947|1920|1032|1920|1032|1920|1080|Win32");
        let q = build_signed_query("", "msToken=TOK123; verifyFp=verify_fixed; sessionid=s", &mut signer, "");
        assert!(q.contains("verifyFp=verify_fixed&fp=verify_fixed"));
        assert!(q.contains("&msToken=TOK123&a_bogus="));
    }

    #[test]
    fn query_escape_matches_go_style() {
        assert_eq!(query_escape("a+b/c=d e"), "a%2Bb%2Fc%3Dd%20e");
        assert_eq!(query_escape("AZaz09-_.~"), "AZaz09-_.~");
    }
}
```

- [ ] **Step 5: 编写 `crates/api/src/feed.rs`（含解析测试）**

```rust
use serde_json::Value;

use crate::http::ApiError;

pub const FEED_PATH: &str = "/aweme/v1/web/tab/feed/";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeedItem {
    pub id: String,
    pub desc: String,
    pub author: String,
    pub play_url: String,
    pub backup_urls: Vec<String>,
    pub duration_ms: i64,
    pub width: u32,
    pub height: u32,
}

/// "智能" 初版：在 `play_addr.url_list` 中优先取含 `aweme/v1/play` 的地址为主地址，其余为备份。
pub fn pick_play_urls(url_list: &[Value]) -> Option<(String, Vec<String>)> {
    let urls: Vec<String> = url_list
        .iter()
        .filter_map(|v| v.as_str())
        .filter(|u| u.starts_with("http://") || u.starts_with("https://"))
        .map(str::to_string)
        .collect();
    if urls.is_empty() {
        return None;
    }
    let main_idx = urls.iter().position(|u| u.contains("aweme/v1/play"));
    let (main, backups) = match main_idx {
        Some(i) => (urls[i].clone(), urls.into_iter().enumerate().filter(|(j, _)| *j != i).map(|(_, u)| u).collect()),
        None => (urls[0].clone(), urls[1..].to_vec()),
    };
    Some((main, backups))
}

pub fn parse_feed(body: &[u8]) -> Result<Vec<FeedItem>, ApiError> {
    let root: Value = serde_json::from_slice(body)?;
    let code = root.get("status_code").and_then(Value::as_i64).unwrap_or(0);
    if code != 0 {
        return Err(ApiError::StatusCode {
            path: FEED_PATH.into(),
            code,
        });
    }
    let Some(list) = root.get("aweme_list").and_then(Value::as_array) else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    for a in list {
        if a.get("is_ads").and_then(Value::as_bool).unwrap_or(false) {
            continue;
        }
        let Some(id) = a.get("aweme_id").and_then(Value::as_str) else {
            continue;
        };
        let Some(video) = a.get("video") else {
            continue;
        };
        let Some(play_addr) = video.get("play_addr") else {
            continue;
        };
        let Some(url_list) = play_addr.get("url_list").and_then(Value::as_array) else {
            continue;
        };
        let Some((play_url, backup_urls)) = pick_play_urls(url_list) else {
            continue;
        };
        let author = a
            .pointer("/author/nickname")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        out.push(FeedItem {
            id: id.to_string(),
            desc: a.get("desc").and_then(Value::as_str).unwrap_or("").to_string(),
            author,
            play_url,
            backup_urls,
            duration_ms: video.get("duration").and_then(Value::as_i64).unwrap_or(0),
            width: play_addr.get("width").and_then(Value::as_u64).unwrap_or(0) as u32,
            height: play_addr.get("height").and_then(Value::as_u64).unwrap_or(0) as u32,
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"{
      "status_code": 0,
      "aweme_list": [
        {
          "aweme_id": "7372484719365098803",
          "desc": "普通视频 😀",
          "is_ads": false,
          "author": {"nickname": "作者A"},
          "video": {
            "duration": 15000,
            "play_addr": {
              "width": 1080,
              "height": 1920,
              "url_list": [
                "https://up.example/backup-1.mp4",
                "https://v3-dy.example/aweme/v1/play/?video_id=1",
                "https://up.example/backup-2.mp4"
              ]
            }
          }
        },
        {
          "aweme_id": "999",
          "desc": "广告",
          "is_ads": true,
          "video": {"play_addr": {"url_list": ["https://v3-dy.example/aweme/v1/play/?video_id=ad"]}}
        }
      ]
    }"#;

    #[test]
    fn filters_ads_and_picks_primary_play_url() {
        let items = parse_feed(SAMPLE.as_bytes()).unwrap();
        assert_eq!(items.len(), 1);
        let it = &items[0];
        assert_eq!(it.id, "7372484719365098803");
        assert_eq!(it.author, "作者A");
        assert_eq!(it.duration_ms, 15000);
        assert_eq!(it.width, 1080);
        assert_eq!(it.height, 1920);
        assert!(it.play_url.contains("aweme/v1/play"));
        assert_eq!(
            it.backup_urls,
            vec![
                "https://up.example/backup-1.mp4".to_string(),
                "https://up.example/backup-2.mp4".to_string()
            ]
        );
    }

    #[test]
    fn falls_back_to_first_url_when_no_play_marker() {
        let urls = vec![
            Value::String("https://a.example/1.mp4".into()),
            Value::String("https://b.example/2.mp4".into()),
        ];
        let (main, backups) = pick_play_urls(&urls).unwrap();
        assert_eq!(main, "https://a.example/1.mp4");
        assert_eq!(backups, vec!["https://b.example/2.mp4".to_string()]);
    }

    #[test]
    fn rejects_nonzero_status() {
        let err = parse_feed(br#"{"status_code":8,"aweme_list":[]}"#).unwrap_err();
        assert!(matches!(err, ApiError::StatusCode { code: 8, .. }));
    }
}
```

- [ ] **Step 6: 编写探针 `crates/api/examples/feed_probe.rs`**

```rust
use std::path::PathBuf;

use mydouyin_api::client::{DouyinClient, UA};
use mydouyin_api::feed::{parse_feed, FEED_PATH};
use mydouyin_api::http::HttpProfile;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mut profile = HttpProfile::RustlsH2;
    let mut print_url = false;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--profile" => {
                i += 1;
                let name = args.get(i).map(String::as_str).unwrap_or("rustls-h2");
                profile = HttpProfile::parse(name).unwrap_or_else(|| {
                    eprintln!("unknown profile {name}; use rustls-h2|rustls-h1|native-h1");
                    std::process::exit(2);
                });
            }
            "--print-url" => print_url = true,
            _ => {}
        }
        i += 1;
    }
    let config_dir = std::env::var_os("MYDOUYIN_CONFIG_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::temp_dir().join("mydouyin-rs-dev"));
    let mut client = DouyinClient::new(profile, config_dir);
    println!("profile={}", profile.name());
    let extra = "count=10&refresh_index=1&video_type_select=1&aweme_pc_rec_raw_data=%7B%7D&globalwid=&pull_type=0";
    match client.get_raw(FEED_PATH, extra) {
        Ok(bytes) => {
            println!("http=200 bytes={}", bytes.len());
            match parse_feed(&bytes) {
                Ok(items) => {
                    println!("items={} (ads filtered)", items.len());
                    for it in items.iter().take(3) {
                        println!("  id={} author={} desc={}", it.id, it.author, it.desc.chars().take(24).collect::<String>());
                    }
                    if print_url {
                        if let Some(it) = items.first() {
                            println!("PLAY_URL={}", it.play_url);
                            for b in &it.backup_urls {
                                println!("BACKUP_URL={b}");
                            }
                        }
                    }
                    if items.is_empty() {
                        eprintln!("WARN: JSON ok but no playable items");
                        std::process::exit(1);
                    }
                }
                Err(e) => {
                    eprintln!("parse failed: {e}");
                    println!("first120={}", String::from_utf8_lossy(&bytes[..bytes.len().min(120)]));
                    std::process::exit(1);
                }
            }
        }
        Err(e) => {
            eprintln!("FAILED profile={} err={e}", profile.name());
            std::process::exit(1);
        }
    }
    let _ = UA;
}
```

- [ ] **Step 7: 运行离线测试与编译检查**

Run:
```bash
export PATH="$HOME/.cargo/bin:$PATH"
cargo test -p mydouyin-api
cargo check -p mydouyin-api --examples
```
Expected: 4 个已有签名测试 + 6 个新增测试全部 PASS；`feed_probe` 编译通过。

- [ ] **Step 8: 在真实网络下执行三档配置矩阵**

Run（逐个执行，记录输出到 `docs/spikes/http-profile.md`）：
```bash
cargo run -p mydouyin-api --example feed_probe -- --profile rustls-h2 --print-url
cargo run -p mydouyin-api --example feed_probe -- --profile rustls-h1 --print-url
cargo run -p mydouyin-api --example feed_probe -- --profile native-h1 --print-url
```
Expected: 至少一档输出 `http=200`、`items>=1`、`PLAY_URL=https://...`。把每档的完整第一行与结果（成功/状态码/body 前 120 字节）写入 `docs/spikes/http-profile.md`，并在文件末尾写明选定默认档位。

- [ ] **Step 9: 按结果决策**

- 若任一档成功：将成功档位作为 `DouyinClient::new` 默认探针参数，并在 `docs/spikes/http-profile.md` 标注 `selected=<profile>`；继续 Task 2。
- 若三档全部失败（403 空响应/非 JSON/验证头）：**不要**继续 Task 3 验收；在 `docs/spikes/http-profile.md` 记录失败证据，先把 Task 4 的隐藏签名页提前实现并增加 `pageGet` 兜底读取，再回来复测本任务。

- [ ] **Step 10: 提交**

```bash
cargo fmt --all
git add crates/api/Cargo.toml crates/api/src crates/api/examples docs/spikes/http-profile.md
git commit -m "feat(api): 打通匿名 ttwid 与推荐流读取"
```

---

## Task 2: 本地回环媒体代理（R2 前半）

**Files:**
- Modify `crates/media/Cargo.toml`（非 dev 依赖加入 `reqwest = { version = "0.13.6", default-features = false, features = ["blocking", "rustls"] }`）
- Create `crates/media/src/proxy.rs`
- Modify `crates/media/src/lib.rs`（`pub mod proxy;`）

**Interfaces:**
- Consumes: 无内部依赖；`reqwest::blocking` 访问上游。
- Produces:
  - `proxy::MediaProxy`：`start() -> Result<Self, MediaError>`、`local_url(&self, upstreams: Vec<String>, referer: &str) -> String`、`addr(&self) -> SocketAddr`
  - `proxy::ProxyRoute { upstreams: Vec<String>, referer: String }`
  - 对外路径 `http://127.0.0.1:<port>/m/<id>`
  - 上游请求头固定：`User-Agent=client::UA`（本 crate 内置同值常量）、`Referer=<route.referer>`、`Accept:*/*`，并透传客户端 `Range`；响应透传 `Content-Type`、`Content-Length`、`Content-Range`、`Accept-Ranges`，`Connection: close`。

- [ ] **Step 1: 更新 `crates/media/Cargo.toml`**

在 `[dependencies]` 下加入：
```toml
reqwest = { version = "0.13.6", default-features = false, features = ["blocking", "rustls"] }
```

- [ ] **Step 2: 编写 `crates/media/src/proxy.rs` 实现**

```rust
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use reqwest::blocking::Client;
use reqwest::header::{HeaderMap, HeaderValue, CONTENT_RANGE, RANGE};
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
        let addr = listener.local_addr().map_err(|e| MediaError::Msg(e.to_string()))?;
        let routes: Arc<Mutex<HashMap<u64, Arc<ProxyRoute>>>> = Arc::new(Mutex::new(HashMap::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let routes_bg = routes.clone();
        let stop_bg = stop.clone();
        thread::spawn(move || {
            let client = Client::builder()
                .connect_timeout(Duration::from_secs(8))
                .timeout(Duration::from_secs(30))
                .build()
                .expect("proxy reqwest client");
            while !stop_bg.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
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
    let id = match req.path.strip_prefix("/m/").and_then(|s| s.parse::<u64>().ok()) {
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
                "content-type" | "content-length" | "content-range" | "accept-ranges" | "cache-control"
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
```

- [ ] **Step 3: 在 `crates/media/src/proxy.rs` 末尾追加集成测试**

```rust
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
                let Ok((mut s, _)) = listener.accept() else { break };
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
        assert!(seen.contains("Referer: https://www.douyin.com/"));
        assert!(seen.contains("User-Agent: Mozilla/5.0"));
        assert!(seen.contains("Range: bytes=0-4"));
    }
}
```

- [ ] **Step 4: 运行测试并提交**

Run:
```bash
export PATH="$HOME/.cargo/bin:$PATH"
cargo test -p mydouyin-media
```
Expected: `injects_headers_and_falls_back_on_403 ... ok`（以及已有 0 个库测试）。

```bash
cargo fmt --all
git add crates/media/Cargo.toml crates/media/src/proxy.rs crates/media/src/lib.rs
git commit -m "feat(media): 增加本地回环媒体代理与主备上游回退"
```

---

## Task 3: MF 播放补齐 HTTP 流 + 音频 + 1080p 验收（R2 后半）

**Files:**
- Modify `crates/media/Cargo.toml`（windows features 增加 `Win32_Media_Audio`、`Win32_System_Threading` 若编译器要求）
- Modify `crates/media/src/mf.rs`：
  - 新增 `pub fn open_url(url: &str) -> Result<Self>`，现有 `open(path: &Path)` 改为把路径转字符串后调用它（两者都走 `MFCreateSourceReaderFromURL`）。
- Create `crates/media/src/audio.rs`：`PcmAudioDecoder`（MF 音频流→PCM 16bit/48kHz/2ch）与 `AudioOut`（WASAPI shared + AUTOCONVERTPCM）。
- Modify `crates/media/src/lib.rs`：`#[cfg(windows)] pub mod audio;`
- Modify `crates/media/examples/mf_egui_spike.rs`：
  - 支持 `--douyin-url <CDN URL...>`：内部启动 `MediaProxy`（Referer `https://www.douyin.com/`）并把代理地址交给解码器；
  - 默认在存在音频流时启动音频线程；`--no-audio` 关闭；
  - `--decode-only N` 同时统计音频包数量并打印 `audio: pcm bytes=...`。

**Interfaces:**
- Consumes: `MediaDecoder`（`mf.rs` 已有 `open`/`info`/`read_frame`）、`MediaProxy`（Task 2）。
- Produces:
  - `mf::MfDecoder::open_url(&str) -> Result<Self>`
  - `audio::PcmAudioDecoder::open(&str) -> Result<Self>`，`read_pcm(&mut self) -> Result<Option<Vec<u8>>>`（固定 48000Hz/2ch/16bit，每帧 4 字节，EOS 返回 `None`）
  - `audio::AudioOut::start() -> Result<Self>`，`write_pcm(&self, pcm: &[u8]) -> Result<()>`，`stop(&self)`
  - `audio::run_audio_loop(url: String, stop: Arc<AtomicBool>)`：独立线程打开解码器与 WASAPI 输出，按 `write_pcm` 背压节流写入，直到 EOS 或 stop。

- [ ] **Step 1: 扩展 `mf.rs` 支持 URL**

把 `open` 的签名改为：
```rust
impl MfDecoder {
    pub fn open(path: &Path) -> Result<Self> {
        Self::open_url(&path.to_string_lossy())
    }

    pub fn open_url(location: &str) -> Result<Self> {
        init_mf()?;
        unsafe {
            // ... 原有 D3D11 设备、DXGI manager、属性创建逻辑不变 ...
            let url = HSTRING::from(location);
            let reader = MFCreateSourceReaderFromURL(&url, &attrs)?;
            // ... 后续选流/输出类型逻辑不变 ...
        }
    }
}
```
并把原 `open` 内部从 `let url = HSTRING::from(path.as_os_str());` 起的代码整合进 `open_url`。（改完 `cargo check -p mydouyin-media` 必须无错。）

- [ ] **Step 2: 编写 `crates/media/src/audio.rs`**

```rust
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use windows::core::{Interface, HSTRING};
use windows::Win32::Foundation::RPC_E_CHANGED_MODE;
use windows::Win32::Media::Audio::{
    eConsole, eRender, IAudioClient, IAudioRenderClient, IMMDeviceEnumerator, MMDeviceEnumerator,
    AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, WAVEFORMATEX,
};
use windows::Win32::Media::MediaFoundation::{
    IMFMediaType, IMFSample, IMFSourceReader, MFAudioFormat_PCM, MFCreateMediaType,
    MFCreateSourceReaderFromURL, MFMediaType_Audio, MFStartup, MFVideoFormat_NV12, MF_MT_AUDIO_AVG_BYTES_PER_SECOND,
    MF_MT_AUDIO_BITS_PER_SAMPLE, MF_MT_AUDIO_BLOCK_ALIGNMENT, MF_MT_AUDIO_NUM_CHANNELS,
    MF_MT_AUDIO_SAMPLES_PER_SECOND, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE,
    MF_SOURCE_READERF_ENDOFSTREAM, MF_SOURCE_READER_ALL_STREAMS,
    MF_SOURCE_READER_FIRST_AUDIO_STREAM, MFSTARTUP_FULL,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CLSCTX_ALL, COINIT_MULTITHREADED,
};

use crate::mf::MediaError;

const SAMPLE_RATE: u32 = 48_000;
const CHANNELS: u16 = 2;
const BITS: u16 = 16;
const FRAME_BYTES: usize = (CHANNELS as usize) * (BITS as usize) / 8;

fn init_thread_com() {
    unsafe {
        let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
        let _ = hr; // RPC_E_CHANGED_MODE 可忽略
    }
}

pub struct PcmAudioDecoder {
    reader: IMFSourceReader,
}

impl PcmAudioDecoder {
    pub fn open(location: &str) -> Result<Self, MediaError> {
        init_thread_com();
        unsafe {
            let _ = MFStartup(0x0002_0070, MFSTARTUP_FULL);
            let url = HSTRING::from(location);
            let reader = MFCreateSourceReaderFromURL(&url, None)
                .map_err(|e| MediaError::Msg(format!("audio source reader: {e}")))?;
            reader.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)?;
            reader.SetStreamSelection(MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32, true)?;
            let mt: IMFMediaType = MFCreateMediaType()?;
            mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
            mt.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)?;
            mt.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, SAMPLE_RATE)?;
            mt.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, CHANNELS as u32)?;
            mt.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, BITS as u32)?;
            mt.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, CHANNELS as u32 * 2)?;
            mt.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, SAMPLE_RATE * CHANNELS as u32 * 2)?;
            reader
                .SetCurrentMediaType(MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32, None, &mt)
                .map_err(|e| MediaError::Msg(format!("audio output type: {e}")))?;
            Ok(Self { reader })
        }
    }

    pub fn read_pcm(&mut self) -> Result<Option<Vec<u8>>, MediaError> {
        unsafe {
            loop {
                let mut flags = 0u32;
                let mut sample: Option<IMFSample> = None;
                self.reader.ReadSample(
                    MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32,
                    0,
                    None,
                    Some(&mut flags),
                    None,
                    Some(&mut sample),
                )?;
                if flags & (MF_SOURCE_READERF_ENDOFSTREAM.0 as u32) != 0 {
                    return Ok(None);
                }
                let Some(sample) = sample else { continue };
                let buffer = sample.GetBufferByIndex(0)?;
                let mut data: *mut u8 = ptr::null_mut();
                let mut current = 0u32;
                buffer.Lock(&mut data, None, Some(&mut current))?;
                let bytes = std::slice::from_raw_parts(data, current as usize).to_vec();
                buffer.Unlock()?;
                if !bytes.is_empty() {
                    return Ok(Some(bytes));
                }
            }
        }
    }
}

pub struct AudioOut {
    client: IAudioClient,
    render: IAudioRenderClient,
    buffer_frames: u32,
}

impl AudioOut {
    pub fn start() -> Result<Self, MediaError> {
        init_thread_com();
        unsafe {
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let device = enumerator.GetDefaultAudioEndpoint(eRender, eConsole)?;
            let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
            let fmt = WAVEFORMATEX {
                wFormatTag: 1,
                nChannels: CHANNELS,
                nSamplesPerSec: SAMPLE_RATE,
                nAvgBytesPerSec: SAMPLE_RATE * CHANNELS as u32 * (BITS as u32 / 8),
                nBlockAlign: CHANNELS * (BITS / 8),
                wBitsPerSample: BITS,
                cbSize: 0,
            };
            let flags = AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
            client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 2_000_000, 0, &fmt, None)?;
            let render: IAudioRenderClient = client.GetService()?;
            let buffer_frames = client.GetBufferSize()?;
            client.Start()?;
            Ok(Self {
                client,
                render,
                buffer_frames,
            })
        }
    }

    pub fn write_pcm(&self, pcm: &[u8]) -> Result<(), MediaError> {
        unsafe {
            let mut offset = 0usize;
            while offset < pcm.len() {
                let padding = self.client.GetCurrentPadding()?;
                let space = self.buffer_frames.saturating_sub(padding);
                let want_frames = (pcm.len() - offset) / FRAME_BYTES;
                let frames = want_frames.min(space as usize) as u32;
                if frames == 0 {
                    thread::sleep(Duration::from_millis(5));
                    continue;
                }
                let nbytes = frames as usize * FRAME_BYTES;
                let dst = self.render.GetBuffer(frames)?;
                ptr::copy_nonoverlapping(pcm.as_ptr().add(offset), dst, nbytes);
                self.render.ReleaseBuffer(frames, 0)?;
                offset += nbytes;
            }
            Ok(())
        }
    }

    pub fn stop(&self) {
        unsafe {
            let _ = self.client.Stop();
        }
    }
}

pub fn run_audio_loop(url: String, stop: Arc<AtomicBool>) {
    let result = (|| -> Result<(), MediaError> {
        let mut dec = PcmAudioDecoder::open(&url)?;
        let out = AudioOut::start()?;
        println!("audio: pcm {}Hz {}ch {}bit -> WASAPI shared", SAMPLE_RATE, CHANNELS, BITS);
        while !stop.load(Ordering::Relaxed) {
            match dec.read_pcm()? {
                Some(pcm) => out.write_pcm(&pcm)?,
                None => {
                    println!("audio: EOS");
                    break;
                }
            }
        }
        out.stop();
        Ok(())
    })();
    if let Err(e) = result {
        eprintln!("audio stopped: {e}");
    }
}
```

- [ ] **Step 3: 改造 `crates/media/examples/mf_egui_spike.rs`**

1. 新增参数解析：
```rust
let mut douyin_url: Option<String> = None;
let mut no_audio = false;
// 在参数循环中：
"--douyin-url" => { i += 1; douyin_url = args.get(i).cloned(); }
"--no-audio" => { no_audio = true; }
```
2. 在 `run_decode_only` 与 `run_gui` 中，如需播放真实抖音地址，先启动代理：
```rust
let location = if let Some(upstream) = douyin_url {
    let proxy = mydouyin_media::proxy::MediaProxy::start().map_err(|e| e.to_string())?;
    let local = proxy.local_url(vec![upstream], "https://www.douyin.com/");
    // 注意：decode-only/GUI 期间 proxy 必须存活，保存在 main 作用域
    local
} else {
    video.to_string_lossy().into_owned()
};
```
`MfDecoder::open_url(&location)` 替代 `MfDecoder::open(&video)`。
3. 音频：在 `spawn_decoder` 中（或 GUI 的 `SpikeApp::new` 中）当 `!no_audio` 时：
```rust
let stop = Arc::new(AtomicBool::new(false));
let audio_stop = stop.clone();
let audio_url = location.clone();
std::thread::spawn(move || mydouyin_media::audio::run_audio_loop(audio_url, audio_stop));
```
`run_decode_only` 在 `--no-audio` 时跳过音频；默认先起音频线程并打印 `audio thread started`（若系统无默认输出设备，会打印 `audio stopped: ...` 而不影响视频验证）。
4. 调整 `main` 让 `proxy` 变量在调用期间存活（例如把 `proxy` 放入 `Option<MediaProxy>` 绑定到 `main` 末尾再 drop）。

- [ ] **Step 4: 编译与本地回顾测试**

Run:
```bash
export PATH="$HOME/.cargo/bin:$PATH"
cargo check -p mydouyin-media --examples
cargo run -p mydouyin-media --example mf_egui_spike -- "Z:/Project/GitHub/MyDouyin/cmd/drama-preview/clips/1.mp4" --decode-only 30
```
Expected: 输出 `decoder: 320x180 ... adapter="Intel(R) Iris(R) Xe Graphics"`、`hardware_surface=true`，且出现 `audio: pcm 48000Hz 2ch 16bit -> WASAPI shared`（若该样例无音轨则音频线程打印打开失败后退出，不视为失败）。

- [ ] **Step 5: 1080p 端到端验收（依赖 Task 1 的 `PLAY_URL`）**

Run:
```bash
url=$(cargo run -q -p mydouyin-api --example feed_probe -- --profile rustls-h2 --print-url | grep '^PLAY_URL=' | head -1 | cut -d= -f2-)
cargo run -p mydouyin-media --example mf_egui_spike -- --douyin-url "$url" --decode-only 120
```
Expected: `decoder: <width>x<height>`（高度 ≥1080 或宽高满足 1080p 档）、`(120 from DXGI surfaces)`、`hardware_surface=true`、`frame0 stats: non_black_frac > 0.5`；如该视频有音轨，同时打印 `audio: pcm ...` 且无 `audio stopped` 错误。将实际输出记录到 `docs/spikes/m0-report.md`（Task 6 汇总）。

- [ ] **Step 6: 带窗口与声音人工确认**

Run:
```bash
cargo run -p mydouyin-media --example mf_egui_spike -- --douyin-url "$url"
```
Expected: 窗口正常播放视频帧（egui 面板显示 `frames: shown ... / decoded ...`），扬声器能听到声音；关闭窗口后进程退出。

- [ ] **Step 7: 提交**

```bash
cargo fmt --all
git add crates/media/Cargo.toml crates/media/src crates/media/examples
git commit -m "feat(media): 支持代理 HTTP 流与 WASAPI 音频输出"
```

---

## Task 4: WebView2 登录 / Cookie / DPAPI / 隐藏签名页最小原型（R3）

**Files:**
- Create `crates/core/src/secure.rs`（DPAPI 保护/解保护、加密文件读写）
- Modify `crates/core/Cargo.toml`（`serde`、`serde_json`、`base64`、`mydouyin-web`、`windows` 0.101 特性）
- Modify `crates/core/src/lib.rs`（`#[cfg(windows)] pub mod secure;`）
- Create `crates/web/Cargo.toml` 依赖（`webview2-com 0.39.1`、`windows 0.62`、`serde`、`serde_json`、`base64`）
- Create `crates/web/src/controller.rs`（基于 `webview2-com` 官方 sample 的 Win32 窗口 + WebView2 封装）
- Create `crates/web/src/login.rs`（可见登录窗 + 登录态轮询 + Cookie 读取）
- Create `crates/web/src/sign_page.rs`（隐藏签名页：复用 MyDouyin `readSignPage` HTML 常量 + 就绪检测）
- Modify `crates/web/src/lib.rs`（导出 `pub mod controller; pub mod login; pub mod sign_page;`）
- Create `crates/core/examples/login_probe.rs`（登录→校验→DPAPI 保存→再次运行读回校验）

**Interfaces:**
- Consumes: `mydouyin-core::secure`（core 内部）；`control/webview2-com` 独立 crate。
- Produces:
  - `core::secure::protect(&[u8]) -> Result<Vec<u8>, SecureError>`、`unprotect(&[u8]) -> Result<Vec<u8>, SecureError>`、`write_private(path, plain) -> Result<(), SecureError>`、`read_private(path) -> Result<Vec<u8>, SecureError>`
  - `web::login::LoginResult { pub cookies: Vec<(String, String)>, pub sessionid: String, pub uid: String, pub nickname: String }`
  - `web::login::login_interactive(user_data_dir: &Path, timeout: Duration) -> Result<LoginResult, WebError>`
  - `web::sign_page::SignPageStatus { pub bdms_ready: bool, pub glue_ready: bool, pub raw: String }`
  - `web::sign_page::probe_sign_page(user_data_dir: &Path, timeout: Duration) -> Result<SignPageStatus, WebError>`
  - Cookie 存储约定（`cookies.json` / `accounts.json` 均在配置目录，内容为 DPAPI 密文；`accounts.json` 仅存 `uid`/`sec_uid`/`name`/`avatar` 等元数据与当前账号，不含明文 cookie）。

- [ ] **Step 1: 更新 `crates/core/Cargo.toml` 与 `crates/web/Cargo.toml`**

`crates/core/Cargo.toml`：
```toml
[dependencies]
serde = { version = "1", features = ["derive"] }
serde_json = "1"
base64 = "0.23"
mydouyin-web = { path = "../web" }

[target.'cfg(windows)'.dependencies]
windows = { version = "0.101", features = [
    "Win32_Foundation",
    "Win32_Security_Cryptography",
    "Win32_System_Memory",
] }
```

`crates/web/Cargo.toml`：
```toml
[package]
name = "mydouyin-web"
version.workspace = true
edition.workspace = true

[target.'cfg(windows)'.dependencies]
webview2-com = "0.39.1"
windows = { version = "0.62", features = [
    "Win32_Foundation",
    "Win32_Graphics_Gdi",
    "Win32_System_Com",
    "Win32_System_LibraryLoader",
    "Win32_System_Threading",
    "Win32_UI_HiDpi",
    "Win32_UI_Input_KeyboardAndMouse",
    "Win32_UI_WindowsAndMessaging",
] }
serde = { version = "1", features = ["derive"] }
serde_json = "1"
base64 = "0.23"
```
（`windows 0.62` 必须与 `webview2-com 0.39.1` 依赖的 windows 大版本一致；media/core 各自使用 0.101 不冲突。）

- [ ] **Step 2: 编写 `crates/core/src/secure.rs`（含 3 个测试）**

```rust
use std::ptr;
use std::ffi::c_void;

use windows::Win32::Foundation::{LocalFree, HLOCAL};
use windows::Win32::Security::Cryptography::{
    CryptProtectData, CryptUnprotectData, CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN,
};

#[derive(Debug)]
pub enum SecureError {
    Windows(windows::core::Error),
    Io(std::io::Error),
    BadCipher,
}

impl std::fmt::Display for SecureError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SecureError::Windows(e) => write!(f, "dpapi: {e}"),
            SecureError::Io(e) => write!(f, "io: {e}"),
            SecureError::BadCipher => write!(f, "empty cipher"),
        }
    }
}
impl std::error::Error for SecureError {}
impl From<windows::core::Error> for SecureError {
    fn from(e: windows::core::Error) -> Self { SecureError::Windows(e) }
}
impl From<std::io::Error> for SecureError {
    fn from(e: std::io::Error) -> Self { SecureError::Io(e) }
}

fn blob(data: &[u8]) -> CRYPT_INTEGER_BLOB {
    CRYPT_INTEGER_BLOB {
        cbData: data.len() as u32,
        pbData: data.as_ptr() as *mut u8,
    }
}

pub fn protect(plain: &[u8]) -> Result<Vec<u8>, SecureError> {
    unsafe {
        let input = blob(plain);
        let mut output = CRYPT_INTEGER_BLOB::default();
        CryptProtectData(
            &input,
            None,
            None,
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        )?;
        let out = std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec();
        LocalFree(Some(HLOCAL(output.pbData as *mut c_void)));
        Ok(out)
    }
}

pub fn unprotect(cipher: &[u8]) -> Result<Vec<u8>, SecureError> {
    if cipher.is_empty() {
        return Err(SecureError::BadCipher);
    }
    unsafe {
        let input = blob(cipher);
        let mut output = CRYPT_INTEGER_BLOB::default();
        CryptUnprotectData(
            &input,
            None,
            None,
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        )?;
        let out = std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec();
        LocalFree(Some(HLOCAL(output.pbData as *mut c_void)));
        Ok(out)
    }
}

pub fn write_private(path: &std::path::Path, plain: &[u8]) -> Result<(), SecureError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let cipher = protect(plain)?;
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, &cipher)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

pub fn read_private(path: &std::path::Path) -> Result<Vec<u8>, SecureError> {
    let cipher = std::fs::read(path)?;
    unprotect(&cipher)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_and_no_plaintext_on_disk() {
        let dir = std::env::temp_dir().join(format!("mydouyin-secure-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("cookies.json");
        let secret = br#"{"sessionid":"SECRET_SESSIONID_VALUE","uid":"42"}"#;
        write_private(&path, secret).unwrap();
        let raw = std::fs::read(&path).unwrap();
        assert!(!raw.windows(b"SECRET_SESSIONID_VALUE".len()).any(|w| w == b"SECRET_SESSIONID_VALUE"));
        assert_eq!(read_private(&path).unwrap(), secret);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tampered_cipher_is_rejected() {
        let mut c = protect(b"hello").unwrap();
        let last = c.len() - 1;
        c[last] ^= 0xFF;
        assert!(unprotect(&c).is_err());
    }

    #[test]
    fn empty_cipher_is_rejected() {
        assert!(matches!(unprotect(&[]), Err(SecureError::BadCipher)));
    }
}
```

- [ ] **Step 3: 编写 `crates/web/src/controller.rs`（WebView2 宿主）**

以 `webview2-com` 官方 `examples/sample.rs` 的 `WebView` 封装为蓝本，落到最小实现：
- `pub struct WebHost { ... }` 持有 `ICoreWebView2Controller` 与 `ICoreWebView2`；
- `pub fn create(parent_hwnd: HWND, user_data_dir: &Path, visible: bool) -> Result<WebHost, WebError>`：
  1. `CoInitializeEx(None, COINIT_APARTMENTTHREADED)`；
  2. `CreateCoreWebView2EnvironmentWithOptions(None, PCWSTR(user_data_dir), Some(options.into()), handler)`，用 `wait_with_pump(rx)` 等回调得到 `ICoreWebView2Environment`；
  3. `env.CreateCoreWebView2Controller(parent_hwnd, controller_handler)` 得到 `ICoreWebView2Controller`，设置 `put_IsVisible(visible)`、Bounds=RECT{0,0,w,h}；
  4. `controller.CoreWebView2()` 得到 `ICoreWebView2`。
- 辅助方法：
  - `pub fn navigate(&self, url: &str) -> Result<(), WebError>`
  - `pub fn execute_script(&self, js: &str) -> Result<String, WebError>`：调用 `ICoreWebView2::ExecuteScript`，经 `ExecuteScriptCompletedHandler` 回调拿到 JSON 字符串（WebView2 返回 JSON 字面量，如 `"\"ok\""` 或对象字符串需要二次解析）；
  - `pub fn cookies(&self) -> Result<Vec<(String, String)>, WebError>`：`webview.CookieManager()?.GetCookies("https://www.douyin.com", handler)`，遍历 `ICoreWebView2CookieList` 读取 `Name()`/`Value()`；
  - `pub fn close(&self)`：`controller.Close()`。

要点（写进代码注释即可）：`WebView2Loader.dll` 由 `webview2-com` 链接/系统运行时提供，机器已安装 WebView2 Runtime 159.x；所有 COM 调用在创建窗口的 UI 线程执行，等待结果时用 `webview2_com::wait_with_pump`。

- [ ] **Step 4: 编写 `crates/web/src/login.rs` 与 `crates/web/src/sign_page.rs`**

`login.rs` 关键实现：
```rust
const LOGIN_URL: &str = "https://www.douyin.com/user/self";
const PROFILE_JS: &str = r#"
(async () => {
  try {
    const r = await fetch("/aweme/v1/web/user/profile/self/?device_platform=webapp&aid=6383&channel=channel_pc_web", { credentials: "include" });
    const t = await r.text();
    return JSON.stringify({ http: r.status, body: t });
  } catch (e) { return JSON.stringify({ http: 0, body: String(e) }); }
})()
"#;
```
流程：
1. 在专用 UI 线程创建可见 Win32 窗口（`RegisterClassW` + `CreateWindowExW` 800x900，标题“mydouyin-rs 登录”）与 `WebHost`（`visible=true`），`navigate(LOGIN_URL)`；
2. 消息循环中使用 `SetTimer`/`PostMessage` 每 1 秒轮询：UI 线程上 `execute_script(PROFILE_JS)`，解析外层 `ExecuteScript` 结果（JSON 字符串）得到 `{http, body}`；`body` 解析 JSON，要求 `status_code == 0` 且 `user.uid` 非空（对应 FR-ACC-02：不能只看出现 sessionid）；
3. 读取 `cookies()`，要求存在非空 `sessionid`；提取 `uid`、`nickname`、`avatar_url`（`user.nickname` / `user.avatar_thumb.url_list[0]`）；返回 `LoginResult`；
4. 超时或窗口被关闭返回 `WebError::Timeout/Closed`。

`sign_page.rs`：
- 常量 `READ_SIGN_PAGE_HTML` 从参考实现 `Z:/Project/GitHub/MyDouyin/internal/app/signpage.go` 的 `readSignPage` 原文复制（含 script 列表：`runtime_bundler_34.js`、`webmssdk.es5.js`、`sdk-glue.js` 与 `_SdkGlueInit` 配置），仅作为字符串放进 `crates/web/src/sign_page.rs`；
- `probe_sign_page(user_data_dir, timeout)`：创建 0x0 隐藏窗口（`visible=false`）与 `WebHost`，`CreateCoreWebView2Controller` 后 `NavigateToString(&html)`（或对 `https://www.douyin.com/robots.txt` 等空白页 `navigate` 后 `ExecuteScript` 注入 `document.open();document.write(html);document.close()`，以保持 douyin.com 源——实现时优先用 navigate + document.write 方案）；
- 每 500ms `execute_script("JSON.stringify({bdms: typeof window.bdms, glue: typeof window._SdkGlueInit, acrawler: typeof window.byted_acrawler})")`，直到 `bdms`/`glue` 任一非 `undefined` 或超时 15 秒；返回 `SignPageStatus`。

- [ ] **Step 5: 编写 `crates/core/examples/login_probe.rs`**

行为：
```rust
// 用法：
//   login_probe --config-dir <dir>            交互登录、校验、DPAPI 保存 cookies.json + accounts.json
//   login_probe --config-dir <dir> --check    读取 DPAPI 文件，打印账号与 cookie 名（不打印值）
//   login_probe --config-dir <dir> --sign-page 运行隐藏签名页就绪探针
```
- 登录成功后：
  - `cookies` 序列化为 JSON（`[{"name":..., "value":...}]`）写入 `<dir>/cookies.json`（`secure::write_private`）；
  - `accounts.json`（JSON：`[{"uid":..., "name":..., "avatar":..., "current":true}]`）同样 `write_private`；
  - 终端只输出 `uid`、`nickname`、`cookie_names=[...]`、`sessionid_len=N`，绝不输出 cookie 值；
- `--check` 调用 `secure::read_private` 反序列化并打印 `ok uid=... cookies=...`；
- `--sign-page` 调用 `probe_sign_page` 并打印 `bdms_ready=... glue_ready=...`。

- [ ] **Step 6: 编译与单元测试**

Run:
```bash
export PATH="$HOME/.cargo/bin:$PATH"
cargo test -p mydouyin-core
cargo check -p mydouyin-web --examples
cargo check -p mydouyin-core --examples
```
Expected: `secure` 的 3 个测试 PASS；web/core 编译通过。

- [ ] **Step 7: 人工执行登录与签名页探针（需要屏幕与扫码）**

Run:
```bash
dir="$TEMP/mydouyin-m0-login"
cargo run -p mydouyin-core --example login_probe -- --config-dir "$dir"
```
Expected: 弹出抖音登录窗；手机扫码确认后终端打印 `uid=<非空> nickname=<非空> sessionid_len=<非空>` 并退出；`$dir/cookies.json` 与 `$dir/accounts.json` 存在且二进制内容不含 `sessionid` 明文（用 `grep -a sessionid` 检查应无匹配）。

Run（验证重启后读回）:
```bash
cargo run -p mydouyin-core --example login_probe -- --config-dir "$dir" --check
```
Expected: 输出 `ok uid=<同上>`，且 `sessionid_len > 0`。

Run（隐藏签名页就绪探针）:
```bash
cargo run -p mydouyin-core --example login_probe -- --config-dir "$dir" --sign-page
```
Expected: 15 秒内输出 `bdms_ready=true` 或 `glue_ready=true`（取决于网络能否拉到 bytedance 安全脚本）；将实际输出记录到 `docs/spikes/m0-report.md`。

- [ ] **Step 8: 提交**

```bash
cargo fmt --all
git add crates/core crates/web
git commit -m "feat(web): 增加 WebView2 登录、DPAPI 存储与签名页探针"
```

---

## Task 5: 更新清单 Ed25519 签名与验签（R4）

**Files:**
- Modify `crates/core/Cargo.toml`（加入 `ed25519-dalek = "3.0.0"`、`sha2 = "0.11.3"`）
- Create `crates/core/src/update.rs`
- Modify `crates/core/src/lib.rs`（`pub mod update;`）
- Create `crates/core/examples/sign_manifest.rs`

**Interfaces:**
- Consumes: 无内部依赖。
- Produces:
  - `update::UpdateManifest { version: String, notes: String, files: BTreeMap<String, UpdateFile> }`
  - `update::UpdateFile { sha256: String, urls: Vec<String> }`
  - `update::UpdateError { InvalidEnvelope, InvalidKey, BadSignature, InvalidPayload, NoPublicKey, Json }`
  - `update::sign_manifest(&UpdateManifest, &SigningKey) -> Result<Vec<u8>, UpdateError>`（输出信封 JSON：`{"payload":"<base64(compact payload json)>","signature":"<base64(64B sig)>"}`）
  - `update::verify_manifest(&[u8], public_key_b64: &str) -> Result<UpdateManifest, UpdateError>`
  - `update::verify_for_build(&[u8]) -> Result<UpdateManifest, UpdateError>`：从编译期 `option_env!("MYDOUYIN_UPDATE_PUBKEY")` 取公钥；**未设置时返回 `NoPublicKey`（开发构建不启用自动更新）**
  - `update::built_in_public_key() -> Option<&'static str>`
  - `update::sha256_hex(&[u8]) -> String`
  - `update::verify_file_sha256(path: &Path, expected_hex: &str) -> Result<(), UpdateError>`
  - `update::parse_public_key(b64: &str) -> Result<VerifyingKey, UpdateError>`
  - `update::keygen() -> (SigningKey, String)`? 便于 sign_manifest 的 keygen 子命令：用 OS 随机源；若不想引入 rand，可用 32 字节时间/计数器混合（仅开发工具；说明生产私钥由 CI 安全生成）。实现：用 `std::time` + 进程 ID 混合 32 字节作为种子生成 `SigningKey`，打印 `private_key_b64=` 与 `public_key_b64=`。

- [ ] **Step 1: 更新 `crates/core/Cargo.toml`**

```toml
ed25519-dalek = "3.0.0"
sha2 = "0.11.3"
```

- [ ] **Step 2: 编写 `crates/core/src/update.rs`**

```rust
use std::collections::BTreeMap;
use std::path::Path;

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateManifest {
    pub version: String,
    pub notes: String,
    pub files: BTreeMap<String, UpdateFile>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateFile {
    pub sha256: String,
    pub urls: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize)]
struct SignedDocument {
    payload: String,
    signature: String,
}

#[derive(Debug)]
pub enum UpdateError {
    InvalidEnvelope,
    InvalidKey,
    BadSignature,
    InvalidPayload,
    NoPublicKey,
    Json(serde_json::Error),
    Io(std::io::Error),
    HashMismatch,
}

impl std::fmt::Display for UpdateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            UpdateError::InvalidEnvelope => write!(f, "invalid signed document envelope"),
            UpdateError::InvalidKey => write!(f, "invalid ed25519 key"),
            UpdateError::BadSignature => write!(f, "manifest signature rejected"),
            UpdateError::InvalidPayload => write!(f, "invalid manifest payload"),
            UpdateError::NoPublicKey => write!(f, "no built-in update public key (dev build)"),
            UpdateError::Json(e) => write!(f, "json: {e}"),
            UpdateError::Io(e) => write!(f, "io: {e}"),
            UpdateError::HashMismatch => write!(f, "sha256 mismatch"),
        }
    }
}
impl std::error::Error for UpdateError {}
impl From<serde_json::Error> for UpdateError {
    fn from(e: serde_json::Error) -> Self { UpdateError::Json(e) }
}
impl From<std::io::Error> for UpdateError {
    fn from(e: std::io::Error) -> Self { UpdateError::Io(e) }
}

pub fn sign_manifest(manifest: &UpdateManifest, key: &SigningKey) -> Result<Vec<u8>, UpdateError> {
    let payload = serde_json::to_vec(manifest)?;
    let sig = key.sign(&payload);
    let doc = SignedDocument {
        payload: B64.encode(payload),
        signature: B64.encode(sig.to_bytes()),
    };
    Ok(serde_json::to_vec_pretty(&doc)?)
}

pub fn parse_public_key(public_key_b64: &str) -> Result<VerifyingKey, UpdateError> {
    let raw = B64.decode(public_key_b64.trim()).map_err(|_| UpdateError::InvalidKey)?;
    let bytes: [u8; 32] = raw.try_into().map_err(|_| UpdateError::InvalidKey)?;
    VerifyingKey::from_bytes(&bytes).map_err(|_| UpdateError::InvalidKey)
}

pub fn verify_manifest(raw: &[u8], public_key_b64: &str) -> Result<UpdateManifest, UpdateError> {
    let key = parse_public_key(public_key_b64)?;
    let doc: SignedDocument = serde_json::from_slice(raw).map_err(|_| UpdateError::InvalidEnvelope)?;
    let payload = B64.decode(doc.payload.as_bytes()).map_err(|_| UpdateError::InvalidEnvelope)?;
    let sig_bytes = B64.decode(doc.signature.as_bytes()).map_err(|_| UpdateError::InvalidEnvelope)?;
    let sig_arr: [u8; 64] = sig_bytes.try_into().map_err(|_| UpdateError::InvalidEnvelope)?;
    let sig = Signature::from_bytes(&sig_arr);
    key.verify(&payload, &sig).map_err(|_| UpdateError::BadSignature)?;
    serde_json::from_slice(&payload).map_err(|_| UpdateError::InvalidPayload)
}

pub fn built_in_public_key() -> Option<&'static str> {
    option_env!("MYDOUYIN_UPDATE_PUBKEY")
}

pub fn verify_for_build(raw: &[u8]) -> Result<UpdateManifest, UpdateError> {
    match built_in_public_key() {
        Some(pubkey) => verify_manifest(raw, pubkey),
        None => Err(UpdateError::NoPublicKey),
    }
}

pub fn sha256_hex(data: &[u8]) -> String {
    let digest = Sha256::digest(data);
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn verify_file_sha256(path: &Path, expected_hex: &str) -> Result<(), UpdateError> {
    let data = std::fs::read(path)?;
    if sha256_hex(&data).eq_ignore_ascii_case(expected_hex.trim()) {
        Ok(())
    } else {
        Err(UpdateError::HashMismatch)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_manifest() -> UpdateManifest {
        let mut files = BTreeMap::new();
        files.insert(
            "mydouyin-rs-0.1.0-windows-x64.zip".to_string(),
            UpdateFile {
                sha256: "a".repeat(64),
                urls: vec!["https://github.com/thinkdsh/mydouyin-rs/releases/download/v0.1.0/mydouyin-rs-0.1.0-windows-x64.zip".into()],
            },
        );
        UpdateManifest {
            version: "0.1.0".into(),
            notes: "- 首个版本\n- 无广告推荐流".into(),
            files,
        }
    }

    fn keypair() -> (SigningKey, VerifyingKey) {
        let sk = SigningKey::from_bytes(&[7u8; 32]);
        let vk = sk.verifying_key();
        (sk, vk)
    }

    #[test]
    fn sign_and_verify_roundtrip() {
        let (sk, vk) = keypair();
        let raw = sign_manifest(&sample_manifest(), &sk).unwrap();
        let pk = B64.encode(vk.to_bytes());
        let parsed = verify_manifest(&raw, &pk).unwrap();
        assert_eq!(parsed, sample_manifest());
    }

    #[test]
    fn rejects_tampered_payload() {
        let (sk, vk) = keypair();
        let raw = sign_manifest(&sample_manifest(), &sk).unwrap();
        let mut doc: serde_json::Value = serde_json::from_slice(&raw).unwrap();
        let payload = doc["payload"].as_str().unwrap().to_string();
        let mut bytes = B64.decode(&payload).unwrap();
        bytes[0] ^= 0x01;
        doc["payload"] = serde_json::Value::String(B64.encode(bytes));
        let tampered = serde_json::to_vec(&doc).unwrap();
        let pk = B64.encode(vk.to_bytes());
        assert!(matches!(verify_manifest(&tampered, &pk), Err(UpdateError::BadSignature)));
    }

    #[test]
    fn rejects_tampered_signature_and_wrong_key() {
        let (sk, vk) = keypair();
        let raw = sign_manifest(&sample_manifest(), &sk).unwrap();
        let mut doc: serde_json::Value = serde_json::from_slice(&raw).unwrap();
        let mut sig = B64.decode(doc["signature"].as_str().unwrap()).unwrap();
        sig[0] ^= 0xFF;
        doc["signature"] = serde_json::Value::String(B64.encode(sig));
        let tampered = serde_json::to_vec(&doc).unwrap();
        let pk = B64.encode(vk.to_bytes());
        assert!(matches!(verify_manifest(&tampered, &pk), Err(UpdateError::BadSignature)));

        let wrong = B64.encode(SigningKey::from_bytes(&[9u8; 32]).verifying_key().to_bytes());
        assert!(matches!(verify_manifest(&raw, &wrong), Err(UpdateError::BadSignature)));
    }

    #[test]
    fn rejects_malformed_inputs() {
        let (_, vk) = keypair();
        let pk = B64.encode(vk.to_bytes());
        assert!(matches!(verify_manifest(b"not json", &pk), Err(UpdateError::InvalidEnvelope)));
        assert!(matches!(verify_manifest(b"{}", &pk), Err(UpdateError::InvalidEnvelope)));
        assert!(matches!(verify_manifest(b"{}", "bad-key"), Err(UpdateError::InvalidKey)));
    }

    #[test]
    fn dev_build_without_pubkey_does_not_update() {
        assert!(built_in_public_key().is_none(), "dev test build has no embedded pubkey");
        assert!(matches!(verify_for_build(b"{}"), Err(UpdateError::NoPublicKey)));
    }

    #[test]
    fn sha256_matches_known_vector_and_file_check() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let dir = std::env::temp_dir().join(format!("mydouyin-update-hash-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("pkg.bin");
        std::fs::write(&p, b"abc").unwrap();
        assert!(verify_file_sha256(&p, &sha256_hex(b"abc")).is_ok());
        assert!(matches!(
            verify_file_sha256(&p, &sha256_hex(b"other")),
            Err(UpdateError::HashMismatch)
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
```

- [ ] **Step 3: 编写签名工具 `crates/core/examples/sign_manifest.rs`**

支持 3 个子命令：
- `keygen <out-private.txt>`：生成 32 字节私钥（混合系统时间纳秒、进程 ID 与计数器，写出 base64 到文件），并打印 `public_key_b64=...`；
- `sign <private-key-file> <manifest.json> <out-signed.json>`：读取私钥 base64（32 字节），序列化并签名 `UpdateManifest`（输入 manifest 文件是明文 JSON），输出已签名信封；
- `verify <public-key-b64> <signed.json>`：验签并打印 `OK version=<version> files=<n>`，失败退出码 1。

代码要点：
```rust
use mydouyin_core::update::{parse_public_key, sign_manifest, verify_manifest, UpdateManifest};
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use ed25519_dalek::SigningKey;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("keygen") => { /* 生成 32 字节种子 -> B64 -> 写文件 -> B64.encode(sk.verifying_key().to_bytes()) 打印 */ }
        Some("sign") => { /* 读 key -> 解析输入 manifest -> sign_manifest -> 写 out */ }
        Some("verify") => { /* 读 signed -> verify_manifest -> 打印 OK 或退出 1 */ }
        _ => { eprintln!("usage: keygen <out> | sign <key> <manifest.json> <out.json> | verify <pub-b64> <signed.json>"); std::process::exit(2); }
    }
}
```

- [ ] **Step 4: 运行测试与工具端到端验证**

Run:
```bash
export PATH="$HOME/.cargo/bin:$PATH"
cargo test -p mydouyin-core
```
Expected: `secure` 3 个测试 + `update` 6 个测试全部 PASS。

Run 手工端到端（临时目录）:
```bash
tmp="$TEMP/mydouyin-update-demo"; mkdir -p "$tmp"
cargo run -q -p mydouyin-core --example sign_manifest -- keygen "$tmp/dev.key" > "$tmp/keygen.txt"
cat "$tmp/keygen.txt"   # 拿到 public_key_b64=...
cat > "$tmp/manifest.json" <<'EOF'
{"version":"0.1.0","notes":"M0 test","files":{"mydouyin-rs-0.1.0-windows-x64.zip":{"sha256":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","urls":["https://example.invalid/pkg.zip"]}}}
EOF
cargo run -q -p mydouyin-core --example sign_manifest -- sign "$tmp/dev.key" "$tmp/manifest.json" "$tmp/update-windows-x64.json"
# 用 keygen 输出的公钥验证：
cargo run -q -p mydouyin-core --example sign_manifest -- verify "<public_key_b64>" "$tmp/update-windows-x64.json"
# 篡改副本：
sed 's/0.1.0/0.1.1/' "$tmp/update-windows-x64.json" > "$tmp/forged.json"
cargo run -q -p mydouyin-core --example sign_manifest -- verify "<public_key_b64>" "$tmp/forged.json"; echo "exit=$?"
```
Expected: 第一条 `verify` 打印 `OK version=0.1.0 files=1`；伪造副本打印 `verify failed: manifest signature rejected` 且 `exit=1`。（`<public_key_b64>` 用 `keygen.txt` 的实际值，步骤执行时直接替换。）

- [ ] **Step 5: 提交**

```bash
cargo fmt --all
git add crates/core/Cargo.toml crates/core/src crates/core/examples
git commit -m "feat(core): 增加 Ed25519 更新清单签名与验签"
```

---

## Task 6: 集成收口、CI 与 M0 验收报告（R5）

**Files:**
- Create `.github/workflows/ci.yml`
- Create `docs/spikes/m0-report.md`
- Modify `README.md`（“当前状态”从“项目骨架阶段”更新为 M0 已完成的描述）

**Interfaces:**
- Consumes: Task 1–5 全部产物。
- Produces: 可重复的 M0 验收记录与 Windows CI 工作流。

- [ ] **Step 1: 编写 `.github/workflows/ci.yml`**

```yaml
name: CI
on:
  push:
    branches: [main]
  pull_request:

jobs:
  windows:
    runs-on: windows-latest
    steps:
      - uses: actions/checkout@v4
      - uses: dtolnay/rust-toolchain@stable
        with:
          components: rustfmt, clippy
      - uses: Swatinem/rust-cache@v2
      - name: Format
        run: cargo fmt --all -- --check
      - name: Clippy
        run: cargo clippy --workspace --all-targets -- -D warnings
      - name: Test
        run: cargo test --workspace
      - name: Check all targets
        run: cargo check --workspace --all-targets
```

- [ ] **Step 2: 本地执行与 CI 等价的收口检查**

Run:
```bash
export PATH="$HOME/.cargo/bin:$PATH"
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo check --workspace --all-targets
```
Expected: 全部通过。若 clippy 报既有骨架 `unused dependency` 类警告属于 manifest 警告不触发 `-D warnings`；如触发则在本任务内修复并重新执行。

- [ ] **Step 3: 汇总 M0 验收报告 `docs/spikes/m0-report.md`**

报告必须逐条记录以下命令的真实输出（从 Task 1/3/4/5 的执行记录复制）：

1. **匿名推荐流**：`cargo run -p mydouyin-api --example feed_probe -- --profile <selected> --print-url` 的 `profile=`、`http=`、`items=` 行，以及 `docs/spikes/http-profile.md` 的三档对比结论。
2. **1080p 硬解播放**：`cargo run -p mydouyin-media --example mf_egui_spike -- --douyin-url "<PLAY_URL>" --decode-only 120` 的 `decoder:`、`decoded ... from DXGI surfaces`、`frame0 stats`、`audio:` 行；附窗口播放人工确认结论（能看到画面/听到声音）。若使用降级（静音），明确写出降级原因。
3. **扫码登录与 Cookie 保存**：`login_probe` 的 `uid=`、`nickname=`、`sessionid_len=`、`cookie_names=` 输出；`cookies.json` 密文不含 `sessionid` 明文的 `grep -a` 结果；`--check` 重启读回输出；`--sign-page` 的 `bdms_ready/glue_ready` 输出。
4. **伪造更新清单被拒绝**：`sign_manifest` 正常验签 `OK ...` 输出与篡改后 `manifest signature rejected`、`exit=1` 输出；`cargo test -p mydouyin-core update` 中 6 个测试的通过结果。
5. 已知遗留（如实记录）：RGB32 输出回落到 NV12、当前为 staging CPU 回读写路径（零拷贝共享纹理留到 M1）、实时播放时 CPU/内存未做正式基准、签名页仅验证脚本就绪未实现写操作、商业推广过滤与多清晰度选择尚未进入 M0。

- [ ] **Step 4: 更新 `README.md` 当前状态**

把“当前状态：需求确认与项目骨架阶段，功能尚未实现。”改为：
```markdown
- **当前状态**：M0 基础设施已验证（`a_bogus` 对拍、匿名推荐流读取、Media Foundation 硬解 1080p + WASAPI 音频、WebView2 登录与 DPAPI 存储、Ed25519 更新清单验签原型），详细证据见 `docs/spikes/m0-report.md`。
```

- [ ] **Step 5: 提交**

```bash
cargo fmt --all
git add .github/workflows/ci.yml docs/spikes/m0-report.md README.md
git commit -m "docs: 汇总 M0 验收报告并添加 Windows CI"
```

---

## Self-Review

**Spec coverage（对照 PRD §8 M0 出口标准）**
- “能匿名刷出推荐流”：Task 1（ttwid + 公共参数 + a_bogus + feed 解析 + 过滤 is_ads + 真实探针）。
- “能播放一条视频 1080p 硬解”：Task 2（回环代理 Range/Referer/备源）+ Task 3（HTTP 流、音频、1080p 真视频验收）+ 已有 `mf.rs` 与 spike 示例。
- “能扫码登录并保存 Cookie”：Task 4（WebView2 登录、profile/self 有效性确认、DPAPI 保存、重启读回、隐藏签名页原型）。
- “伪造更新清单能被拒绝”：Task 5（Ed25519 信封、篡改 payload/签名/错误公钥测试、开发构建无公钥不更新）。
- 约束覆盖：不引入 FFmpeg/Node/Electron；写操作不直连；DPAPI 加密无明文；代理仅 127.0.0.1；日志不泄露 cookie；CI 全量验证。
- 明确不在 M0 范围（转 M1/M2）：多清晰度/智能档选择（FR-PLAY-02）、商业推广过滤开关（FR-FEED-02 后半）、预取（FR-PLAY-05）、写操作签名页与闸门（FR-INT-02/03）、零拷贝 D3D11→wgpu 共享纹理。

**Placeholder scan：** 所有任务步骤均给出具体文件路径、完整代码或具体命令与预期输出；没有 “TBD/TODO/后续补充”。Task 4 的 `controller.rs` 因依赖 WebView2 COM 回调样板代码，明确指定以 `webview2-com 0.39.1` 官方 `examples/sample.rs` 的 `WebView` 封装为蓝本并列出全部接口与行为要点；Task 5 的 `sign_manifest` 明确列出三个子命令的输入输出契约。

**Type consistency：** `ApiError` 在 `http.rs` 定义并被 `device.rs`/`client.rs`/`feed.rs` 共用；`MediaError` 由 `mf.rs` 提供并被 `proxy.rs`/`audio.rs` 复用；`DouyinClient` 方法均为 `&mut self`（与 `Signer::sign(&mut self)` 一致）；`FeedItem.play_url/backup_urls` 直接被 Task 2 代理与 Task 3 探针消费；`core::secure` 与 `web::login`/`sign_page` 签名在 Task 4 内自洽；`UpdateManifest`/`UpdateFile`/`UpdateError` 在 Task 5 测试与示例中名称一致。

**已知实现风险提示（执行时留意的编译适配点）：**
- `windows 0.101` 的 API 为高层封装（如 `MFCreateSourceReaderFromURL` 直接返回 reader、`GetDesc` 写指针参数），Task 3 中音频调用需按编译器提示微调（常量类型 `.0`、`&[u8]` 参数）。
- `webview2-com 0.39.1` 依赖 `windows 0.62`，`crates/web` 必须固定 0.62，不要与 media/core 的 0.101 混用类型。
- `ed25519-dalek 3.0.0` 的 `Signature::from_bytes(&[u8;64])` 与 `Verifier` trait 若小版本有签名变化，以编译器提示为准，测试向量/行为断言不变。
