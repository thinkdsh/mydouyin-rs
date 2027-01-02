//! 评论相关类型、解析与查询构造（参考 Go `internal/dy/client.go` 的评论/回复/表情解析）。
//!
//! Task 4 先提供 `PublishMention` 供 `core::verify::CommentDraft` 引用；Task 6 在同一模块
//! 扩展评论/回复/表情解析、查询构造；Task 7 扩展发布协议（`text_extra`/发布 body/页面 JS/
//! 发布结果解析）。

use std::collections::HashSet;

use serde_json::Value;

use crate::client::query_escape;
use crate::http::ApiError;
use crate::web::{NOT_SIGNED_JS, WAIT_FOR_SIGNING_JS};

pub const COMMENTS_PATH: &str = "/aweme/v1/web/comment/list/";
pub const REPLIES_PATH: &str = "/aweme/v1/web/comment/list/reply/";
pub const EMOJI_PATH: &str = "/aweme/v1/web/emoji/list";
pub const COMMENT_PUBLISH_PATH: &str = "/aweme/v1/web/comment/publish";
pub const COMMENT_PAGE_SIZE: i64 = 20;

/// 评论发布时 @ 的用户。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishMention {
    pub user_id: String,
    pub sec_uid: String,
    pub nickname: String,
}

/// 已上传到 ImageX 的评论图片（发布时作为 `image_uri_list` 等字段提交）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommentImage {
    pub uri: String,
    pub width: i64,
    pub height: i64,
    pub format: String,
}

/// 评论发布成功后抖音返回的评论（可能缺少 id 或 text，由上层用草稿文本兜底）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishedComment {
    pub id: String,
    pub text: String,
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

// ---------------------------------------------------------------------------
// 评论发布协议（参考 Go `internal/dy/comment_publish.go`）
// ---------------------------------------------------------------------------

/// 匹配到的 @ 提及（字节区间 + UTF-16 区间 + 用户标识）。
struct ResolvedMention {
    byte_start: usize,
    byte_end: usize,
    utf16_start: usize,
    utf16_end: usize,
    user_id: String,
    sec_uid: String,
}

/// 计算每个 char 起始字节位置对应的 UTF-16 索引（BMP +1，补充平面 +2）。
fn utf16_index_map(text: &str) -> Vec<usize> {
    let mut map = vec![0usize; text.len() + 1];
    let mut u = 0usize;
    for (i, ch) in text.char_indices() {
        map[i] = u;
        u += if ch as u32 > 0xFFFF { 2 } else { 1 };
    }
    map[text.len()] = u;
    map
}

/// 解析文本中出现的 `@昵称`（参考 Go `resolvePublishMentions`）：
/// - 过滤空昵称或 user_id/sec_uid 均为空的 mention；
/// - 按昵称字节长度降序稳定排序，长昵称先占用区间；
/// - 每个 mention 只取首个完整字符边界且不与已匹配区间重叠的出现；
/// - 结果按字节起点升序。
fn resolve_publish_mentions(text: &str, mentions: &[PublishMention]) -> Vec<ResolvedMention> {
    if text.is_empty() || mentions.is_empty() {
        return Vec::new();
    }
    let utf16_of = utf16_index_map(text);
    let mut order: Vec<usize> = mentions
        .iter()
        .enumerate()
        .filter(|(_, m)| !m.nickname.is_empty() && !(m.user_id.is_empty() && m.sec_uid.is_empty()))
        .map(|(i, _)| i)
        .collect();
    if order.is_empty() {
        return Vec::new();
    }
    // 稳定排序：长昵称优先；相同昵称保持原始顺序。
    order.sort_by(|&a, &b| mentions[b].nickname.len().cmp(&mentions[a].nickname.len()));

    let mut out: Vec<ResolvedMention> = Vec::new();
    let overlaps = |out: &[ResolvedMention], s: usize, e: usize| {
        out.iter().any(|r| s < r.byte_end && r.byte_start < e)
    };
    for idx in order {
        let m = &mentions[idx];
        let token = format!("@{}", m.nickname);
        let mut search_from = 0usize;
        while search_from + token.len() <= text.len() {
            let Some(rel) = text.get(search_from..).and_then(|t| t.find(&token)) else {
                break;
            };
            let s = search_from + rel;
            let e = s + token.len();
            if text.is_char_boundary(e) && !overlaps(&out, s, e) {
                out.push(ResolvedMention {
                    byte_start: s,
                    byte_end: e,
                    utf16_start: utf16_of[s],
                    utf16_end: utf16_of[e],
                    user_id: m.user_id.clone(),
                    sec_uid: m.sec_uid.clone(),
                });
                break;
            }
            search_from = s + 1;
        }
    }
    out.sort_by_key(|r| r.byte_start);
    out
}

