//! 视频详情接口：按 aweme_id 拉取并解析单条视频（用于 URL 过期刷新与历史续播）。

use crate::client::query_escape;
use crate::feed::{parse_aweme, FeedItem};
use crate::http::ApiError;

pub const DETAIL_PATH: &str = "/aweme/v1/web/aweme/detail/";

pub fn parse_detail(body: &[u8]) -> Result<FeedItem, ApiError> {
    let root: serde_json::Value = serde_json::from_slice(body)?;
    let code = root
        .get("status_code")
        .and_then(serde_json::Value::as_i64)
        .unwrap_or(0);
    if code != 0 {
        return Err(ApiError::StatusCode {
            path: DETAIL_PATH.into(),
            code,
        });
    }
    root.get("aweme_detail")
        .and_then(parse_aweme)
        .ok_or_else(|| ApiError::Other("detail: missing aweme_detail".into()))
}

pub fn detail_query(aweme_id: &str) -> String {
    format!("aweme_id={}", query_escape(aweme_id))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_valid_aweme_detail() {
        let body = json!({
            "status_code": 0,
            "aweme_detail": {
                "aweme_id": "7372484719365098803",
                "desc": "详情视频",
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
            }
        });
        let item = parse_detail(body.to_string().as_bytes()).unwrap();
        assert_eq!(item.id, "7372484719365098803");
        assert_eq!(item.desc, "详情视频");
        assert_eq!(item.author, "作者A");
        assert_eq!(item.duration_ms, 15000);
        assert_eq!(item.width, 1080);
        assert_eq!(item.height, 1920);
        assert!(item.play_url.contains("aweme/v1/play"));
        assert_eq!(
            item.backup_urls,
            vec![
                "https://up.example/backup-1.mp4".to_string(),
                "https://up.example/backup-2.mp4".to_string()
            ]
        );
        assert!(!item.is_live);
        assert!(!item.commerce);
    }

    #[test]
    fn detail_parses_interaction_fields_via_parse_aweme() {
        let body = json!({
            "status_code": 0,
            "aweme_detail": {
                "aweme_id": "7",
                "user_digged": 1,
                "collect_stat": 1,
                "author": {"nickname": "作者B", "uid": "42", "follow_status": 1},
                "video": {
                    "play_addr": {"url_list": ["https://v3-dy.example/aweme/v1/play/?video_id=7"]}
                }
            }
        });
        let item = parse_detail(body.to_string().as_bytes()).unwrap();
        assert!(item.liked);
        assert!(item.saved);
        assert_eq!(item.author_uid, "42");
        assert_eq!(item.follow_status, 1);
    }

    #[test]
    fn nonzero_status_code_returns_status_code_error() {
        let body = br#"{"status_code":8,"aweme_detail":{"aweme_id":"1"}}"#;
        let err = parse_detail(body).unwrap_err();
        assert!(matches!(err, ApiError::StatusCode { code: 8, .. }));
    }

    #[test]
    fn missing_aweme_detail_returns_other() {
        let err = parse_detail(br#"{"status_code":0}"#).unwrap_err();
        assert!(matches!(err, ApiError::Other(_)));

        // aweme_detail 存在但不是可解析的视频结构，同样返回 Other。
        let err =
            parse_detail(br#"{"status_code":0,"aweme_detail":{"aweme_id":"1"}}"#).unwrap_err();
        assert!(matches!(err, ApiError::Other(_)));
    }

    #[test]
    fn detail_query_escapes_aweme_id() {
        assert_eq!(detail_query("123456"), "aweme_id=123456");
        assert_eq!(detail_query("a b/c=1&d"), "aweme_id=a%20b%2Fc%3D1%26d");
    }
}
