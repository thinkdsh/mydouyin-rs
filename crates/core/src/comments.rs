//! 评论/回复/表情/评论赞的纯状态与业务辅助（运行期编排在 `runtime`）。
//!
//! 状态与分页/乐观点赞/回滚逻辑保持纯函数（可离线单测）；读取流程复用 Task 4 的
//! 后台读取任务（直接 HTTP + 签名页兜底 + 可见验证 + 页内读取窗口）。

use std::collections::{HashMap, HashSet};

use mydouyin_api::comment::{Comment, CommentPage, Emoji};
use mydouyin_api::http::ApiError;

/// 未登录查看评论时的固定提示。
pub const MSG_COMMENT_LOGIN_REQUIRED: &str = "请先登录后查看评论";
/// 未登录点赞评论时的固定提示（引导打开账号菜单）。
pub const MSG_COMMENT_NEED_LOGIN: &str =
    "请先登录后再点赞评论（可在右上角账号菜单扫码或导入 Cookie）";

/// 某条评论的楼中楼回复状态。
#[derive(Debug, Clone, Default)]
pub struct ReplyState {
    pub items: Vec<Comment>,
    pub cursor: i64,
    pub has_more: bool,
    pub loading: bool,
    pub error: Option<String>,
}

/// 当前视频的评论区状态。
#[derive(Debug, Clone, Default)]
pub struct CommentState {
    pub video_id: String,
    pub items: Vec<Comment>,
    pub cursor: i64,
    pub has_more: bool,
    pub loading: bool,
    pub error: Option<String>,
    pub replies: HashMap<String, ReplyState>,
    pub emojis: Vec<Emoji>,
    pub emojis_loaded: bool,
    pub like_pending: HashSet<String>,
    /// 当前视频本次会话内本地插入的新发布评论：同视频刷新/重拉第一页时保留在顶部，
    /// 避免服务端尚未索引的新评论被分页覆盖；切换到其它视频时清空。
    pub published_local: Vec<Comment>,
    /// 本次会话内本地插入过的楼中楼回复 ID（首屏合并时只保留这些本地条目，不保留旧分页条目）。
    pub published_reply_ids: HashSet<String>,
}

/// 评论点赞乐观更新记录（用于写成功/失败回滚的字段级校验）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommentLikeChange {
    pub before_liked: bool,
    pub before_likes: i64,
    pub desired: bool,
    pub after_likes: i64,
}

/// 依据 before/desired 计算目标赞数（与视频点赞一致的饱和/不低于 0 规则）。
pub fn expected_likes(before_liked: bool, before_likes: i64, desired: bool) -> i64 {
    match (before_liked, desired) {
        (false, true) => before_likes.saturating_add(1),
        (true, false) => before_likes.saturating_sub(1).max(0),
        _ => before_likes,
    }
}

/// 评论读取错误 → 中文提示：`status_code=8` 统一提示先登录。
pub fn comment_read_error(err: &ApiError, reply: bool) -> String {
    match err {
        ApiError::StatusCode { code: 8, .. } => MSG_COMMENT_LOGIN_REQUIRED.to_string(),
        _ => {
            let label = if reply { "回复" } else { "评论" };
            format!("{label}加载失败：{err}")
        }
    }
}

fn push_unique(items: &mut Vec<Comment>, incoming: &[Comment]) {
    for c in incoming {
        if c.id.is_empty() || !items.iter().any(|x| x.id == c.id) {
            items.push(c.clone());
        }
    }
}

/// 无当前视频时打开评论面板：重置为等待视频的非 loading 空状态（保留全局表情缓存）。
///
/// 该状态回包会结束 UI 的加载态；视频开始后 `runtime::begin_interaction` 会按
/// `comments_open` 自动加载新视频评论第一页。
pub fn reset_comments_pending_video(state: &mut CommentState) {
    let emojis = std::mem::take(&mut state.emojis);
    let emojis_loaded = state.emojis_loaded;
    *state = CommentState {
        emojis,
        emojis_loaded,
        ..CommentState::default()
    };
}

