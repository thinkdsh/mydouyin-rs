//! 评论图片上传协议：图片尺寸探测、ImageX STS 凭证解析、AWS4-HMAC-SHA256 签名与
//! apply/upload/commit 三步直传（参考 Go `internal/dy/comment_upload.go`）。
//!
//! 约束：
//! - 凭证由签名页内 fetch 获取（[`COMMENT_UPLOAD_AUTH_JS`]），`UploadAuth` 不缓存、不日志
//!   （`Debug` 手工脱敏）；
//! - 直传 ImageX 的 HTTP 请求不携带任何抖音会话 Cookie；错误信息剥离请求 URL（避免泄露
//!   query 中的签名参数）；
//! - 图片 ≤ 10MB，仅支持 png/jpeg/webp/gif。

use std::io::Read;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use reqwest::blocking::Client;
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::client::UA;
use crate::comment::CommentImage;

pub const IMAGEX_GATEWAY_DEFAULT: &str = "https://imagex.bytedanceapi.com";
pub const IMAGEX_REGION: &str = "cn-north-1";
pub const IMAGEX_SERVICE: &str = "imagex";
pub const IMAGEX_VERSION: &str = "2018-08-01";
/// 抖音网页端单张评论图片上限（10MB）。
pub const MAX_COMMENT_IMAGE_BYTES: usize = 10 * 1024 * 1024;

/// 图片为空提示。
pub const MSG_IMAGE_EMPTY: &str = "图片内容为空";
/// 图片超过 10MB 提示。
pub const MSG_IMAGE_TOO_LARGE: &str = "图片超过 10MB，抖音不支持上传";
/// 不支持的图片格式/损坏提示。
pub const MSG_IMAGE_UNSUPPORTED: &str = "不支持的图片格式或图片已损坏";
/// 获取传图凭证时账号登录失效提示（上层映射为重新登录）。
pub const MSG_UPLOAD_AUTH_NEED_LOGIN: &str = "需要重新登录";

/// 页面内获取 ImageX 临时上传凭证 JS（在已登录签名页 `eval_js` 执行）。
pub const COMMENT_UPLOAD_AUTH_JS: &str = r#"const u = "https://www.douyin.com/aweme/v1/web/comment/upload/auth/?content_type=0&device_platform=webapp&aid=6383&channel=channel_pc_web";
const r = await fetch(u, { method: "GET", credentials: "include" });
const text = await r.text();
return { http: r.status, text };"#;

/// 图片尺寸与格式探测结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageMeta {
    pub width: u32,
    pub height: u32,
    pub format: &'static str,
}

/// ImageX 临时 STS 凭证（永不缓存/打印；`Debug` 脱敏）。
#[derive(Clone, PartialEq, Eq)]
pub struct UploadAuth {
    pub access_key: String,
    pub secret_key: String,
    pub session_token: String,
    pub service_id: String,
    pub clock_offset_sec: i64,
}

impl std::fmt::Debug for UploadAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UploadAuth")
            .field("access_key", &"<redacted>")
            .field("secret_key", &"<redacted>")
            .field("session_token", &"<redacted>")
            .field("service_id", &self.service_id)
            .field("clock_offset_sec", &self.clock_offset_sec)
            .finish()
    }
}

// ---------------------------------------------------------------------------
// 图片探测
// ---------------------------------------------------------------------------

const PNG_SIG: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];

fn probe_jpeg(data: &[u8]) -> Option<(u32, u32)> {
    let mut i = 2usize;
    while i + 1 < data.len() {
        if data[i] != 0xFF {
            i += 1;
            continue;
        }
        let mut j = i + 1;
        while j < data.len() && data[j] == 0xFF {
            j += 1;
        }
        if j >= data.len() {
            return None;
        }
        let marker = data[j];
        i = j + 1;
        match marker {
            // 无长度字段的独立标记。
            0xD8 | 0x01 | 0xD0..=0xD7 => continue,
            // EOI / SOS 之后不再有尺寸信息。
            0xD9 | 0xDA => return None,
            _ => {}
        }
        if i + 2 > data.len() {
            return None;
        }
        let seg_len = u16::from_be_bytes([data[i], data[i + 1]]) as usize;
        if seg_len < 2 || i + seg_len > data.len() {
            return None;
        }
        if matches!(
            marker,
            0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF
        ) {
            if seg_len < 7 {
                return None;
            }
            let h = u16::from_be_bytes([data[i + 3], data[i + 4]]) as u32;
            let w = u16::from_be_bytes([data[i + 5], data[i + 6]]) as u32;
            return Some((w, h));
        }
        i += seg_len;
    }
    None
}

fn probe_webp(data: &[u8]) -> Option<(u32, u32)> {
    if data.len() < 20 {
        return None;
    }
    match &data[12..16] {
        b"VP8 " => {
            if data.len() < 30 || data[23] != 0x9d || data[24] != 0x01 || data[25] != 0x2a {
                return None;
            }
            let w = (u16::from_le_bytes([data[26], data[27]]) & 0x3FFF) as u32;
            let h = (u16::from_le_bytes([data[28], data[29]]) & 0x3FFF) as u32;
            Some((w, h))
        }
        b"VP8L" => {
            if data.len() < 25 || data[20] != 0x2f {
                return None;
            }
            let bits = u32::from_le_bytes([data[21], data[22], data[23], data[24]]);
            let w = (bits & 0x3FFF) + 1;
            let h = ((bits >> 14) & 0x3FFF) + 1;
            Some((w, h))
        }
        b"VP8X" => {
            if data.len() < 30 {
                return None;
            }
            let w =
                (u32::from(data[24]) | (u32::from(data[25]) << 8) | (u32::from(data[26]) << 16))
                    + 1;
            let h =
                (u32::from(data[27]) | (u32::from(data[28]) << 8) | (u32::from(data[29]) << 16))
                    + 1;
            Some((w, h))
        }
        _ => None,
    }
}

