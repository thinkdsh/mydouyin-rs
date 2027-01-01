//! 可见登录窗：加载抖音登录/个人页，轮询 profile/self 校验登录态并读取 Cookie。
//!
//! 登录有效判定（FR-ACC-02）：仅当页面内 `profile/self` 返回 `status_code == 0` 且
//! `user.uid` 非空、并且 Cookie 中存在非空 `sessionid` 时才接受登录，绝不只看 sessionid。

use std::path::Path;
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::Value;

use crate::controller::{self, WebError, WebHost};

const LOGIN_URL: &str = "https://www.douyin.com/user/self";

const PROFILE_JS: &str = r#"
(async () => {
  try {
    const r = await fetch("/aweme/v1/web/user/profile/self/?device_platform=webapp&aid=6383&channel=channel_pc_web", { credentials: "include" });
    const t = await r.text();
    return JSON.stringify({ http: r.status, body: t });
  } catch (e) { return JSON.stringify({ http: 0, body: String(e) }); }
})()
"#;

const POLL_INTERVAL: Duration = Duration::from_secs(1);
const TICK: Duration = Duration::from_millis(20);

/// 登录成功结果。`cookies` 为 `https://www.douyin.com` 下的全部 Cookie（名称、值）。
#[derive(Debug, Clone)]
pub struct LoginResult {
    pub cookies: Vec<(String, String)>,
    pub sessionid: String,
    pub uid: String,
    pub nickname: String,
    /// 头像 URL（`user.avatar_thumb.url_list[0]`），用于 accounts.json 元数据。
    pub avatar: String,
}

#[derive(Debug, Deserialize)]
struct ProfileEnvelope {
    http: u16,
    body: String,
}

/// 打开可见登录窗口并等待扫码登录完成。
///
/// - 在专用 UI 线程（当前线程）创建 800x900 窗口与可见 WebView2；
/// - 每 1 秒在页面内请求 `profile/self`，要求 `status_code == 0` 且 `user.uid` 非空；
/// - 通过后读取 Cookie 并要求存在非空 `sessionid`；
/// - 超时返回 `WebError::Timeout`，窗口关闭返回 `WebError::Closed`。
pub fn login_interactive(user_data_dir: &Path, timeout: Duration) -> Result<LoginResult, WebError> {
    controller::set_dpi_awareness();
    let hwnd = controller::create_window("mydouyin-rs 登录", 800, 900)?;
    controller::show_window(hwnd);

    let host = match WebHost::create(hwnd, user_data_dir, true) {
        Ok(host) => host,
        Err(e) => {
            controller::destroy_window(hwnd);
            return Err(e);
        }
    };

    if let Err(e) = host.navigate(LOGIN_URL) {
        host.close();
        controller::destroy_window(hwnd);
        return Err(e);
    }

    let deadline = Instant::now() + timeout;
    let mut next_poll = Instant::now();

    let result = loop {
        if controller::pump_messages() || controller::window_closed() {
            break Err(WebError::Closed);
        }
        if Instant::now() >= deadline {
            break Err(WebError::Timeout);
        }
        if Instant::now() >= next_poll {
            next_poll = Instant::now() + POLL_INTERVAL;
            match check_login(&host) {
                Ok(Some(login)) => break Ok(login),
                // 尚未登录 / 响应不满足校验条件：继续等待。
                Ok(None) => {}
                // 页面尚未加载完成等瞬时错误：忽略并在下个周期重试；
                // 窗口关闭导致的回调取消会在循环顶部被识别为 Closed。
                Err(_) => {
                    if controller::window_closed() {
                        break Err(WebError::Closed);
                    }
                }
            }
        }
        std::thread::sleep(TICK);
    };

    host.close();
    controller::destroy_window(hwnd);
    result
}

/// 在页面主世界启动一次异步 profile/self 请求，并把字符串结果写入
/// `window.__mdProfile`（WebView2 的 ExecuteScript 不会等待 Promise）。
fn kick_profile_probe(host: &WebHost) -> Result<(), WebError> {
    let script = format!(
        "window.__mdProfile = \"pending\";\n\
         Promise.resolve({PROFILE_JS}).then(\n\
           v => {{ window.__mdProfile = v; }},\n\
           e => {{ window.__mdProfile = JSON.stringify({{ http: 0, body: String(e) }}); }}\n\
         );\n\
         \"pending\";"
    );
    host.execute_script(&script)?;
    Ok(())
}

/// 读取上一轮探测结果字符串；尚未完成时返回 `None`。
fn read_profile_probe(host: &WebHost) -> Result<Option<String>, WebError> {
    let raw = host.execute_script(
        "(typeof window.__mdProfile === 'string' && window.__mdProfile !== 'pending') ? window.__mdProfile : ''",
    )?;
    // ExecuteScript 返回 JSON 字面量（这里是一个 JSON 字符串）。
    let text: String = serde_json::from_str(&raw)?;
    if text.is_empty() {
        Ok(None)
    } else {
        Ok(Some(text))
    }
}

fn check_login(host: &WebHost) -> Result<Option<LoginResult>, WebError> {
    let Some(profile_text) = read_profile_probe(host)? else {
        kick_profile_probe(host)?;
        return Ok(None);
    };

    let envelope: ProfileEnvelope = serde_json::from_str(&profile_text)?;
    if envelope.http != 200 {
        kick_profile_probe(host)?;
        return Ok(None);
    }
    let body: Value = match serde_json::from_str(&envelope.body) {
        Ok(v) => v,
        Err(_) => {
            kick_profile_probe(host)?;
            return Ok(None);
        }
    };

    let valid_profile = body.get("status_code").and_then(|v| v.as_i64()) == Some(0)
        && body
            .get("user")
            .and_then(|u| u.get("uid"))
            .map(uid_to_string)
            .map(|uid| !uid.is_empty())
            .unwrap_or(false);

    if !valid_profile {
        kick_profile_probe(host)?;
        return Ok(None);
    }

    let user = &body["user"];
    let uid = user.get("uid").map(uid_to_string).unwrap_or_default();
    let nickname = user
        .get("nickname")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let avatar = user
        .pointer("/avatar_thumb/url_list/0")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    let cookies = host.cookies()?;
    let sessionid = cookies
        .iter()
        .find(|(name, _)| name == "sessionid")
        .map(|(_, value)| value.clone())
        .unwrap_or_default();
    if sessionid.is_empty() {
        // profile 有效但 Cookie 尚未就绪：下轮再试。
        kick_profile_probe(host)?;
        return Ok(None);
    }

    Ok(Some(LoginResult {
        cookies,
        sessionid,
        uid,
        nickname,
        avatar,
    }))
}

fn uid_to_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        _ => String::new(),
    }
}