fn json_string(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| "\"\"".to_string())
}

/// 把评论文本中的 @ 提及编码为抖音 `text_extra` JSON 数组
/// （`{start,end,user_id?,sec_uid?,type:0}`，UTF-16 索引；无匹配返回 `"[]"`）。
pub fn encode_text_extra(text: &str, mentions: &[PublishMention]) -> String {
    let resolved = resolve_publish_mentions(text, mentions);
    if resolved.is_empty() {
        return "[]".to_string();
    }
    let mut out = String::from("[");
    for (i, r) in resolved.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str(&format!(
            "{{\"start\":{},\"end\":{}",
            r.utf16_start, r.utf16_end
        ));
        if !r.user_id.is_empty() {
            out.push_str(&format!(",\"user_id\":{}", json_string(&r.user_id)));
        }
        if !r.sec_uid.is_empty() {
            out.push_str(&format!(",\"sec_uid\":{}", json_string(&r.sec_uid)));
        }
        out.push_str(",\"type\":0}");
    }
    out.push(']');
    out
}

/// 构造评论发布表单 body（字段顺序稳定，参考 Go `PublishComment`）。
///
/// 表单值使用 RFC3986 编码（空格 `%20`，与 `query_escape` 一致）；`reply_id`/`reply_to_reply_id`
/// 为空或 `"0"` 时不下发回复字段；带图时下发 `image_uri_list` 等字段与 `paste_edit_method`。
#[allow(clippy::too_many_arguments)]
pub fn build_comment_publish_body(
    video_id: &str,
    text: &str,
    reply_id: Option<&str>,
    reply_to_reply_id: Option<&str>,
    mentions: &[PublishMention],
    image: Option<&CommentImage>,
    pasted: bool,
) -> String {
    let mut fields: Vec<(&str, String)> = vec![
        ("aweme_id", video_id.to_string()),
        ("text", text.to_string()),
        ("text_extra", encode_text_extra(text, mentions)),
        ("comment_send_celltime", "0".to_string()),
        ("comment_video_celltime", "0".to_string()),
    ];
    if let Some(rid) = reply_id.filter(|v| !v.is_empty() && *v != "0") {
        fields.push(("reply_id", rid.to_string()));
        let target = reply_to_reply_id
            .filter(|v| !v.is_empty() && *v != "0")
            .unwrap_or("0");
        fields.push(("reply_to_reply_id", target.to_string()));
    }
    if let Some(img) = image.filter(|i| !i.uri.is_empty()) {
        fields.push(("image_uri_list", img.uri.clone()));
        fields.push(("image_widths", img.width.to_string()));
        fields.push(("image_heights", img.height.to_string()));
        fields.push(("image_formats", img.format.clone()));
        fields.push((
            "paste_edit_method",
            if pasted { "paste" } else { "non_paste" }.to_string(),
        ));
        fields.push(("one_level_comment_rank", "-1".to_string()));
    }
    fields
        .iter()
        .map(|(k, v)| format!("{k}={}", query_escape(v)))
        .collect::<Vec<_>>()
        .join("&")
}

