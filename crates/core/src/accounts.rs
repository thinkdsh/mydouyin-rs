//! 多账号存储：DPAPI 加密的账号列表、按账号 Cookie（单一事实来源）与当前账号镜像。
//!
//! 文件布局（全部经 [`crate::secure`] DPAPI 加密，绑定当前 Windows 用户）：
//! - `accounts.json`：账号列表与当前会话；
//! - `account-cookies/<session>.json`：各账号 Cookie（`Vec<Cookie>`）；
//! - `cookies.json`：当前账号 Cookie 的镜像（兼容旧版本/PRD §7.4 表）；
//! - `webview/<session>/`：WebView2 用户数据目录（由 web 层使用）。
//!
//! 兼容 M0 `login_probe` 旧格式：`accounts.json` 为简单数组、`cookies.json` 为
//! `Vec<{name,value}>`，在加载时迁移到 `default` 会话（不删除旧文件）。

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::cookies::{self, Cookie};
use crate::secure::{read_private, write_private};

static SESSION_COUNTER: AtomicU64 = AtomicU64::new(0);
const ACCOUNTS_FILE: &str = "accounts.json";
const CURRENT_COOKIES_FILE: &str = "cookies.json";
const ACCOUNT_COOKIES_DIR: &str = "account-cookies";
const WEBVIEW_DIR: &str = "webview";
const LEGACY_SESSION: &str = "default";
const INVALID_SESSION_ERR: &str = "账号会话名无效";

