//! 写操作协议：WebView2 签名页抽象、写请求/回复类型、passport 判定与页面内 JS 模板。
//!
//! 参考 Go `internal/dy/write.go`。写操作必须从已登录的抖音网页发起，由页面脚本
//! 附加签名与 ticket guard 头；本模块只构造协议数据与脚本，不接触 Cookie 值。

use std::fmt;
use std::time::Duration;

/// 写请求默认的表单 Content-Type（与 Go `form` 常量一致）。
pub const FORM_CONTENT_TYPE: &str = "application/x-www-form-urlencoded; charset=UTF-8";

/// 写操作基础 query（与 Go `sendResult` 的 base 一致）。
const WRITE_BASE_QUERY: &str = "device_platform=webapp&aid=6383&channel=channel_pc_web&pc_client_type=1&version_code=170400&version_name=17.4.0";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WebPageError {
    Unavailable(String),
    Timeout,
    Closed,
    Js(String),
    BadReply(String),
    /// 页面读取被验证码/验证头拦截。
    Verify,
}

impl fmt::Display for WebPageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WebPageError::Unavailable(msg) => write!(f, "抖音网页不可用：{msg}"),
            WebPageError::Timeout => write!(f, "等待抖音网页超时"),
            WebPageError::Closed => write!(f, "抖音网页已关闭"),
            WebPageError::Js(msg) => write!(f, "抖音网页脚本执行失败：{msg}"),
            WebPageError::BadReply(msg) => write!(f, "抖音网页返回无法解析：{msg}"),
            WebPageError::Verify => write!(f, "抖音网页需要先完成验证"),
        }
    }
}

impl std::error::Error for WebPageError {}

