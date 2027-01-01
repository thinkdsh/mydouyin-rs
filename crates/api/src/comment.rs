//! 评论相关共享类型。
//!
//! Task 4 先提供 `PublishMention` 供 `core::verify::CommentDraft` 引用（避免前置类型缺失），
//! Task 6/7 在同一模块扩展评论解析、表情、发布 JS 与上传类型。

/// 评论发布时 @ 的用户。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishMention {
    pub user_id: String,
    pub sec_uid: String,
    pub nickname: String,
}
