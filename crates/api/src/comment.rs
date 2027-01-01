//! 评论相关类型、解析与查询构造（参考 Go `internal/dy/client.go` 的评论/回复/表情解析）。
//!
//! Task 4 先提供 `PublishMention` 供 `core::verify::CommentDraft` 引用；Task 6 在同一模块
//! 扩展评论/回复/表情解析、查询构造；Task 7 再扩展发布 JS 与上传类型。

use std::collections::HashSet;

use serde_json::Value;

use crate::client::query_escape;
use crate::http::ApiError;

pub const COMMENTS_PATH: &str = "/aweme/v1/web/comment/list/";
pub const REPLIES_PATH: &str = "/aweme/v1/web/comment/list/reply/";
pub const EMOJI_PATH: &str = "/aweme/v1/web/emoji/list";
pub const COMMENT_PAGE_SIZE: i64 = 20;

/// 评论发布时 @ 的用户。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishMention {
    pub user_id: String,
    pub sec_uid: String,
    pub nickname: String,
}

/// 评论携带的图片：`thumb` 用于列表缩略图，`origin` 用于查看原图。
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
pub struct CommentPic {
    pub thumb: String,
    pub origin: String,
}

/// 评论或回复（实际解析由 [`parse_comments`] / [`parse_replies`] 手工从 JSON 构造；
/// 带 serde 仅便于 core/UI 事件克隆与后续扩展）。
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
pub struct Comment {
    pub id: String,
    pub text: String,
    pub author: String,
    pub author_sec_uid: String,
    pub avatar: String,
    pub reply_to: String,
    pub reply_to_sec_uid: String,
    pub reply_to_reply_id: String,
    pub likes: i64,
    pub replies: i64,
    pub created_at: i64,
    pub liked: bool,
    pub pics: Vec<CommentPic>,
}

/// 一页评论/回复及分页游标。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommentPage {
    pub comments: Vec<Comment>,
    pub cursor: i64,
    pub has_more: bool,
}

/// 抖音行内文本表情（正文写作 `[微笑]`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Emoji {
    pub name: String,
    pub url: String,
}

fn first_url(addr: Option<&Value>) -> String {
    addr.and_then(|a| a.get("url_list"))
        .and_then(Value::as_array)
        .and_then(|list| {
            list.iter()
                .filter_map(Value::as_str)
                .find(|u| !u.trim().is_empty())
        })
        .unwrap_or("")
        .to_string()
}

fn first_non_empty<'a>(values: &[&'a str]) -> &'a str {
    values.iter().copied().find(|v| !v.is_empty()).unwrap_or("")
}

/// 字符串或数字统一转字符串（缺失/其它类型 → 空串）。
fn string_or_number(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.trim().to_string(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

/// 整数容错解析：数字或数字字符串；缺失/非法 → 0。
fn int_field(v: Option<&Value>) -> i64 {
    match v {
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f as i64))
            .unwrap_or(0),
        Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(0),
        _ => 0,
    }
}

/// 布尔/数字/字符串容错解析（has_more 既可能是数字 0/1 也可能是 bool）。
fn bool_field(v: Option<&Value>) -> bool {
    match v {
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().map(|f| f != 0.0).unwrap_or(false),
        Some(Value::String(s)) => {
            let t = s.trim();
            t == "1" || t.eq_ignore_ascii_case("true")
        }
        _ => false,
    }
}

fn parse_pics(c: &Value) -> Vec<CommentPic> {
    let Some(list) = c.get("image_list").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in list {
        let medium = first_url(item.get("medium_url"));
        let thumb_url = first_url(item.get("thumb_url"));
        let origin_url = first_url(item.get("origin_url"));
        let thumb = first_non_empty(&[&medium, &thumb_url, &origin_url]);
        let origin = first_non_empty(&[&origin_url, thumb]);
        if !thumb.is_empty() {
            out.push(CommentPic {
                thumb: thumb.to_string(),
                origin: origin.to_string(),
            });
        }
    }
    out
}