fn opt_int_field(v: Option<&Value>) -> Option<i64> {
    match v {
        Some(Value::Number(n)) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Some(Value::String(s)) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

/// 解析评论发布响应（参考 Go `PublishedComment`）：
/// - `status_code == 8` → [`ApiError::StatusCode`]；
/// - 非 0（或缺失）→ `status_msg` 或 `抖音未接受评论（code N）` 的 [`ApiError::Other`]；
/// - `status_code == 0` 且缺少 `comment` → 空 id/text（由上层用草稿文本兜底）；
/// - 非 JSON → [`ApiError::Json`]。
pub fn parse_published_comment(body: &[u8]) -> Result<PublishedComment, ApiError> {
    let root: Value = serde_json::from_slice(body)?;
    let code = opt_int_field(root.get("status_code"));
    if code == Some(8) {
        return Err(ApiError::StatusCode {
            path: COMMENT_PUBLISH_PATH.to_string(),
            code: 8,
        });
    }
    if code != Some(0) {
        let msg = root
            .get("status_msg")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if !msg.is_empty() {
            return Err(ApiError::Other(msg.to_string()));
        }
        return Err(ApiError::Other(format!(
            "抖音未接受评论（code {}）",
            code.unwrap_or(-1)
        )));
    }
    if let Some(c) = root.get("comment").filter(|v| v.is_object()) {
        Ok(PublishedComment {
            id: string_or_number(c.get("cid")),
            text: c
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
        })
    } else {
        Ok(PublishedComment {
            id: String::new(),
            text: String::new(),
        })
    }
}

/// 解析发布响应中的完整评论对象（参考 Go `PublishedComment`：直接用返回的 `comment`
/// 构造完整 `Comment` 供本地插入列表；缺失字段用草稿兜底，不额外重拉列表）。
pub fn parse_published_full_comment(
    body: &[u8],
    fallback_text: &str,
    fallback_reply_to: &str,
    fallback_reply_to_reply_id: &str,
) -> Result<Comment, ApiError> {
    let meta = parse_published_comment(body)?;
    let root: Value = serde_json::from_slice(body)?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let mut cm = if let Some(c) = root.get("comment").filter(|v| v.is_object()) {
        parse_comment(c)
    } else {
        Comment {
            id: meta.id,
            text: meta.text.clone(),
            author: String::new(),
            author_sec_uid: String::new(),
            avatar: String::new(),
            reply_to: String::new(),
            reply_to_sec_uid: String::new(),
            reply_to_reply_id: String::new(),
            likes: 0,
            replies: 0,
            created_at: 0,
            liked: false,
            pics: Vec::new(),
        }
    };
    if cm.text.is_empty() {
        cm.text = if meta.text.is_empty() {
            fallback_text.to_string()
        } else {
            meta.text
        };
    }
    if cm.created_at <= 0 {
        cm.created_at = now;
    }
    if cm.reply_to.is_empty() {
        cm.reply_to = fallback_reply_to.to_string();
    }
    if cm.reply_to_reply_id.is_empty() {
        cm.reply_to_reply_id = fallback_reply_to_reply_id.to_string();
    }
    Ok(cm)
}

/// 发布请求的 URL 查询与 fetchInit JS 片段（参考 Go `reqPrefix`）。
///
/// `cookie_lookup_js=true` 时在页面内读取 `document.cookie` 动态拼 `msToken/webid/verifyFp/fp`
/// （Cookie 值不进入 Rust，属页面内行为，符合参考实现）；`false` 时仅使用固定公共参数。
pub fn comment_publish_url_query(cookie_lookup_js: bool) -> String {
    let mut js = String::new();
    if cookie_lookup_js {
        js.push_str(
            r#"const ck = (n) => {
  const s = (typeof document !== "undefined" && document.cookie) || "";
  const m = s.match(new RegExp("(?:^|;\\s*)" + n + "=([^;]*)"));
  return m ? decodeURIComponent(m[1]) : "";
};
const fp = ck("s_v_web_id") || ck("verifyFp");
"#,
        );
    }
    js.push_str(
        r#"const q = new URLSearchParams({
  app_name: "aweme",
  enter_from: "video_detail",
  previous_page: "video_detail",
  device_platform: "webapp",
  aid: "6383",
  channel: "channel_pc_web",
  pc_client_type: "1",
  version_code: "170400",
  version_name: "17.4.0",
});
"#,
    );
    if cookie_lookup_js {
        js.push_str(
            r#"for (const [k, v] of [["msToken", ck("msToken")], ["webid", ck("webid")], ["verifyFp", fp], ["fp", fp]]) {
  if (v) q.set(k, v);
}
"#,
        );
    }
    js.push_str(
        r#"const u = "https://www.douyin.com/aweme/v1/web/comment/publish?" + q.toString();
const fetchInit = {
  method: "POST",
  credentials: "include",
  headers: {
    "content-type": "application/x-www-form-urlencoded; charset=UTF-8",
    "x-secsdk-csrf-token": "DOWNGRADE",
  },
  body: bodyStr,
};
"#,
    );
    js
}

