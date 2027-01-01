//! M0 登录探针示例。
//!
//! 用法：
//!   login_probe --config-dir <dir>              交互登录、校验、DPAPI 保存 cookies.json + accounts.json
//!   login_probe --config-dir <dir> --check      读取 DPAPI 文件，打印账号与 cookie 统计（不打印值）
//!   login_probe --config-dir <dir> --sign-page  运行隐藏签名页就绪探针
//!
//! 安全约定：终端输出绝不包含 Cookie / sessionid 明文，只输出 uid、nickname、
//! cookie 名称列表与 sessionid 长度。

use std::path::{Path, PathBuf};
use std::time::Duration;

use mydouyin_core::secure;
use mydouyin_web::login::login_interactive;
use mydouyin_web::sign_page::probe_sign_page;
use serde::{Deserialize, Serialize};

/// `cookies.json` 中单条 Cookie（DPAPI 加密后落盘）。
#[derive(Debug, Serialize, Deserialize)]
struct CookieEntry {
    name: String,
    value: String,
}

/// `accounts.json` 中单个账号元数据（不含明文 Cookie）。
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Account {
    uid: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    avatar: String,
    #[serde(default)]
    current: bool,
}

fn main() {
    if let Err(err) = run() {
        eprintln!("error: {err}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut config_dir: Option<PathBuf> = None;
    let mut check = false;
    let mut sign_page = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--config-dir" => {
                i += 1;
                let value = args
                    .get(i)
                    .ok_or_else(|| "--config-dir requires a path".to_string())?;
                config_dir = Some(PathBuf::from(value));
            }
            "--check" => check = true,
            "--sign-page" => sign_page = true,
            "-h" | "--help" => {
                print_usage();
                return Ok(());
            }
            other => return Err(format!("unknown argument: {other}")),
        }
        i += 1;
    }

    let dir = config_dir.ok_or_else(|| "missing --config-dir <dir>".to_string())?;
    if check && sign_page {
        return Err("--check and --sign-page are mutually exclusive".to_string());
    }
    let user_data_dir = dir.join("webview2");

    if check {
        return check_saved(&dir);
    }
    if sign_page {
        return run_sign_page(&user_data_dir);
    }
    run_login(&dir, &user_data_dir)
}

fn print_usage() {
    println!(
        "usage:\n  \
         login_probe --config-dir <dir>              interactive login + DPAPI save\n  \
         login_probe --config-dir <dir> --check      read DPAPI files (values never printed)\n  \
         login_probe --config-dir <dir> --sign-page  hidden sign-page readiness probe"
    );
}

fn run_login(dir: &Path, user_data_dir: &Path) -> Result<(), String> {
    let login = login_interactive(user_data_dir, Duration::from_secs(180))
        .map_err(|e| format!("login failed: {e}"))?;

    let cookie_entries: Vec<CookieEntry> = login
        .cookies
        .iter()
        .map(|(name, value)| CookieEntry {
            name: name.clone(),
            value: value.clone(),
        })
        .collect();
    let cookie_bytes =
        serde_json::to_vec(&cookie_entries).map_err(|e| format!("encode cookies: {e}"))?;
    secure::write_private(&dir.join("cookies.json"), &cookie_bytes)
        .map_err(|e| format!("write cookies.json: {e}"))?;

    let accounts_path = dir.join("accounts.json");
    let mut accounts: Vec<Account> = match secure::read_private(&accounts_path) {
        Ok(raw) => serde_json::from_slice(&raw).unwrap_or_default(),
        Err(_) => Vec::new(),
    };
    for account in &mut accounts {
        account.current = false;
    }
    if let Some(account) = accounts.iter_mut().find(|a| a.uid == login.uid) {
        account.name = login.nickname.clone();
        account.avatar = login.avatar.clone();
        account.current = true;
    } else {
        accounts.push(Account {
            uid: login.uid.clone(),
            name: login.nickname.clone(),
            avatar: login.avatar.clone(),
            current: true,
        });
    }
    let account_bytes =
        serde_json::to_vec(&accounts).map_err(|e| format!("encode accounts: {e}"))?;
    secure::write_private(&accounts_path, &account_bytes)
        .map_err(|e| format!("write accounts.json: {e}"))?;

    let cookie_names: Vec<&str> = login
        .cookies
        .iter()
        .map(|(name, _)| name.as_str())
        .collect();
    println!(
        "uid={} nickname={} cookie_names={:?} sessionid_len={}",
        login.uid,
        login.nickname,
        cookie_names,
        login.sessionid.len()
    );
    Ok(())
}

fn check_saved(dir: &Path) -> Result<(), String> {
    let cookies_raw = secure::read_private(&dir.join("cookies.json"))
        .map_err(|e| format!("read cookies.json: {e}"))?;
    let cookies: Vec<CookieEntry> =
        serde_json::from_slice(&cookies_raw).map_err(|e| format!("decode cookies.json: {e}"))?;

    let accounts_raw = secure::read_private(&dir.join("accounts.json"))
        .map_err(|e| format!("read accounts.json: {e}"))?;
    let accounts: Vec<Account> =
        serde_json::from_slice(&accounts_raw).map_err(|e| format!("decode accounts.json: {e}"))?;

    let uid = accounts
        .iter()
        .find(|a| a.current)
        .or_else(|| accounts.first())
        .map(|a| a.uid.clone())
        .unwrap_or_default();
    let sessionid_len = cookies
        .iter()
        .find(|c| c.name == "sessionid")
        .map(|c| c.value.len())
        .unwrap_or(0);

    println!(
        "ok uid={} cookies={} sessionid_len={}",
        uid,
        cookies.len(),
        sessionid_len
    );
    Ok(())
}

fn run_sign_page(user_data_dir: &Path) -> Result<(), String> {
    let status = probe_sign_page(user_data_dir, Duration::from_secs(15))
        .map_err(|e| format!("sign-page probe failed: {e}"))?;
    println!(
        "bdms_ready={} glue_ready={} raw={}",
        status.bdms_ready, status.glue_ready, status.raw
    );
    Ok(())
}