/// 会话名必须是 `[A-Za-z0-9_-]+`（非空，不含 `..`/路径分隔符等），用于安全拼接路径。
pub fn is_valid_session(session: &str) -> bool {
    !session.is_empty()
        && session
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Account {
    pub session: String,
    pub uid: String,
    pub sec_uid: String,
    pub name: String,
    pub avatar: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Accounts {
    #[serde(default)]
    pub current: String,
    #[serde(default)]
    pub list: Vec<Account>,
}

fn same_identity(a: &Account, b: &Account) -> bool {
    if !a.sec_uid.trim().is_empty() && !b.sec_uid.trim().is_empty() {
        return a.sec_uid == b.sec_uid;
    }
    if !a.uid.trim().is_empty() && !b.uid.trim().is_empty() {
        return a.uid == b.uid;
    }
    false
}

impl Accounts {
    /// 生成未占用的会话名：`douyin-account-<16 hex>`，由纳秒时间 + pid + 计数器经 SHA-256 生成。
    pub fn new_session(&self) -> String {
        loop {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let counter = SESSION_COUNTER.fetch_add(1, Ordering::Relaxed);
            let input = format!("{nanos}|{}|{counter}", std::process::id());
            let digest = Sha256::digest(input.as_bytes());
            let mut hex = String::with_capacity(16);
            for b in &digest[..8] {
                use std::fmt::Write as _;
                let _ = write!(&mut hex, "{b:02x}");
            }
            let name = format!("douyin-account-{hex}");
            if name != self.current && self.index_of(&name).is_none() {
                return name;
            }
        }
    }

    pub fn index_of(&self, session: &str) -> Option<usize> {
        self.list.iter().position(|a| a.session == session)
    }

    /// 记住 account（同会话覆盖，同 sec_uid/uid 的其他会话去重），返回被丢弃的 session 列表。
    pub fn remember(&mut self, account: Account) -> Vec<String> {
        let mut dropped: Vec<String> = Vec::new();
        self.list.retain(|o| {
            if o.session != account.session && same_identity(o, &account) {
                dropped.push(o.session.clone());
                false
            } else {
                true
            }
        });
        if let Some(idx) = self.index_of(&account.session) {
            self.list[idx] = account;
        } else {
            self.list.push(account);
        }
        dropped
    }

    /// 从列表移除 session；若移除的是当前会话则回退到列表第一个并返回其 session，否则返回 None。
    pub fn remove(&mut self, session: &str) -> Option<String> {
        self.list.retain(|a| a.session != session);
        if self.current == session {
            if let Some(next) = self.list.first() {
                self.current = next.session.clone();
                Some(next.session.clone())
            } else {
                self.current.clear();
                None
            }
        } else {
            None
        }
    }

    /// 清洗损坏/手改文件：丢弃空 uid/sec_uid/空/重复 session；current 失效时回退第一个。
    pub fn valid(self) -> Self {
        let mut out = Accounts {
            current: self.current,
            list: Vec::new(),
        };
        for acc in self.list {
            if !is_valid_session(&acc.session)
                || acc.uid.trim().is_empty()
                || acc.sec_uid.trim().is_empty()
            {
                continue;
            }
            if out.index_of(&acc.session).is_some() {
                continue;
            }
            out.list.push(acc);
        }
        if out.current.is_empty()
            || !is_valid_session(&out.current)
            || out.index_of(&out.current).is_none()
        {
            out.current = out
                .list
                .first()
                .map(|a| a.session.clone())
                .unwrap_or_default();
        }
        out
    }
}

#[derive(Debug, Clone)]
pub struct AccountStore {
    dir: PathBuf,
}

#[derive(Debug, Deserialize)]
struct LegacyAccount {
    #[serde(default)]
    uid: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    avatar: String,
    #[serde(default)]
    current: bool,
}

impl AccountStore {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    pub fn accounts_path(&self) -> PathBuf {
        self.dir.join(ACCOUNTS_FILE)
    }

    /// 各账号 Cookie 文件路径；会话名非法时拒绝（返回 `Err`），避免路径穿越。
    pub fn account_cookies_path(&self, session: &str) -> Result<PathBuf, String> {
        if !is_valid_session(session) {
            return Err(INVALID_SESSION_ERR.to_string());
        }
        Ok(self
            .dir
            .join(ACCOUNT_COOKIES_DIR)
            .join(format!("{session}.json")))
    }

    pub fn current_cookies_path(&self) -> PathBuf {
        self.dir.join(CURRENT_COOKIES_FILE)
    }

    /// 各账号 WebView 用户数据目录；会话名非法时拒绝（返回 `Err`）。
    pub fn webview_dir(&self, session: &str) -> Result<PathBuf, String> {
        if !is_valid_session(session) {
            return Err(INVALID_SESSION_ERR.to_string());
        }
        Ok(self.dir.join(WEBVIEW_DIR).join(session))
    }

    /// 删除指定会话的 WebView2 用户数据目录（仅在页面宿主已关闭并排空后调用）。
    pub fn remove_webview_dir(&self, session: &str) -> bool {
        match self.webview_dir(session) {
            Ok(dir) => match std::fs::remove_dir_all(&dir) {
                Ok(()) => true,
                Err(e) => e.kind() == std::io::ErrorKind::NotFound,
            },
            Err(_) => false,
        }
    }

    pub fn load_accounts(&self) -> Accounts {
        let Ok(raw) = read_private(&self.accounts_path()) else {
            return Accounts::default();
        };
        let Ok(value) = serde_json::from_slice::<serde_json::Value>(&raw) else {
            return Accounts::default();
        };
        if value.is_array() {
            let legacy: Vec<LegacyAccount> = serde_json::from_value(value).unwrap_or_default();
            return migrate_legacy_accounts(legacy);
        }
        serde_json::from_value::<Accounts>(value)
            .unwrap_or_default()
            .valid()
    }

    pub fn save_accounts(&self, a: &Accounts) -> Result<(), String> {
        self.write_accounts(a)
    }

    fn write_accounts(&self, a: &Accounts) -> Result<(), String> {
        validate_accounts(a)?;
        let bytes = serde_json::to_vec(a).map_err(|e| format!("encode accounts: {e}"))?;
        write_private(&self.accounts_path(), &bytes).map_err(|e| format!("write accounts: {e}"))
    }

    /// 读取账号 Cookie；`default` 会话在 `account-cookies/default.json` 不存在时，
    /// 仅当当前镜像仍是 M0 旧格式时回退旧 `cookies.json`（绝不把已覆盖的新格式镜像当作旧账号 Cookie）。
    pub fn load_cookies(&self, session: &str) -> Result<Vec<Cookie>, String> {
        let path = self.account_cookies_path(session)?;
        if path.exists() {
            let raw = read_private(&path).map_err(|e| format!("read account cookies: {e}"))?;
            let mut list: Vec<Cookie> =
                serde_json::from_slice(&raw).map_err(|_| "账号 Cookie 数据格式无效".to_string())?;
            normalize_loaded_cookies(&mut list);
            return Ok(list);
        }
        if session == LEGACY_SESSION {
            let raw = read_private(&self.current_cookies_path())
                .map_err(|e| format!("read cookies: {e}"))?;
            if !mirror_is_legacy_cookie_json(&raw) {
                return Err("账号 Cookie 不存在".to_string());
            }
            let mut list: Vec<Cookie> =
                serde_json::from_slice(&raw).map_err(|_| "Cookie 数据格式无效".to_string())?;
            normalize_loaded_cookies(&mut list);
            return Ok(list);
        }
        Err("账号 Cookie 不存在".to_string())
    }

    /// 覆盖指定会话的 Cookie 文件（不从 `accounts.json` 改动账号元数据或当前会话）。
    /// `sync_mirror=true` 时同时刷新当前账号镜像 `cookies.json`。
    pub fn save_cookies(
        &self,
        session: &str,
        cookies: &[Cookie],
        sync_mirror: bool,
    ) -> Result<(), String> {
        if !is_valid_session(session) {
            return Err(INVALID_SESSION_ERR.to_string());
        }
        let bytes = serde_json::to_vec(cookies).map_err(|e| format!("encode cookies: {e}"))?;
        write_private(&self.account_cookies_path(session)?, &bytes)
            .map_err(|e| format!("write account cookies: {e}"))?;
        if sync_mirror {
            write_private(&self.current_cookies_path(), &bytes)
                .map_err(|e| format!("write current cookies: {e}"))?;
        }
        Ok(())
    }

    /// 在覆盖当前镜像前，把 M0 旧 `cookies.json` 落到 `account-cookies/default.json`，
    /// 仅当 `default` 仍在账号列表中且其独立 Cookie 文件缺失、镜像仍为旧格式时执行。
    fn materialize_legacy_cookies(&self, accs: &Accounts) -> Result<(), String> {
        if accs.index_of(LEGACY_SESSION).is_none() {
            return Ok(());
        }
        let target = self.account_cookies_path(LEGACY_SESSION)?;
        if target.exists() {
            return Ok(());
        }
        let Ok(raw) = read_private(&self.current_cookies_path()) else {
            return Ok(());
        };
        if !mirror_is_legacy_cookie_json(&raw) {
            return Ok(());
        }
        let mut list: Vec<Cookie> =
            serde_json::from_slice(&raw).map_err(|_| "Cookie 数据格式无效".to_string())?;
        normalize_loaded_cookies(&mut list);
        let bytes = serde_json::to_vec(&list).map_err(|e| format!("encode cookies: {e}"))?;
        write_private(&target, &bytes).map_err(|e| format!("write account cookies: {e}"))
    }

    pub fn cookie_header(&self, session: &str) -> Option<String> {
        let list = self.load_cookies(session).ok()?;
        let header = cookies::cookie_header(&list);
        if header.is_empty() {
            None
        } else {
            Some(header)
        }
    }

    /// 新增或更新账号：设置当前会话、去重同身份旧会话、写入 Cookie/账号/镜像并清理旧会话文件。
    pub fn upsert(
        &self,
        accs: &mut Accounts,
        account: Account,
        cookies: &[Cookie],
    ) -> Result<Vec<String>, String> {
        validate_accounts(accs)?;
        if !is_valid_session(&account.session) {
            return Err(INVALID_SESSION_ERR.to_string());
        }
        self.materialize_legacy_cookies(accs)?;
        let session = account.session.clone();
        let dropped = accs.remember(account);
        accs.current = session.clone();
        let cookie_bytes =
            serde_json::to_vec(cookies).map_err(|e| format!("encode cookies: {e}"))?;
        write_private(&self.account_cookies_path(&session)?, &cookie_bytes)
            .map_err(|e| format!("write account cookies: {e}"))?;
        self.write_accounts(accs)?;
        write_private(&self.current_cookies_path(), &cookie_bytes)
            .map_err(|e| format!("write current cookies: {e}"))?;
        // 只清理 Cookie 文件；WebView 目录必须等 runtime 关闭并排空页面宿主后再由后台
        // 线程删除（见 runtime `close_page_and_remove`），否则锁定的 profile 文件会残留。
        for old in &dropped {
            if let Ok(path) = self.account_cookies_path(old) {
                let _ = std::fs::remove_file(path);
            }
        }
        Ok(dropped)
    }

    /// 切换当前账号并同步当前镜像 `cookies.json`。
    pub fn switch(&self, accs: &mut Accounts, session: &str) -> Result<(), String> {
        validate_accounts(accs)?;
        if !is_valid_session(session) {
            return Err(INVALID_SESSION_ERR.to_string());
        }
        if accs.index_of(session).is_none() {
            return Err("账号不存在".to_string());
        }
        self.materialize_legacy_cookies(accs)?;
        let cookies = self.load_cookies(session)?;
        let bytes = serde_json::to_vec(&cookies).map_err(|e| format!("encode cookies: {e}"))?;
        write_private(&self.current_cookies_path(), &bytes)
            .map_err(|e| format!("write current cookies: {e}"))?;
        let mut next = accs.clone();
        next.current = session.to_string();
        self.write_accounts(&next)?;
        *accs = next;
        Ok(())
    }

    /// 删除账号（含其 Cookie 文件与 WebView 目录）；仅允许删除列表中存在的账号。
    /// 若删除当前账号则切到列表第一个并更新镜像。
    pub fn remove(&self, accs: &mut Accounts, session: &str) -> Result<Option<String>, String> {
        validate_accounts(accs)?;
        if !is_valid_session(session) {
            return Err(INVALID_SESSION_ERR.to_string());
        }
        if accs.index_of(session).is_none() {
            return Err("账号不存在".to_string());
        }
        self.materialize_legacy_cookies(accs)?;
        let was_current = accs.current == session;
        let mut next = accs.clone();
        let next_session = next.remove(session);
        if was_current {
            if let Some(ns) = next_session.as_deref() {
                let cookies = self.load_cookies(ns)?;
                let bytes =
                    serde_json::to_vec(&cookies).map_err(|e| format!("encode cookies: {e}"))?;
                write_private(&self.current_cookies_path(), &bytes)
                    .map_err(|e| format!("write current cookies: {e}"))?;
            } else {
                let _ = std::fs::remove_file(self.current_cookies_path());
            }
        }
        self.write_accounts(&next)?;
        let _ = std::fs::remove_file(self.account_cookies_path(session)?);
        // WebView 目录由 runtime 在页面宿主关闭并排空后删除（不在此处删除）。
        *accs = next;
        Ok(next_session)
    }

    /// 退出当前登录：删除当前账号与其页面会话；有其他账号则切到第一个，否则清空账号与镜像。
    pub fn logout(&self, accs: &mut Accounts) -> Result<(), String> {
        validate_accounts(accs)?;
        let current = accs.current.clone();
        if current.is_empty() {
            if accs.list.is_empty() {
                let _ = std::fs::remove_file(self.current_cookies_path());
            }
            return self.write_accounts(accs);
        }
        if !is_valid_session(&current) {
            return Err(INVALID_SESSION_ERR.to_string());
        }
        self.materialize_legacy_cookies(accs)?;
        let mut next = accs.clone();
        let next_session = next.remove(&current);
        if let Some(ns) = next_session.as_deref() {
            let cookies = self.load_cookies(ns)?;
            let bytes = serde_json::to_vec(&cookies).map_err(|e| format!("encode cookies: {e}"))?;
            write_private(&self.current_cookies_path(), &bytes)
                .map_err(|e| format!("write current cookies: {e}"))?;
        } else {
            let _ = std::fs::remove_file(self.current_cookies_path());
        }
        self.write_accounts(&next)?;
        let _ = std::fs::remove_file(self.account_cookies_path(&current)?);
        // WebView 目录由 runtime 在页面宿主关闭并排空后删除（不在此处删除）。
        *accs = next;
        Ok(())
    }
}

fn validate_accounts(a: &Accounts) -> Result<(), String> {
    if !a.current.is_empty() && !is_valid_session(&a.current) {
        return Err(INVALID_SESSION_ERR.to_string());
    }
    if a.list.iter().any(|acc| !is_valid_session(&acc.session)) {
        return Err(INVALID_SESSION_ERR.to_string());
    }
    Ok(())
}

/// 判断 `cookies.json` 是否为 M0 旧格式（`Vec<{name,value}>`，无 `domain`/`path` 字段）。
fn mirror_is_legacy_cookie_json(raw: &[u8]) -> bool {
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(raw) else {
        return false;
    };
    let Some(items) = value.as_array() else {
        return false;
    };
    items.iter().all(|item| {
        item.as_object()
            .is_some_and(|obj| !obj.contains_key("domain") && !obj.contains_key("path"))
    })
}

fn migrate_legacy_accounts(list: Vec<LegacyAccount>) -> Accounts {
    let chosen = list.iter().find(|a| a.current).or_else(|| list.first());
    let Some(legacy) = chosen else {
        return Accounts::default();
    };
    if legacy.uid.trim().is_empty() {
        return Accounts::default();
    }
    let account = Account {
        session: LEGACY_SESSION.to_string(),
        uid: legacy.uid.clone(),
        sec_uid: legacy.uid.clone(),
        name: legacy.name.clone(),
        avatar: legacy.avatar.clone(),
    };
    Accounts {
        current: LEGACY_SESSION.to_string(),
        list: vec![account],
    }
    .valid()
}

fn normalize_loaded_cookies(list: &mut Vec<Cookie>) {
    for c in list.iter_mut() {
        if c.domain.trim().is_empty() {
            c.domain = ".douyin.com".into();
        }
        if c.path.trim().is_empty() {
            c.path = "/".into();
        }
    }
    // 损坏/手改的 Cookie 文件同样拒绝控制字符值/非法名（防止请求头注入）。
    list.retain(|c| {
        !c.name.trim().is_empty()
            && cookies::valid_cookie_name(&c.name)
            && cookies::valid_cookie_value(&c.value)
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "mydouyin-accounts-test-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn account(session: &str, uid: &str, sec_uid: &str, name: &str) -> Account {
        Account {
            session: session.into(),
            uid: uid.into(),
            sec_uid: sec_uid.into(),
            name: name.into(),
            avatar: String::new(),
        }
    }

    fn sample_cookies(sessionid: &str) -> Vec<Cookie> {
        vec![
            Cookie {
                name: "sessionid".into(),
                value: sessionid.into(),
                domain: ".douyin.com".into(),
                path: "/".into(),
                expires: 0,
                secure: false,
                http_only: true,
            },
            Cookie {
                name: "ttwid".into(),
                value: "tt".into(),
                domain: ".douyin.com".into(),
                path: "/".into(),
                expires: 0,
                secure: false,
                http_only: false,
            },
        ]
    }

    fn read_mirror_header(store: &AccountStore) -> String {
        let raw = read_private(&store.current_cookies_path()).unwrap();
        let list: Vec<Cookie> = serde_json::from_slice(&raw).unwrap();
        cookies::cookie_header(&list)
    }

    #[test]
    fn new_session_is_unique_and_well_formed() {
        let mut accs = Accounts::default();
        let a = accs.new_session();
        assert!(a.starts_with("douyin-account-"));
        assert_eq!(a.len(), "douyin-account-".len() + 16);
        assert!(a["douyin-account-".len()..]
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()));
        accs.current = a.clone();
        let other = accs.new_session();
        accs.list.push(account(&other, "1", "s1", "one"));
        let b = accs.new_session();
        assert_ne!(a, b);
        assert_ne!(b, other);
    }

    #[test]
    fn remember_dedupes_by_sec_uid_or_uid_and_updates_in_place() {
        let mut accs = Accounts::default();
        accs.list.push(account("s1", "100", "SEC1", "old"));
        accs.list.push(account("s2", "200", "SEC2", "other"));
        let dropped = accs.remember(account("s3", "100", "SEC1", "new"));
        assert_eq!(dropped, vec!["s1"]);
        assert_eq!(accs.list.len(), 2);
        assert_eq!(accs.list[0].session, "s2");
        assert_eq!(accs.list[1].session, "s3");
        assert_eq!(accs.list[1].name, "new");

        // 空 sec_uid 时按 uid 去重。
        let mut accs2 = Accounts::default();
        accs2.list.push(account("a", "7", "", "x"));
        let dropped = accs2.remember(account("b", "7", "", "y"));
        assert_eq!(dropped, vec!["a"]);
        assert_eq!(accs2.list.len(), 1);
        assert_eq!(accs2.list[0].session, "b");

        // 同 session 更新不产生 dropped。
        let dropped = accs2.remember(account("b", "7", "", "z"));
        assert!(dropped.is_empty());
        assert_eq!(accs2.list[0].name, "z");
    }

    #[test]
    fn valid_drops_invalid_and_duplicate_sessions_and_fixes_current() {
        let accs = Accounts {
            current: "missing".into(),
            list: vec![
                account("s1", "1", "SEC1", "one"),
                account("s1", "2", "SEC2", "dup"),
                account("", "3", "SEC3", "no session"),
                account("s2", "", "SEC4", "no uid"),
                account("s3", "5", "", "no sec"),
                account("s4", "6", "SEC6", "good"),
            ],
        };
        let valid = accs.valid();
        assert_eq!(valid.list.len(), 2);
        assert_eq!(valid.list[0].session, "s1");
        assert_eq!(valid.list[1].session, "s4");
        assert_eq!(valid.current, "s1");

        let empty = Accounts {
            current: "x".into(),
            list: vec![],
        }
        .valid();
        assert_eq!(empty.current, "");
        assert!(empty.list.is_empty());
    }

    #[test]
    fn remove_state_machine_falls_back_to_first_or_clears() {
        let mut accs = Accounts {
            current: "b".into(),
            list: vec![
                account("a", "1", "S1", "a"),
                account("b", "2", "S2", "b"),
                account("c", "3", "S3", "c"),
            ],
        };
        // 删除非当前：不改变 current，返回 None。
        assert_eq!(accs.remove("c"), None);
        assert_eq!(accs.current, "b");
        // 删除当前：回退第一个。
        assert_eq!(accs.remove("b"), Some("a".into()));
        assert_eq!(accs.current, "a");
        assert_eq!(accs.remove("a"), None);
        assert_eq!(accs.current, "");
        assert!(accs.list.is_empty());
    }

    #[test]
    fn upsert_writes_dpapi_files_without_plaintext_sessionid() {
        let dir = temp_dir("dpapi");
        let store = AccountStore::new(&dir);
        let mut accs = Accounts::default();
        let secret = "SENTINEL_SESSIONID_SECRET_VALUE";
        let session = accs.new_session();
        let dropped = store
            .upsert(
                &mut accs,
                account(&session, "42", "SEC42", "alice"),
                &sample_cookies(secret),
            )
            .unwrap();
        assert!(dropped.is_empty());
        assert_eq!(accs.current, session);

        for path in [
            store.accounts_path(),
            store.account_cookies_path(&session).unwrap(),
            store.current_cookies_path(),
        ] {
            let raw = std::fs::read(&path).unwrap();
            assert!(!raw.windows(secret.len()).any(|w| w == secret.as_bytes()));
        }

        let loaded = store.load_accounts();
        assert_eq!(loaded.current, session);
        assert_eq!(loaded.list.len(), 1);
        assert_eq!(
            store.load_cookies(&session).unwrap(),
            sample_cookies(secret)
        );
        assert_eq!(
            store.cookie_header(&session).unwrap(),
            format!("sessionid={secret}; ttwid=tt")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn upsert_dedupes_same_sec_uid_and_cleans_old_files() {
        let dir = temp_dir("dedupe");
        let store = AccountStore::new(&dir);
        let mut accs = Accounts::default();

        let s1 = accs.new_session();
        store
            .upsert(
                &mut accs,
                account(&s1, "42", "SEC42", "alice"),
                &sample_cookies("old"),
            )
            .unwrap();
        std::fs::create_dir_all(store.webview_dir(&s1).unwrap()).unwrap();
        assert!(store.webview_dir(&s1).unwrap().is_dir());

        let s2 = accs.new_session();
        let dropped = store
            .upsert(
                &mut accs,
                account(&s2, "42", "SEC42", "alice2"),
                &sample_cookies("new"),
            )
            .unwrap();
        assert_eq!(dropped, vec![s1.clone()]);
        assert_eq!(accs.current, s2);
        assert_eq!(accs.list.len(), 1);
        assert_eq!(accs.list[0].session, s2);
        assert!(!store.account_cookies_path(&s1).unwrap().exists());
        // upsert 不再在 store 内删除 WebView 目录：留给 runtime 关闭页面宿主后清理。
        assert!(store.webview_dir(&s1).unwrap().is_dir());
        assert!(store.remove_webview_dir(&s1));
        assert!(!store.webview_dir(&s1).unwrap().exists());
        assert_eq!(read_mirror_header(&store), "sessionid=new; ttwid=tt");
        assert_eq!(store.load_accounts().current, s2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn switch_remove_logout_sync_mirror() {
        let dir = temp_dir("machine");
        let store = AccountStore::new(&dir);
        let mut accs = Accounts::default();
        let s1 = accs.new_session();
        store
            .upsert(
                &mut accs,
                account(&s1, "1", "SEC1", "one"),
                &sample_cookies("c1"),
            )
            .unwrap();
        let s2 = accs.new_session();
        store
            .upsert(
                &mut accs,
                account(&s2, "2", "SEC2", "two"),
                &sample_cookies("c2"),
            )
            .unwrap();
        assert_eq!(accs.list.len(), 2);
        assert_eq!(accs.current, s2);

        // 切换：镜像同步为 s1。
        store.switch(&mut accs, &s1).unwrap();
        assert_eq!(accs.current, s1);
        assert_eq!(read_mirror_header(&store), "sessionid=c1; ttwid=tt");
        assert_eq!(store.load_accounts().current, s1);

        // 删除非当前账号：current/镜像不变。
        let next = store.remove(&mut accs, &s2).unwrap();
        assert_eq!(next, None);
        assert_eq!(accs.current, s1);
        assert_eq!(accs.list.len(), 1);
        assert!(!store.account_cookies_path(&s2).unwrap().exists());
        assert_eq!(read_mirror_header(&store), "sessionid=c1; ttwid=tt");

        // 退出最后一个账号：清空列表/current、删除镜像。
        store.logout(&mut accs).unwrap();
        assert!(accs.list.is_empty());
        assert_eq!(accs.current, "");
        assert!(!store.current_cookies_path().exists());
        assert!(!store.account_cookies_path(&s1).unwrap().exists());
        let loaded = store.load_accounts();
        assert!(loaded.list.is_empty());
        assert_eq!(loaded.current, "");

        // 无账号时退出：即使存在遗留镜像也清理并写空账号。
        write_private(&store.current_cookies_path(), b"[]").unwrap();
        store.logout(&mut accs).unwrap();
        assert!(!store.current_cookies_path().exists());
        assert!(store.load_accounts().list.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn logout_with_other_accounts_switches_to_first() {
        let dir = temp_dir("logout");
        let store = AccountStore::new(&dir);
        let mut accs = Accounts::default();
        let s1 = accs.new_session();
        store
            .upsert(
                &mut accs,
                account(&s1, "1", "SEC1", "one"),
                &sample_cookies("c1"),
            )
            .unwrap();
        let s2 = accs.new_session();
        store
            .upsert(
                &mut accs,
                account(&s2, "2", "SEC2", "two"),
                &sample_cookies("c2"),
            )
            .unwrap();
        store.logout(&mut accs).unwrap();
        assert_eq!(accs.current, s1);
        assert_eq!(accs.list.len(), 1);
        assert_eq!(accs.list[0].session, s1);
        assert!(!store.account_cookies_path(&s2).unwrap().exists());
        assert_eq!(read_mirror_header(&store), "sessionid=c1; ttwid=tt");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn remove_current_account_switches_mirror_to_next() {
        let dir = temp_dir("remove-current");
        let store = AccountStore::new(&dir);
        let mut accs = Accounts::default();
        let s1 = accs.new_session();
        store
            .upsert(
                &mut accs,
                account(&s1, "1", "SEC1", "one"),
                &sample_cookies("c1"),
            )
            .unwrap();
        let s2 = accs.new_session();
        store
            .upsert(
                &mut accs,
                account(&s2, "2", "SEC2", "two"),
                &sample_cookies("c2"),
            )
            .unwrap();
        let next = store.remove(&mut accs, &s2).unwrap();
        assert_eq!(next, Some(s1.clone()));
        assert_eq!(accs.current, s1);
        assert_eq!(read_mirror_header(&store), "sessionid=c1; ttwid=tt");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_m0_files_migrate_on_load() {
        let dir = temp_dir("legacy");
        let store = AccountStore::new(&dir);
        let legacy_accounts = r#"[{"uid":"12345","name":"Legacy","avatar":"https://a.example/x.png","current":true}]"#;
        write_private(&store.accounts_path(), legacy_accounts.as_bytes()).unwrap();
        let legacy_cookies = r#"[{"name":"sessionid","value":"legacy_secret"},{"name":"ttwid","value":"legacy_tt"}]"#;
        write_private(&store.current_cookies_path(), legacy_cookies.as_bytes()).unwrap();

        let accounts = store.load_accounts();
        assert_eq!(accounts.current, "default");
        assert_eq!(accounts.list.len(), 1);
        let acc = &accounts.list[0];
        assert_eq!(acc.session, "default");
        assert_eq!(acc.uid, "12345");
        assert_eq!(acc.sec_uid, "12345");
        assert_eq!(acc.name, "Legacy");
        assert_eq!(acc.avatar, "https://a.example/x.png");

        let cookies = store.load_cookies("default").unwrap();
        assert_eq!(cookies.len(), 2);
        assert_eq!(cookies[0].name, "sessionid");
        assert_eq!(cookies[0].value, "legacy_secret");
        assert_eq!(cookies[0].domain, ".douyin.com");
        assert_eq!(cookies[0].path, "/");
        assert_eq!(
            store.cookie_header("default").unwrap(),
            "sessionid=legacy_secret; ttwid=legacy_tt"
        );

        // 迁移后可通过 upsert 落新结构（account-cookies/<session>.json），旧文件不再作为来源。
        let mut accs = accounts;
        let account = account("default", "12345", "12345", "Legacy");
        store.upsert(&mut accs, account, &cookies).unwrap();
        assert!(store.account_cookies_path("default").unwrap().exists());
        assert_eq!(store.load_cookies("default").unwrap(), cookies);
        assert_eq!(store.load_accounts().current, "default");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_account_cookies_survive_adding_and_switching_to_new_account() {
        let dir = temp_dir("legacy-add");
        let store = AccountStore::new(&dir);
        // M0 旧状态：accounts.json 为数组，cookies.json 为 account A 的旧格式 Cookie。
        let legacy_accounts = r#"[{"uid":"111","name":"LegacyA","avatar":"","current":true}]"#;
        write_private(&store.accounts_path(), legacy_accounts.as_bytes()).unwrap();
        let legacy_cookies =
            r#"[{"name":"sessionid","value":"legacyA"},{"name":"ttwid","value":"ttA"}]"#;
        write_private(&store.current_cookies_path(), legacy_cookies.as_bytes()).unwrap();

        let mut accs = store.load_accounts();
        assert_eq!(accs.current, "default");
        assert_eq!(accs.list.len(), 1);
        assert_eq!(
            store.cookie_header("default").unwrap(),
            "sessionid=legacyA; ttwid=ttA"
        );

        // 添加账号 B：覆盖镜像前先把 A 的旧 Cookie 物化到 account-cookies/default.json。
        let sb = accs.new_session();
        store
            .upsert(
                &mut accs,
                account(&sb, "222", "SEC222", "B"),
                &sample_cookies("newB"),
            )
            .unwrap();
        assert_eq!(accs.current, sb);
        assert_eq!(accs.list.len(), 2);
        assert!(store.account_cookies_path("default").unwrap().exists());
        assert_eq!(read_mirror_header(&store), "sessionid=newB; ttwid=tt");
        // A 的 Cookie 仍可读取，且不是已被覆盖的 B 镜像。
        let a_cookies = store.load_cookies("default").unwrap();
        assert_eq!(
            cookies::cookie_header(&a_cookies),
            "sessionid=legacyA; ttwid=ttA"
        );

        // 切回 A：镜像恢复为 A。
        store.switch(&mut accs, "default").unwrap();
        assert_eq!(accs.current, "default");
        assert_eq!(read_mirror_header(&store), "sessionid=legacyA; ttwid=ttA");
        assert_eq!(store.load_cookies("default").unwrap(), a_cookies);

        // 切到 B 后退登 B：A 保留，镜像与账号列表回到 A。
        store.switch(&mut accs, &sb).unwrap();
        store.logout(&mut accs).unwrap();
        assert_eq!(accs.current, "default");
        assert_eq!(accs.list.len(), 1);
        assert_eq!(accs.list[0].session, "default");
        assert!(!store.account_cookies_path(&sb).unwrap().exists());
        assert_eq!(store.load_cookies("default").unwrap(), a_cookies);
        assert_eq!(read_mirror_header(&store), "sessionid=legacyA; ttwid=ttA");
        let loaded = store.load_accounts();
        assert_eq!(loaded.current, "default");
        assert_eq!(loaded.list.len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_fallback_never_serves_new_format_mirror_from_another_account() {
        let dir = temp_dir("legacy-wrong-mirror");
        let store = AccountStore::new(&dir);
        let mut accs = Accounts {
            current: "default".into(),
            list: vec![account("default", "111", "111", "A")],
        };
        // 模拟旧缺陷：新格式镜像已被其它账号写入，而 default.json 缺失。
        let bytes = serde_json::to_vec(&sample_cookies("otherB")).unwrap();
        write_private(&store.current_cookies_path(), &bytes).unwrap();
        assert!(store.load_cookies("default").is_err());

        // upsert 不会把已被覆盖的新格式镜像误迁移为 default 的 Cookie。
        let sb = accs.new_session();
        store
            .upsert(
                &mut accs,
                account(&sb, "222", "SEC222", "B"),
                &sample_cookies("newB"),
            )
            .unwrap();
        assert!(!store.account_cookies_path("default").unwrap().exists());
        assert!(store.load_cookies("default").is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn invalid_and_traversal_sessions_are_rejected() {
        let dir = temp_dir("traversal");
        let store = AccountStore::new(&dir);
        for bad in [
            "../accounts",
            "..",
            ".",
            "a/b",
            "a\\b",
            "",
            "x.y",
            "a b",
            "../../evil",
        ] {
            assert!(!is_valid_session(bad), "should reject {bad:?}");
            assert!(store.account_cookies_path(bad).is_err());
            assert!(store.webview_dir(bad).is_err());
            assert!(store.load_cookies(bad).is_err());
        }
        assert!(is_valid_session("default"));
        assert!(is_valid_session("douyin-account-0123456789abcdef"));
        assert!(is_valid_session("ok_session-1"));

        // accounts.json 中的恶意 session 在加载/清洗时被丢弃。
        let malicious = Accounts {
            current: "../accounts".into(),
            list: vec![
                account("../accounts", "1", "SEC1", "evil"),
                account("ok-session_1", "2", "SEC2", "ok"),
            ],
        };
        let valid = malicious.clone().valid();
        assert_eq!(valid.list.len(), 1);
        assert_eq!(valid.list[0].session, "ok-session_1");
        assert_eq!(valid.current, "ok-session_1");

        // 公开 store API 拒绝写入/操作非法会话名。
        let mut accs = Accounts {
            current: "ok-session_1".into(),
            list: vec![account("ok-session_1", "2", "SEC2", "ok")],
        };
        assert!(store.save_accounts(&malicious).is_err());
        assert!(store
            .upsert(
                &mut accs,
                account("../evil", "3", "SEC3", "evil"),
                &sample_cookies("x"),
            )
            .is_err());
        assert!(store.switch(&mut accs, "../accounts").is_err());
        assert!(store.remove(&mut accs, "../accounts").is_err());
        assert_eq!(accs.list.len(), 1);
        assert!(!dir.join("accounts.json.tmp").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn remove_unknown_session_is_rejected_without_touching_files() {
        let dir = temp_dir("remove-unknown");
        let store = AccountStore::new(&dir);
        let mut accs = Accounts::default();
        let s1 = accs.new_session();
        store
            .upsert(
                &mut accs,
                account(&s1, "1", "SEC1", "one"),
                &sample_cookies("c1"),
            )
            .unwrap();

        // 不在账号列表中的会话（文件可能存在）：remove 拒绝且不删除任何文件。
        let ghost = "ghost-session";
        let ghost_cookie = store.account_cookies_path(ghost).unwrap();
        write_private(&ghost_cookie, b"[]").unwrap();
        let ghost_dir = store.webview_dir(ghost).unwrap();
        std::fs::create_dir_all(&ghost_dir).unwrap();

        assert!(store.remove(&mut accs, ghost).is_err());
        assert!(ghost_cookie.exists());
        assert!(ghost_dir.is_dir());
        assert_eq!(accs.list.len(), 1);
        assert_eq!(accs.current, s1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn store_mutations_leave_webview_dirs_for_runtime_cleanup() {
        let dir = temp_dir("webview-deferred");
        let store = AccountStore::new(&dir);
        let mut accs = Accounts::default();
        let s1 = accs.new_session();
        store
            .upsert(
                &mut accs,
                account(&s1, "1", "SEC1", "one"),
                &sample_cookies("c1"),
            )
            .unwrap();
        let s2 = accs.new_session();
        store
            .upsert(
                &mut accs,
                account(&s2, "2", "SEC2", "two"),
                &sample_cookies("c2"),
            )
            .unwrap();
        std::fs::create_dir_all(store.webview_dir(&s1).unwrap()).unwrap();
        std::fs::create_dir_all(store.webview_dir(&s2).unwrap()).unwrap();

        // 删除非当前账号：Cookie 文件删除，WebView 目录保留待后台清理。
        store.remove(&mut accs, &s1).unwrap();
        assert!(!store.account_cookies_path(&s1).unwrap().exists());
        assert!(store.webview_dir(&s1).unwrap().is_dir());

        // 退出登录：Cookie 文件删除，WebView 目录同样保留待关闭宿主后清理。
        store.logout(&mut accs).unwrap();
        assert!(!store.account_cookies_path(&s2).unwrap().exists());
        assert!(store.webview_dir(&s2).unwrap().is_dir());

        assert!(store.remove_webview_dir(&s1));
        assert!(store.remove_webview_dir(&s2));
        assert!(!store.webview_dir(&s1).unwrap().exists());
        assert!(!store.webview_dir(&s2).unwrap().exists());
        // 已不存在的目录返回 true（幂等）；非法会话名返回 false。
        assert!(store.remove_webview_dir(&s1));
        assert!(!store.remove_webview_dir("../bad"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn loaded_cookies_reject_control_chars_and_invalid_names() {
        let dir = temp_dir("loaded-control");
        let store = AccountStore::new(&dir);
        let mut accs = Accounts::default();
        let s1 = accs.new_session();
        store
            .upsert(
                &mut accs,
                account(&s1, "1", "SEC1", "one"),
                &sample_cookies("c1"),
            )
            .unwrap();
        let raw = r#"[
            {"name":"sessionid","value":"sess","domain":".douyin.com","path":"/"},
            {"name":"bad","value":"x\u0001y","domain":".douyin.com","path":"/"},
            {"name":"bad2","value":"p\u007fq","domain":".douyin.com","path":"/"},
            {"name":"bad name","value":"x","domain":".douyin.com","path":"/"},
            {"name":"ttwid","value":"tt","domain":".douyin.com","path":"/"}
        ]"#;
        write_private(&store.account_cookies_path(&s1).unwrap(), raw.as_bytes()).unwrap();
        let loaded = store.load_cookies(&s1).unwrap();
        let names: Vec<&str> = loaded.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["sessionid", "ttwid"]);
        assert_eq!(
            store.cookie_header(&s1).unwrap(),
            "sessionid=sess; ttwid=tt"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupted_files_fall_back_to_default() {
        let dir = temp_dir("corrupt");
        let store = AccountStore::new(&dir);
        write_private(&store.accounts_path(), b"not json").unwrap();
        assert_eq!(store.load_accounts(), Accounts::default());

        // 损坏的数组/缺字段也回落默认。
        write_private(&store.accounts_path(), b"[{\"name\":\"x\"}]").unwrap();
        assert_eq!(store.load_accounts(), Accounts::default());

        write_private(&store.current_cookies_path(), b"not json").unwrap();
        assert!(store.load_cookies("default").is_err());
        assert!(store.load_cookies("missing-session").is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
