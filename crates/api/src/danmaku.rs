//! 弹幕相关类型、解析与请求构造（参考 Go `internal/dy/client.go` 的 `Danmaku`
//! 与 `internal/dy/write.go` 的 `SendDanmaku`）。
//!
//! 拉取走 GET `/aweme/v1/web/danmaku/get_v2/`（按 32s 窗口）；发送走写闸门的
//! POST 表单请求 `https://www-hj.douyin.com/aweme/v1/web/danmaku/post_v2/`（写宿主；
//! query 携带参数，body 为空）。

use serde_json::Value;

use crate::client::query_escape;
use crate::http::ApiError;
use crate::web::{WriteKind, WriteRequest};

pub const DANMAKU_PATH: &str = "/aweme/v1/web/danmaku/get_v2/";
pub const DANMAKU_SEND_PATH: &str = "https://www-hj.douyin.com/aweme/v1/web/danmaku/post_v2/";
/// 发送弹幕的写请求重试次数（交互优先）。
pub const DANMAKU_SEND_TRIES: u8 = 3;

/// 一条弹幕：`at_ms` 为视频内出现时间（毫秒），`text` 为去空白后的正文。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Danmaku {
    pub at_ms: i64,
    pub text: String,
}

/// 整数容错解析：接受整数或数字字符串；缺失/非法/非整数浮点 → None。
fn opt_int_field(v: Option<&Value>) -> Option<i64> {
    match v {
        Some(Value::Number(n)) => n.as_i64(),
        Some(Value::String(s)) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

/// 解析弹幕窗口响应（`danmaku_list[].offset_time` + `text`）：
/// - `status_code != 0` → [`ApiError::StatusCode`]（缺失按 0 处理，与 Go status 零值一致）；
/// - `offset_time` 缺失/非整数或 `text` 缺失/空白 → 跳过该条；
/// - 仅保留 `from_ms <= at_ms < to_ms` 的条目（保持响应顺序，不排序）；
/// - 非 JSON → [`ApiError::Json`]。
pub fn parse_danmaku(body: &[u8], from_ms: i64, to_ms: i64) -> Result<Vec<Danmaku>, ApiError> {
    let root: Value = serde_json::from_slice(body)?;
    let code = opt_int_field(root.get("status_code")).unwrap_or(0);
    if code != 0 {
        return Err(ApiError::StatusCode {
            path: DANMAKU_PATH.to_string(),
            code,
        });
    }
    let mut out = Vec::new();
    if let Some(list) = root.get("danmaku_list").and_then(Value::as_array) {
        for item in list {
            let Some(at_ms) = opt_int_field(item.get("offset_time")) else {
                continue;
            };
            let text = item
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if text.is_empty() {
                continue;
            }
            if at_ms >= from_ms && at_ms < to_ms {
                out.push(Danmaku {
                    at_ms,
                    text: text.to_string(),
                });
            }
        }
    }
    Ok(out)
}

/// 弹幕窗口查询（参考 Go `Danmaku`）：字段顺序
/// `app_name=aweme&format=json&group_id=<id>&item_id=<id>&start_time=<from_ms>&end_time=<to_ms>&duration=<duration_ms>`。
pub fn danmaku_query(video_id: &str, duration_ms: i64, from_ms: i64, to_ms: i64) -> String {
    format!(
        "app_name=aweme&format=json&group_id={}&item_id={}&start_time={}&end_time={}&duration={}",
        query_escape(video_id),
        query_escape(video_id),
        from_ms,
        to_ms,
        duration_ms
    )
}

/// 发送弹幕请求（参考 Go `SendDanmaku`）：POST 表单，query 携带全部参数，body 为空。
///
/// query 字段顺序：`item_id`、`offset_time`、`text`、`user_id`、`enter_from`、`previous_page`；
/// 值使用 RFC3986 编码（空格 `%20`，中文/emoji 按 UTF-8 字节百分号编码）。
/// 空文本/长度上限等校验由上层（core）负责。
pub fn danmaku_send_request(video_id: &str, uid: &str, at_ms: i64, text: &str) -> WriteRequest {
    let query = format!(
        "item_id={}&offset_time={}&text={}&user_id={}&enter_from=video_detail&previous_page=video_detail",
        query_escape(video_id),
        at_ms,
        query_escape(text),
        query_escape(uid)
    );
    WriteRequest::form(
        DANMAKU_SEND_PATH,
        query,
        String::new(),
        WriteKind::Danmaku,
        DANMAKU_SEND_TRIES,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::web::{WritePriority, FORM_CONTENT_TYPE};
    use serde_json::json;

    fn assert_no_secrets(text: &str) {
        let lower = text.to_ascii_lowercase();
        for needle in [
            "cookie",
            "sessionid",
            "session",
            "token",
            "mstoken",
            "a_bogus",
        ] {
            assert!(!lower.contains(needle), "leaked {needle}: {text}");
        }
    }

    fn parse_form(body: &str) -> Vec<(String, String)> {
        fn decode(s: &str) -> String {
            let bytes = s.as_bytes();
            let mut out = Vec::new();
            let mut i = 0;
            while i < bytes.len() {
                match bytes[i] {
                    b'%' if i + 2 < bytes.len() => {
                        let hi = (bytes[i + 1] as char).to_digit(16);
                        let lo = (bytes[i + 2] as char).to_digit(16);
                        if let (Some(h), Some(l)) = (hi, lo) {
                            out.push((h * 16 + l) as u8);
                            i += 3;
                            continue;
                        }
                        out.push(b'%');
                        i += 1;
                    }
                    b => {
                        out.push(b);
                        i += 1;
                    }
                }
            }
            String::from_utf8_lossy(&out).into_owned()
        }
        body.split('&')
            .filter(|p| !p.is_empty())
            .map(|pair| {
                let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
                (k.to_string(), decode(v))
            })
            .collect()
    }

    #[test]
    fn parse_filters_window_boundaries_and_keeps_order() {
        let body = json!({
            "status_code": 0,
            "danmaku_list": [
                {"offset_time": 32000, "text": "边界尾（不含）"},
                {"offset_time": 1000, "text": " 你好 "},
                {"offset_time": 0, "text": "边界头（含）"},
                {"offset_time": 31999, "text": "窗口内尾部"},
                {"offset_time": -1, "text": "负数"}
            ]
        });
        let items = parse_danmaku(body.to_string().as_bytes(), 0, 32000).unwrap();
        // 窗口 [0, 32000)：0 含、32000 不含；保持响应顺序（乱序输入原样保留）；
        // 文本 trim 前后空白。
        assert_eq!(
            items,
            vec![
                Danmaku {
                    at_ms: 1000,
                    text: "你好".into()
                },
                Danmaku {
                    at_ms: 0,
                    text: "边界头（含）".into()
                },
                Danmaku {
                    at_ms: 31999,
                    text: "窗口内尾部".into()
                },
            ]
        );

        // 第二窗口：32000 含、64000 不含；负数/先前窗口不出现。
        let items = parse_danmaku(body.to_string().as_bytes(), 32000, 64000).unwrap();
        assert_eq!(
            items,
            vec![Danmaku {
                at_ms: 32000,
                text: "边界尾（不含）".into()
            }]
        );

        // 负数窗口过滤。
        let neg = parse_danmaku(body.to_string().as_bytes(), -10, 0).unwrap();
        assert_eq!(
            neg,
            vec![Danmaku {
                at_ms: -1,
                text: "负数".into()
            }]
        );
    }

    #[test]
    fn parse_skips_missing_or_invalid_items_and_handles_status() {
        let body = json!({
            "status_code": 0,
            "danmaku_list": [
                {"text": "缺 offset"},
                {"offset_time": "2000", "text": "字符串 offset 容错"},
                {"offset_time": 3000},
                {"offset_time": 4000, "text": "   "},
                {"offset_time": 5000, "text": 123},
                {"offset_time": 1.5, "text": "浮点非法"},
                {"offset_time": null, "text": "空 offset"},
                {"offset_time": 6000, "text": "有效"}
            ]
        });
        let items = parse_danmaku(body.to_string().as_bytes(), 0, 32000).unwrap();
        assert_eq!(
            items,
            vec![
                Danmaku {
                    at_ms: 2000,
                    text: "字符串 offset 容错".into()
                },
                Danmaku {
                    at_ms: 6000,
                    text: "有效".into()
                },
            ]
        );

        // 空列表 / 缺 danmaku_list / 缺 status_code（按 0 处理）。
        assert!(
            parse_danmaku(br#"{"status_code":0,"danmaku_list":[]}"#, 0, 32000)
                .unwrap()
                .is_empty()
        );
        assert!(parse_danmaku(br#"{"status_code":0}"#, 0, 32000)
            .unwrap()
            .is_empty());
        assert!(
            parse_danmaku(
                br#"{"danmaku_list":[{"offset_time":5,"text":"x"}]}"#,
                0,
                32000
            )
            .unwrap()
            .len()
                == 1
        );
        // 非数组 danmaku_list 跳过。
        assert!(
            parse_danmaku(br#"{"status_code":0,"danmaku_list":{}}"#, 0, 32000)
                .unwrap()
                .is_empty()
        );

        // status_code 8 → StatusCode 错误（携带拉取路径）。
        match parse_danmaku(br#"{"status_code":8,"danmaku_list":[]}"#, 0, 32000).unwrap_err() {
            ApiError::StatusCode { path, code } => {
                assert_eq!(path, DANMAKU_PATH);
                assert_eq!(code, 8);
            }
            other => panic!("expected StatusCode(8), got {other:?}"),
        }
        // 非 JSON → Json 错误。
        assert!(matches!(
            parse_danmaku(b"<html>challenge</html>", 0, 32000),
            Err(ApiError::Json(_))
        ));
    }

    #[test]
    fn query_builder_matches_go_field_order_and_escapes() {
        assert_eq!(
            danmaku_query("7372484719365098803", 64000, 0, 32000),
            "app_name=aweme&format=json&group_id=7372484719365098803&item_id=7372484719365098803&start_time=0&end_time=32000&duration=64000"
        );
        assert_eq!(
            danmaku_query("v 1&x=2", 30000, 32000, 64000),
            "app_name=aweme&format=json&group_id=v%201%26x%3D2&item_id=v%201%26x%3D2&start_time=32000&end_time=64000&duration=30000"
        );
        assert_no_secrets(&danmaku_query("video1", 60000, 0, 32000));
    }

    #[test]
    fn send_request_is_form_post_with_query_params_and_empty_body() {
        let req = danmaku_send_request("video1", "123456", 4500, "前方高能");
        assert_eq!(req.endpoint, DANMAKU_SEND_PATH);
        assert_eq!(
            req.endpoint,
            "https://www-hj.douyin.com/aweme/v1/web/danmaku/post_v2/"
        );
        assert_eq!(
            req.query,
            "item_id=video1&offset_time=4500&text=%E5%89%8D%E6%96%B9%E9%AB%98%E8%83%BD&user_id=123456&enter_from=video_detail&previous_page=video_detail"
        );
        assert_eq!(req.body, "");
        assert_eq!(req.content_type, FORM_CONTENT_TYPE);
        assert_eq!(req.kind, WriteKind::Danmaku);
        assert_eq!(req.tries, 3);
        assert_eq!(req.priority, WritePriority::Interactive);
        assert_no_secrets(&req.query);

        // 中文 + emoji + 特殊字符：逐字段解码还原原文，字段顺序固定。
        let text = "哈哈哈😀 & a=b 你好";
        let req = danmaku_send_request("v&1=2", "u/3", 999, text);
        let pairs = parse_form(&req.query);
        assert_eq!(
            pairs.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(),
            vec![
                "item_id",
                "offset_time",
                "text",
                "user_id",
                "enter_from",
                "previous_page"
            ]
        );
        let map: std::collections::HashMap<_, _> = pairs.into_iter().collect();
        assert_eq!(map["item_id"], "v&1=2");
        assert_eq!(map["offset_time"], "999");
        assert_eq!(map["text"], text);
        assert_eq!(map["user_id"], "u/3");
        assert_eq!(map["enter_from"], "video_detail");
        assert_eq!(map["previous_page"], "video_detail");
        // 原始 query 不包含未转义的文本/特殊字符。
        assert!(!req.query.contains("前方高能"));
        assert!(req.query.contains(
            "text=%E5%93%88%E5%93%88%E5%93%88%F0%9F%98%80%20%26%20a%3Db%20%E4%BD%A0%E5%A5%BD"
        ));
        // 空格编码为 %20（RFC3986），不是 '+'。
        assert!(!req.query.contains('+'));
        assert_eq!(req.body, "");
        assert_eq!(req.kind, WriteKind::Danmaku);
        assert_eq!(req.tries, 3);
    }

    #[test]
    fn empty_text_and_zero_offset_are_encoded_by_upper_layer_validation() {
        // 纯请求构造不校验空文本（由 core 校验）；空文本编码为空值占位。
        let req = danmaku_send_request("v1", "u1", 0, "");
        assert!(req
            .query
            .starts_with("item_id=v1&offset_time=0&text=&user_id=u1&enter_from=video_detail&previous_page=video_detail"));
        assert_eq!(req.body, "");
    }
}
