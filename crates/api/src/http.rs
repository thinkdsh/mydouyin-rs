use std::fmt;
use std::time::Duration;

use reqwest::blocking::Client;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HttpProfile {
    RustlsH2,
    RustlsH1,
    NativeTlsH1,
}

/// 默认 HTTP profile：rustls + HTTP/2。
pub const DEFAULT_PROFILE: HttpProfile = HttpProfile::RustlsH2;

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

impl ApiError {
    /// 将 `reqwest::Error` 转为 `ApiError::Http`，并剥离其携带的完整请求 URL。
    ///
    /// 请求 URL 的查询串包含签名 token（`msToken`、`verifyFp`/`fp`、`a_bogus`），
    /// 而 `reqwest::Error` 的 `Display`/`Debug` 默认会打印 URL；NFR 禁止在日志中
    /// 泄露 token 值，因此所有转换路径都必须先调用 `without_url()`。
    pub fn from_reqwest(e: reqwest::Error) -> Self {
        ApiError::Http(e.without_url())
    }
}

impl From<reqwest::Error> for ApiError {
    fn from(e: reqwest::Error) -> Self {
        ApiError::from_reqwest(e)
    }
}

impl From<serde_json::Error> for ApiError {
    fn from(e: serde_json::Error) -> Self {
        ApiError::Json(e)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_profile_is_rustls_h2() {
        assert_eq!(DEFAULT_PROFILE, HttpProfile::RustlsH2);
        assert_eq!(DEFAULT_PROFILE.name(), "rustls-h2");
    }

    fn error_with_sensitive_url() -> reqwest::Error {
        let client = Client::builder().no_proxy().build().expect("build client");
        // 非法 URL 在构造请求时立即返回 builder 错误，不触网、耗时确定。
        let err = client.get("not-a-valid-url").send().unwrap_err();
        // 通过公开的 `with_url` 附加带签名 token 的 URL，与 send 错误携带 URL 的形态一致。
        let url = reqwest::Url::parse(
            "https://www.douyin.com/aweme/v1/web/feed/?msToken=SENTINEL_MS_TOKEN&verifyFp=verify_SENTINEL&fp=verify_SENTINEL&a_bogus=SENTINEL_SIG",
        )
        .unwrap();
        err.with_url(url)
    }

    #[test]
    fn api_error_strips_signed_query_url() {
        let converters: [fn(reqwest::Error) -> ApiError; 2] =
            [ApiError::from, ApiError::from_reqwest];
        for convert in converters {
            let raw = error_with_sensitive_url();
            // 证明原始 reqwest 错误确实会暴露 URL（否则断言没有意义）。
            assert!(
                raw.to_string().contains("SENTINEL_MS_TOKEN"),
                "raw reqwest error should contain url: {raw}"
            );
            let api = convert(raw);
            let text = format!("{api}");
            let debug = format!("{api:?}");
            for rendered in [&text, &debug] {
                assert!(
                    !rendered.contains("SENTINEL_MS_TOKEN"),
                    "leaked msToken: {rendered}"
                );
                assert!(
                    !rendered.contains("SENTINEL_SIG"),
                    "leaked a_bogus: {rendered}"
                );
                assert!(
                    !rendered.contains("verify_SENTINEL"),
                    "leaked fp: {rendered}"
                );
                assert!(!rendered.contains("douyin.com"), "leaked url: {rendered}");
            }
        }
    }
}