fn parse_comment(c: &Value) -> Comment {
    let raw_reply_to_reply = string_or_number(c.get("reply_to_reply_id"));
    let reply_to_reply_id = if raw_reply_to_reply == "0" {
        String::new()
    } else {
        raw_reply_to_reply
    };
    Comment {
        id: string_or_number(c.get("cid")),
        text: c
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        author: c
            .pointer("/user/nickname")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        author_sec_uid: c
            .pointer("/user/sec_uid")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        avatar: first_url(c.pointer("/user/avatar_thumb")),
        reply_to: c
            .get("reply_to_username")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        reply_to_sec_uid: c
            .get("reply_to_user_sec_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        reply_to_reply_id,
        likes: int_field(c.get("digg_count")),
        replies: int_field(c.get("reply_comment_total")),
        created_at: int_field(c.get("create_time")),
        liked: bool_field(c.get("user_digged")),
        pics: parse_pics(c),
    }
}

fn parse_page(body: &[u8], path: &str) -> Result<CommentPage, ApiError> {
    let root: Value = serde_json::from_slice(body)?;
    let code = int_field(root.get("status_code"));
    if code != 0 {
        return Err(ApiError::StatusCode {
            path: path.to_string(),
            code,
        });
    }
    let comments = root
        .get("comments")
        .and_then(Value::as_array)
        .map(|list| list.iter().map(parse_comment).collect())
        .unwrap_or_default();
    Ok(CommentPage {
        comments,
        cursor: int_field(root.get("cursor")),
        has_more: bool_field(root.get("has_more")),
    })
}

/// 解析评论列表页（`/aweme/v1/web/comment/list/`）。
pub fn parse_comments(body: &[u8]) -> Result<CommentPage, ApiError> {
    parse_page(body, COMMENTS_PATH)
}

/// 解析楼中楼回复列表页（`/aweme/v1/web/comment/list/reply/`，同样返回 `comments` 数组）。
pub fn parse_replies(body: &[u8]) -> Result<CommentPage, ApiError> {
    parse_page(body, REPLIES_PATH)
}

/// 解析表情列表：`emoji_list[].display_name` + `emoji_url.url_list[0]`，去重保序，
/// 空名/空 URL 跳过。
pub fn parse_emojis(body: &[u8]) -> Result<Vec<Emoji>, ApiError> {
    let root: Value = serde_json::from_slice(body)?;
    let code = int_field(root.get("status_code"));
    if code != 0 {
        return Err(ApiError::StatusCode {
            path: EMOJI_PATH.to_string(),
            code,
        });
    }
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    if let Some(list) = root.get("emoji_list").and_then(Value::as_array) {
        for e in list {
            let name = e
                .get("display_name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let url = first_url(e.get("emoji_url"));
            if name.is_empty() || url.is_empty() || !seen.insert(name.clone()) {
                continue;
            }
            out.push(Emoji { name, url });
        }
    }
    Ok(out)
}

/// 评论列表 query（参考 Go `CommentsAt`）：`aweme_id`/`cursor`/`count=20`/`item_type=0`/
/// `insert_ids`/`whale_cut_token=`/`cut_version=1`/`rcFT=`。
pub fn comments_query(video_id: &str, cursor: i64, insert_id: &str) -> String {
    format!(
        "aweme_id={}&cursor={}&count=20&item_type=0&insert_ids={}&whale_cut_token=&cut_version=1&rcFT=",
        query_escape(video_id),
        cursor,
        query_escape(insert_id)
    )
}

/// 回复列表 query（参考 Go `RepliesAt`）：`cursor==0` 且 `insert_id` 非空时追加 `insert_ids`。
pub fn replies_query(video_id: &str, comment_id: &str, cursor: i64, insert_id: &str) -> String {
    let mut q = format!(
        "item_id={}&comment_id={}&cut_version=1&cursor={}&count=20&item_type=0",
        query_escape(video_id),
        query_escape(comment_id),
        cursor
    );
    if cursor == 0 && !insert_id.is_empty() {
        q.push_str("&insert_ids=");
        q.push_str(&query_escape(insert_id));
    }
    q
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample_comment() -> Value {
        json!({
            "cid": "c1",
            "text": "你好[微笑]",
            "user": {
                "nickname": "甲",
                "sec_uid": "SEC_A",
                "avatar_thumb": {
                    "url_list": ["https://p.example/a.jpg", "https://p.example/a2.jpg"]
                }
            },
            "digg_count": 5,
            "reply_comment_total": 2,
            "create_time": 1700000000,
            "reply_to_username": "",
            "reply_to_user_sec_id": "",
            "reply_to_reply_id": "0",
            "user_digged": 1,
            "image_list": [
                {
                    "medium_url": {"url_list": ["https://p.example/m.jpg"]},
                    "thumb_url": {"url_list": ["https://p.example/t.jpg"]},
                    "origin_url": {"url_list": ["https://p.example/o.jpg"]}
                },
                {
                    "thumb_url": {"url_list": ["https://p.example/t2.jpg"]}
                }
            ],
            "reply_comment": [{"cid": "r1"}]
        })
    }

    fn sample_reply_comment() -> Value {
        json!({
            "cid": 1002,
            "text": "回复内容",
            "user": {
                "nickname": "乙",
                "sec_uid": "SEC_B",
                "avatar_thumb": {"url_list": ["https://p.example/b.jpg"]}
            },
            "digg_count": 1,
            "reply_comment_total": 0,
            "create_time": 1700000100,
            "reply_to_username": "@乙",
            "reply_to_user_sec_id": "SEC_B",
            "reply_to_reply_id": "r1",
            "user_digged": 0
        })
    }

    #[test]
    fn parses_full_comments_page_with_two_floors_reply_pic_and_liked() {
        let body = json!({
            "status_code": 0,
            "cursor": 20,
            "has_more": 1,
            "comments": [sample_comment(), sample_reply_comment()]
        });
        let page = parse_comments(body.to_string().as_bytes()).unwrap();
        assert_eq!(page.cursor, 20);
        assert!(page.has_more);
        assert_eq!(page.comments.len(), 2);

        let c = &page.comments[0];
        assert_eq!(c.id, "c1");
        assert_eq!(c.text, "你好[微笑]");
        assert_eq!(c.author, "甲");
        assert_eq!(c.author_sec_uid, "SEC_A");
        assert_eq!(c.avatar, "https://p.example/a.jpg");
        assert_eq!(c.reply_to, "");
        assert_eq!(c.reply_to_sec_uid, "");
        // reply_to_reply_id == "0" 归一为空串。
        assert_eq!(c.reply_to_reply_id, "");
        assert_eq!(c.likes, 5);
        assert_eq!(c.replies, 2);
        assert_eq!(c.created_at, 1700000000);
        assert!(c.liked);
        assert_eq!(
            c.pics,
            vec![
                CommentPic {
                    thumb: "https://p.example/m.jpg".into(),
                    origin: "https://p.example/o.jpg".into(),
                },
                CommentPic {
                    thumb: "https://p.example/t2.jpg".into(),
                    origin: "https://p.example/t2.jpg".into(),
                },
            ]
        );

        // 回复楼层：cid 为数字、带 @ 与 reply_to_reply_id、未点赞、无图。
        let r = &page.comments[1];
        assert_eq!(r.id, "1002");
        assert_eq!(r.text, "回复内容");
        assert_eq!(r.author, "乙");
        assert_eq!(r.author_sec_uid, "SEC_B");
        assert_eq!(r.avatar, "https://p.example/b.jpg");
        assert_eq!(r.reply_to, "@乙");
        assert_eq!(r.reply_to_sec_uid, "SEC_B");
        assert_eq!(r.reply_to_reply_id, "r1");
        assert_eq!(r.likes, 1);
        assert_eq!(r.replies, 0);
        assert_eq!(r.created_at, 1700000100);
        assert!(!r.liked);
        assert!(r.pics.is_empty());

        // 回复接口同样解析 `comments` 数组。
        let replies = parse_replies(body.to_string().as_bytes()).unwrap();
        assert_eq!(replies, page);

        // has_more 兼容 bool；缺失字段默认空/0。
        let alt = json!({
            "status_code": 0,
            "cursor": 0,
            "has_more": true,
            "comments": [{"cid": "x"}]
        });
        let page = parse_comments(alt.to_string().as_bytes()).unwrap();
        assert!(page.has_more);
        let x = &page.comments[0];
        assert_eq!(x.id, "x");
        assert_eq!(x.text, "");
        assert_eq!(x.author, "");
        assert_eq!(x.author_sec_uid, "");
        assert_eq!(x.avatar, "");
        assert_eq!(x.reply_to, "");
        assert_eq!(x.reply_to_sec_uid, "");
        assert_eq!(x.reply_to_reply_id, "");
        assert_eq!(x.likes, 0);
        assert_eq!(x.replies, 0);
        assert_eq!(x.created_at, 0);
        assert!(!x.liked);
        assert!(x.pics.is_empty());
    }

    #[test]
    fn empty_comments_and_status_code_8() {
        let page = parse_comments(br#"{"status_code":0,"comments":[]}"#).unwrap();
        assert!(page.comments.is_empty());
        assert_eq!(page.cursor, 0);
        assert!(!page.has_more);

        let missing = parse_comments(br#"{"status_code":0}"#).unwrap();
        assert!(missing.comments.is_empty());

        let err = parse_comments(br#"{"status_code":8,"comments":[]}"#).unwrap_err();
        match err {
            ApiError::StatusCode { path, code } => {
                assert_eq!(path, COMMENTS_PATH);
                assert_eq!(code, 8);
            }
            other => panic!("expected StatusCode(8), got {other:?}"),
        }
        let err = parse_replies(br#"{"status_code":8,"comments":[]}"#).unwrap_err();
        assert!(matches!(err, ApiError::StatusCode { code: 8, .. }));

        assert!(matches!(
            parse_comments(b"not json"),
            Err(ApiError::Json(_))
        ));
    }

    #[test]
    fn parses_emojis_dedupes_and_skips_empty() {
        let body = json!({
            "status_code": 0,
            "emoji_list": [
                {"display_name": "微笑", "emoji_url": {"url_list": ["https://p.example/smile.png"]}},
                {"display_name": "微笑", "emoji_url": {"url_list": ["https://p.example/smile2.png"]}},
                {"display_name": "", "emoji_url": {"url_list": ["https://p.example/empty-name.png"]}},
                {"display_name": "无图", "emoji_url": {"url_list": []}},
                {"display_name": "思考", "emoji_url": {"url_list": ["", "https://p.example/think.png"]}},
                {"display_name": "哭", "emoji_url": {"url_list": ["https://p.example/cry.png"]}}
            ]
        });
        let emojis = parse_emojis(body.to_string().as_bytes()).unwrap();
        assert_eq!(
            emojis,
            vec![
                Emoji {
                    name: "微笑".into(),
                    url: "https://p.example/smile.png".into(),
                },
                Emoji {
                    name: "思考".into(),
                    url: "https://p.example/think.png".into(),
                },
                Emoji {
                    name: "哭".into(),
                    url: "https://p.example/cry.png".into(),
                },
            ]
        );

        let err = parse_emojis(br#"{"status_code":8}"#).unwrap_err();
        assert!(matches!(err, ApiError::StatusCode { code: 8, .. }));
    }

    #[test]
    fn query_builders_match_go_and_escape_values() {
        assert_eq!(
            comments_query("7372484719365098803", 0, ""),
            "aweme_id=7372484719365098803&cursor=0&count=20&item_type=0&insert_ids=&whale_cut_token=&cut_version=1&rcFT="
        );
        assert_eq!(
            comments_query("v 1&x=2", 20, "a b"),
            "aweme_id=v%201%26x%3D2&cursor=20&count=20&item_type=0&insert_ids=a%20b&whale_cut_token=&cut_version=1&rcFT="
        );

        assert_eq!(
            replies_query("video1", "cid1", 0, ""),
            "item_id=video1&comment_id=cid1&cut_version=1&cursor=0&count=20&item_type=0"
        );
        // cursor==0 且 insert_id 非空：追加 insert_ids。
        assert_eq!(
            replies_query("video1", "cid1", 0, "r 1"),
            "item_id=video1&comment_id=cid1&cut_version=1&cursor=0&count=20&item_type=0&insert_ids=r%201"
        );
        // cursor>0 时不追加 insert_ids。
        assert_eq!(
            replies_query("v&1", "c/2", 20, "r1"),
            "item_id=v%261&comment_id=c%2F2&cut_version=1&cursor=20&count=20&item_type=0"
        );
    }
}