impl CommentState {
    /// 打开评论面板/切换视频：重置当前视频的评论与回复状态（保留表情缓存）。
    pub fn reset_for_video(&mut self, video_id: &str) {
        let keep_local = self.video_id == video_id;
        self.video_id = video_id.to_string();
        self.items = if keep_local {
            self.published_local.clone()
        } else {
            self.published_local.clear();
            self.published_reply_ids.clear();
            Vec::new()
        };
        self.cursor = 0;
        self.has_more = false;
        self.loading = true;
        self.error = None;
        self.replies.clear();
        self.like_pending.clear();
    }

    /// 应用一页评论：`reset=true` 替换第一页，否则追加去重；`has_more` 要求游标前进。
    pub fn apply_comments_page(&mut self, page: CommentPage, reset: bool) {
        let prev_cursor = if reset { 0 } else { self.cursor };
        if reset {
            let local = self.published_local.clone();
            self.items.clear();
            push_unique(&mut self.items, &local);
        }
        push_unique(&mut self.items, &page.comments);
        self.cursor = page.cursor;
        self.has_more = page.has_more && page.cursor > prev_cursor;
        self.loading = false;
        self.error = None;
    }

    /// 应用一页楼中楼回复：`reset=true` 替换第一页，否则追加去重；`has_more` 要求游标前进。
    pub fn apply_replies_page(&mut self, comment_id: &str, page: CommentPage, reset: bool) {
        let local_ids = self.published_reply_ids.clone();
        let reply = self.replies.entry(comment_id.to_string()).or_default();
        let prev_cursor = if reset { 0 } else { reply.cursor };
        if reset {
            // 只把本地新发布的回复（且尚未出现在服务端本页中的）放在顶部；
            // 不把已加载的旧分页条目保留在新首页前面导致乱序。
            let local_only: Vec<Comment> = reply
                .items
                .iter()
                .filter(|c| {
                    local_ids.contains(&c.id) && !page.comments.iter().any(|p| p.id == c.id)
                })
                .cloned()
                .collect();
            reply.items = local_only;
        }
        push_unique(&mut reply.items, &page.comments);
        reply.cursor = page.cursor;
        reply.has_more = page.has_more && page.cursor > prev_cursor;
        reply.loading = false;
        reply.error = None;
    }