fn publish_body_args(body: &str) -> String {
    serde_json::to_string(&[body]).unwrap_or_else(|_| "[\"\"]".to_string())
}

/// 评论发布页面 JS（参考 Go `comment_publish.go`）：静音页面媒体、等待签名就绪、
/// 预热指针事件、监听 captcha DOM 增长/选择器（最长 15s）、单次 fetch 发布。
///
/// 返回对象 `{http, code, text, passport, notReady, verify}`；`verify:true` 表示页面出现
/// 验证码或 15s 内未完成。表单 body 以 JSON 数组编码嵌入，不插值原始用户文本。
pub fn comment_publish_js(body: &str) -> String {
    let mut js = String::new();
    js.push_str("const [bodyStr] = ");
    js.push_str(&publish_body_args(body));
    js.push_str(";\n");
    js.push_str(&comment_publish_url_query(true));
    js.push_str(&publish_tail_js());
    js
}

/// 发布 JS 的页面主体（静音 + 等待签名 + 指针预热 + captcha 轮询与 15s 超时 fetch）。
const PUBLISH_MEDIA_AND_CAPTCHA_JS: &str = r#"document.querySelectorAll("video,audio").forEach(m => { m.muted = true; try { m.pause(); } catch (_) {} });
"#;

/// 预留给 `comment_publish_js` 的模板：用常量拼接避免 format! 大括号转义。
fn publish_tail_js() -> String {
    let mut js = String::new();
    js.push_str(PUBLISH_MEDIA_AND_CAPTCHA_JS);
    js.push_str(WAIT_FOR_SIGNING_JS);
    js.push_str(NOT_SIGNED_JS);
    js.push_str(
        r#"if (!window.__mdPointerSeen) {
  window.__mdPointerSeen = true;
  document.dispatchEvent(new MouseEvent("mousemove", { clientX: Math.round(innerWidth / 2), clientY: Math.round(innerHeight / 2), bubbles: true }));
  await new Promise(resolve => setTimeout(resolve, 300));
}
const capEl = document.getElementById("captcha_container");
const capBefore = capEl ? capEl.childElementCount : 0;
const bodyBefore = document.body ? document.body.childElementCount : 0;
const hasCaptcha = () => {
  if (capEl && capEl.childElementCount > capBefore) return true;
  if (window.__mdSignPage && document.body && document.body.childElementCount > bodyBefore) {
    for (let i = bodyBefore; i < document.body.children.length; i++) {
      const tag = document.body.children[i].tagName;
      if (tag !== "SCRIPT" && tag !== "STYLE" && tag !== "LINK") return true;
    }
  }
  return !!document.querySelector(".captcha_verify_container, .vc-captcha-verify-container, #secsdk-captcha-drag-wrapper, iframe[src*='/verifycenter/captcha/'], #vc_captcha_wrapper");
};
return await new Promise((resolve, reject) => {
  let done = false;
  const finish = (v) => {
    if (done) return;
    done = true;
    clearInterval(iv);
    clearTimeout(to);
    resolve(v);
  };
  const iv = setInterval(() => {
    if (hasCaptcha()) finish({ http: 200, text: "", verify: true });
  }, 200);
  const to = setTimeout(() => finish({ http: 200, text: "", verify: true }), 15000);
  fetch(u, fetchInit).then(async (r) => {
    const text = await r.text();
    let code = null;
    try { code = JSON.parse(text).status_code; } catch {}
    finish({ http: r.status, code, text, passport: r.headers.get("x-tt-verify-passport-decision") || "" });
  }).catch((e) => {
    if (!done) {
      done = true;
      clearInterval(iv);
      clearTimeout(to);
      reject(e);
    }
  });
});"#,
    );
    js
}

