//! 互动写请求构造：点赞、收藏、关注、评论点赞（参考 Go `internal/dy/write.go`）。
//!
//! 只构造协议数据（endpoint/query/body），不接触 Cookie/session/token；实际发送统一由
//! `mydouyin_core` 的签名页写闸门（`submit_write`）执行。

use crate::client::query_escape;
use crate::web::{WriteKind, WriteRequest};

/// 写宿主（与 Go `WriteDomain` 一致）：点赞/收藏/评论赞/弹幕等写请求发往 www-hj.douyin.com。
pub const WRITE_HOST: &str = "https://www-hj.douyin.com";
/// 点赞/取消点赞走写宿主。
pub const LIKE_PATH: &str = "https://www-hj.douyin.com/aweme/v1/web/commit/item/digg/";
/// 收藏/取消收藏走写宿主。
pub const COLLECT_PATH: &str = "https://www-hj.douyin.com/aweme/v1/web/aweme/collect/";
/// 关注走 www.douyin.com（与 Go `followEndpoint` 一致）。
pub const FOLLOW_ENDPOINT: &str = "https://www.douyin.com/aweme/v1/web/commit/follow/user/";
/// 评论点赞走写宿主。
pub const COMMENT_DIGG_PATH: &str = "https://www-hj.douyin.com/aweme/v1/web/comment/digg";

/// 互动写请求重试次数（交互优先）。
pub const INTERACTION_TRIES: u8 = 3;

/// 表单/query 键值对转义（Go `url.Values.Encode` 风格；空格编码为 `%20`）。
pub fn form_pair(key: &str, value: &str) -> String {
    format!("{}={}", query_escape(key), query_escape(value))
}

fn form_encode(pairs: &[(&str, &str)]) -> String {
    pairs
        .iter()
        .map(|(k, v)| form_pair(k, v))
        .collect::<Vec<_>>()
        .join("&")
}

/// 点赞/取消点赞：body `aweme_id=<id>&item_type=0&type=<0|1>`（参考 Go `SetLiked`）。
pub fn like_request(aweme_id: &str, on: bool) -> WriteRequest {
    let body = format!(
        "aweme_id={}&item_type=0&type={}",
        query_escape(aweme_id),
        if on { 1 } else { 0 }
    );
    WriteRequest::form(
        LIKE_PATH,
        String::new(),
        body,
        WriteKind::Like,
        INTERACTION_TRIES,
    )
}

/// 收藏/取消收藏：body `action=<1|0>&aweme_id=<id>&aweme_type=<aweme_type>`
/// （参考 Go `SetSaved`；图文作品 aweme_type 为 68）。
pub fn collect_request(aweme_id: &str, aweme_type: i64, on: bool) -> WriteRequest {
    let body = format!(
        "action={}&aweme_id={}&aweme_type={}",
        if on { 1 } else { 0 },
        query_escape(aweme_id),
        aweme_type
    );
    WriteRequest::form(
        COLLECT_PATH,
        String::new(),
        body,
        WriteKind::Collect,
        INTERACTION_TRIES,
    )
}

/// 关注/取消关注：endpoint 为完整 `FOLLOW_ENDPOINT`，body `user_id=<uid>&type=<1|0>`
/// （参考 Go `SetFollowed`）。
pub fn follow_request(author_uid: &str, on: bool) -> WriteRequest {
    let body = format!(
        "user_id={}&type={}",
        query_escape(author_uid),
        if on { 1 } else { 0 }
    );
    WriteRequest::form(
        FOLLOW_ENDPOINT,
        String::new(),
        body,
        WriteKind::Follow,
        INTERACTION_TRIES,
    )
}

