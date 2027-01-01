//! 账号界面纯映射辅助：展示标签、当前账号高亮、登录提示与导入弹窗条件。

use mydouyin_core::runtime::{AccountView, LOGIN_SUCCESS_MESSAGE};

pub const MSG_BUSY_HINT: &str = "请在登录窗口完成扫码…";
pub const MSG_IMPORT_PLACEHOLDER: &str =
    "粘贴 Cookie 请求头 / Copy as cURL / Cookie-Editor JSON 数组";

/// 账号展示名：昵称优先，空则 uid，最后回退会话名。
pub fn account_display_name(a: &AccountView) -> String {
    let name = a.name.trim();
    let uid = a.uid.trim();
    if !name.is_empty() {
        name.to_string()
    } else if !uid.is_empty() {
        uid.to_string()
    } else {
        a.session.clone()
    }
}

/// 账号行标签：`name (uid)`（缺失字段自动省略）。
pub fn account_label(a: &AccountView) -> String {
    let name = a.name.trim();
    let uid = a.uid.trim();
    match (name.is_empty(), uid.is_empty()) {
        (false, false) => format!("{name} ({uid})"),
        (false, true) => name.to_string(),
        (true, false) => uid.to_string(),
        (true, true) => a.session.clone(),
    }
}

/// 账号头像占位：取展示名首字符（不加载远程图片）。
pub fn account_initial(a: &AccountView) -> String {
    account_display_name(a)
        .chars()
        .next()
        .map(|c| c.to_string())
        .unwrap_or_else(|| "?".to_string())
}

/// 账号是否当前账号（按 session 比较）。
pub fn is_current_account(account: &AccountView, current: Option<&AccountView>) -> bool {
    current.is_some_and(|c| c.session == account.session)
}

/// 登录提示条文案：空闲无消息不显示；忙碌无消息显示扫码提示；否则显示消息。
pub fn login_banner_text(busy: bool, message: Option<&str>) -> Option<String> {
    match message {
        Some(m) if !m.trim().is_empty() => Some(m.to_string()),
        _ if busy => Some(MSG_BUSY_HINT.to_string()),
        _ => None,
    }
}

/// 导入按钮是否可用：非忙碌且输入非空。
pub fn import_can_submit(busy: bool, text: &str) -> bool {
    !busy && !text.trim().is_empty()
}

/// 本次 LoginState 是否表示登录成功（UI 据此关闭导入弹窗并清空输入）。
pub fn import_submitted_successfully(busy: bool, message: Option<&str>) -> bool {
    !busy && message == Some(LOGIN_SUCCESS_MESSAGE)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn view(session: &str, uid: &str, name: &str) -> AccountView {
        AccountView {
            session: session.into(),
            uid: uid.into(),
            sec_uid: format!("sec-{uid}"),
            name: name.into(),
            avatar: String::new(),
        }
    }

    #[test]
    fn labels_fall_back_to_uid_or_session() {
        assert_eq!(account_label(&view("s1", "42", "alice")), "alice (42)");
        assert_eq!(account_label(&view("s1", "42", "  ")), "42");
        assert_eq!(account_label(&view("s1", "", "alice")), "alice");
        assert_eq!(account_label(&view("s1", "", "")), "s1");
        assert_eq!(account_display_name(&view("s1", "42", "alice")), "alice");
        assert_eq!(account_initial(&view("s1", "42", "alice")), "a");
        assert_eq!(account_initial(&view("s1", "", "")), "s");
    }

    #[test]
    fn current_account_highlight_matches_session() {
        let a = view("s1", "1", "one");
        let b = view("s2", "2", "two");
        assert!(is_current_account(&a, Some(&a)));
        assert!(!is_current_account(&b, Some(&a)));
        assert!(!is_current_account(&a, None));
    }

    #[test]
    fn login_banner_text_covers_busy_message_and_idle() {
        assert_eq!(login_banner_text(false, None), None);
        assert_eq!(login_banner_text(false, Some("  ")), None);
        assert_eq!(
            login_banner_text(false, Some("登录成功")),
            Some("登录成功".to_string())
        );
        assert_eq!(
            login_banner_text(true, None),
            Some(MSG_BUSY_HINT.to_string())
        );
        assert_eq!(
            login_banner_text(true, Some("正在验证 Cookie…")),
            Some("正在验证 Cookie…".to_string())
        );
    }

    #[test]
    fn import_submit_requires_content_and_not_busy() {
        assert!(import_can_submit(false, "sessionid=x"));
        assert!(!import_can_submit(true, "sessionid=x"));
        assert!(!import_can_submit(false, "   "));
        assert!(import_submitted_successfully(
            false,
            Some(LOGIN_SUCCESS_MESSAGE)
        ));
        assert!(!import_submitted_successfully(
            true,
            Some(LOGIN_SUCCESS_MESSAGE)
        ));
        assert!(!import_submitted_successfully(false, Some("失败")));
    }
}