/// 验证后续接重发 JS（参考 Go `resendJS`）：仅 fetch 同一表单 body，不等待签名、
/// 无 captcha 轮询与 15s 超时（用于 Passport 验证后的单次自动重发）。
pub fn comment_resend_js(body: &str) -> String {
    let mut js = String::new();
    js.push_str("const [bodyStr] = ");
    js.push_str(&publish_body_args(body));
    js.push_str(";\n");
    js.push_str(&comment_publish_url_query(true));
    js.push_str(
        r#"const r = await fetch(u, fetchInit);
const t = await r.text();
let code = null;
try { code = JSON.parse(t).status_code; } catch {}
return { http: r.status, code, text: code === 0 ? t : t.slice(0, 300), passport: r.headers.get("x-tt-verify-passport-decision") || "" };"#,
    );
    js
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

    fn mention(uid: &str, sec: &str, nick: &str) -> PublishMention {
        PublishMention {
            user_id: uid.into(),
            sec_uid: sec.into(),
            nickname: nick.into(),
        }
    }

    fn parse_form(body: &str) -> std::collections::HashMap<String, String> {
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
                    b'+' => {
                        out.push(b' ');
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
                (decode(k), decode(v))
            })
            .collect()
    }

    fn extra_entries(raw: &str) -> Vec<Value> {
        serde_json::from_str::<Vec<Value>>(raw).expect("text_extra json")
    }

    #[test]
    fn text_extra_plain_and_single_mention_positions() {
        assert_eq!(encode_text_extra("", &[mention("1", "s1", "作者")]), "[]");
        assert_eq!(encode_text_extra("普通文本", &[]), "[]");
        assert_eq!(
            encode_text_extra("普通文本", &[mention("1", "s1", "作者")]),
            "[]"
        );
        // 无 @ 不报错。
        assert_eq!(
            encode_text_extra("没有提及", &[mention("1", "s1", "作者")]),
            "[]"
        );

        let extras = extra_entries(&encode_text_extra(
            "@作者 你好",
            &[mention("1", "s1", "作者")],
        ));
        assert_eq!(
            extras,
            vec![json!({"start": 0, "end": 3, "user_id": "1", "sec_uid": "s1", "type": 0})]
        );

        // 句尾。
        let extras = extra_entries(&encode_text_extra(
            "你好 @作者",
            &[mention("1", "s1", "作者")],
        ));
        assert_eq!(extras[0]["start"], json!(3));
        assert_eq!(extras[0]["end"], json!(6));
        // 中间。
        let extras = extra_entries(&encode_text_extra(
            "开头 @作者 结尾",
            &[mention("1", "s1", "作者")],
        ));
        assert_eq!(extras[0]["start"], json!(3));
        assert_eq!(extras[0]["end"], json!(6));

        // 仅 sec_uid（user_id 为空）：省略 user_id 字段。
        let extras = extra_entries(&encode_text_extra("@作者", &[mention("", "s1", "作者")]));
        assert_eq!(
            extras,
            vec![json!({"start": 0, "end": 3, "sec_uid": "s1", "type": 0})]
        );
        // 空昵称 / user_id 与 sec_uid 均为空的 mention 被忽略。
        assert_eq!(
            encode_text_extra("@", &[mention("1", "s1", ""), mention("", "", "作者")]),
            "[]"
        );
    }

    #[test]
    fn text_extra_utf16_emoji_indices() {
        // 😀 占 2 个 UTF-16 单元：'@作者' 从 2 到 5。
        let extras = extra_entries(&encode_text_extra("😀@作者", &[mention("1", "s1", "作者")]));
        assert_eq!(
            extras,
            vec![json!({"start": 2, "end": 5, "user_id": "1", "sec_uid": "s1", "type": 0})]
        );

        // Go 参考：'👋 @阿🧈 和 @小明，快看' → @阿🧈(3..7) @小明(10..13)。
        let extras = extra_entries(&encode_text_extra(
            "👋 @阿🧈 和 @小明，快看",
            &[
                mention("202", "sec-ming", "小明"),
                mention("101", "sec-abu", "阿🧈"),
            ],
        ));
        assert_eq!(
            extras,
            vec![
                json!({"start": 3, "end": 7, "user_id": "101", "sec_uid": "sec-abu", "type": 0}),
                json!({"start": 10, "end": 13, "user_id": "202", "sec_uid": "sec-ming", "type": 0}),
            ]
        );
    }

    #[test]
    fn text_extra_longest_prefix_overlap_and_orphans() {
        // 长昵称 "@小明" 先占区间，短昵称 "@小" 与重复 "@小明" 均不重叠匹配。
        let mentions = vec![
            mention("1", "sec-short", "小"),
            mention("2", "sec-m1", "小明"),
            mention("3", "sec-m2", "小明"),
            mention("4", "sec-extra", "小明"),
            mention("5", "sec-del", "已删"),
        ];
        let extras = extra_entries(&encode_text_extra("@小明 @小 和 @小明", &mentions));
        assert_eq!(
            extras,
            vec![
                json!({"start": 0, "end": 3, "user_id": "2", "sec_uid": "sec-m1", "type": 0}),
                json!({"start": 4, "end": 6, "user_id": "1", "sec_uid": "sec-short", "type": 0}),
                json!({"start": 9, "end": 12, "user_id": "3", "sec_uid": "sec-m2", "type": 0}),
            ]
        );

        // 文本编辑后仅剩 "@小"：孤儿 "@小明" 被丢弃，text_extra 回退为 []。
        assert_eq!(
            encode_text_extra("删掉了 @小", &[mention("2", "sec-m1", "小明")]),
            "[]"
        );
        // "@小" 作为 "@小明" 的前缀不额外匹配（边界检查）：只有长昵称被匹配。
        let extras = extra_entries(&encode_text_extra(
            "@小明",
            &[
                mention("1", "sec-short", "小"),
                mention("2", "sec-m1", "小明"),
            ],
        ));
        assert_eq!(extras.len(), 1);
        assert_eq!(extras[0]["user_id"], json!("2"));
    }

    #[test]
    fn publish_body_plain_reply_and_reply_to_reply() {
        let plain = build_comment_publish_body("v123", "真不错[赞]", None, None, &[], None, false);
        let form = parse_form(&plain);
        assert_eq!(form["aweme_id"], "v123");
        assert_eq!(form["text"], "真不错[赞]");
        assert_eq!(form["text_extra"], "[]");
        assert_eq!(form["comment_send_celltime"], "0");
        assert_eq!(form["comment_video_celltime"], "0");
        assert!(!form.contains_key("reply_id"));
        assert!(!form.contains_key("reply_to_reply_id"));
        assert!(!form.contains_key("image_uri_list"));
        assert!(!form.contains_key("paste_edit_method"));

        // 回复顶层评论：reply_to_reply_id 用 "0"。
        let reply = build_comment_publish_body("v1", "回复", Some("c1"), None, &[], None, false);
        let form = parse_form(&reply);
        assert_eq!(form["reply_id"], "c1");
        assert_eq!(form["reply_to_reply_id"], "0");

        // 回复回复：使用 reply_to_reply_id；"0" 归一为 "0"。
        let nested =
            build_comment_publish_body("v1", "回复回复", Some("c1"), Some("c2"), &[], None, false);
        let form = parse_form(&nested);
        assert_eq!(form["reply_id"], "c1");
        assert_eq!(form["reply_to_reply_id"], "c2");
        let zero =
            build_comment_publish_body("v1", "回复", Some("c1"), Some("0"), &[], None, false);
        assert_eq!(parse_form(&zero)["reply_to_reply_id"], "0");
        // reply_id 为空或 "0" 时不下发回复字段。
        for rid in [None, Some(""), Some("0")] {
            let body = build_comment_publish_body("v1", "x", rid, Some("c2"), &[], None, false);
            let form = parse_form(&body);
            assert!(!form.contains_key("reply_id"));
            assert!(!form.contains_key("reply_to_reply_id"));
        }
    }

    #[test]
    fn publish_body_image_mentions_and_form_escaping() {
        let img = CommentImage {
            uri: "tos-cn-i-abc/img1".into(),
            width: 800,
            height: 600,
            format: "jpeg".into(),
        };
        let mentions = vec![mention("202", "sec-ming", "小明")];
        let pasted = build_comment_publish_body(
            "v1",
            "你好 @小明 & x=1",
            Some("c1"),
            Some("c2"),
            &mentions,
            Some(&img),
            true,
        );
        let form = parse_form(&pasted);
        assert_eq!(form["text"], "你好 @小明 & x=1");
        assert_eq!(form["aweme_id"], "v1");
        assert_eq!(form["reply_id"], "c1");
        assert_eq!(form["reply_to_reply_id"], "c2");
        assert_eq!(form["image_uri_list"], "tos-cn-i-abc/img1");
        assert_eq!(form["image_widths"], "800");
        assert_eq!(form["image_heights"], "600");
        assert_eq!(form["image_formats"], "jpeg");
        assert_eq!(form["paste_edit_method"], "paste");
        assert_eq!(form["one_level_comment_rank"], "-1");
        let extras = extra_entries(&form["text_extra"]);
        assert_eq!(extras.len(), 1);
        assert_eq!(extras[0]["start"], json!(3));
        assert_eq!(extras[0]["end"], json!(6));
        assert_eq!(extras[0]["user_id"], json!("202"));

        // 非粘贴图片：non_paste；encode 值中的空格为 %20，不破坏表单结构。
        let non_pasted =
            build_comment_publish_body("v1", "带 空格 & 符号", None, None, &[], Some(&img), false);
        assert!(
            non_pasted.contains("text=%E5%B8%A6%20%E7%A9%BA%E6%A0%BC%20%26%20%E7%AC%A6%E5%8F%B7")
        );
        let form = parse_form(&non_pasted);
        assert_eq!(form["text"], "带 空格 & 符号");
        assert_eq!(form["paste_edit_method"], "non_paste");

        // 空 URI 的图片不生成图片字段。
        let empty_img = CommentImage {
            uri: String::new(),
            width: 1,
            height: 1,
            format: "png".into(),
        };
        let body = build_comment_publish_body("v1", "x", None, None, &[], Some(&empty_img), true);
        let form = parse_form(&body);
        assert!(!form.contains_key("image_uri_list"));
        assert!(!form.contains_key("paste_edit_method"));
        assert!(!form.contains_key("one_level_comment_rank"));
    }

    #[test]
    fn published_comment_parse_success_and_errors() {
        let ok =
            parse_published_comment(br#"{"status_code":0,"comment":{"cid":"c9","text":"hi"}}"#)
                .unwrap();
        assert_eq!(
            ok,
            PublishedComment {
                id: "c9".into(),
                text: "hi".into()
            }
        );
        // cid 为数字也转字符串。
        let num = parse_published_comment(br#"{"status_code":0,"comment":{"cid":1002}}"#).unwrap();
        assert_eq!(num.id, "1002");
        assert_eq!(num.text, "");
        // 缺失/空 comment 但 code 0：返回空 id/text（上层用草稿文本兜底）。
        assert_eq!(
            parse_published_comment(br#"{"status_code":0}"#).unwrap(),
            PublishedComment {
                id: String::new(),
                text: String::new()
            }
        );
        assert_eq!(
            parse_published_comment(br#"{"status_code":0,"comment":null}"#).unwrap(),
            PublishedComment {
                id: String::new(),
                text: String::new()
            }
        );

        // code 8 → StatusCode。
        match parse_published_comment(r#"{"status_code":8,"status_msg":"用户未登录"}"#.as_bytes())
            .unwrap_err()
        {
            ApiError::StatusCode { path, code } => {
                assert_eq!(path, COMMENT_PUBLISH_PATH);
                assert_eq!(code, 8);
            }
            other => panic!("expected StatusCode(8), got {other:?}"),
        }
        // 非 0 带 status_msg → Other 文案。
        match parse_published_comment(r#"{"status_code":5,"status_msg":"评论太频繁"}"#.as_bytes())
            .unwrap_err()
        {
            ApiError::Other(msg) => assert_eq!(msg, "评论太频繁"),
            other => panic!("expected Other, got {other:?}"),
        }
        // 非 0 无 status_msg → 固定文案。
        match parse_published_comment(br#"{"status_code":5}"#).unwrap_err() {
            ApiError::Other(msg) => assert!(msg.contains("抖音未接受评论（code 5）")),
            other => panic!("expected Other, got {other:?}"),
        }
        // 缺失 status_code → code -1。
        match parse_published_comment(br#"{}"#).unwrap_err() {
            ApiError::Other(msg) => assert!(msg.contains("code -1")),
            other => panic!("expected Other, got {other:?}"),
        }
        // 非 JSON / 空响应 → Json。
        assert!(matches!(
            parse_published_comment(b"<html>challenge</html>"),
            Err(ApiError::Json(_))
        ));
        assert!(matches!(
            parse_published_comment(b""),
            Err(ApiError::Json(_))
        ));
    }

    #[test]
    fn publish_js_contains_required_primitives_and_escapes_body() {
        let body = "aweme_id=v1&text=含\"引号\"\n中文😀";
        let js = comment_publish_js(body);
        // body 以 JSON 数组安全嵌入：解析回原文，不因引号/换行破坏脚本。
        let rest = js.strip_prefix("const [bodyStr] = ").expect("body prefix");
        let end = rest.find(";\n").expect("body terminator");
        let arr: Vec<String> = serde_json::from_str(&rest[..end]).unwrap();
        assert_eq!(arr, vec![body.to_string()]);
        assert!(!rest[..end].contains('\n'));
        assert!(rest[..end].contains("\\\"引号\\\""));

        for want in [
            "/aweme/v1/web/comment/publish",
            "x-secsdk-csrf-token",
            "DOWNGRADE",
            r#"credentials: "include""#,
            "document.getElementById(\"captcha_container\")",
            "hasCaptcha",
            "captcha_verify_container",
            "vc-captcha-verify-container",
            "secsdk-captcha-drag-wrapper",
            "verifycenter/captcha",
            "vc_captcha_wrapper",
            "signingReady",
            "window.bdms",
            "mousemove",
            "__mdPointerSeen",
            "notReady",
            "15000",
            "x-tt-verify-passport-decision",
            "passport",
            "document.cookie",
            "s_v_web_id",
            "msToken",
            "webid",
        ] {
            assert!(js.contains(want), "publish js missing {want}");
        }

        // URL query 片段：cookie_lookup=true 才读取页面 document.cookie 动态拼参。
        let with_ck = comment_publish_url_query(true);
        assert!(with_ck.contains("document.cookie"));
        assert!(with_ck.contains("verifyFp"));
        assert!(with_ck.contains("msToken"));
        let without_ck = comment_publish_url_query(false);
        assert!(!without_ck.contains("document.cookie"));
        assert!(!without_ck.contains("msToken"));
        assert!(without_ck.contains("/aweme/v1/web/comment/publish"));
        assert!(without_ck.contains("x-secsdk-csrf-token"));
    }

    #[test]
    fn resend_js_is_fetch_only_without_captcha_or_signing_wait() {
        let body = "aweme_id=v1&text=hi";
        let js = comment_resend_js(body);
        let rest = js.strip_prefix("const [bodyStr] = ").expect("body prefix");
        let end = rest.find(";\n").expect("body terminator");
        let arr: Vec<String> = serde_json::from_str(&rest[..end]).unwrap();
        assert_eq!(arr, vec![body.to_string()]);

        for want in [
            "/aweme/v1/web/comment/publish",
            "x-secsdk-csrf-token",
            r#"credentials: "include""#,
            "x-tt-verify-passport-decision",
            "fetch(u, fetchInit)",
        ] {
            assert!(js.contains(want), "resend js missing {want}");
        }
        for banned in [
            "hasCaptcha",
            "captcha",
            "setTimeout",
            "signingReady",
            "__mdPointerSeen",
            "notReady",
            "window.bdms",
        ] {
            assert!(!js.contains(banned), "resend js must not contain {banned}");
        }
    }
}

#[cfg(test)]
mod published_full_tests {
    use super::*;

    #[test]
    fn published_full_comment_parses_user_time_and_fallbacks() {
        let body = r#"{"status_code":0,"comment":{"cid":"c123","text":"hello","user":{"nickname":"小明","sec_uid":"sec1","avatar_thumb":{"url_list":["https://p1.example/a.jpg"]}},"digg_count":2,"create_time":0}}"#;
        let cm = parse_published_full_comment(body.as_bytes(), "fallback", "", "").unwrap();
        assert_eq!(cm.id, "c123");
        assert_eq!(cm.text, "hello");
        assert_eq!(cm.author, "小明");
        assert_eq!(cm.likes, 2);
        assert!(cm.created_at > 0);

        // 服务端只回 status_code/无 comment 对象时用草稿文本兜底
        let body2 = r#"{"status_code":0}"#;
        let cm2 = parse_published_full_comment(body2.as_bytes(), "草稿内容", "楼主", "r1").unwrap();
        assert_eq!(cm2.text, "草稿内容");
        assert_eq!(cm2.reply_to, "楼主");
        assert_eq!(cm2.reply_to_reply_id, "r1");
    }
}
