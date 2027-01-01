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

const POLL_INTERVAL: Duration = Duration::from_secs(2);
const TICK: Duration = Duration::from_millis(20);
/// 探测长期停留在 `"pending"`（远超一次正常 fetch RTT）时允许重新发起一次。
const PROBE_PENDING_REKICK: Duration = Duration::from_secs(5);
const PROBE_PENDING_MARKER: &str = "pending";

/// 登录成功结果。`cookies` 为 `https://www.douyin.com` 下的全部 Cookie（名称、值）。
#[derive(Debug, Clone)]
pub struct LoginResult {
    pub cookies: Vec<(String, String)>,
    pub sessionid: String,
    pub uid: String,
    /// 用户 sec_uid（`user.sec_uid`），用于账号去重与后续功能。
    pub sec_uid: String,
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
/// - 每 2 秒读取页面内 `profile/self` 探测结果，要求 `status_code == 0` 且 `user.uid` 非空；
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
    // 上次重新发起探测的时间；None 表示尚未发起或结果已结算。
    let mut last_kick: Option<Instant> = None;

    let result = loop {
        if controller::pump_messages() || controller::window_closed_handle(hwnd) {
            break Err(WebError::Closed);
        }
        if Instant::now() >= deadline {
            break Err(WebError::Timeout);
        }
        if Instant::now() >= next_poll {
            next_poll = Instant::now() + POLL_INTERVAL;
            match check_login(&host, &mut last_kick) {
                Ok(Some(login)) => break Ok(login),
                // 尚未登录 / 响应不满足校验条件：继续等待。
                Ok(None) => {}
                // 页面尚未加载完成等瞬时错误：忽略并在下个周期重试；
                // 窗口关闭导致的回调取消会在循环顶部被识别为 Closed。
                Err(_) => {
                    if controller::window_closed_handle(hwnd) {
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

/// 读取 `window.__mdProfile` 原始标记并归类为：未初始化/非字符串 → `None`，
/// 否则返回标记字符串（`"pending"` 或上一次结果 JSON 字符串）。
fn read_profile_marker(host: &WebHost) -> Result<Option<String>, WebError> {
    let raw =
        host.execute_script("(typeof window.__mdProfile === 'string') ? window.__mdProfile : ''")?;
    Ok(decode_probe_marker(&raw)?)
}

/// ExecuteScript 返回 JSON 字面量（这里是一个 JSON 字符串）：空字符串表示标记缺失。
fn decode_probe_marker(raw: &str) -> Result<Option<String>, serde_json::Error> {
    let text: String = serde_json::from_str(raw)?;
    if text.is_empty() {
        Ok(None)
    } else {
        Ok(Some(text))
    }
}

/// 单次轮询对探测标记的处置决策。
#[derive(Debug, Clone, PartialEq, Eq)]
enum ProbeAction {
    /// 标记缺失、未初始化，或 `"pending"` 已超过阈值：重新发起一次探测。
    Kick,
    /// 探测仍在进行且未超过阈值：本轮不重发，避免重置已接近完成的结果。
    Wait,
    /// 已有结果字符串：直接解析，不重发。
    Reparse(String),
}

/// 根据当前标记与距上次 kick 的时长决定下一步。
fn decide_probe(marker: Option<&str>, pending_for: Duration) -> ProbeAction {
    match marker {
        None | Some("") => ProbeAction::Kick,
        Some(PROBE_PENDING_MARKER) => {
            if pending_for >= PROBE_PENDING_REKICK {
                ProbeAction::Kick
            } else {
                ProbeAction::Wait
            }
        }
        Some(result) => ProbeAction::Reparse(result.to_string()),
    }
}

/// 发起一次探测并记录时间戳。
fn kick_and_mark(host: &WebHost, last_kick: &mut Option<Instant>) -> Result<(), WebError> {
    kick_profile_probe(host)?;
    *last_kick = Some(Instant::now());
    Ok(())
}

fn check_login(
    host: &WebHost,
    last_kick: &mut Option<Instant>,
) -> Result<Option<LoginResult>, WebError> {
    let marker = read_profile_marker(host)?;
    let pending_for = last_kick.map(|t| t.elapsed()).unwrap_or(Duration::MAX);
    let envelope: ProfileEnvelope = match decide_probe(marker.as_deref(), pending_for) {
        ProbeAction::Kick => {
            kick_and_mark(host, last_kick)?;
            return Ok(None);
        }
        ProbeAction::Wait => return Ok(None),
        ProbeAction::Reparse(text) => {
            // 结果已结算，清除 pending 计时；解析失败则重新发起探测。
            *last_kick = None;
            match serde_json::from_str(&text) {
                Ok(env) => env,
                Err(_) => {
                    kick_and_mark(host, last_kick)?;
                    return Ok(None);
                }
            }
        }
    };

    if envelope.http != 200 {
        kick_and_mark(host, last_kick)?;
        return Ok(None);
    }
    let body: Value = match serde_json::from_str(&envelope.body) {
        Ok(v) => v,
        Err(_) => {
            kick_and_mark(host, last_kick)?;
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
        kick_and_mark(host, last_kick)?;
        return Ok(None);
    }

    let user = &body["user"];
    let uid = user.get("uid").map(uid_to_string).unwrap_or_default();
    let sec_uid = user
        .get("sec_uid")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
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
        kick_and_mark(host, last_kick)?;
        return Ok(None);
    }

    Ok(Some(LoginResult {
        cookies,
        sessionid,
        uid,
        sec_uid,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_kicks_once_when_marker_absent() {
        // 从未发起探测（标记为 undefined/非字符串）或标记为空：必须 kick。
        assert_eq!(decide_probe(None, Duration::ZERO), ProbeAction::Kick);
        assert_eq!(
            decide_probe(None, Duration::from_secs(1)),
            ProbeAction::Kick
        );
        assert_eq!(
            decide_probe(Some(""), Duration::from_secs(1)),
            ProbeAction::Kick
        );
    }

    #[test]
    fn probe_waits_on_pending_within_threshold() {
        // fetch 尚未返回且未超过阈值：不得重新 kick（否则会重置 pending 并漏掉结果）。
        assert_eq!(
            decide_probe(Some("pending"), Duration::ZERO),
            ProbeAction::Wait
        );
        assert_eq!(
            decide_probe(Some("pending"), Duration::from_millis(900)),
            ProbeAction::Wait
        );
        assert_eq!(
            decide_probe(
                Some("pending"),
                PROBE_PENDING_REKICK - Duration::from_millis(1)
            ),
            ProbeAction::Wait
        );
    }

    #[test]
    fn probe_rekicks_when_pending_exceeds_threshold() {
        assert_eq!(
            decide_probe(Some("pending"), PROBE_PENDING_REKICK),
            ProbeAction::Kick
        );
        assert_eq!(
            decide_probe(Some("pending"), Duration::from_secs(30)),
            ProbeAction::Kick
        );
    }

    #[test]
    fn probe_parses_result_without_rekick() {
        let result = r#"{"http":200,"body":"{}"}"#;
        // 已有结果：直接解析，即使距离上次 kick 很久也不再重新 kick。
        assert_eq!(
            decide_probe(Some(result), Duration::ZERO),
            ProbeAction::Reparse(result.to_string())
        );
        assert_eq!(
            decide_probe(Some(result), Duration::from_secs(60)),
            ProbeAction::Reparse(result.to_string())
        );
    }

    #[test]
    fn probe_marker_decoding_distinguishes_absent_pending_and_result() {
        assert_eq!(decode_probe_marker("\"\"").unwrap(), None);
        assert_eq!(
            decode_probe_marker("\"pending\"").unwrap(),
            Some("pending".to_string())
        );
        let result = r#"{"http":200,"body":"{}"}"#;
        let raw = serde_json::to_string(result).unwrap();
        assert_eq!(decode_probe_marker(&raw).unwrap(), Some(result.to_string()));
        assert!(decode_probe_marker("not json").is_err());
    }
}
