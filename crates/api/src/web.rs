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

/// 可见验证窗口要完成的验证类型（参考 Go `PassportVerifyJS` 与 `runVerificationLoop`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VerifyFlowMode {
    /// 身份验证：将网关返回的 `x-tt-verify-passport-decision` 原始 header 交给
    /// 抖音页面内的 passport 二次验证 SDK（`PassportVerifyJS`）。
    Passport { decision: String },
    /// 验证码兜底：在可见抖音页面等待验证码，随后用 `probe_path_query`（完整路径+query）
    /// 探测被扣留的读取，收到真实非验证 JSON 才算通过。
    Captcha { probe_path_query: String },
}

/// 可见验证流程结果（`passed=true` 才允许自动重发/重试读取）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifyFlowResult {
    pub passed: bool,
    pub message: Option<String>,
}

/// 每账号一个 WebView2 签名页宿主实现的页面能力抽象（mock 可测）。
pub trait WebPage: Send + Sync {
    fn eval_js(&self, js: &str, timeout: Duration) -> Result<String, WebPageError>;
    fn prepare_write(&self) -> Result<(), WebPageError>;
    fn page_get(&self, path_and_query: &str, timeout: Duration) -> Result<Vec<u8>, WebPageError>;
    /// 旧版诊断用可见页面打开（`verify_probe --open-verify`）；验证编排不再使用。
    fn open_verify_page(&self, url: Option<&str>, timeout: Duration) -> Result<(), WebPageError>;
    /// 在可见抖音页面内执行验证流程（Passport 身份验证 / Captcha 验证码+读取探测）。
    /// 只有返回 `Ok(VerifyFlowResult { passed: true, .. })` 才视为验证通过。
    fn run_verify_flow(
        &self,
        mode: &VerifyFlowMode,
        timeout: Duration,
    ) -> Result<VerifyFlowResult, WebPageError>;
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

/// 可见元素判定 JS 片段（参考 Go `visibleJS`）。
pub const VERIFY_VISIBLE_JS: &str = r#"
const vis = e => {
  if (!e) return false;
  const r = e.getBoundingClientRect();
  return r.width > 0 && r.height > 0 && getComputedStyle(e).visibility === "visible";
};"#;

/// 验证码 iframe / 容器选择器（参考 Go `captchaSelector`）。
pub const CAPTCHA_FRAME_SELECTOR: &str = "iframe[src*='/verifycenter/captcha/']";
pub const CAPTCHA_SELECTOR: &str = "iframe[src*='/verifycenter/captcha/'], #vc_captcha_wrapper, .captcha_verify_container, .vc-captcha-verify-container, #secsdk-captcha-drag-wrapper";
/// 二次验证（短信/扫码/刷脸）选择器（参考 Go `secondVerifySelector`）。
pub const SECOND_VERIFY_SELECTOR: &str = "#uc-second-verify *, .second-verify-mask, [class*='second_verify_mask'], [class*='face_auth_mask'], .vc-second-valid-container, .vc-second-valid-mask";

/// 验证码页面状态 JS（移植 Go `CaptchaStateJS`）：返回 `"none" | "hidden" | "shown"`。
pub const CAPTCHA_STATE_JS: &str = r##"
const vis = e => {
  if (!e) return false;
  const r = e.getBoundingClientRect();
  return r.width > 0 && r.height > 0 && getComputedStyle(e).visibility === "visible";
};
const el = document.querySelector("iframe[src*='/verifycenter/captcha/'], #vc_captcha_wrapper, .captcha_verify_container, .vc-captcha-verify-container, #secsdk-captcha-drag-wrapper");
if (el) return getComputedStyle(el).visibility === "hidden" ? "hidden" : "shown";
return [...document.querySelectorAll("#uc-second-verify *, .second-verify-mask, [class*='second_verify_mask'], [class*='face_auth_mask'], .vc-second-valid-container, .vc-second-valid-mask")].some(vis) ? "shown" : "none";"##;

/// 等待页面可见布局完成且由新导航的文档接管（`__mdNavMark` 已随导航清除）。
pub const VERIFY_LAYOUT_JS: &str = r#"(typeof window.__mdNavMark === "undefined" && window.innerWidth > 0 && window.innerHeight > 0 && document.readyState !== "loading")"#;

/// 探测被扣留读取的页面内 JS（参考 Go `passVerification.probeJS`）。
/// 占位符 `__URL__` 由 Rust 侧替换为 JSON 字符串字面量。
pub const VERIFY_PROBE_JS: &str = r#"const probeUrl = __URL__;
while (!(innerWidth > 0 && innerHeight > 0)) await new Promise(r => setTimeout(r, 100));
const r = await fetch(probeUrl, { credentials: "include" });
return { status: r.status, verifyHeader: r.headers.get("x-vc-bdturing-parameters") || "", text: await r.text() };"#;

fn js_json_string(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| "\"\"".to_string())
}

