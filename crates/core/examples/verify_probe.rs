//! 验证兜底探针示例（Task 4）。
//!
//! 用法：
//!   verify_probe --config-dir <dir>
//!       打印账号登录状态（不打印 Cookie/session/token 值）与验证提示文案。
//!   verify_probe --config-dir <dir> --hint passport|captcha
//!       打印对应验证类型的用户提示。
//!   verify_probe --config-dir <dir> --open-verify [--url <url>] [--seconds N]
//!       使用当前账号的 WebView2 目录打开可见抖音页面 N 秒（默认 30，最多 180），
//!       关闭后把页面续期 Cookie 同步回账号存储（仅有效登录且发生变化时写入，
//!       不打印任何 Cookie 值）。不会发起任何写操作。
//!
//! 说明：验证码/身份验证只能由真实写操作被抖音拦截时触发；本探针不伪造通过。
//! 真实验证兜底（Passport 自动重发一次、Captcha+Comment 手动重发、Captcha 后 180s
//! 页内读取窗口）需 Task 10 用真实账号人工验收触发并记录。

use std::path::PathBuf;
use std::time::Duration;

use mydouyin_api::web::WebPage;
use mydouyin_core::accounts::AccountStore;
use mydouyin_core::cookies::logged_in;
use mydouyin_core::verify::{sync_web_cookies, verify_hint, VerifyKind};

fn main() {
    if let Err(err) = run() {
        eprintln!("error: {err}");
        std::process::exit(1);
    }
}

fn usage() {
    println!("用法：verify_probe --config-dir <dir> [--hint passport|captcha | --open-verify [--url <url>] [--seconds N]]");
}

fn run() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut config_dir: Option<PathBuf> = None;
    let mut hint: Option<String> = None;
    let mut open_verify = false;
    let mut url: Option<String> = None;
    let mut seconds: u64 = 30;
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
            "--hint" => {
                i += 1;
                hint = Some(
                    args.get(i)
                        .ok_or_else(|| "--hint requires passport|captcha".to_string())?
                        .clone(),
                );
            }
            "--open-verify" => open_verify = true,
            "--url" => {
                i += 1;
                url = Some(
                    args.get(i)
                        .ok_or_else(|| "--url requires a value".to_string())?
                        .clone(),
                );
            }
            "--seconds" => {
                i += 1;
                let value = args
                    .get(i)
                    .ok_or_else(|| "--seconds requires a value".to_string())?;
                seconds = value
                    .parse::<u64>()
                    .map_err(|_| "invalid --seconds value".to_string())?;
            }
            "-h" | "--help" => {
                usage();
                return Ok(());
            }
            other => return Err(format!("unknown argument: {other}")),
        }
        i += 1;
    }
    let dir = config_dir.ok_or_else(|| "missing --config-dir <dir>".to_string())?;

    if let Some(kind) = hint.as_deref() {
        let kind = match kind {
            "passport" => VerifyKind::Passport,
            "captcha" => VerifyKind::Captcha,
            other => return Err(format!("unknown hint kind: {other}")),
        };
        println!("hint: {}", verify_hint(kind, ""));
        return Ok(());
    }

    let store = AccountStore::new(&dir);
    let mut accounts = store.load_accounts();
    let current = accounts.current.clone();
    println!("config_dir: {}", dir.display());
    println!("accounts: {}", accounts.list.len());
    if current.is_empty() || accounts.index_of(&current).is_none() {
        println!("current: (未登录)");
        if open_verify {
            return Err("未登录账号：请先扫码登录或导入 Cookie 后再运行 --open-verify".to_string());
        }
        return Ok(());
    }
    let account = accounts
        .list
        .iter()
        .find(|a| a.session == current)
        .expect("current account exists");
    println!(
        "current: uid={} name={} session={}",
        account.uid, account.name, account.session
    );
    let cookies = store.load_cookies(&current).unwrap_or_default();
    let has_login = logged_in(&cookies);
    println!(
        "cookies: count={} logged_in={}",
        cookies.len(),
        if has_login { "yes" } else { "no" }
    );
    if !open_verify {
        if !has_login {
            return Err("当前账号 Cookie 缺少 sessionid，请重新登录或导入 Cookie".to_string());
        }
        println!(
            "提示：使用 --open-verify 可手动打开可见抖音页面并同步续期 Cookie（不发起写操作）。"
        );
        println!("真实验证兜底需由真实写操作触发，请按 Task 10 人工清单验收。");
        return Ok(());
    }
    if !has_login {
        return Err("当前账号 Cookie 缺少 sessionid，请重新登录或导入 Cookie".to_string());
    }
    open_visible_page(&store, &mut accounts, &current, url.as_deref(), seconds)
}

#[cfg(windows)]
fn open_visible_page(
    store: &AccountStore,
    accounts: &mut mydouyin_core::accounts::Accounts,
    session: &str,
    url: Option<&str>,
    seconds: u64,
) -> Result<(), String> {
    use mydouyin_web::WritePageHost;

    let dir = store.webview_dir(session)?;
    let page = WritePageHost::start(dir).map_err(|e| format!("启动抖音网页失败：{e}"))?;
    let cookies = store.load_cookies(session).unwrap_or_default();
    let pairs: Vec<(String, String)> = cookies.into_iter().map(|c| (c.name, c.value)).collect();
    let _ = page.write_cookies(&pairs);
    let wait = Duration::from_secs(seconds.clamp(1, 180));
    println!(
        "opening visible page for {}s（关闭窗口或超时后同步 Cookie）…",
        wait.as_secs()
    );
    page.open_verify_page(url, wait)
        .map_err(|e| format!("打开可见页面失败：{e}"))?;
    match sync_web_cookies(page.as_ref(), store, accounts, session) {
        Ok(changed) => println!("cookie_sync_changed: {changed}（未打印任何 Cookie 值）"),
        Err(e) => println!("cookie_sync_error: {e}"),
    }
    page.close();
    println!("说明：本探针不发起写操作，未伪造任何验证通过结果。");
    Ok(())
}

#[cfg(not(windows))]
fn open_visible_page(
    _store: &AccountStore,
    _accounts: &mut mydouyin_core::accounts::Accounts,
    _session: &str,
    _url: Option<&str>,
    _seconds: u64,
) -> Result<(), String> {
    Err("verify_probe --open-verify 仅支持 Windows WebView2".to_string())
}
