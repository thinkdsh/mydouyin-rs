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
        .map_err(ApiError::from_reqwest)?;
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
    Err(ApiError::Other(
        "ttwid register: no ttwid in Set-Cookie".into(),
    ))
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