/// 生成 Passport 身份验证 JS（移植 Go `PassportVerifyJS(decision)`，见 `web_login.go`）。
///
/// 通过 `webpackChunkdouyin_web` 模块扫描找到处理 `x-tt-verify-passport-decision`
/// 的统一验签函数（含 `"second_verify"` 与 `needRetry`），找不到时回退到 comment
/// interceptor + 假 axios 路径。返回 `{ state: "passed" | "failed" | "unavailable" | "stalled", message? }`。
pub fn passport_verify_js(decision: &str) -> String {
    let decision_js = js_json_string(decision);
    let captcha = js_json_string(CAPTCHA_SELECTOR);
    let second = js_json_string(SECOND_VERIFY_SELECTOR);
    format!(
        r#"{visible}
const decision = {decision_js};
let parsed = null;
try {{ parsed = JSON.parse(decision); }} catch (e) {{}}
if (!parsed || typeof parsed !== "object" || (!parsed.url && parsed.verify_from !== "verify_center")) {{
  return {{ state: "unavailable", message: "missing verify url in passport decision" }};
}}
while (!(innerWidth > 0 && innerHeight > 0) || document.readyState === "loading") {{
  await new Promise(r => setTimeout(r, 100));
}}
let wpReq = null;
const findHandlers = () => {{
  if (!wpReq && Array.isArray(window.webpackChunkdouyin_web)) {{
    try {{
      window.webpackChunkdouyin_web.push([["__md_pv_" + Date.now() + "_" + Math.random()], {{}}, r => {{ wpReq = r; }}]);
    }} catch (e) {{}}
  }}
  if (!wpReq || !wpReq.m) return null;
  let unifiedFn = null;
  let axiosMod = null;
  for (const [id, fn] of Object.entries(wpReq.m)) {{
    let src = "";
    try {{ src = Function.prototype.toString.call(fn); }} catch (e) {{ continue; }}
    if (!src.includes("x-tt-verify-passport-decision")) continue;
    if (!unifiedFn && src.includes('"second_verify"') && src.includes("needRetry")) {{
      try {{
        const mod = wpReq(id);
        const cand = Object.values(mod || {{}}).find(v => typeof v === "function");
        if (cand) unifiedFn = cand;
      }} catch (e) {{}}
    }}
    if (!axiosMod && src.includes("/aweme/v1/web/comment/publish")) {{
      try {{
        const mod = wpReq(id);
        if (mod) axiosMod = mod;
      }} catch (e) {{}}
    }}
    if (unifiedFn) break;
  }}
  if (!unifiedFn && !axiosMod) return null;
  return {{ unifiedFn, axiosMod }};
}};
const deadline = Date.now() + 15000;
let found = null;
while (Date.now() < deadline) {{
  found = findHandlers();
  if (found) break;
  await new Promise(r => setTimeout(r, 200));
}}
if (!found) {{
  return {{ state: "unavailable", message: "passport verify handler not found" }};
}}
const before = new Set(document.body.children);
const overlayShows = () => [...document.querySelectorAll({captcha} + ", " + {second})].some(vis)
  || [...document.body.children].some(e => !before.has(e) && /验证/.test(e.innerText || "") && [e, ...e.querySelectorAll("*")].some(vis));
const stalled = {{ state: "stalled", message: "passport verify overlay did not show" }};
const orStalled = verifying => Promise.race([verifying, (async () => {{
  const until = Date.now() + 15000;
  while (!overlayShows()) {{
    if (Date.now() >= until) return stalled;
    await new Promise(r => setTimeout(r, 200));
  }}
  return new Promise(() => {{}});
}})()]);
if (found.unifiedFn) {{
  try {{
    const res = await orStalled(found.unifiedFn({{
      verifyType: "second_verify",
      headers: {{ "x-tt-verify-passport-decision": decision }},
    }}));
    if (res === stalled) return stalled;
    if (res && res.success) return {{ state: "passed" }};
    return {{ state: "failed", message: String((res && res.message) || "") }};
  }} catch (e) {{
    return {{ state: "failed", message: String((e && e.message) || e || "") }};
  }}
}}
const vals = Object.values(found.axiosMod || {{}});
const paths = vals.find(v => Array.isArray(v) && v.includes("/aweme/v1/web/comment/publish"));
const intercept = vals.find(v => typeof v === "function" && Function.prototype.toString.call(v).includes("x-tt-verify-passport-decision"));
if (!paths || !intercept) {{
  return {{ state: "unavailable", message: "passport verify interceptor not found" }};
}}
let retried = false;
const fakeAxios = {{ request: async () => {{ retried = true; return {{ __mdRetried: true }}; }} }};
const fakeResp = {{
  config: {{ url: paths[0] }},
  headers: {{ "x-tt-verify-passport-decision": decision }},
}};
try {{
  const out = await orStalled(intercept(fakeAxios, fakeResp));
  if (out === stalled) return stalled;
  if (retried || (out && out.__mdRetried)) return {{ state: "passed" }};
  return {{ state: "failed", message: "" }};
}} catch (e) {{
  return {{ state: "failed", message: String((e && e.message) || e || "") }};
}}"#,
        visible = VERIFY_VISIBLE_JS,
        decision_js = decision_js,
        captcha = captcha,
        second = second,
    )
}

