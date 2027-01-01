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