/// 每账号一个 WebView2 签名页宿主实现的页面能力抽象（mock 可测）。
pub trait WebPage: Send + Sync {
    fn eval_js(&self, js: &str, timeout: Duration) -> Result<String, WebPageError>;
    fn prepare_write(&self) -> Result<(), WebPageError>;
    fn page_get(&self, path_and_query: &str, timeout: Duration) -> Result<Vec<u8>, WebPageError>;
    fn open_verify_page(&self, url: Option<&str>, timeout: Duration) -> Result<(), WebPageError>;
    fn cookies(&self) -> Result<Vec<(String, String)>, WebPageError>;
    fn write_cookies(&self, cookies: &[(String, String)]) -> Result<(), WebPageError>;
    fn close(&self);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WritePriority {
    Interactive,
    Background,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteKind {
    Like,
    Collect,
    Follow,
    Comment,
    CommentLike,
    Danmaku,
    Other,
}

#[derive(Debug, Clone)]
pub struct WriteRequest {
    /// 路径（如 `/aweme/v1/web/commit/item/digg/`）或完整 URL（follow）。
    pub endpoint: String,
    pub query: String,
    pub body: String,
    pub content_type: String,
    pub kind: WriteKind,
    pub tries: u8,
    pub priority: WritePriority,
}

impl WriteRequest {
    /// 构造一个表单写请求：交互优先、默认表单 Content-Type。
    pub fn form(endpoint: &str, query: String, body: String, kind: WriteKind, tries: u8) -> Self {
        Self {
            endpoint: endpoint.to_string(),
            query,
            body,
            content_type: FORM_CONTENT_TYPE.to_string(),
            kind,
            tries,
            priority: WritePriority::Interactive,
        }
    }
}

#[derive(Debug, Clone, Default, serde::Deserialize)]
pub struct WriteReply {
    pub http: u16,
    pub code: Option<i64>,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub passport: String,
    #[serde(default)]
    pub verify: bool,
    #[serde(default, rename = "notReady")]
    pub not_ready: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PassportInfo {
    pub scene: String,
    /// 原始 header JSON。
    pub decision: String,
    /// `decision.url`（verify.js 资源地址，可作提示/打开参考）。
    pub url: Option<String>,
}

/// 解析 `execute_script` 返回的写结果 JSON 文本。
pub fn parse_write_reply(raw: &str) -> Result<WriteReply, WebPageError> {
    serde_json::from_str::<WriteReply>(raw)
        .map_err(|e| WebPageError::BadReply(format!("写操作回复解析失败：{e}")))
}

/// `account_flow == "verify"` 时返回场景/原始 decision/url。
pub fn passport_decision(raw: &str) -> Option<PassportInfo> {
    #[derive(Default, serde::Deserialize)]
    struct EventParams {
        #[serde(default)]
        verify_scene: String,
    }
    #[derive(serde::Deserialize)]
    struct Decision {
        #[serde(default)]
        account_flow: String,
        #[serde(default)]
        url: Option<String>,
        #[serde(default)]
        event_params: EventParams,
    }
    if raw.trim().is_empty() {
        return None;
    }
    let d: Decision = serde_json::from_str(raw).ok()?;
    if d.account_flow != "verify" {
        return None;
    }
    Some(PassportInfo {
        scene: d.event_params.verify_scene,
        decision: raw.to_string(),
        url: d.url,
    })
}

/// 写操作基础 query + 调用方 query（参考 Go `sendResult` 的 base；endpoint 已带 `?` 时用 `&`）。
pub fn build_write_endpoint(endpoint: &str, query: &str) -> String {
    let sep = if endpoint.contains('?') { '&' } else { '?' };
    let mut out = format!("{endpoint}{sep}{WRITE_BASE_QUERY}");
    if !query.is_empty() {
        out.push('&');
        out.push_str(query);
    }
    out
}

/// 等待页面签名就绪（移植 Go `waitForSigningJS`）：签名完整稳定 500ms 才放行，10s 超时。
pub const WAIT_FOR_SIGNING_JS: &str = r#"
const signingReady = await (async () => {
  for (const start = Date.now(); ;) {
    const sdk = window.ucSecureConsumerSDK;
    const status = sdk && typeof sdk.getStatus === "function" && sdk.getStatus();
    if (document.readyState === "complete" && window.bdms && window.DTraitSDK && (!status || status.state === "ready")) {
      if (!window.__mdSigningSince) window.__mdSigningSince = Date.now();
      if (window.__mdSignReady || Date.now() - window.__mdSigningSince >= 500) return true;
    }
    if (Date.now() - start >= 10000) return false; // by the clock: a hidden page's timers run late
    await new Promise(resolve => setTimeout(resolve, 100));
  }
})();
"#;

/// 签名未就绪时不发出写请求（移植 Go `notSignedJS`）。
pub const NOT_SIGNED_JS: &str =
    "if (!signingReady) return { http: 0, text: \"\", notReady: true };\n";

fn js_args(endpoint_with_query: &str, content_type: &str, body: &str) -> String {
    serde_json::to_string(&(endpoint_with_query, content_type, body))
        .expect("serialize write js args")
}

fn write_fetch_tail() -> &'static str {
    r#"const r = await fetch(u, { method: "POST", credentials: "include", headers: { "content-type": type }, body });
const t = await r.text();
let code = null; try { code = JSON.parse(t).status_code; } catch {}
return { http: r.status, code, text: code === 0 ? t : t.slice(0, 300), passport: r.headers.get("x-tt-verify-passport-decision") || "", verify: false };"#
}

/// 生成页面内写操作 JS（body 为 async IIFE 函数体；返回对象 `{http, code, text, passport, verify:false, notReady}`）。
pub fn build_write_js(endpoint_with_query: &str, content_type: &str, body: &str) -> String {
    let args = js_args(endpoint_with_query, content_type, body);
    format!(
        "const [u, type, body] = {args};\n{WAIT_FOR_SIGNING_JS}{NOT_SIGNED_JS}{tail}",
        tail = write_fetch_tail()
    )
}

/// 验证后续接重发 JS（不等待 signing 稳定、无 captcha 中断轮询，参考 Go `resendJS`）。
pub fn build_resend_js(endpoint_with_query: &str, content_type: &str, body: &str) -> String {
    let args = js_args(endpoint_with_query, content_type, body);
    format!(
        "const [u, type, body] = {args};\n{tail}",
        tail = write_fetch_tail()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoint_query_construction() {
        let plain = build_write_endpoint("/aweme/v1/web/commit/item/digg/", "");
        assert_eq!(
            plain,
            "/aweme/v1/web/commit/item/digg/?device_platform=webapp&aid=6383&channel=channel_pc_web&pc_client_type=1&version_code=170400&version_name=17.4.0"
        );

        let full = "https://www.douyin.com/aweme/v1/web/commit/follow/user/";
        let followed = build_write_endpoint(full, "user_id=1&type=1");
        assert!(followed.starts_with("https://www.douyin.com/aweme/v1/web/commit/follow/user/?device_platform=webapp&aid=6383"));
        assert!(followed.ends_with("&version_name=17.4.0&user_id=1&type=1"));

        let with_q = build_write_endpoint(
            "/aweme/v1/web/aweme/collect/?app_name=douyin_web",
            "action=1",
        );
        assert!(with_q.starts_with(
            "/aweme/v1/web/aweme/collect/?app_name=douyin_web&device_platform=webapp&aid=6383"
        ));
        assert!(with_q.ends_with("&version_name=17.4.0&action=1"));
        assert!(!with_q.contains("??"));
    }

    #[test]
    fn parses_write_reply_outcomes() {
        let ok = parse_write_reply(
            r#"{"http":200,"code":0,"text":"{\"status_code\":0}","passport":"","verify":false}"#,
        )
        .unwrap();
        assert_eq!(ok.http, 200);
        assert_eq!(ok.code, Some(0));
        assert_eq!(ok.text, r#"{"status_code":0}"#);
        assert!(!ok.verify);
        assert!(!ok.not_ready);
        assert!(ok.passport.is_empty());

        let login = parse_write_reply(r#"{"http":200,"code":8,"text":"x"}"#).unwrap();
        assert_eq!(login.code, Some(8));

        let not_ready = parse_write_reply(r#"{"http":0,"text":"","notReady":true}"#).unwrap();
        assert!(not_ready.not_ready);
        assert_eq!(not_ready.http, 0);
        assert_eq!(not_ready.code, None);

        let decision = r#"{"account_flow":"verify","event_params":{"verify_scene":"/aweme/v1/web/commit/item/digg/"}}"#;
        let raw = serde_json::json!({
            "http": 200,
            "code": null,
            "text": "",
            "passport": decision,
            "verify": false,
        })
        .to_string();
        let held = parse_write_reply(&raw).unwrap();
        assert_eq!(held.passport, decision);
        assert!(held.code.is_none());

        let captcha =
            parse_write_reply(r#"{"http":200,"code":null,"text":"","verify":true}"#).unwrap();
        assert!(captcha.verify);

        assert!(matches!(
            parse_write_reply("not json"),
            Err(WebPageError::BadReply(_))
        ));
        assert!(matches!(
            parse_write_reply("{\"code\":0}"),
            Err(WebPageError::BadReply(_))
        ));
    }

    #[test]
    fn passport_decision_parses_reference_header() {
        let decision = r#"{"account_flow":"verify","url":"https://lf-douyin-pc-web.douyinstatic.com/obj/passport-fe/verify.js","event_params":{"verify_reason":"gateway_biz_verify","verify_scene":"/aweme/v1/web/comment/publish"},"verify_way_name_list":"mobile_sms_verify,qr_code_verify"}"#;
        let info = passport_decision(decision).expect("verify decision");
        assert_eq!(info.scene, "/aweme/v1/web/comment/publish");
        assert_eq!(info.decision, decision);
        assert_eq!(
            info.url.as_deref(),
            Some("https://lf-douyin-pc-web.douyinstatic.com/obj/passport-fe/verify.js")
        );

        assert!(passport_decision(r#"{"account_flow":"login"}"#).is_none());
        assert!(passport_decision("").is_none());
        assert!(passport_decision("not json").is_none());
        assert!(passport_decision(r#"{"event_params":{"verify_scene":"/x"}}"#).is_none());

        let no_url = passport_decision(r#"{"account_flow":"verify","event_params":{"verify_scene":"/aweme/v1/web/comment/publish"}}"#)
            .expect("verify decision without url");
        assert_eq!(no_url.scene, "/aweme/v1/web/comment/publish");
        assert_eq!(no_url.url, None);
    }

    #[test]
    fn write_js_contains_required_primitives() {
        let endpoint = "https://www.douyin.com/aweme/v1/web/commit/follow/user/?device_platform=webapp&aid=6383";
        let body = "user_id=123&type=1";
        let js = build_write_js(endpoint, FORM_CONTENT_TYPE, body);

        assert!(js.contains(endpoint));
        assert!(js.contains(body));
        assert!(js.contains(r#"credentials: "include""#));
        assert!(js.contains("x-tt-verify-passport-decision"));
        assert!(js.contains("notReady"));
        assert!(js.contains("signingReady"));
        assert!(js.contains(r#"document.readyState === "complete""#));
        assert!(js.contains("window.bdms"));
        assert!(js.contains("window.DTraitSDK"));
        assert!(js.contains("Date.now() - window.__mdSigningSince >= 500"));
        assert!(js.contains("Date.now() - start >= 10000"));
        assert!(js.contains("verify: false"));
        assert!(!js.contains("document.cookie"));
        assert!(!js.contains("sessionid"));
        assert!(!js.contains("msToken"));

        let resend = build_resend_js(endpoint, FORM_CONTENT_TYPE, body);
        assert!(resend.contains(endpoint));
        assert!(resend.contains(body));
        assert!(resend.contains(r#"credentials: "include""#));
        assert!(resend.contains("x-tt-verify-passport-decision"));
        assert!(!resend.contains("signingReady"));
        assert!(!resend.contains("notReady"));
        assert!(!resend.contains("window.bdms"));
        assert!(!resend.contains("document.cookie"));
    }

    #[test]
    fn write_request_form_defaults() {
        let req = WriteRequest::form(
            "/aweme/v1/web/commit/item/digg/",
            String::new(),
            "aweme_id=1&item_type=0&type=1".to_string(),
            WriteKind::Like,
            3,
        );
        assert_eq!(req.content_type, FORM_CONTENT_TYPE);
        assert_eq!(req.priority, WritePriority::Interactive);
        assert_eq!(req.kind, WriteKind::Like);
        assert_eq!(req.tries, 3);
    }
}
