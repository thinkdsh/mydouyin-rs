//! 登录态校验：解析 `/aweme/v1/web/user/profile/self/` 响应并通过 HTTP 校验 Cookie。
//!
//! 有效登录的唯一判定（FR-ACC-02）：`status_code == 0` 且 `user.sec_uid` 非空；
//! `status_code == 8` 或 `status_code == 0` 但缺少 `user`/`sec_uid` 视为未登录；
//! 其它非零 `status_code` 或缺少 `status_code` 视为校验错误（不据此接受登录）。

use serde_json::Value;

use crate::client::DouyinClient;
use crate::http::ApiError;

pub const PROFILE_SELF_PATH: &str = "/aweme/v1/web/user/profile/self/";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelfProfile {
    pub uid: String,
    pub sec_uid: String,
    pub nickname: String,
    pub avatar: String,
}

/// 解析 profile/self 响应：`Ok(None)` 表示服务端判定未登录/无效。
pub fn parse_profile_self(body: &[u8]) -> Result<Option<SelfProfile>, ApiError> {
    let value: Value = serde_json::from_slice(body).map_err(ApiError::Json)?;
    let Some(code) = value.get("status_code").and_then(|v| v.as_i64()) else {
        return Err(ApiError::Other(
            "profile/self: missing status_code".to_string(),
        ));
    };
    if code == 8 {
        return Ok(None);
    }
    if code != 0 {
        return Err(ApiError::StatusCode {
            path: PROFILE_SELF_PATH.to_string(),
            code,
        });
    }
    let Some(user) = value.get("user").filter(|u| u.is_object()) else {
        return Ok(None);
    };
    let sec_uid = user
        .get("sec_uid")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if sec_uid.is_empty() {
        return Ok(None);
    }
    let uid = match user.get("uid") {
        Some(Value::String(s)) => s.trim().to_string(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    };
    let nickname = user
        .get("nickname")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let avatar = user
        .pointer("/avatar_thumb/url_list/0")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    Ok(Some(SelfProfile {
        uid,
        sec_uid,
        nickname,
        avatar,
    }))
}

impl DouyinClient {
    /// 用给定 Cookie 请求 profile/self 校验登录态；请求前后恢复客户端原有 Cookie。
    ///
    /// 返回 `Ok(Some)` 表示有效登录，`Ok(None)` 表示服务端判定无效；
    /// `Err(ApiError)` 表示网络/验证等不确定结果（调用方应保守处理）。
    pub fn check_login(&mut self, cookie_header: &str) -> Result<Option<SelfProfile>, ApiError> {
        let saved = self.cookie_header().to_string();
        self.set_cookies(cookie_header.to_string());
        let result = self.get_raw(PROFILE_SELF_PATH, "");
        self.set_cookies(saved);
        let body = result?;
        parse_profile_self(&body)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_profile_parses_fields() {
        let body = r#"{
            "status_code": 0,
            "user": {
                "uid": "1234567890",
                "sec_uid": "MS4wLjABAAAA",
                "nickname": "测试昵称",
                "avatar_thumb": {"url_list": ["https://p.example/a.jpg", "https://p.example/b.jpg"]}
            }
        }"#;
        let profile = parse_profile_self(body.as_bytes()).unwrap().unwrap();
        assert_eq!(profile.uid, "1234567890");
        assert_eq!(profile.sec_uid, "MS4wLjABAAAA");
        assert_eq!(profile.nickname, "测试昵称");
        assert_eq!(profile.avatar, "https://p.example/a.jpg");
    }

    #[test]
    fn numeric_uid_is_accepted_and_missing_avatar_is_empty() {
        let body = br#"{"status_code":0,"user":{"uid":42,"sec_uid":"SEC","nickname":"n"}}"#;
        let profile = parse_profile_self(body).unwrap().unwrap();
        assert_eq!(profile.uid, "42");
        assert_eq!(profile.avatar, "");
    }

    #[test]
    fn status_8_empty_user_or_missing_sec_uid_means_not_logged_in() {
        let none_cases: [&[u8]; 5] = [
            br#"{"status_code":8,"user":{}}"#,
            br#"{"status_code":8}"#,
            br#"{"status_code":0,"user":{}}"#,
            br#"{"status_code":0,"user":{"uid":"123","sec_uid":"","nickname":"n"}}"#,
            br#"{"status_code":0}"#,
        ];
        for body in none_cases {
            assert_eq!(parse_profile_self(body).unwrap(), None, "body: {body:?}");
        }
    }

    #[test]
    fn other_status_codes_are_errors() {
        let body = br#"{"status_code":5,"user":{"uid":"1","sec_uid":"SEC"}}"#;
        let err = parse_profile_self(body).unwrap_err();
        assert!(
            matches!(err, ApiError::StatusCode { ref path, code } if code == 5 && path == PROFILE_SELF_PATH)
        );
    }

    #[test]
    fn missing_status_code_and_invalid_json_are_errors() {
        let err = parse_profile_self(br#"{"user":{"uid":"1","sec_uid":"SEC"}}"#).unwrap_err();
        assert!(matches!(err, ApiError::Other(_)));
        let err = parse_profile_self(b"not json").unwrap_err();
        assert!(matches!(err, ApiError::Json(_)));
    }
}