    /// 发布成功后把服务端返回的评论本地插入列表/楼中楼顶部（参考 Go `shown(cm)`）：
    /// 不发起额外重拉，不去重已有同 ID 项；回复同时给顶层父评论的回复数 +1。
    pub fn add_published_comment(&mut self, comment: Comment, parent_id: Option<&str>) {
        // 不改动 self.loading / entry.loading：可能有首屏/回复读取仍在途，提前清除 loading
        // 会放开并发重复加载守卫；在途回包到达时会自行收尾并合并本地新评论。
        match parent_id
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != "0")
        {
            Some(pid) => {
                if !comment.id.is_empty() {
                    self.published_reply_ids.insert(comment.id.clone());
                }
                let entry = self.replies.entry(pid.to_string()).or_default();
                let exists =
                    !comment.id.is_empty() && entry.items.iter().any(|c| c.id == comment.id);
                if !exists {
                    entry.items.insert(0, comment);
                    for c in &mut self.items {
                        if c.id == pid {
                            c.replies = c.replies.saturating_add(1);
                        }
                    }
                }
            }
            None => {
                if !comment.id.is_empty()
                    && !self.published_local.iter().any(|c| c.id == comment.id)
                {
                    self.published_local.insert(0, comment.clone());
                    self.published_local.truncate(20);
                }
                if comment.id.is_empty() || !self.items.iter().any(|c| c.id == comment.id) {
                    self.items.insert(0, comment);
                }
                self.error = None;
            }
        }
    }

    /// 标记某条回复加载失败（首次加载失败保留空列表）。
    pub fn fail_replies(&mut self, comment_id: &str, message: String) {
        let reply = self.replies.entry(comment_id.to_string()).or_default();
        reply.loading = false;
        reply.error = Some(message);
    }

    /// 查找评论（`reply=true` 在楼中楼回复中查找，否则在顶层评论中查找）。
    pub fn find_comment(&self, comment_id: &str, reply: bool) -> Option<&Comment> {
        if reply {
            self.replies
                .values()
                .find_map(|rs| rs.items.iter().find(|c| c.id == comment_id))
        } else {
            self.items.iter().find(|c| c.id == comment_id)
        }
    }

    fn find_comment_mut(&mut self, comment_id: &str, reply: bool) -> Option<&mut Comment> {
        if reply {
            self.replies
                .values_mut()
                .find_map(|rs| rs.items.iter_mut().find(|c| c.id == comment_id))
        } else {
            self.items.iter_mut().find(|c| c.id == comment_id)
        }
    }

    /// 评论点赞乐观更新：同一评论已有在飞请求时拒绝（返回 `None`）。
    pub fn optimistic_comment_like(
        &mut self,
        comment_id: &str,
        reply: bool,
    ) -> Option<CommentLikeChange> {
        if self.like_pending.contains(comment_id) {
            return None;
        }
        let c = self.find_comment_mut(comment_id, reply)?;
        let before_liked = c.liked;
        let before_likes = c.likes;
        let desired = !before_liked;
        let after_likes = expected_likes(before_liked, before_likes, desired);
        c.liked = desired;
        c.likes = after_likes;
        self.like_pending.insert(comment_id.to_string());
        Some(CommentLikeChange {
            before_liked,
            before_likes,
            desired,
            after_likes,
        })
    }

    /// 写成功：清除 pending；仅当当前字段仍等于该操作的乐观期望时视为有效并返回当前值。
    pub fn complete_comment_like_success(
        &mut self,
        comment_id: &str,
        reply: bool,
        desired: bool,
        before_liked: bool,
        before_likes: i64,
    ) -> Option<(bool, i64)> {
        self.like_pending.remove(comment_id);
        let expected = expected_likes(before_liked, before_likes, desired);
        let c = self.find_comment_mut(comment_id, reply)?;
        if c.liked == desired && c.likes == expected {
            Some((c.liked, c.likes))
        } else {
            None
        }
    }

    /// 写失败/验证失败/Unconfirmed/账号切换：清除 pending；仅当当前字段仍等于乐观期望时
    /// 回滚到 before，返回 `(liked, likes)` 供广播；字段已被其它操作改写时跳过。
    pub fn rollback_comment_like(
        &mut self,
        comment_id: &str,
        reply: bool,
        desired: bool,
        before_liked: bool,
        before_likes: i64,
    ) -> Option<(bool, i64)> {
        self.like_pending.remove(comment_id);
        let expected = expected_likes(before_liked, before_likes, desired);
        let c = self.find_comment_mut(comment_id, reply)?;
        if c.liked == desired && c.likes == expected {
            c.liked = before_liked;
            c.likes = before_likes;
            Some((before_liked, before_likes))
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn comment(id: &str, liked: bool, likes: i64) -> Comment {
        Comment {
            id: id.to_string(),
            text: format!("text-{id}"),
            author: format!("author-{id}"),
            author_sec_uid: String::new(),
            avatar: String::new(),
            reply_to: String::new(),
            reply_to_sec_uid: String::new(),
            reply_to_reply_id: String::new(),
            likes,
            replies: 0,
            created_at: 0,
            liked,
            pics: Vec::new(),
        }
    }

    fn page(ids: &[(&str, i64)], cursor: i64, has_more: bool) -> CommentPage {
        CommentPage {
            comments: ids
                .iter()
                .map(|(id, likes)| comment(id, false, *likes))
                .collect(),
            cursor,
            has_more,
        }
    }

    #[test]
    fn apply_page_resets_appends_dedupes_and_updates_cursor() {
        let mut st = CommentState::default();
        st.reset_for_video("v1");
        assert!(st.loading);
        assert_eq!(st.video_id, "v1");

        st.apply_comments_page(page(&[("c1", 1), ("c2", 2)], 20, true), true);
        assert!(!st.loading);
        assert_eq!(st.cursor, 20);
        assert!(st.has_more);
        assert_eq!(
            st.items.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(),
            vec!["c1", "c2"]
        );

        // 第二页：追加并去重（重复的 c2 不重复插入）。
        st.loading = true;
        st.apply_comments_page(page(&[("c2", 2), ("c3", 3)], 40, false), false);
        assert_eq!(st.cursor, 40);
        assert!(!st.has_more);
        assert_eq!(
            st.items.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(),
            vec!["c1", "c2", "c3"]
        );

        // 游标未前进时 has_more 视为 false，避免“加载更多”死循环。
        let mut st = CommentState::default();
        st.reset_for_video("v2");
        st.apply_comments_page(page(&[("c1", 0)], 0, true), true);
        assert_eq!(st.cursor, 0);
        assert!(!st.has_more);

        // reset=true 替换旧列表。
        st.apply_comments_page(page(&[("c9", 9)], 20, true), true);
        assert_eq!(
            st.items.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(),
            vec!["c9"]
        );
        assert!(st.has_more);

        // 空 id 不去重（全部保留）。
        let mut st = CommentState::default();
        st.apply_comments_page(page(&[("", 0), ("", 0)], 20, true), true);
        assert_eq!(st.items.len(), 2);
    }

    #[test]
    fn reset_for_video_clears_items_replies_and_pending_but_keeps_emojis() {
        let mut st = CommentState {
            emojis: vec![Emoji {
                name: "微笑".into(),
                url: "https://p.example/smile.png".into(),
            }],
            emojis_loaded: true,
            video_id: "v1".into(),
            ..Default::default()
        };
        st.apply_comments_page(page(&[("c1", 0)], 20, true), true);
        st.apply_replies_page("c1", page(&[("r1", 0)], 20, false), true);
        st.like_pending.insert("c1".into());
        st.error = Some("旧错误".into());

        st.reset_for_video("v2");
        assert_eq!(st.video_id, "v2");
        assert!(st.items.is_empty());
        assert_eq!(st.cursor, 0);
        assert!(!st.has_more);
        assert!(st.loading);
        assert!(st.error.is_none());
        assert!(st.replies.is_empty());
        assert!(st.like_pending.is_empty());
        // 表情列表全局缓存保留。
        assert!(st.emojis_loaded);
        assert_eq!(st.emojis.len(), 1);
    }

    #[test]
    fn replies_page_append_dedupe_and_cursor_guard() {
        let mut st = CommentState::default();
        st.apply_replies_page("c1", page(&[("r1", 1)], 20, true), true);
        let r = st.replies.get("c1").unwrap();
        assert_eq!(r.cursor, 20);
        assert!(r.has_more);
        assert!(!r.loading);
        assert!(r.error.is_none());
        assert_eq!(r.items.len(), 1);

        // 加载更多追加（重复项去重）。
        st.replies.get_mut("c1").unwrap().loading = true;
        st.apply_replies_page("c1", page(&[("r1", 1), ("r2", 2)], 40, false), false);
        let r = st.replies.get("c1").unwrap();
        assert_eq!(r.cursor, 40);
        assert!(!r.has_more);
        assert_eq!(
            r.items.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(),
            vec!["r1", "r2"]
        );

        // 游标不前进的 has_more 视为 false。
        st.apply_replies_page("c2", page(&[("r1", 0)], 0, true), true);
        assert!(!st.replies.get("c2").unwrap().has_more);

        // 失败标记保留已有列表并记录错误。
        st.fail_replies("c1", "加载失败".into());
        let r = st.replies.get("c1").unwrap();
        assert!(!r.loading);
        assert_eq!(r.error.as_deref(), Some("加载失败"));
        assert_eq!(r.items.len(), 2);
    }

    #[test]
    fn optimistic_comment_like_toggles_blocks_pending_and_rolls_back() {
        let mut st = CommentState::default();
        st.reset_for_video("v1");
        st.apply_comments_page(page(&[("c1", 10), ("c2", 5)], 20, true), true);

        // 点赞：false→true，赞数 +1，记录 pending。
        let change = st.optimistic_comment_like("c1", false).unwrap();
        assert_eq!(
            change,
            CommentLikeChange {
                before_liked: false,
                before_likes: 10,
                desired: true,
                after_likes: 11,
            }
        );
        assert!(st.find_comment("c1", false).unwrap().liked);
        assert_eq!(st.find_comment("c1", false).unwrap().likes, 11);
        assert!(st.like_pending.contains("c1"));

        // 同一评论在飞时不能再次乐观切换。
        assert!(st.optimistic_comment_like("c1", false).is_none());

        // 写失败回滚：恢复 before 并清除 pending（Unconfirmed 同路径）。
        let rolled = st
            .rollback_comment_like("c1", false, true, false, 10)
            .unwrap();
        assert_eq!(rolled, (false, 10));
        let c1 = st.find_comment("c1", false).unwrap();
        assert!(!c1.liked);
        assert_eq!(c1.likes, 10);
        assert!(!st.like_pending.contains("c1"));
        // 其它评论不受影响。
        assert_eq!(st.find_comment("c2", false).unwrap().likes, 5);

        // 取消点赞：true→false，赞数 -1，不低于 0。
        let mut st = CommentState::default();
        st.apply_comments_page(
            CommentPage {
                comments: vec![comment("c1", true, 0)],
                cursor: 20,
                has_more: false,
            },
            true,
        );
        let change = st.optimistic_comment_like("c1", false).unwrap();
        assert_eq!(change.after_likes, 0);
        assert!(!st.find_comment("c1", false).unwrap().liked);

        // 写成功：清除 pending，返回权威当前值。
        let done = st
            .complete_comment_like_success("c1", false, false, true, 0)
            .unwrap();
        assert_eq!(done, (false, 0));
        assert!(!st.like_pending.contains("c1"));
        // 不存在的评论返回 None。
        assert!(st.optimistic_comment_like("missing", false).is_none());
        assert!(st
            .rollback_comment_like("missing", false, true, false, 0)
            .is_none());
    }

    #[test]
    fn rollback_and_success_are_field_scoped_against_changed_state() {
        let mut st = CommentState::default();
        st.apply_comments_page(page(&[("c1", 10)], 20, true), true);
        let change = st.optimistic_comment_like("c1", false).unwrap();
        assert!(change.desired);

        // 当前字段被其它路径改写（不再等于乐观期望）：回滚跳过、不覆盖，但清理 pending。
        st.items[0].likes = 99;
        assert!(st
            .rollback_comment_like(
                "c1",
                false,
                change.desired,
                change.before_liked,
                change.before_likes
            )
            .is_none());
        assert!(!st.like_pending.contains("c1"));
        assert_eq!(st.items[0].likes, 99);

        // 写成功同样字段级校验：过期成功不宣称权威值。
        st.items[0].liked = false;
        st.items[0].likes = 10;
        assert!(st
            .complete_comment_like_success(
                "c1",
                false,
                change.desired,
                change.before_liked,
                change.before_likes
            )
            .is_none());
    }

    #[test]
    fn reply_like_is_scoped_to_replies_collection() {
        let mut st = CommentState::default();
        st.apply_comments_page(page(&[("c1", 1)], 20, true), true);
        st.apply_replies_page("c1", page(&[("r1", 2)], 20, true), true);

        let change = st.optimistic_comment_like("r1", true).unwrap();
        assert_eq!(change.before_likes, 2);
        assert_eq!(st.find_comment("r1", true).unwrap().likes, 3);
        // 顶层列表不含 r1，且未被修改。
        assert!(st.find_comment("r1", false).is_none());
        assert_eq!(st.find_comment("c1", false).unwrap().likes, 1);

        let rolled = st
            .rollback_comment_like("r1", true, true, false, 2)
            .unwrap();
        assert_eq!(rolled, (false, 2));
        assert!(!st.find_comment("r1", true).unwrap().liked);
    }

    #[test]
    fn read_error_maps_status_code_8_to_login_message() {
        let err = ApiError::StatusCode {
            path: "/aweme/v1/web/comment/list/".into(),
            code: 8,
        };
        assert_eq!(comment_read_error(&err, false), MSG_COMMENT_LOGIN_REQUIRED);
        assert_eq!(comment_read_error(&err, true), MSG_COMMENT_LOGIN_REQUIRED);
        assert_eq!(MSG_COMMENT_LOGIN_REQUIRED, "请先登录后查看评论");

        let other = ApiError::StatusCode {
            path: "/aweme/v1/web/comment/list/".into(),
            code: 5,
        };
        assert!(comment_read_error(&other, false).contains("评论加载失败"));
        assert!(comment_read_error(&other, true).contains("回复加载失败"));
        assert!(MSG_COMMENT_NEED_LOGIN.contains("请先登录"));
    }

    #[test]
    fn open_without_video_resets_to_non_loading_while_keeping_emojis() {
        let mut st = CommentState::default();
        st.reset_for_video("v1");
        st.apply_comments_page(page(&[("c1", 1)], 20, true), true);
        st.apply_replies_page("c1", page(&[("r1", 2)], 20, true), true);
        st.emojis = vec![Emoji {
            name: "微笑".into(),
            url: "https://p.example/smile.png".into(),
        }];
        st.emojis_loaded = true;
        st.loading = true;

        reset_comments_pending_video(&mut st);

        // 无当前视频：视频 ID 为空、列表/回复清空、loading=false 结束 UI 等待态。
        assert!(st.video_id.is_empty());
        assert!(st.items.is_empty());
        assert!(st.replies.is_empty());
        assert!(!st.has_more);
        assert!(!st.loading);
        assert!(st.error.is_none());
        // 全局表情缓存保留（不重新拉取）。
        assert!(st.emojis_loaded);
        assert_eq!(st.emojis.len(), 1);
        assert_eq!(st.emojis[0].name, "微笑");
    }
}

#[cfg(test)]
mod published_local_tests {
    use super::*;

    fn c(id: &str) -> Comment {
        Comment {
            id: id.to_string(),
            text: format!("t-{id}"),
            author: "me".to_string(),
            author_sec_uid: String::new(),
            avatar: String::new(),
            reply_to: String::new(),
            reply_to_sec_uid: String::new(),
            reply_to_reply_id: String::new(),
            likes: 0,
            replies: 0,
            created_at: 100,
            liked: false,
            pics: Vec::new(),
        }
    }

    fn page(ids: &[&str], cursor: i64, has_more: bool) -> CommentPage {
        CommentPage {
            comments: ids.iter().map(|id| c(id)).collect(),
            cursor,
            has_more,
        }
    }

    #[test]
    fn two_published_comments_stay_both_and_survive_same_video_refresh() {
        let mut st = CommentState::default();
        st.reset_for_video("v1");
        st.apply_comments_page(page(&["a", "b"], 20, true), true);

        st.add_published_comment(c("p1"), None);
        st.add_published_comment(c("p2"), None);
        assert_eq!(
            st.items.iter().map(|x| x.id.as_str()).collect::<Vec<_>>(),
            vec!["p2", "p1", "a", "b"]
        );

        // 同视频刷新（open_comments_for 重置后回来第一页，尚未索引 p1/p2）：本地新评论保留
        st.reset_for_video("v1");
        st.apply_comments_page(page(&["x", "a"], 20, true), true);
        assert_eq!(
            st.items.iter().map(|x| x.id.as_str()).collect::<Vec<_>>(),
            vec!["p2", "p1", "x", "a"]
        );
        assert_eq!(st.cursor, 20);
        assert!(st.has_more);
    }

    #[test]
    fn switching_video_drops_previous_video_published_local() {
        let mut st = CommentState::default();
        st.reset_for_video("v1");
        st.add_published_comment(c("p1"), None);
        st.reset_for_video("v2");
        st.apply_comments_page(page(&["b1"], 10, false), true);
        assert_eq!(
            st.items.iter().map(|x| x.id.as_str()).collect::<Vec<_>>(),
            vec!["b1"]
        );
    }

    #[test]
    fn in_flight_first_page_arriving_after_publish_does_not_wipe_new_comment() {
        let mut st = CommentState::default();
        st.reset_for_video("v1");
        st.add_published_comment(c("p1"), None);
        st.apply_comments_page(page(&["a", "b"], 20, true), true);
        assert_eq!(
            st.items.iter().map(|x| x.id.as_str()).collect::<Vec<_>>(),
            vec!["p1", "a", "b"]
        );
    }

    #[test]
    fn published_reply_inserts_and_bumps_parent_count_without_duplicate() {
        let mut st = CommentState::default();
        st.reset_for_video("v1");
        st.apply_comments_page(page(&["root"], 5, false), true);
        st.apply_replies_page("root", page(&["r1"], 8, true), true);

        st.add_published_comment(c("rn"), Some("root"));
        assert_eq!(st.items[0].replies, 1);
        assert_eq!(
            st.replies["root"]
                .items
                .iter()
                .map(|x| x.id.as_str())
                .collect::<Vec<_>>(),
            vec!["rn", "r1"]
        );
        // 再次插入同 ID 不重复、不重复加回复数
        st.add_published_comment(c("rn"), Some("root"));
        assert_eq!(st.items[0].replies, 1);
        assert_eq!(st.replies["root"].items.len(), 2);
        // 服务端回复第一页随后到达也不覆盖本地新回复
        st.apply_replies_page("root", page(&["r1", "r2"], 9, true), true);
        assert_eq!(
            st.replies["root"]
                .items
                .iter()
                .map(|x| x.id.as_str())
                .collect::<Vec<_>>(),
            vec!["rn", "r1", "r2"]
        );
    }

    #[test]
    fn add_published_does_not_clobber_in_flight_loading_flags() {
        let mut st = CommentState {
            loading: true,
            ..CommentState::default()
        };
        st.add_published_comment(c("p1"), None);
        assert!(st.loading, "首屏在途 loading 不应被本地插入清掉");
        st.replies.insert(
            "root".to_string(),
            ReplyState {
                loading: true,
                ..ReplyState::default()
            },
        );
        st.add_published_comment(c("r1"), Some("root"));
        assert!(
            st.replies["root"].loading,
            "回复在途 loading 不应被本地插入清掉"
        );
    }

    #[test]
    fn replies_reset_does_not_keep_old_page2_items_above_page1() {
        let mut st = CommentState::default();
        st.apply_replies_page("root", page(&["r1", "r2"], 2, true), true);
        st.apply_replies_page("root", page(&["r3"], 3, false), false);
        st.apply_replies_page("root", page(&["r1", "r2", "rNew"], 3, false), true);
        assert_eq!(
            st.replies["root"]
                .items
                .iter()
                .map(|x| x.id.as_str())
                .collect::<Vec<_>>(),
            vec!["r1", "r2", "rNew"]
        );
    }
}