/// 探测图片格式与尺寸（支持 PNG/JPEG/GIF/WebP）；不支持或损坏返回中文错误。
pub fn probe_image(data: &[u8]) -> Result<ImageMeta, String> {
    if data.len() >= 24 && data.starts_with(&PNG_SIG) {
        let w = u32::from_be_bytes([data[16], data[17], data[18], data[19]]);
        let h = u32::from_be_bytes([data[20], data[21], data[22], data[23]]);
        if w == 0 || h == 0 {
            return Err(MSG_IMAGE_UNSUPPORTED.to_string());
        }
        return Ok(ImageMeta {
            width: w,
            height: h,
            format: "png",
        });
    }
    if data.len() >= 10 && (data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a")) {
        let w = u16::from_le_bytes([data[6], data[7]]) as u32;
        let h = u16::from_le_bytes([data[8], data[9]]) as u32;
        if w == 0 || h == 0 {
            return Err(MSG_IMAGE_UNSUPPORTED.to_string());
        }
        return Ok(ImageMeta {
            width: w,
            height: h,
            format: "gif",
        });
    }
    if data.len() >= 4 && data[0] == 0xFF && data[1] == 0xD8 {
        if let Some((w, h)) = probe_jpeg(data) {
            if w > 0 && h > 0 {
                return Ok(ImageMeta {
                    width: w,
                    height: h,
                    format: "jpeg",
                });
            }
        }
        return Err(MSG_IMAGE_UNSUPPORTED.to_string());
    }
    if data.len() >= 16 && &data[0..4] == b"RIFF" && &data[8..12] == b"WEBP" {
        if let Some((w, h)) = probe_webp(data) {
            if w > 0 && h > 0 {
                return Ok(ImageMeta {
                    width: w,
                    height: h,
                    format: "webp",
                });
            }
        }
        return Err(MSG_IMAGE_UNSUPPORTED.to_string());
    }
    Err(MSG_IMAGE_UNSUPPORTED.to_string())
}

// ---------------------------------------------------------------------------
// 上传凭证解析
// ---------------------------------------------------------------------------

fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn opt_int(v: Option<&Value>) -> Option<i64> {
    match v {
        Some(Value::Number(n)) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Some(Value::String(s)) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

fn string_or_number(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.trim().to_string(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

/// 按给定当前时间（UNIX 秒）解析上传凭证；`current_time` 与本地时间相差超过 60s
/// 时记录 `clock_offset_sec`（用于签名时间校准）。
pub fn parse_upload_auth_at(body: &[u8], now_secs: i64) -> Result<UploadAuth, String> {
    let root: Value = serde_json::from_slice(body).map_err(|e| format!("传图凭证解析失败：{e}"))?;
    let code = opt_int(root.get("status_code"));
    if code == Some(8) {
        return Err(MSG_UPLOAD_AUTH_NEED_LOGIN.to_string());
    }
    let access_key = string_or_number(root.get("access_key"));
    let secret_key = string_or_number(root.get("secret_key"));
    let session_token = string_or_number(root.get("session_token"));
    let service_id = string_or_number(root.get("service_id"));
    if code.is_some_and(|c| c != 0)
        || access_key.is_empty()
        || secret_key.is_empty()
        || session_token.is_empty()
        || service_id.is_empty()
    {
        let msg = root
            .get("status_msg")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if !msg.is_empty() {
            return Err(msg.to_string());
        }
        return Err("抖音未返回图片上传凭证".to_string());
    }
    let current_time = match root.get("current_time") {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        Some(Value::String(s)) => s.trim().parse::<f64>().unwrap_or(0.0),
        _ => 0.0,
    };
    let mut clock_offset_sec = 0i64;
    if current_time > 0.0 {
        let gap = current_time as i64 - now_secs;
        if !(-60..=60).contains(&gap) {
            clock_offset_sec = gap;
        }
    }
    Ok(UploadAuth {
        access_key,
        secret_key,
        session_token,
        service_id,
        clock_offset_sec,
    })
}

/// 解析上传凭证（使用本地当前时间计算时钟偏移）。
pub fn parse_upload_auth(body: &[u8]) -> Result<UploadAuth, String> {
    parse_upload_auth_at(body, now_unix_secs())
}

// ---------------------------------------------------------------------------
// AWS4-HMAC-SHA256 手写实现
// ---------------------------------------------------------------------------

fn sha256_hex(data: &[u8]) -> String {
    let digest = Sha256::digest(data);
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

fn hmac_sha256(key: &[u8], msg: &[u8]) -> [u8; 32] {
    const BLOCK: usize = 64;
    let mut k = [0u8; BLOCK];
    if key.len() > BLOCK {
        let digest = Sha256::digest(key);
        k[..32].copy_from_slice(&digest);
    } else {
        k[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0x36u8; BLOCK];
    let mut opad = [0x5cu8; BLOCK];
    for i in 0..BLOCK {
        ipad[i] ^= k[i];
        opad[i] ^= k[i];
    }
    let inner = Sha256::new()
        .chain_update(ipad)
        .chain_update(msg)
        .finalize();
    let outer = Sha256::new()
        .chain_update(opad)
        .chain_update(inner)
        .finalize();
    let mut out = [0u8; 32];
    out.copy_from_slice(&outer);
    out
}

/// RFC3986 百分号编码（仅保留 unreserved：ALPHA / DIGIT / `-_.~`）。
fn rfc3986_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for &b in s.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// AWS4 canonical query：键值编码后按键、值排序并 `&` 连接。
fn aws4_canonical_query(params: &[(String, String)]) -> String {
    let mut pairs: Vec<(String, String)> = params
        .iter()
        .map(|(k, v)| (rfc3986_encode(k), rfc3986_encode(v)))
        .collect();
    pairs.sort();
    pairs
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("&")
}

fn is_aws4_unsignable(name: &str) -> bool {
    matches!(
        name,
        "authorization"
            | "content-type"
            | "content-length"
            | "user-agent"
            | "presigned-expires"
            | "expect"
            | "x-amzn-trace-id"
    )
}

/// 生成 Authorization 头（参考 Go `aws4Authorization`）。
#[allow(clippy::too_many_arguments)]
fn aws4_authorization(
    method: &str,
    path: &str,
    query: &[(String, String)],
    headers: &[(String, String)],
    access_key: &str,
    secret_key: &str,
    region: &str,
    service: &str,
    amz_date: &str,
) -> String {
    let mut signed: Vec<(String, String)> = Vec::new();
    let mut body_hash = String::new();
    for (k, v) in headers {
        let lk = k.to_ascii_lowercase();
        if lk == "x-amz-content-sha256" {
            body_hash = v.clone();
        }
        if lk.starts_with("x-amz-") || !is_aws4_unsignable(&lk) {
            signed.push((lk, v.trim().to_string()));
        }
    }
    signed.sort_by(|a, b| a.0.cmp(&b.0));
    if body_hash.is_empty() {
        body_hash = sha256_hex(b"");
    }
    let mut canon_headers = String::new();
    let names: Vec<&str> = signed.iter().map(|(k, _)| k.as_str()).collect();
    for (k, v) in &signed {
        let collapsed = v.split_whitespace().collect::<Vec<_>>().join(" ");
        canon_headers.push_str(k);
        canon_headers.push(':');
        canon_headers.push_str(&collapsed);
        canon_headers.push('\n');
    }
    let signed_headers = names.join(";");
    let path = if path.is_empty() { "/" } else { path };
    let canonical_request = [
        method.to_ascii_uppercase(),
        path.to_string(),
        aws4_canonical_query(query),
        canon_headers,
        signed_headers.clone(),
        body_hash,
    ]
    .join("\n");
    let day = &amz_date[..8.min(amz_date.len())];
    let scope = format!("{day}/{region}/{service}/aws4_request");
    let to_sign = format!(
        "AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}",
        sha256_hex(canonical_request.as_bytes())
    );
    let k_date = hmac_sha256(format!("AWS4{secret_key}").as_bytes(), day.as_bytes());
    let k_region = hmac_sha256(&k_date, region.as_bytes());
    let k_service = hmac_sha256(&k_region, service.as_bytes());
    let k_signing = hmac_sha256(&k_service, b"aws4_request");
    let sig: String = hmac_sha256(&k_signing, to_sign.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    format!(
        "AWS4-HMAC-SHA256 Credential={access_key}/{scope}, SignedHeaders={signed_headers}, Signature={sig}"
    )
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m as u32, d as u32)
}

fn amz_date_from_unix(secs: i64) -> String {
    let days = secs.div_euclid(86_400);
    let sod = secs.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    let hh = sod / 3600;
    let mm = (sod % 3600) / 60;
    let ss = sod % 60;
    format!("{y:04}{m:02}{d:02}T{hh:02}{mm:02}{ss:02}Z")
}

static NONCE_COUNTER: AtomicU64 = AtomicU64::new(1);

/// 16 位十六进制 nonce（时间 + 计数器 sha256 前 8 字节；非安全用途）。
fn random_nonce() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let counter = NONCE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut h = Sha256::new();
    h.update(nanos.to_le_bytes());
    h.update(counter.to_le_bytes());
    let digest = h.finalize();
    digest[..8].iter().map(|b| format!("{b:02x}")).collect()
}

// ---------------------------------------------------------------------------
// ImageX 请求构造与响应解析
// ---------------------------------------------------------------------------

struct RawRequest {
    method: &'static str,
    url: String,
    headers: Vec<(String, String)>,
    body: Option<Vec<u8>>,
}

// 含临时上传凭证/会话密钥：不派生 Debug，避免日志/错误输出泄漏（手写脱敏实现）。
#[derive(Clone, PartialEq, Eq)]
struct UploadAddress {
    host: String,
    store_uri: String,
    auth: String,
    session_key: String,
    extra_headers: Vec<(String, String)>,
}

impl std::fmt::Debug for UploadAddress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UploadAddress")
            .field("host", &self.host)
            .field("store_uri_len", &self.store_uri.len())
            .field("auth", &"<redacted>")
            .field("session_key", &"<redacted>")
            .field(
                "extra_header_names",
                &self
                    .extra_headers
                    .iter()
                    .map(|(k, _)| k)
                    .collect::<Vec<_>>(),
            )
            .finish()
    }
}

fn set_header(headers: &mut Vec<(String, String)>, name: &str, value: String) {
    headers.retain(|(k, _)| !k.eq_ignore_ascii_case(name));
    headers.push((name.to_string(), value));
}

fn signed_upload_request(
    gateway: &str,
    service: &str,
    method: &'static str,
    query: &[(String, String)],
    body: Option<&[u8]>,
    auth: &UploadAuth,
    now_secs: i64,
) -> RawRequest {
    let amz_date = amz_date_from_unix(now_secs + auth.clock_offset_sec);
    let mut headers: Vec<(String, String)> = vec![
        ("X-Amz-Date".to_string(), amz_date.clone()),
        (
            "x-amz-security-token".to_string(),
            auth.session_token.clone(),
        ),
    ];
    if let Some(b) = body {
        headers.push(("X-Amz-Content-Sha256".to_string(), sha256_hex(b)));
    }
    let auth_header = aws4_authorization(
        method,
        "/",
        query,
        &headers,
        &auth.access_key,
        &auth.secret_key,
        IMAGEX_REGION,
        service,
        &amz_date,
    );
    headers.push(("Authorization".to_string(), auth_header));
    let url = format!(
        "{}/?{}",
        gateway.trim_end_matches('/'),
        aws4_canonical_query(query)
    );
    if body.is_some() {
        headers.push(("Content-Type".to_string(), "application/json".to_string()));
    }
    RawRequest {
        method,
        url,
        headers,
        body: body.map(|b| b.to_vec()),
    }
}

fn build_apply_image_upload_req(
    gateway: &str,
    auth: &UploadAuth,
    file_size: usize,
    nonce: &str,
    now_secs: i64,
) -> RawRequest {
    let query = vec![
        ("Action".to_string(), "ApplyImageUpload".to_string()),
        ("Version".to_string(), IMAGEX_VERSION.to_string()),
        ("ServiceId".to_string(), auth.service_id.clone()),
        ("NeedFallback".to_string(), "true".to_string()),
        ("FileSize".to_string(), file_size.to_string()),
        ("s".to_string(), nonce.to_string()),
    ];
    signed_upload_request(gateway, IMAGEX_SERVICE, "GET", &query, None, auth, now_secs)
}

fn build_commit_image_upload_req(
    gateway: &str,
    auth: &UploadAuth,
    session_key: &str,
    now_secs: i64,
) -> RawRequest {
    let query = vec![
        ("Action".to_string(), "CommitImageUpload".to_string()),
        ("Version".to_string(), IMAGEX_VERSION.to_string()),
        ("ServiceId".to_string(), auth.service_id.clone()),
    ];
    let body = serde_json::to_vec(&serde_json::json!({ "SessionKey": session_key }))
        .unwrap_or_else(|_| b"{}".to_vec());
    signed_upload_request(
        gateway,
        IMAGEX_SERVICE,
        "POST",
        &query,
        Some(&body),
        auth,
        now_secs,
    )
}

fn crc32_ieee(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

fn build_upload_image_req(
    scheme: &str,
    addr: &UploadAddress,
    data: &[u8],
    file_name: &str,
    user_id: &str,
) -> RawRequest {
    let url = format!("{scheme}://{}/upload/v1/{}", addr.host, addr.store_uri);
    let mut headers: Vec<(String, String)> = addr.extra_headers.clone();
    set_header(&mut headers, "Authorization", addr.auth.clone());
    set_header(
        &mut headers,
        "Content-CRC32",
        format!("{:08x}", crc32_ieee(data)),
    );
    set_header(&mut headers, "X-Storage-U", rfc3986_encode(user_id));
    set_header(
        &mut headers,
        "Content-Type",
        "application/octet-stream".to_string(),
    );
    set_header(
        &mut headers,
        "Content-Disposition",
        format!("attachment; filename=\"{}\"", rfc3986_encode(file_name)),
    );
    RawRequest {
        method: "POST",
        url,
        headers,
        body: Some(data.to_vec()),
    }
}

fn check_imagex_metadata_error(data: &[u8], step: &str) -> Result<(), String> {
    let Ok(root) = serde_json::from_slice::<Value>(data) else {
        return Ok(());
    };
    let Some(e) = root
        .pointer("/ResponseMetadata/Error")
        .filter(|v| v.is_object())
    else {
        return Ok(());
    };
    let mut code = e
        .get("Code")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if code.is_empty() {
        if let Some(code_n) = e.get("CodeN").and_then(Value::as_i64).filter(|c| *c != 0) {
            code = code_n.to_string();
        }
    }
    let message = e
        .get("Message")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if !message.is_empty() {
        return Err(format!("图片上传失败（{step} {code}：{message}）"));
    }
    Err(format!("图片上传失败（{step} {code}）"))
}

fn parse_apply_image_upload(data: &[u8]) -> Result<UploadAddress, String> {
    check_imagex_metadata_error(data, "申请")?;
    let root: Value =
        serde_json::from_slice(data).map_err(|_| "图片上传失败（申请返回的数据无法解析）")?;
    let addr = root.pointer("/Result/UploadAddress");
    let host = addr
        .and_then(|a| a.get("UploadHosts"))
        .and_then(Value::as_array)
        .and_then(|list| list.first())
        .and_then(Value::as_str)
        .unwrap_or("");
    let session_key = addr
        .and_then(|a| a.get("SessionKey"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let store = addr
        .and_then(|a| a.get("StoreInfos"))
        .and_then(Value::as_array)
        .and_then(|list| list.first());
    let store_uri = store
        .and_then(|s| s.get("StoreUri"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let auth = store
        .and_then(|s| s.get("Auth"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if host.is_empty() || store_uri.is_empty() || auth.is_empty() || session_key.is_empty() {
        return Err("图片上传失败（申请未返回完整上传地址）".to_string());
    }
    let mut extra_headers = Vec::new();
    if let Some(map) = addr
        .and_then(|a| a.get("UploadHeader"))
        .and_then(Value::as_object)
    {
        for (k, v) in map {
            if let Some(v) = v.as_str() {
                extra_headers.push((k.clone(), v.to_string()));
            }
        }
    }
    extra_headers.sort();
    Ok(UploadAddress {
        host: host.to_string(),
        store_uri: store_uri.to_string(),
        auth: auth.to_string(),
        session_key: session_key.to_string(),
        extra_headers,
    })
}

fn check_upload_image(data: &[u8]) -> Result<(), String> {
    let root: Value =
        serde_json::from_slice(data).map_err(|_| "图片上传失败（传图返回的数据无法解析）")?;
    let code = opt_int(root.get("code")).unwrap_or(0);
    if code != 2000 {
        let msg = root
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if !msg.is_empty() {
            return Err(format!("图片上传失败（传图 {code}：{msg}）"));
        }
        return Err(format!("图片上传失败（传图 {code}）"));
    }
    Ok(())
}

fn parse_commit_image_upload(data: &[u8], fallback: ImageMeta) -> Result<CommentImage, String> {
    check_imagex_metadata_error(data, "提交")?;
    let root: Value =
        serde_json::from_slice(data).map_err(|_| "图片上传失败（提交返回的数据无法解析）")?;
    let results = root.pointer("/Result/Results").and_then(Value::as_array);
    let Some(first) = results.and_then(|list| list.first()) else {
        return Err("图片上传失败（提交未返回图片 URI）".to_string());
    };
    let mut out = CommentImage {
        uri: first
            .get("Uri")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        width: fallback.width as i64,
        height: fallback.height as i64,
        format: fallback.format.to_string(),
    };
    if let Some(p) = root
        .pointer("/Result/PluginResult")
        .and_then(Value::as_array)
        .and_then(|list| list.first())
    {
        if let Some(uri) = p
            .get("ImageUri")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            out.uri = uri.to_string();
        }
        if let Some(w) = opt_int(p.get("ImageWidth")) {
            if w > 0 {
                out.width = w;
            }
        }
        if let Some(h) = opt_int(p.get("ImageHeight")) {
            if h > 0 {
                out.height = h;
            }
        }
        if let Some(f) = p
            .get("ImageFormat")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            out.format = f.to_string();
        }
    }
    if out.uri.is_empty() {
        return Err("图片上传失败（提交未返回图片 URI）".to_string());
    }
    Ok(out)
}

fn do_imagex_req(http: &Client, raw: &RawRequest, step: &str) -> Result<Vec<u8>, String> {
    let mut headers = raw.headers.clone();
    set_header(&mut headers, "Origin", "https://www.douyin.com".to_string());
    set_header(
        &mut headers,
        "Referer",
        "https://www.douyin.com/".to_string(),
    );
    set_header(&mut headers, "User-Agent", UA.to_string());
    let mut builder = match raw.method {
        "GET" => http.get(&raw.url),
        _ => http
            .post(&raw.url)
            .body(raw.body.clone().unwrap_or_default()),
    };
    for (k, v) in &headers {
        builder = builder.header(k, v);
    }
    let resp = builder
        .send()
        .map_err(|e| format!("图片上传失败（{step}）：{}", e.without_url()))?;
    let status = resp.status().as_u16();
    let mut resp = resp;
    let mut body = Vec::new();
    std::io::Read::take(&mut resp, (2 << 20) as u64)
        .read_to_end(&mut body)
        .map_err(|e| format!("图片上传失败（{step}）：{e}"))?;
    if !(200..300).contains(&status) {
        if step == "传图" {
            check_upload_image(&body)?;
        } else {
            check_imagex_metadata_error(&body, step)?;
        }
        return Err(format!("图片上传失败（{step} HTTP {status}）"));
    }
    Ok(body)
}

#[allow(clippy::too_many_arguments)]
fn upload_to_imagex_at(
    http: &Client,
    gateway: &str,
    auth: &UploadAuth,
    data: &[u8],
    file_name: &str,
    user_id: &str,
    meta: ImageMeta,
    now_secs: i64,
) -> Result<CommentImage, String> {
    let nonce = random_nonce();
    let apply_req = build_apply_image_upload_req(gateway, auth, data.len(), &nonce, now_secs);
    let apply_body = do_imagex_req(http, &apply_req, "申请")?;
    let addr = parse_apply_image_upload(&apply_body)?;

    let scheme = if gateway.starts_with("http://") {
        "http"
    } else {
        "https"
    };
    let up_req = build_upload_image_req(scheme, &addr, data, file_name, user_id);
    let up_body = do_imagex_req(http, &up_req, "传图")?;
    check_upload_image(&up_body)?;

    let commit_req = build_commit_image_upload_req(gateway, auth, &addr.session_key, now_secs);
    let commit_body = do_imagex_req(http, &commit_req, "提交")?;
    parse_commit_image_upload(&commit_body, meta)
}

/// 上传评论图片到 ImageX（apply → upload → commit）；不携带任何抖音 Cookie。
///
/// 调用方负责先通过签名页获取 `auth` 并用无 Cookie 的独立 HTTP client；错误信息不包含
/// 凭证或签名 URL。`file_name` 为空时使用 `comment.jpg`。
pub fn upload_comment_image(
    gateway: &str,
    http: &Client,
    auth: &UploadAuth,
    data: &[u8],
    file_name: &str,
    user_id: &str,
    meta: ImageMeta,
) -> Result<CommentImage, String> {
    if data.is_empty() {
        return Err(MSG_IMAGE_EMPTY.to_string());
    }
    if data.len() > MAX_COMMENT_IMAGE_BYTES {
        return Err(MSG_IMAGE_TOO_LARGE.to_string());
    }
    let file_name = if file_name.is_empty() {
        "comment.jpg"
    } else {
        file_name
    };
    upload_to_imagex_at(
        http,
        gateway,
        auth,
        data,
        file_name,
        user_id,
        meta,
        now_unix_secs(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::io::Write;
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::Duration;

    #[test]
    fn probe_png_gif_jpeg_webp_headers() {
        // PNG 1x2。
        let mut png = Vec::new();
        png.extend_from_slice(&PNG_SIG);
        png.extend_from_slice(&13u32.to_be_bytes());
        png.extend_from_slice(b"IHDR");
        png.extend_from_slice(&1u32.to_be_bytes());
        png.extend_from_slice(&2u32.to_be_bytes());
        assert_eq!(
            probe_image(&png),
            Ok(ImageMeta {
                width: 1,
                height: 2,
                format: "png"
            })
        );

        // GIF89a 320x240。
        let mut gif = b"GIF89a".to_vec();
        gif.extend_from_slice(&320u16.to_le_bytes());
        gif.extend_from_slice(&240u16.to_le_bytes());
        assert_eq!(
            probe_image(&gif),
            Ok(ImageMeta {
                width: 320,
                height: 240,
                format: "gif"
            })
        );
        let gif87 = b"GIF87a\x10\x00\x20\x00".to_vec();
        assert_eq!(
            probe_image(&gif87).unwrap(),
            ImageMeta {
                width: 16,
                height: 32,
                format: "gif"
            }
        );

        // JPEG：SOI + APP0(len 4) + SOF0(640x480)。
        let mut jpeg = vec![0xFF, 0xD8];
        jpeg.extend_from_slice(&[0xFF, 0xE0, 0x00, 0x04, 0x00, 0x00]);
        jpeg.extend_from_slice(&[0xFF, 0xC0, 0x00, 0x11, 0x08]);
        jpeg.extend_from_slice(&480u16.to_be_bytes());
        jpeg.extend_from_slice(&640u16.to_be_bytes());
        jpeg.extend_from_slice(&[0x03, 0x01, 0x22, 0x00, 0x02, 0x11, 0x01, 0x03, 0x11, 0x01]);
        assert_eq!(
            probe_image(&jpeg),
            Ok(ImageMeta {
                width: 640,
                height: 480,
                format: "jpeg"
            })
        );

        // WebP VP8X：800x600（宽高减 1 存 24 位 LE）。
        let mut webp = b"RIFF".to_vec();
        webp.extend_from_slice(&(4u32 + 8 + 10 + 2).to_le_bytes());
        webp.extend_from_slice(b"WEBP");
        webp.extend_from_slice(b"VP8X");
        webp.extend_from_slice(&10u32.to_le_bytes());
        webp.extend_from_slice(&[0, 0, 0, 0]);
        webp.extend_from_slice(&[0x1F, 0x03, 0x00]);
        webp.extend_from_slice(&[0x57, 0x02, 0x00]);
        assert_eq!(
            probe_image(&webp),
            Ok(ImageMeta {
                width: 800,
                height: 600,
                format: "webp"
            })
        );

        // WebP VP8L：宽高打包在 4 字节（(w-1) | (h-1)<<14）。
        let mut vp8l = b"RIFF".to_vec();
        vp8l.extend_from_slice(&0u32.to_le_bytes());
        vp8l.extend_from_slice(b"WEBP");
        vp8l.extend_from_slice(b"VP8L");
        vp8l.extend_from_slice(&0u32.to_le_bytes());
        vp8l.push(0x2f);
        let bits: u32 = (99) | (49 << 14);
        vp8l.extend_from_slice(&bits.to_le_bytes());
        assert_eq!(
            probe_image(&vp8l),
            Ok(ImageMeta {
                width: 100,
                height: 50,
                format: "webp"
            })
        );

        // WebP VP8 lossy：帧标记 3 字节 + 同步码 9d 01 2a + 14 位宽高。
        let mut vp8 = b"RIFF".to_vec();
        vp8.extend_from_slice(&0u32.to_le_bytes());
        vp8.extend_from_slice(b"WEBP");
        vp8.extend_from_slice(b"VP8 ");
        vp8.extend_from_slice(&0u32.to_le_bytes());
        vp8.extend_from_slice(&[0, 0, 0, 0x9d, 0x01, 0x2a]);
        vp8.extend_from_slice(&300u16.to_le_bytes());
        vp8.extend_from_slice(&200u16.to_le_bytes());
        assert_eq!(
            probe_image(&vp8),
            Ok(ImageMeta {
                width: 300,
                height: 200,
                format: "webp"
            })
        );
    }

    #[test]
    fn probe_rejects_unknown_truncated_and_zero_dimensions() {
        for bad in [
            Vec::new(),
            b"not an image".to_vec(),
            vec![0xFF, 0xD8],
            vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00],
            PNG_SIG[..8].to_vec(),
            b"GIF89a".to_vec(),
            b"RIFF1234WEBP".to_vec(),
            {
                let mut png = Vec::new();
                png.extend_from_slice(&PNG_SIG);
                png.extend_from_slice(&13u32.to_be_bytes());
                png.extend_from_slice(b"IHDR");
                png.extend_from_slice(&0u32.to_be_bytes());
                png.extend_from_slice(&5u32.to_be_bytes());
                png
            },
        ] {
            let err = probe_image(&bad).unwrap_err();
            assert_eq!(err, MSG_IMAGE_UNSUPPORTED);
        }
    }

    #[test]
    fn parses_upload_auth_status_clock_and_service_id_forms() {
        let body = br#"{"status_code":0,"access_key":"ak","secret_key":"sk","session_token":"tok","service_id":"svc1","current_time":1000}"#;
        let auth = parse_upload_auth_at(body, 1000).unwrap();
        assert_eq!(auth.access_key, "ak");
        assert_eq!(auth.secret_key, "sk");
        assert_eq!(auth.session_token, "tok");
        assert_eq!(auth.service_id, "svc1");
        assert_eq!(auth.clock_offset_sec, 0);
        // 相差恰为 60s 不记录偏移；61s 记录偏移。
        assert_eq!(
            parse_upload_auth_at(body, 1060).unwrap().clock_offset_sec,
            0
        );
        assert_eq!(
            parse_upload_auth_at(body, 1061).unwrap().clock_offset_sec,
            -61
        );
        assert_eq!(
            parse_upload_auth_at(body, 939).unwrap().clock_offset_sec,
            61
        );

        // service_id 为数字。
        let numeric = br#"{"status_code":0,"access_key":"ak","secret_key":"sk","session_token":"tok","service_id":123456}"#;
        assert_eq!(
            parse_upload_auth_at(numeric, 0).unwrap().service_id,
            "123456"
        );
        // 缺 status_code 但字段齐全：接受。
        let no_code =
            br#"{"access_key":"ak","secret_key":"sk","session_token":"tok","service_id":"svc"}"#;
        assert!(parse_upload_auth_at(no_code, 0).is_ok());

        // code 8 → 需要重新登录。
        let login = r#"{"status_code":8,"status_msg":"用户未登录"}"#.as_bytes();
        assert_eq!(
            parse_upload_auth_at(login, 0).unwrap_err(),
            MSG_UPLOAD_AUTH_NEED_LOGIN
        );
        // 非 0 带 status_msg。
        let refused = r#"{"status_code":5,"status_msg":"风控拦截"}"#.as_bytes();
        assert_eq!(parse_upload_auth_at(refused, 0).unwrap_err(), "风控拦截");
        // 缺字段且无 status_msg。
        let missing = br#"{"status_code":0,"access_key":"ak"}"#;
        assert_eq!(
            parse_upload_auth_at(missing, 0).unwrap_err(),
            "抖音未返回图片上传凭证"
        );
        // 非 JSON。
        assert!(parse_upload_auth_at(b"<html>", 0)
            .unwrap_err()
            .contains("传图凭证解析失败"));

        // Debug 脱敏：不打印密钥/token 明文。
        let dbg = format!("{:?}", parse_upload_auth_at(body, 1000).unwrap());
        assert!(!dbg.contains("\"sk\""));
        assert!(!dbg.contains("\"tok\""));
        assert!(!dbg.contains("\"ak\""));
        assert!(dbg.contains("<redacted>"));
        assert!(dbg.contains("svc1"));
    }

    #[test]
    fn crypto_helpers_match_known_vectors() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        // RFC 4231 Test Case 2。
        let mac = hmac_sha256(b"Jefe", b"what do ya want for nothing?");
        let hex: String = mac.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(
            hex,
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
        assert_eq!(crc32_ieee(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32_ieee(b""), 0);
        assert_eq!(
            rfc3986_encode("评论 图.jpg"),
            "%E8%AF%84%E8%AE%BA%20%E5%9B%BE.jpg"
        );
        assert_eq!(rfc3986_encode("AZaz09-_.~"), "AZaz09-_.~");
        assert_eq!(
            aws4_canonical_query(&[
                ("b".into(), "2".into()),
                ("a".into(), "1 3".into()),
                ("A".into(), "0".into()),
            ]),
            "A=0&a=1%203&b=2"
        );
        assert_eq!(amz_date_from_unix(0), "19700101T000000Z");
        assert_eq!(amz_date_from_unix(1_700_000_000), "20231114T221320Z");
        let nonce = random_nonce();
        assert_eq!(nonce.len(), 16);
        assert!(nonce.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(nonce, random_nonce());
    }

    struct Recorded {
        method: String,
        path: String,
        query: String,
        headers: HashMap<String, String>,
        body: Vec<u8>,
    }

    fn read_http_request(stream: &mut std::net::TcpStream) -> Option<Recorded> {
        stream.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
        let mut buf: Vec<u8> = Vec::new();
        let mut tmp = [0u8; 4096];
        let header_end = loop {
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos;
            }
            let n = stream.read(&mut tmp).ok()?;
            if n == 0 {
                return None;
            }
            buf.extend_from_slice(&tmp[..n]);
        };
        let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
        let mut body = buf[header_end + 4..].to_vec();
        let mut lines = head.split("\r\n");
        let first = lines.next()?;
        let mut parts = first.split_whitespace();
        let method = parts.next()?.to_string();
        let target = parts.next()?.to_string();
        let (path, query) = match target.split_once('?') {
            Some((p, q)) => (p.to_string(), q.to_string()),
            None => (target, String::new()),
        };
        let mut headers = HashMap::new();
        for line in lines {
            if let Some((k, v)) = line.split_once(':') {
                headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
            }
        }
        let content_len: usize = headers
            .get("content-length")
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        while body.len() < content_len {
            let n = stream.read(&mut tmp).ok()?;
            if n == 0 {
                break;
            }
            body.extend_from_slice(&tmp[..n]);
        }
        body.truncate(content_len);
        Some(Recorded {
            method,
            path,
            query,
            headers,
            body,
        })
    }

    fn write_json(stream: &mut std::net::TcpStream, status: u16, body: &str) {
        let resp = format!(
            "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(resp.as_bytes());
        let _ = stream.flush();
    }

    fn no_proxy_client() -> Client {
        Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(10))
            .build()
            .expect("build test client")
    }

    #[test]
    fn upload_to_imagex_end_to_end_against_local_fake_gateway() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind fake gateway");
        let addr = listener.local_addr().unwrap();
        let host = addr.to_string();
        let recorded: Arc<Mutex<Vec<Recorded>>> = Arc::new(Mutex::new(Vec::new()));
        let rec_thread = recorded.clone();
        let host_thread = host.clone();
        let server = thread::spawn(move || {
            let mut errors: Vec<String> = Vec::new();
            for conn_idx in 0..3usize {
                let (mut stream, _) = listener.accept().expect("accept");
                let req = read_http_request(&mut stream).expect("read request");
                let auth_hdr = req
                    .headers
                    .get("authorization")
                    .cloned()
                    .unwrap_or_default();
                match conn_idx {
                    0 => {
                        // apply
                        if req.method != "GET" {
                            errors.push(format!("apply method {}", req.method));
                        }
                        if req.path != "/" || !req.query.contains("Action=ApplyImageUpload") {
                            errors.push(format!("apply target {}?{}", req.path, req.query));
                        }
                        if !auth_hdr.contains("SignedHeaders=x-amz-date;x-amz-security-token,") {
                            errors.push(format!("apply signed headers wrong: {auth_hdr}"));
                        }
                        if req.headers.get("x-amz-security-token").map(String::as_str)
                            != Some("tok")
                        {
                            errors.push("missing security token".to_string());
                        }
                        if req.headers.contains_key("cookie") {
                            errors.push("apply must not send Cookie".to_string());
                        }
                        let body = serde_json::json!({
                            "Result": {
                                "UploadAddress": {
                                    "UploadHosts": [host_thread],
                                    "SessionKey": "SESSION==",
                                    "UploadHeader": {"X-Extra": "1"},
                                    "StoreInfos": [{"StoreUri": "tos-cn-i-abc/0123", "Auth": "SpaceKey/sig"}]
                                }
                            }
                        })
                        .to_string();
                        write_json(&mut stream, 200, &body);
                    }
                    1 => {
                        // upload
                        if req.method != "POST" || req.path != "/upload/v1/tos-cn-i-abc/0123" {
                            errors.push(format!("upload target {} {}", req.method, req.path));
                        }
                        if auth_hdr != "SpaceKey/sig" {
                            errors.push(format!("upload auth {auth_hdr}"));
                        }
                        if req.headers.get("content-crc32").map(String::as_str) != Some("cbf43926")
                        {
                            errors.push(format!(
                                "upload crc32 {:?}",
                                req.headers.get("content-crc32")
                            ));
                        }
                        if req.headers.get("x-storage-u").map(String::as_str) != Some("12345") {
                            errors.push("upload X-Storage-U wrong".to_string());
                        }
                        if req.headers.get("x-extra").map(String::as_str) != Some("1") {
                            errors.push("upload X-Extra wrong".to_string());
                        }
                        let want_cd = "attachment; filename=\"%E8%AF%84%E8%AE%BA%20%E5%9B%BE.jpg\"";
                        if req.headers.get("content-disposition").map(String::as_str)
                            != Some(want_cd)
                        {
                            errors.push(format!(
                                "content-disposition {:?}",
                                req.headers.get("content-disposition")
                            ));
                        }
                        if req.headers.contains_key("cookie") {
                            errors.push("upload must not send Cookie".to_string());
                        }
                        if req.body != b"123456789" {
                            errors.push(format!("upload body {:?}", req.body));
                        }
                        write_json(&mut stream, 200, r#"{"code":2000,"message":"Success"}"#);
                    }
                    _ => {
                        // commit
                        if req.method != "POST" || req.path != "/" {
                            errors.push(format!("commit target {} {}", req.method, req.path));
                        }
                        if !req.query.contains("Action=CommitImageUpload") {
                            errors.push(format!("commit query {}", req.query));
                        }
                        if !auth_hdr.contains(
                            "SignedHeaders=x-amz-content-sha256;x-amz-date;x-amz-security-token,",
                        ) {
                            errors.push(format!("commit signed headers wrong: {auth_hdr}"));
                        }
                        if req.body != br#"{"SessionKey":"SESSION=="}"# {
                            errors.push(format!("commit body {:?}", req.body));
                        }
                        let want_sha = sha256_hex(&req.body);
                        if req.headers.get("x-amz-content-sha256").map(String::as_str)
                            != Some(want_sha.as_str())
                        {
                            errors.push("commit sha256 mismatch".to_string());
                        }
                        let body = serde_json::json!({
                            "Result": {
                                "Results": [{"Uri": "tos-cn-i-abc/0123"}],
                                "PluginResult": [{
                                    "ImageUri": "tos-cn-i-abc/0123",
                                    "ImageWidth": 640,
                                    "ImageHeight": 480,
                                    "ImageFormat": "jpeg"
                                }]
                            }
                        })
                        .to_string();
                        write_json(&mut stream, 200, &body);
                    }
                }
                rec_thread.lock().unwrap().push(req);
            }
            errors
        });

        let auth = UploadAuth {
            access_key: "ak".into(),
            secret_key: "sk".into(),
            session_token: "tok".into(),
            service_id: "svc1".into(),
            clock_offset_sec: 0,
        };
        let gateway = format!("http://{host}");
        let client = no_proxy_client();
        let got = upload_comment_image(
            &gateway,
            &client,
            &auth,
            b"123456789",
            "评论 图.jpg",
            "12345",
            ImageMeta {
                width: 10,
                height: 20,
                format: "png",
            },
        )
        .expect("upload succeeds");
        assert_eq!(
            got,
            CommentImage {
                uri: "tos-cn-i-abc/0123".into(),
                width: 640,
                height: 480,
                format: "jpeg".into(),
            }
        );
        let errors = server.join().expect("fake gateway thread");
        assert!(errors.is_empty(), "fake gateway assertions: {errors:?}");
        let steps: Vec<(String, String)> = {
            let rec = recorded.lock().unwrap();
            rec.iter()
                .map(|r| (r.method.clone(), r.path.clone()))
                .collect()
        };
        assert_eq!(
            steps,
            vec![
                ("GET".to_string(), "/".to_string()),
                (
                    "POST".to_string(),
                    "/upload/v1/tos-cn-i-abc/0123".to_string()
                ),
                ("POST".to_string(), "/".to_string()),
            ]
        );
    }

    #[test]
    fn upload_errors_map_to_chinese_messages() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind fake gateway");
        let addr = listener.local_addr().unwrap();
        let host = addr.to_string();
        let server = thread::spawn(move || {
            // apply 返回错误 metadata。
            let (mut stream, _) = listener.accept().expect("accept");
            let _ = read_http_request(&mut stream);
            write_json(
                &mut stream,
                200,
                r#"{"ResponseMetadata":{"Error":{"Code":"InvalidAccessKeyId","CodeN":1001,"Message":"bad key"}}}"#,
            );
        });
        let auth = UploadAuth {
            access_key: "ak".into(),
            secret_key: "sk".into(),
            session_token: "tok".into(),
            service_id: "svc1".into(),
            clock_offset_sec: 0,
        };
        let err = upload_comment_image(
            &format!("http://{host}"),
            &no_proxy_client(),
            &auth,
            b"123456789",
            "a.jpg",
            "u1",
            ImageMeta {
                width: 1,
                height: 1,
                format: "png",
            },
        )
        .unwrap_err();
        assert_eq!(err, "图片上传失败（申请 InvalidAccessKeyId：bad key）");
        server.join().unwrap();

        // upload 返回 code != 2000。
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind fake gateway");
        let addr = listener.local_addr().unwrap();
        let host = addr.to_string();
        let host_thread = host.clone();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let _ = read_http_request(&mut stream);
            let body = serde_json::json!({
                "Result": {
                    "UploadAddress": {
                        "UploadHosts": [host_thread],
                        "SessionKey": "SK",
                        "StoreInfos": [{"StoreUri": "tos/1", "Auth": "A/s"}]
                    }
                }
            })
            .to_string();
            write_json(&mut stream, 200, &body);
            let (mut stream, _) = listener.accept().expect("accept");
            let _ = read_http_request(&mut stream);
            write_json(&mut stream, 200, r#"{"code":2001,"message":"denied"}"#);
        });
        let err = upload_comment_image(
            &format!("http://{host}"),
            &no_proxy_client(),
            &auth,
            b"123456789",
            "a.jpg",
            "u1",
            ImageMeta {
                width: 1,
                height: 1,
                format: "png",
            },
        )
        .unwrap_err();
        assert_eq!(err, "图片上传失败（传图 2001：denied）");
        server.join().unwrap();

        // 输入校验：空内容 / 超过 10MB。
        let client = no_proxy_client();
        assert_eq!(
            upload_comment_image(
                "http://127.0.0.1:1",
                &client,
                &auth,
                b"",
                "",
                "",
                ImageMeta {
                    width: 1,
                    height: 1,
                    format: "png"
                }
            )
            .unwrap_err(),
            MSG_IMAGE_EMPTY
        );
        let big = vec![0u8; MAX_COMMENT_IMAGE_BYTES + 1];
        assert_eq!(
            upload_comment_image(
                "http://127.0.0.1:1",
                &client,
                &auth,
                &big,
                "",
                "",
                ImageMeta {
                    width: 1,
                    height: 1,
                    format: "png"
                }
            )
            .unwrap_err(),
            MSG_IMAGE_TOO_LARGE
        );
    }

    #[test]
    fn parse_apply_commit_and_upload_errors_are_strict() {
        assert!(
            parse_apply_image_upload(br#"{"Result":{"UploadAddress":{}}}"#)
                .unwrap_err()
                .contains("申请未返回完整上传地址")
        );
        assert!(parse_apply_image_upload(b"not json")
            .unwrap_err()
            .contains("申请返回的数据无法解析"));
        assert!(
            check_upload_image(r#"{"code":2001,"message":"denied"}"#.as_bytes())
                .unwrap_err()
                .contains("传图 2001：denied")
        );
        assert!(check_upload_image(r#"{"code":2001}"#.as_bytes())
            .unwrap_err()
            .contains("传图 2001）"));
        assert!(check_upload_image(b"not json")
            .unwrap_err()
            .contains("传图返回的数据无法解析"));
        assert!(check_upload_image(r#"{"code":2000,"message":"Success"}"#.as_bytes()).is_ok());

        let meta = ImageMeta {
            width: 10,
            height: 20,
            format: "png",
        };
        // 缺 PluginResult 时回退 apply 的 StoreUri 与实测 meta。
        let fallback =
            parse_commit_image_upload(br#"{"Result":{"Results":[{"Uri":"tos/fallback"}]}}"#, meta)
                .unwrap();
        assert_eq!(
            fallback,
            CommentImage {
                uri: "tos/fallback".into(),
                width: 10,
                height: 20,
                format: "png".into(),
            }
        );
        // PluginResult 缺字段时保留回退值。
        let partial = parse_commit_image_upload(
            br#"{"Result":{"Results":[{"Uri":"tos/a"}],"PluginResult":[{"ImageWidth":0}]}}"#,
            meta,
        )
        .unwrap();
        assert_eq!(partial.width, 10);
        assert_eq!(partial.uri, "tos/a");
        // 无 Results 或无 URI。
        assert!(parse_commit_image_upload(br#"{"Result":{}}"#, meta)
            .unwrap_err()
            .contains("提交未返回图片 URI"));
        assert!(
            parse_commit_image_upload(br#"{"Result":{"Results":[{"Uri":""}]}}"#, meta)
                .unwrap_err()
                .contains("提交未返回图片 URI")
        );
        assert!(parse_commit_image_upload(b"not json", meta)
            .unwrap_err()
            .contains("提交返回的数据无法解析"));
        // 错误 metadata。
        assert_eq!(
            check_imagex_metadata_error(
                br#"{"ResponseMetadata":{"Error":{"CodeN":42,"Message":"oops"}}}"#,
                "提交"
            )
            .unwrap_err(),
            "图片上传失败（提交 42：oops）"
        );
        assert!(check_imagex_metadata_error(r#"{"Result":{}}"#.as_bytes(), "申请").is_ok());
        assert!(check_imagex_metadata_error(b"not json", "申请").is_ok());

        // 上传凭证 JS 含鉴权接口与 credentials。
        assert!(COMMENT_UPLOAD_AUTH_JS.contains(
            "/aweme/v1/web/comment/upload/auth/?content_type=0&device_platform=webapp&aid=6383&channel=channel_pc_web"
        ));
        assert!(COMMENT_UPLOAD_AUTH_JS.contains(r#"credentials: "include""#));
    }
}