/// 评论点赞/取消：query 与 Go `SetCommentLiked` 的 `url.Values.Encode()` 一致（键按字母序），
/// 即 `app_name=aweme&aweme_id=<id>&channel_id=0&cid=<cid>&digg_type=<1|2>&enter_from=video_detail&item_type=0&level=<1|3>&previous_page=video_detail`；
/// body 为空。`digg_type`：1 点赞 / 2 取消；`level`：1 评论 / 3 回复。
pub fn comment_digg_request(video_id: &str, cid: &str, reply: bool, on: bool) -> WriteRequest {
    let digg = if on { "1" } else { "2" };
    let level = if reply { "3" } else { "1" };
    let query = form_encode(&[
        ("app_name", "aweme"),
        ("aweme_id", video_id),
        ("channel_id", "0"),
        ("cid", cid),
        ("digg_type", digg),
        ("enter_from", "video_detail"),
        ("item_type", "0"),
        ("level", level),
        ("previous_page", "video_detail"),
    ]);
    WriteRequest::form(
        COMMENT_DIGG_PATH,
        query,
        String::new(),
        WriteKind::CommentLike,
        INTERACTION_TRIES,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::web::{WritePriority, FORM_CONTENT_TYPE};

    fn assert_no_secrets(text: &str) {
        let lower = text.to_ascii_lowercase();
        for needle in ["cookie", "sessionid", "session", "token", "mstoken"] {
            assert!(!lower.contains(needle), "leaked {needle}: {text}");
        }
    }

    #[test]
    fn like_requests_on_and_off() {
        let on = like_request("7372484719365098803", true);
        assert_eq!(on.endpoint, LIKE_PATH);
        assert_eq!(
            on.endpoint,
            "https://www-hj.douyin.com/aweme/v1/web/commit/item/digg/"
        );
        assert_eq!(on.query, "");
        assert_eq!(on.body, "aweme_id=7372484719365098803&item_type=0&type=1");
        assert_eq!(on.content_type, FORM_CONTENT_TYPE);
        assert_eq!(on.kind, WriteKind::Like);
        assert_eq!(on.tries, 3);
        assert_eq!(on.priority, WritePriority::Interactive);
        assert_no_secrets(&on.body);

        let off = like_request("42", false);
        assert_eq!(off.body, "aweme_id=42&item_type=0&type=0");
        assert_eq!(off.kind, WriteKind::Like);
        assert_eq!(off.tries, 3);

        // 特殊字符 ID 做表单转义。
        let escaped = like_request("a&b=c d", true);
        assert_eq!(escaped.body, "aweme_id=a%26b%3Dc%20d&item_type=0&type=1");
        assert!(!escaped.body.contains("a&b=c d"));
    }

    #[test]
    fn collect_requests_for_photo_note_aweme_type_68() {
        let on = collect_request("7372484719365098803", 68, true);
        assert_eq!(on.endpoint, COLLECT_PATH);
        assert_eq!(
            on.endpoint,
            "https://www-hj.douyin.com/aweme/v1/web/aweme/collect/"
        );
        assert_eq!(on.query, "");
        assert_eq!(
            on.body,
            "action=1&aweme_id=7372484719365098803&aweme_type=68"
        );
        assert_eq!(on.content_type, FORM_CONTENT_TYPE);
        assert_eq!(on.kind, WriteKind::Collect);
        assert_eq!(on.tries, 3);
        assert_eq!(on.priority, WritePriority::Interactive);
        assert_no_secrets(&on.body);

        let off = collect_request("42", 0, false);
        assert_eq!(off.body, "action=0&aweme_id=42&aweme_type=0");
        assert_eq!(off.kind, WriteKind::Collect);
        assert_eq!(off.tries, 3);
    }

    #[test]
    fn follow_requests_on_and_off() {
        let on = follow_request("1234567890", true);
        assert_eq!(on.endpoint, FOLLOW_ENDPOINT);
        assert_eq!(
            on.endpoint,
            "https://www.douyin.com/aweme/v1/web/commit/follow/user/"
        );
        assert_eq!(on.query, "");
        assert_eq!(on.body, "user_id=1234567890&type=1");
        assert_eq!(on.content_type, FORM_CONTENT_TYPE);
        assert_eq!(on.kind, WriteKind::Follow);
        assert_eq!(on.tries, 3);
        assert_eq!(on.priority, WritePriority::Interactive);
        assert_no_secrets(&on.body);

        let off = follow_request("1234567890", false);
        assert_eq!(off.body, "user_id=1234567890&type=0");

        let escaped = follow_request("u/v?x=1", true);
        assert_eq!(escaped.body, "user_id=u%2Fv%3Fx%3D1&type=1");
    }

    #[test]
    fn comment_digg_requests_reply_and_toggle() {
        let top_on = comment_digg_request("video1", "cid1", false, true);
        assert_eq!(top_on.endpoint, COMMENT_DIGG_PATH);
        assert_eq!(
            top_on.endpoint,
            "https://www-hj.douyin.com/aweme/v1/web/comment/digg"
        );
        assert_eq!(
            top_on.query,
            "app_name=aweme&aweme_id=video1&channel_id=0&cid=cid1&digg_type=1&enter_from=video_detail&item_type=0&level=1&previous_page=video_detail"
        );
        assert_eq!(top_on.body, "");
        assert_eq!(top_on.content_type, FORM_CONTENT_TYPE);
        assert_eq!(top_on.kind, WriteKind::CommentLike);
        assert_eq!(top_on.tries, 3);
        assert_eq!(top_on.priority, WritePriority::Interactive);
        assert_no_secrets(&top_on.query);

        let reply_on = comment_digg_request("video1", "cid1", true, true);
        assert_eq!(
            reply_on.query,
            "app_name=aweme&aweme_id=video1&channel_id=0&cid=cid1&digg_type=1&enter_from=video_detail&item_type=0&level=3&previous_page=video_detail"
        );

        let reply_off = comment_digg_request("video1", "cid1", true, false);
        assert_eq!(
            reply_off.query,
            "app_name=aweme&aweme_id=video1&channel_id=0&cid=cid1&digg_type=2&enter_from=video_detail&item_type=0&level=3&previous_page=video_detail"
        );

        let top_off = comment_digg_request("v 2", "c&d", false, false);
        assert_eq!(
            top_off.query,
            "app_name=aweme&aweme_id=v%202&channel_id=0&cid=c%26d&digg_type=2&enter_from=video_detail&item_type=0&level=1&previous_page=video_detail"
        );
        assert_eq!(top_off.body, "");
    }

    #[test]
    fn form_pair_escapes_like_url_values() {
        assert_eq!(form_pair("a b", "c+d"), "a%20b=c%2Bd");
        assert_eq!(form_pair("AZaz09-_.~", "x/y"), "AZaz09-_.~=x%2Fy");
    }
}