/// 构造验证探测 URL（`https://www.douyin.com` + 完整路径与 query）。
pub fn verify_probe_url(probe_path_query: &str) -> String {
    let path = if probe_path_query.starts_with('/') {
        probe_path_query.to_string()
    } else {
        format!("/{probe_path_query}")
    };
    format!("https://www.douyin.com{path}")
}

/// 生成验证探测 JS（占位符替换为探测 URL）。
pub fn build_verify_probe_js(probe_path_query: &str) -> String {
    let url = js_json_string(&verify_probe_url(probe_path_query));
    VERIFY_PROBE_JS.replacen("__URL__", &url, 1)
}

fn verify_data_present(raw: Option<&serde_json::Value>) -> bool {
    let Some(v) = raw else { return false };
    if v.is_null() {
        return false;
    }
    match v {
        serde_json::Value::Null => false,
        serde_json::Value::String(s) => !s.is_empty(),
        serde_json::Value::Bool(b) => *b,
        serde_json::Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        serde_json::Value::Array(a) => !a.is_empty(),
        serde_json::Value::Object(o) => !o.is_empty(),
    }
}

/// 验证探测响应是否为真实的非验证 JSON（移植 Go `verifyProbePassed`）：
/// status==200、无 `x-vc-bdturing-parameters` 验证头、非空 JSON 且 `status_code==0`，
/// 且 `verify_data` 为空、`search_nil_info`/`nil_info`/`filter_detail` 的 type 不含 verify。
pub fn verify_probe_passed(status: u16, verify_header: &str, body: &str) -> bool {
    if status != 200 || !verify_header.trim().is_empty() || body.trim().is_empty() {
        return false;
    }
    let Ok(root) = serde_json::from_str::<serde_json::Value>(body) else {
        return false;
    };
    let Some(code) = root.get("status_code").and_then(serde_json::Value::as_i64) else {
        return false;
    };
    if code != 0 {
        return false;
    }
    if verify_data_present(root.get("verify_data")) {
        return false;
    }
    for key in ["search_nil_info", "nil_info"] {
        if let Some(ty) = root
            .get(key)
            .and_then(|v| v.get("search_nil_type"))
            .and_then(serde_json::Value::as_str)
        {
            if ty.to_ascii_lowercase().contains("verify") {
                return false;
            }
        }
    }
    if let Some(ty) = root
        .get("filter_detail")
        .and_then(|v| v.get("filter_type"))
        .and_then(serde_json::Value::as_str)
    {
        if ty.to_ascii_lowercase().contains("verify") {
            return false;
        }
    }
    true
}

