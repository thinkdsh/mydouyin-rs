use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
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
    let fp = cookie_value(cookie_header, "verifyFp")
        .or_else(|| cookie_value(cookie_header, "s_v_web_id"))
        .unwrap_or_else(|| {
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
    let ms = cookie_value(cookie_header, "msToken").unwrap_or_else(|| random_bytes(107, TOKEN_SET));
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

    /// 只读请求：直连客户端仅允许 GET，结构上禁止带 Cookie 发写请求（所有写操作必须经
    /// WebView2 签名页 `WebPage::eval_js`，参考 PRD §5.2 / FR-INT-02）。
    pub fn call(
        &mut self,
        method: &str,
        path: &str,
        extra: &str,
        body: &str,
    ) -> Result<Vec<u8>, ApiError> {
        if !method.eq_ignore_ascii_case("GET") {
            return Err(ApiError::Other(
                "直连客户端为只读：写操作必须经签名页执行".to_string(),
            ));
        }
        self.ensure_anonymous()?;
        let q = build_signed_query(extra, &self.cookies, &mut self.signer, body);
        let url = format!("https://www.douyin.com{path}?{q}");
        let mut req = self.http.get(&url);
        req = req
            .header("User-Agent", UA)
            .header("Referer", "https://www.douyin.com/");
        if !self.cookies.is_empty() {
            req = req.header("Cookie", self.cookies.clone());
        }
        let resp = req.send().map_err(ApiError::from_reqwest)?;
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
        if resp.headers().get("x-vc-bdturing-parameters").is_some() {
            return Err(ApiError::Verify { path: path.into() });
        }
        let bytes = resp.bytes().map_err(ApiError::from_reqwest)?.to_vec();
        if bytes.is_empty() {
            return Err(ApiError::Empty { path: path.into() });
        }
        Ok(bytes)
    }

    pub fn get_json(&mut self, path: &str, extra: &str) -> Result<serde_json::Value, ApiError> {
        let bytes = self.get_raw(path, extra)?;
        let v: serde_json::Value =
            serde_json::from_slice(&bytes).map_err(|_| ApiError::NotJson { path: path.into() })?;
        Ok(v)
    }

    /// 拉取单条视频详情并解析为 `FeedItem`（用于 URL 过期刷新与历史续播）。
    pub fn fetch_detail(&mut self, aweme_id: &str) -> Result<crate::feed::FeedItem, ApiError> {
        let bytes = self.get_raw(
            crate::detail::DETAIL_PATH,
            &crate::detail::detail_query(aweme_id),
        )?;
        crate::detail::parse_detail(&bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_contains_all_required_params_and_encoded_signature() {
        let mut signer =
            Signer::with_browser_info(UA, "1920|947|1920|1032|1920|1032|1920|1080|Win32");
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
        let mut signer =
            Signer::with_browser_info(UA, "1920|947|1920|1032|1920|1032|1920|1080|Win32");
        let q = build_signed_query(
            "",
            "msToken=TOK123; verifyFp=verify_fixed; sessionid=s",
            &mut signer,
            "",
        );
        assert!(q.contains("verifyFp=verify_fixed&fp=verify_fixed"));
        assert!(q.contains("&msToken=TOK123&a_bogus="));
    }

    #[test]
    fn s_v_web_id_cookie_is_used_as_verify_fp_when_verifyfp_absent() {
        let mut signer =
            Signer::with_browser_info(UA, "1920|947|1920|1032|1920|1032|1920|1080|Win32");
        let q = build_signed_query(
            "",
            "msToken=TOK; s_v_web_id=verify_from_sv_web; sessionid=s",
            &mut signer,
            "",
        );
        assert!(q.contains("verifyFp=verify_from_sv_web&fp=verify_from_sv_web"));
    }

    #[test]
    fn verifyfp_cookie_takes_precedence_over_s_v_web_id() {
        let mut signer =
            Signer::with_browser_info(UA, "1920|947|1920|1032|1920|1032|1920|1080|Win32");
        let q = build_signed_query(
            "",
            "verifyFp=verify_one; s_v_web_id=verify_two",
            &mut signer,
            "",
        );
        assert!(q.contains("verifyFp=verify_one&fp=verify_one"));
        assert!(!q.contains("verify_two"));
    }

    #[test]
    fn call_rejects_non_get_methods_without_network() {
        use crate::http::DEFAULT_PROFILE;
        let dir = std::env::temp_dir().join(format!(
            "mydouyin-client-readonly-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut client = DouyinClient::new(DEFAULT_PROFILE, &dir);
        for method in ["POST", "post", "PUT", "DELETE"] {
            let err = client.call(method, "/x", "", "a=1").unwrap_err();
            assert!(
                matches!(err, ApiError::Other(ref msg) if msg.contains("只读")),
                "unexpected error for {method}: {err:?}"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn query_escape_matches_go_style() {
        assert_eq!(query_escape("a+b/c=d e"), "a%2Bb%2Fc%3Dd%20e");
        assert_eq!(query_escape("AZaz09-_.~"), "AZaz09-_.~");
    }
}