/// 等待页面签名就绪（移植 Go `waitForSigningJS`）：签名完整稳定 500ms 才放行，10s 超时。
pub const WAIT_FOR_SIGNING_JS: &str = r#"
const signingReady = await (async () => {
  for (const start = Date.now(); ;) {
    const sdk = window.ucSecureConsumerSDK;
    const status = sdk && typeof sdk.getStatus === "function" ? sdk.getStatus() : null;
    const st = status && typeof status.state === "string" ? status.state : "";
    // 现代抖音由 securitySDK 接管时 ucSecureConsumerSDK 状态固定为 "skipped"（实测 2027-01-02）；
    // DOM 到 interactive 即脚本已执行（部分子资源会让 readyState 长期停在 interactive）。
    const ucOk = !status || st === "ready" || (st === "skipped" && typeof window.securitySDK === "object");
    if (document.readyState !== "loading" && window.bdms && window.DTraitSDK && ucOk) {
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
        assert!(js.contains(r#"document.readyState !== "loading""#));
        assert!(js.contains("skipped"));
        assert!(js.contains("window.securitySDK"));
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
    fn write_endpoint_absolute_www_hj_without_query() {
        let ep = "https://www-hj.douyin.com/aweme/v1/web/commit/item/digg/";
        let url = build_write_endpoint(ep, "");
        assert_eq!(
            url,
            "https://www-hj.douyin.com/aweme/v1/web/commit/item/digg/?device_platform=webapp&aid=6383&channel=channel_pc_web&pc_client_type=1&version_code=170400&version_name=17.4.0"
        );
        let with_q = build_write_endpoint(ep, "a=1");
        assert!(with_q.starts_with(ep));
        assert!(with_q.contains("?device_platform=webapp"));
        assert!(with_q.ends_with("&a=1"));
    }

    #[test]
    fn verify_flow_js_contains_required_primitives() {
        let decision = r#"{"account_flow":"verify","url":"https://x/verify.js","event_params":{"verify_scene":"/aweme/v1/web/commit/item/digg/"}}"#;
        let pjs = passport_verify_js(decision);
        for want in [
            "x-tt-verify-passport-decision",
            "webpackChunkdouyin_web",
            "second_verify",
            "needRetry",
            "needRetry",
            "/aweme/v1/web/comment/publish",
            "passport verify overlay did not show",
            "account_flow",
            "innerWidth > 0 && innerHeight > 0",
            "document.readyState === \"loading\"",
            "verifyType: \"second_verify\"",
        ] {
            assert!(pjs.contains(want), "passport js missing {want}");
        }
        // decision 以 JSON 字符串嵌入，不含未转义注入。
        assert!(pjs.contains("const decision = \"{\\\"account_flow\\\":"));
        assert!(pjs.contains("second-verify-mask"));
        assert!(CAPTCHA_STATE_JS.contains("verifycenter/captcha"));
        assert!(CAPTCHA_STATE_JS.contains("second_verify_mask"));
        assert!(CAPTCHA_STATE_JS.contains(r#"visibility === "hidden" ? "hidden" : "shown""#));
        let probe = build_verify_probe_js(
            "/aweme/v1/web/comment/list/?device_platform=webapp&aid=6383&aweme_id=1",
        );
        assert!(probe.contains(
            r#"const probeUrl = "https://www.douyin.com/aweme/v1/web/comment/list/?device_platform=webapp&aid=6383&aweme_id=1";"#
        ));
        assert!(probe.contains(r#"credentials: "include""#));
        assert!(probe.contains("x-vc-bdturing-parameters"));
        assert!(!probe.contains("__URL__"));
    }

    #[test]
    fn verify_probe_passed_matches_go_predicate() {
        assert!(verify_probe_passed(
            200,
            "",
            r#"{"status_code":0,"user":{"sec_uid":"x"}}"#
        ));
        // 非 200 / 验证头 / 空 body / 非 JSON / 非 0 status_code 均不通过。
        assert!(!verify_probe_passed(403, "", r#"{"status_code":0}"#));
        assert!(!verify_probe_passed(
            200,
            r#"{"verify":1}"#,
            r#"{"status_code":0}"#
        ));
        assert!(!verify_probe_passed(200, "  ", ""));
        assert!(!verify_probe_passed(200, "", "<html>"));
        assert!(!verify_probe_passed(200, "", r#"{"status_code":1}"#));
        assert!(!verify_probe_passed(200, "", r#"{"user":{}}"#));
        // 各种 verify 标记不通过。
        assert!(!verify_probe_passed(
            200,
            "",
            r#"{"status_code":0,"verify_data":{"a":1}}"#
        ));
        assert!(!verify_probe_passed(
            200,
            "",
            r#"{"status_code":0,"search_nil_info":{"search_nil_type":"verify_check"}}"#
        ));
        assert!(!verify_probe_passed(
            200,
            "",
            r#"{"status_code":0,"nil_info":{"search_nil_type":"Verify"}}"#
        ));
        assert!(!verify_probe_passed(
            200,
            "",
            r#"{"status_code":0,"filter_detail":{"filter_type":"verify_fail"}}"#
        ));
        // 空 verify_data / null / {} / [] 视为不存在。
        for body in [
            r#"{"status_code":0,"verify_data":null}"#,
            r#"{"status_code":0,"verify_data":""}"#,
            r#"{"status_code":0,"verify_data":false}"#,
            r#"{"status_code":0,"verify_data":0}"#,
            r#"{"status_code":0,"verify_data":{}}"#,
            r#"{"status_code":0,"verify_data":[]}"#,
            r#"{"status_code":0,"search_nil_info":{"search_nil_type":"none"}}"#,
        ] {
            assert!(verify_probe_passed(200, "", body), "expected pass: {body}");
        }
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
