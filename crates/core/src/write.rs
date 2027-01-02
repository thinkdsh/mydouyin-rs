//! 写操作全局串行闸门与结果分类。
//!
//! 所有经签名页发出的写请求（点赞、收藏、关注、评论、弹幕、稍后再看等）都串行通过
//! `WriteGate`：交互操作优先于后台写入；单次写请求 30s 超时，按 `tries` 重试（间隔 1s）；
//! 登录失效、签名未就绪、身份验证/验证码拦截均立即返回不重试。

// 计划固定 `WriteFailure` 内嵌 `PendingWrite`（含请求与重发脚本），因此按值返回的错误较大；
// 保持签名不变并对该 lint 放行。
#![allow(clippy::result_large_err)]

use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::Duration;

use mydouyin_api::comment::{
    comment_publish_js, comment_resend_js, parse_published_comment, COMMENT_PUBLISH_PATH,
};
use mydouyin_api::http::ApiError;
use mydouyin_api::web::{
    build_resend_js, build_write_endpoint, build_write_js, parse_write_reply, passport_decision,
    WebPage, WebPageError, WriteKind, WritePriority, WriteReply, WriteRequest,
};

pub const WRITE_TIMEOUT: Duration = Duration::from_secs(30);
pub const DEFAULT_RETRY_DELAY: Duration = Duration::from_secs(1);
/// 写操作结果未确认（求值超时）：请求可能已经到达抖音，自动重试可能造成重复副作用。
pub const MSG_WRITE_UNCONFIRMED: &str = "写操作未确认，请刷新后确认";
/// 写页面已关闭：宿主/账号页面已销毁，重试无意义且可能重复副作用。
pub const MSG_PAGE_CLOSED: &str = "抖音网页已关闭，请稍后重试";
/// 评论发布单次 JS 求值超时（JS 内最长 15s captcha 等待 + fetch，参考 Go 35s）。
pub const COMMENT_PUBLISH_TIMEOUT: Duration = Duration::from_secs(35);
/// 评论发布结果未确认（网络/eval 超时/空响应/非 JSON）：绝不自动重试，避免重复发帖。
pub const MSG_COMMENT_UNCONFIRMED: &str = "评论发送未确认，请刷新评论区确认后再重试";

#[derive(Debug, Clone)]
pub struct PendingWrite {
    pub request: WriteRequest,
    pub resend_js: String,
}

#[derive(Debug)]
pub enum WriteFailure {
    NeedLogin,
    NotSigned,
    Refused {
        http: u16,
        text: String,
    },
    RetriesExhausted(String),
    VerifyPassport {
        scene: String,
        decision: String,
        url: Option<String>,
        pending: PendingWrite,
    },
    VerifyCaptcha {
        pending: PendingWrite,
    },
    /// 写请求求值超时，结果未知（可能已生效也可能未生效）；不自动重试以避免重复点赞/评论。
    Unconfirmed(String),
    Web(String),
}

#[derive(Debug)]
pub enum ReplyOutcome {
    Success,
    Retry(String),
    Fatal(WriteFailure),
}

struct GateState {
    busy: bool,
    interactive_waiting: usize,
}

/// 全局写操作串行闸门：同时只允许一个写/读取占用签名页，交互操作优先。
pub struct WriteGate {
    state: Mutex<GateState>,
    cv: Condvar,
}

impl WriteGate {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(GateState {
                busy: false,
                interactive_waiting: 0,
            }),
            cv: Condvar::new(),
        }
    }

    fn lock_state(&self) -> MutexGuard<'_, GateState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// 获取闸门；返回的 `GateGuard` 在 drop 时释放并唤醒全部等待者。
    pub fn lock(&self, priority: WritePriority) -> GateGuard<'_> {
        let mut st = self.lock_state();
        match priority {
            WritePriority::Interactive => {
                st.interactive_waiting += 1;
                while st.busy {
                    st = self.cv.wait(st).unwrap_or_else(|e| e.into_inner());
                }
                st.interactive_waiting -= 1;
            }
            WritePriority::Background => {
                while st.busy || st.interactive_waiting > 0 {
                    st = self.cv.wait(st).unwrap_or_else(|e| e.into_inner());
                }
            }
        }
        st.busy = true;
        GateGuard { gate: self }
    }
}

impl Default for WriteGate {
    fn default() -> Self {
        Self::new()
    }
}

/// `WriteGate` 的 RAII 守卫。
pub struct GateGuard<'a> {
    gate: &'a WriteGate,
}

impl Drop for GateGuard<'_> {
    fn drop(&mut self) {
        let mut st = self.gate.lock_state();
        st.busy = false;
        self.gate.cv.notify_all();
    }
}

/// `prepare_write` 失败的统一归类：此时尚未执行任何写 JS，请求一定没有发出。
/// 页面关闭保持原关闭提示，其余（含就绪等待超时）归为 `NotSigned`（签名页未就绪可重试），
/// 不再把 `prepare` 排队/就绪超时包装成 `抖音网页操作失败：等待抖音网页超时`。
fn prepare_failure(e: WebPageError) -> WriteFailure {
    match e {
        WebPageError::Closed => WriteFailure::Web(MSG_PAGE_CLOSED.to_string()),
        _ => WriteFailure::NotSigned,
    }
}

/// 通过签名页发送一次写请求，带交互/后台优先级、重试与结果分类。
///
/// - 登录失效（status_code=8）、签名未就绪（notReady）、身份验证（passport verify）、
///   验证码拦截（verify）均立即返回，不重试；
/// - `eval_js` 返回 [`WebPageError::Timeout`] 时写请求可能已在页面发出，自动重试可能造成
///   重复副作用（重复点赞/评论/关注），因此返回 [`WriteFailure::Unconfirmed`] 且不重试；
/// - 其余可重试回复按 `req.tries`（至少 1 次）重试，每次重试前等待 `retry_delay`。
pub fn send_write(
    page: &dyn WebPage,
    gate: &WriteGate,
    req: &WriteRequest,
    retry_delay: Duration,
) -> Result<WriteReply, WriteFailure> {
    let _guard = gate.lock(req.priority);
    // prepare 阶段尚未发出任何写 JS：失败只代表页面未就绪/可稍后重试，不是“写结果未确认”。
    page.prepare_write().map_err(prepare_failure)?;
    let url = build_write_endpoint(&req.endpoint, &req.query);
    let js = build_write_js(&url, &req.content_type, &req.body);
    let resend_js = build_resend_js(&url, &req.content_type, &req.body);
    let tries = req.tries.max(1);
    let mut last = String::new();
    for attempt in 0..tries {
        if attempt > 0 {
            std::thread::sleep(retry_delay);
        }
        let raw = match page.eval_js(&js, WRITE_TIMEOUT) {
            Ok(raw) => raw,
            // 求值超时无法判断请求是否已生效：不自动重试，避免重复副作用。
            Err(WebPageError::Timeout) => {
                return Err(WriteFailure::Unconfirmed(MSG_WRITE_UNCONFIRMED.to_string()));
            }
            // 页面已关闭是致命错误：不重试（重试只会对已销毁页面反复失败/重复副作用）。
            Err(WebPageError::Closed) => {
                return Err(WriteFailure::Web(MSG_PAGE_CLOSED.to_string()));
            }
            Err(e) => {
                last = e.to_string();
                continue;
            }
        };
        let reply = match parse_write_reply(&raw) {
            Ok(reply) => reply,
            Err(e) => {
                last = e.to_string();
                continue;
            }
        };
        match classify_reply(&reply, req, &resend_js) {
            ReplyOutcome::Success => return Ok(reply),
            ReplyOutcome::Fatal(failure) => return Err(failure),
            ReplyOutcome::Retry(msg) => last = msg,
        }
    }
    Err(WriteFailure::RetriesExhausted(last))
}

/// 发送一次评论发布（顶层评论/回复/带图评论），**只 eval 一次，绝不自动重试**
/// （参考 Go `PublishComment`：超时/模糊响应直接视为未确认，避免重复发帖）。
///
/// - 发布 JS 自带签名等待、csrf 降级头与 captcha DOM 轮询；`resend_js` 为仅 fetch 的简化版，
///   供 Passport 验证后续接单次重发；
/// - 登录失效（code 8）、签名未就绪（notReady）、Passport（身份验证）、验证码（verify）均
///   立即返回对应失败，不重试；
/// - HTTP 200 且 status_code=0 时校验发布响应：空响应/非 JSON → [`WriteFailure::Unconfirmed`]；
///   业务错误（status_msg）→ [`WriteFailure::Refused`]（携带中文消息）；code 8 → 需登录；
/// - 网络/eval 错误或超时、无法解析的写回复 → [`WriteFailure::Unconfirmed`]；
/// - 其它 HTTP 非 200 或未接受 → [`WriteFailure::Refused`]（固定 `评论发送失败（HTTP n）`
///   文案，不透出原始响应体）。
pub fn send_comment_publish(
    page: &dyn WebPage,
    gate: &WriteGate,
    body: &str,
) -> Result<WriteReply, WriteFailure> {
    let _guard = gate.lock(WritePriority::Interactive);
    // prepare 阶段尚未发出评论发布请求：失败返回未就绪可重试，避免误导为已发出或网页故障。
    page.prepare_write().map_err(prepare_failure)?;
    let js = comment_publish_js(body);
    let resend_js = comment_resend_js(body);
    let request = WriteRequest::form(
        COMMENT_PUBLISH_PATH,
        String::new(),
        body.to_string(),
        WriteKind::Comment,
        1,
    );
    // 只求值一次：任何错误（含超时）都可能发生在请求已发出之后，不自动重试。
    let raw = match page.eval_js(&js, COMMENT_PUBLISH_TIMEOUT) {
        Ok(raw) => raw,
        Err(_) => {
            return Err(WriteFailure::Unconfirmed(
                MSG_COMMENT_UNCONFIRMED.to_string(),
            ))
        }
    };
    let reply = match parse_write_reply(&raw) {
        Ok(reply) => reply,
        Err(_) => {
            return Err(WriteFailure::Unconfirmed(
                MSG_COMMENT_UNCONFIRMED.to_string(),
            ))
        }
    };
    match classify_reply(&reply, &request, &resend_js) {
        ReplyOutcome::Success => finish_comment_publish_reply(reply),
        ReplyOutcome::Fatal(failure) => Err(failure),
        ReplyOutcome::Retry(_) => {
            if reply.http == 200 {
                // HTTP 200 但 status_code 非 0（非 8）：解析业务错误消息（参考 Go PublishedComment）。
                finish_comment_publish_reply(reply)
            } else {
                // 非 200 响应体可能是多 KB 的 HTML/WAF 页面：用固定文案，不把原始 body
                // 透出到 CommentPublishState.message/CoreEvent::Error/日志。
                Err(WriteFailure::Refused {
                    http: reply.http,
                    text: format!("评论发送失败（HTTP {}）", reply.http),
                })
            }
        }
    }
}

/// 校验评论发布响应文本：空响应/非 JSON → 未确认；code 8 → 需登录；业务错误 →
/// 拒绝并保留服务端中文消息。
fn finish_comment_publish_reply(reply: WriteReply) -> Result<WriteReply, WriteFailure> {
    if reply.text.trim().is_empty() {
        return Err(WriteFailure::Unconfirmed(
            MSG_COMMENT_UNCONFIRMED.to_string(),
        ));
    }
    match parse_published_comment(reply.text.as_bytes()) {
        Ok(_) => Ok(reply),
        Err(ApiError::StatusCode { code: 8, .. }) => Err(WriteFailure::NeedLogin),
        Err(ApiError::Other(msg)) => Err(WriteFailure::Refused {
            http: reply.http,
            text: msg,
        }),
        Err(_) => Err(WriteFailure::Unconfirmed(
            MSG_COMMENT_UNCONFIRMED.to_string(),
        )),
    }
}

pub(crate) fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        s.chars().take(max).collect()
    }
}

/// 分类写操作回复：成功、可重试或致命失败。
///
/// 判定顺序与 Go `writeReply.outcome` 一致：notReady → 未签名；HTTP 200 且
/// status_code=0 → 成功；status_code=8 → 需登录；passport verify → 身份验证；
/// verify → 验证码；其余可重试。
pub fn classify_reply(reply: &WriteReply, req: &WriteRequest, resend_js: &str) -> ReplyOutcome {
    if reply.not_ready {
        return ReplyOutcome::Fatal(WriteFailure::NotSigned);
    }
    if reply.http == 200 && reply.code == Some(0) {
        return ReplyOutcome::Success;
    }
    if reply.code == Some(8) {
        return ReplyOutcome::Fatal(WriteFailure::NeedLogin);
    }
    if let Some(info) = passport_decision(&reply.passport) {
        return ReplyOutcome::Fatal(WriteFailure::VerifyPassport {
            scene: info.scene,
            decision: info.decision,
            url: info.url,
            pending: PendingWrite {
                request: req.clone(),
                resend_js: resend_js.to_string(),
            },
        });
    }
    if reply.verify {
        return ReplyOutcome::Fatal(WriteFailure::VerifyCaptcha {
            pending: PendingWrite {
                request: req.clone(),
                resend_js: resend_js.to_string(),
            },
        });
    }
    ReplyOutcome::Retry(format!(
        "抖音没接受（HTTP {}）：{}",
        reply.http,
        truncate_chars(&reply.text, 200)
    ))
}

/// 解析 follow_status（0/1/2）并校验与期望的 `on` 一致。
pub fn validate_follow_reply(reply: &WriteReply, on: bool) -> Result<i64, String> {
    let value: serde_json::Value =
        serde_json::from_str(&reply.text).map_err(|_| "抖音关注回复不是有效的 JSON".to_string())?;
    let status = match value
        .get("follow_status")
        .and_then(serde_json::Value::as_i64)
    {
        Some(status) if (0..=2).contains(&status) => status,
        _ => return Err("抖音未返回有效的关注状态".to_string()),
    };
    if (status != 0) != on {
        return Err("抖音未更新关注状态".to_string());
    }
    Ok(status)
}

#[cfg(test)]
mod tests {
    use super::*;
    use mydouyin_api::web::{VerifyFlowMode, VerifyFlowResult, WebPageError, WriteKind};
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{mpsc, Arc};
    use std::thread;

    struct MockPage {
        replies: Mutex<VecDeque<Result<String, WebPageError>>>,
        scripts: Mutex<Vec<String>>,
        prepares: AtomicUsize,
        fail_prepare: bool,
        prepare_timeout: bool,
    }

    impl MockPage {
        fn new(replies: Vec<Result<String, WebPageError>>) -> Self {
            Self {
                replies: Mutex::new(replies.into()),
                scripts: Mutex::new(Vec::new()),
                prepares: AtomicUsize::new(0),
                fail_prepare: false,
                prepare_timeout: false,
            }
        }

        fn script_count(&self) -> usize {
            self.scripts.lock().unwrap().len()
        }
    }

    impl WebPage for MockPage {
        fn eval_js(&self, js: &str, _timeout: Duration) -> Result<String, WebPageError> {
            self.scripts.lock().unwrap().push(js.to_string());
            self.replies
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(Err(WebPageError::Unavailable("no scripted reply".into())))
        }

        fn prepare_write(&self) -> Result<(), WebPageError> {
            self.prepares.fetch_add(1, Ordering::SeqCst);
            if self.prepare_timeout {
                Err(WebPageError::Timeout)
            } else if self.fail_prepare {
                Err(WebPageError::Unavailable("prepare failed".into()))
            } else {
                Ok(())
            }
        }

        fn page_get(
            &self,
            _path_and_query: &str,
            _timeout: Duration,
        ) -> Result<Vec<u8>, WebPageError> {
            Err(WebPageError::Unavailable("unused".into()))
        }

        fn open_verify_page(
            &self,
            _url: Option<&str>,
            _timeout: Duration,
        ) -> Result<(), WebPageError> {
            Ok(())
        }

        fn run_verify_flow(
            &self,
            _mode: &VerifyFlowMode,
            _timeout: Duration,
        ) -> Result<VerifyFlowResult, WebPageError> {
            Ok(VerifyFlowResult {
                passed: true,
                message: None,
            })
        }

        fn cookies(&self) -> Result<Vec<(String, String)>, WebPageError> {
            Ok(Vec::new())
        }

        fn write_cookies(&self, _cookies: &[(String, String)]) -> Result<(), WebPageError> {
            Ok(())
        }

        fn close(&self) {}
    }

    fn ok_reply() -> Result<String, WebPageError> {
        Ok(
            r#"{"http":200,"code":0,"text":"{\"status_code\":0}","passport":"","verify":false}"#
                .to_string(),
        )
    }

    fn retry_reply() -> Result<String, WebPageError> {
        Ok(r#"{"http":500,"code":null,"text":"x"}"#.to_string())
    }

    fn like_req(tries: u8) -> WriteRequest {
        WriteRequest::form(
            "/aweme/v1/web/commit/item/digg/",
            String::new(),
            "aweme_id=1&item_type=0&type=1".to_string(),
            WriteKind::Like,
            tries,
        )
    }

    fn send(page: &MockPage, req: &WriteRequest) -> Result<WriteReply, WriteFailure> {
        let gate = WriteGate::new();
        send_write(page, &gate, req, Duration::ZERO)
    }

    #[test]
    fn success_first_try() {
        let page = MockPage::new(vec![ok_reply()]);
        let req = like_req(3);
        let reply = send(&page, &req).expect("success");
        assert_eq!(reply.http, 200);
        assert_eq!(reply.code, Some(0));
        assert_eq!(page.script_count(), 1);
        assert_eq!(page.prepares.load(Ordering::SeqCst), 1);
        let scripts = page.scripts.lock().unwrap();
        assert!(scripts[0].contains("/aweme/v1/web/commit/item/digg/?device_platform=webapp"));
        assert!(scripts[0].contains("aweme_id=1"));
        assert!(scripts[0].contains("signingReady"));
    }

    #[test]
    fn eval_timeout_is_unconfirmed_without_retry() {
        let page = MockPage::new(vec![Err(WebPageError::Timeout), ok_reply()]);
        let req = like_req(3);
        match send(&page, &req) {
            Err(WriteFailure::Unconfirmed(msg)) => {
                assert_eq!(msg, MSG_WRITE_UNCONFIRMED);
                assert!(msg.contains("写操作未确认"));
            }
            other => panic!("expected Unconfirmed, got {other:?}"),
        }
        assert_eq!(page.script_count(), 1, "timeout must not retry write");
    }

    #[test]
    fn closed_eval_error_is_fatal_without_retry() {
        let page = MockPage::new(vec![Err(WebPageError::Closed), ok_reply()]);
        let req = like_req(3);
        match send(&page, &req) {
            Err(WriteFailure::Web(msg)) => assert_eq!(msg, MSG_PAGE_CLOSED),
            other => panic!("expected Web failure for closed page, got {other:?}"),
        }
        assert_eq!(page.script_count(), 1, "closed page must not retry");
    }

    #[test]
    fn non_timeout_eval_error_still_retries() {
        let page = MockPage::new(vec![
            Err(WebPageError::Unavailable("busy".into())),
            ok_reply(),
        ]);
        let req = like_req(3);
        assert!(send(&page, &req).is_ok());
        assert_eq!(page.script_count(), 2);
    }

    #[test]
    fn prepare_failure_is_not_signed_retryable_without_eval() {
        let mut page = MockPage::new(vec![ok_reply()]);
        page.fail_prepare = true;
        let req = like_req(3);
        match send(&page, &req) {
            Err(f @ WriteFailure::NotSigned) => {
                assert_eq!(
                    crate::verify::write_failure_message(&f),
                    "抖音网页签名尚未就绪，请稍后重试"
                );
            }
            other => panic!("expected NotSigned failure, got {other:?}"),
        }
        assert_eq!(page.script_count(), 0);
        assert_eq!(page.prepares.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn prepare_timeout_is_not_signed_and_not_web_timeout_message() {
        let mut page = MockPage::new(vec![ok_reply()]);
        page.prepare_timeout = true;
        let req = like_req(3);
        match send(&page, &req) {
            Err(f @ WriteFailure::NotSigned) => {
                let msg = crate::verify::write_failure_message(&f);
                assert!(!msg.contains("等待抖音网页超时"), "{msg}");
            }
            other => panic!("expected NotSigned failure, got {other:?}"),
        }
        assert_eq!(page.script_count(), 0);
    }

    #[test]
    fn retries_then_success() {
        let page = MockPage::new(vec![retry_reply(), retry_reply(), ok_reply()]);
        let req = like_req(3);
        let reply = send(&page, &req).expect("third try succeeds");
        assert_eq!(reply.code, Some(0));
        assert_eq!(page.script_count(), 3);
    }

    #[test]
    fn retries_exhausted() {
        let page = MockPage::new(vec![retry_reply(), retry_reply(), retry_reply()]);
        let req = like_req(3);
        match send(&page, &req) {
            Err(WriteFailure::RetriesExhausted(msg)) => assert!(msg.contains("HTTP 500")),
            other => panic!("expected RetriesExhausted, got {other:?}"),
        }
        assert_eq!(page.script_count(), 3);
    }

    #[test]
    fn need_login_no_retry() {
        let page = MockPage::new(vec![
            Ok(r#"{"http":200,"code":8,"text":"please login"}"#.to_string()),
            ok_reply(),
        ]);
        let req = like_req(3);
        assert!(matches!(send(&page, &req), Err(WriteFailure::NeedLogin)));
        assert_eq!(page.script_count(), 1);
    }

    #[test]
    fn not_ready_no_retry() {
        let page = MockPage::new(vec![
            Ok(r#"{"http":0,"text":"","notReady":true}"#.to_string()),
            ok_reply(),
        ]);
        let req = like_req(3);
        assert!(matches!(send(&page, &req), Err(WriteFailure::NotSigned)));
        assert_eq!(page.script_count(), 1);
    }

    #[test]
    fn passport_returns_pending_without_retry() {
        let decision = r#"{"account_flow":"verify","url":"https://cdn.example/verify.js","event_params":{"verify_scene":"/aweme/v1/web/commit/item/digg/"}}"#;
        let raw = serde_json::json!({"http": 200, "code": null, "text": "", "passport": decision})
            .to_string();
        let page = MockPage::new(vec![Ok(raw), ok_reply()]);
        let req = like_req(3);
        match send(&page, &req) {
            Err(WriteFailure::VerifyPassport {
                scene,
                decision: got_decision,
                url,
                pending,
            }) => {
                assert_eq!(scene, "/aweme/v1/web/commit/item/digg/");
                assert_eq!(got_decision, decision);
                assert_eq!(url.as_deref(), Some("https://cdn.example/verify.js"));
                assert_eq!(pending.request.endpoint, req.endpoint);
                assert!(pending
                    .resend_js
                    .contains("/aweme/v1/web/commit/item/digg/?device_platform=webapp"));
                assert!(pending.resend_js.contains("aweme_id=1"));
                assert!(!pending.resend_js.contains("signingReady"));
            }
            other => panic!("expected VerifyPassport, got {other:?}"),
        }
        assert_eq!(page.script_count(), 1);
    }

    #[test]
    fn comment_tries_one() {
        let page = MockPage::new(vec![retry_reply(), ok_reply()]);
        let req = WriteRequest::form(
            "/aweme/v1/web/comment/publish/",
            String::new(),
            "aweme_id=1&text=hi".to_string(),
            WriteKind::Comment,
            1,
        );
        assert!(matches!(
            send(&page, &req),
            Err(WriteFailure::RetriesExhausted(_))
        ));
        assert_eq!(page.script_count(), 1);
    }

    #[test]
    fn captcha_verify_returns_pending() {
        let page = MockPage::new(vec![
            Ok(r#"{"http":200,"code":null,"text":"","verify":true}"#.to_string()),
            ok_reply(),
        ]);
        let req = like_req(3);
        match send(&page, &req) {
            Err(WriteFailure::VerifyCaptcha { pending }) => {
                assert_eq!(pending.request.endpoint, req.endpoint);
                assert!(pending.resend_js.contains("aweme_id=1"));
            }
            other => panic!("expected VerifyCaptcha, got {other:?}"),
        }
        assert_eq!(page.script_count(), 1);
    }

    fn publish(page: &MockPage, body: &str) -> Result<WriteReply, WriteFailure> {
        let gate = WriteGate::new();
        send_comment_publish(page, &gate, body)
    }

    fn publish_ok_raw() -> Result<String, WebPageError> {
        Ok(serde_json::json!({
            "http": 200,
            "code": 0,
            "text": r#"{"status_code":0,"comment":{"cid":"c9","text":"hi"}}"#,
            "passport": "",
            "verify": false
        })
        .to_string())
    }

    #[test]
    fn comment_publish_success_evals_once_with_full_js() {
        let page = MockPage::new(vec![publish_ok_raw(), publish_ok_raw()]);
        let reply = publish(&page, "aweme_id=v1&text=hi").expect("publish ok");
        assert_eq!(reply.http, 200);
        assert_eq!(reply.code, Some(0));
        assert_eq!(page.script_count(), 1, "publish must eval exactly once");
        assert_eq!(page.prepares.load(Ordering::SeqCst), 1);
        let scripts = page.scripts.lock().unwrap();
        let js = &scripts[0];
        for want in [
            "/aweme/v1/web/comment/publish",
            "x-secsdk-csrf-token",
            "DOWNGRADE",
            r#"credentials: "include""#,
            "captcha_container",
            "hasCaptcha",
            "signingReady",
            "mousemove",
            "__mdPointerSeen",
            "await new Promise",
            "fetch(u, fetchInit)",
        ] {
            assert!(js.contains(want), "publish js missing {want}");
        }
        assert!(js.contains(r#"["aweme_id=v1&text=hi"]"#));
    }

    #[test]
    fn comment_publish_http_500_is_refused_with_fixed_message_without_retry() {
        let page = MockPage::new(vec![
            Ok(r#"{"http":500,"code":null,"text":"server error"}"#.to_string()),
            publish_ok_raw(),
        ]);
        match publish(&page, "aweme_id=v1&text=hi") {
            Err(WriteFailure::Refused { http, text }) => {
                assert_eq!(http, 500);
                assert_eq!(text, "评论发送失败（HTTP 500）");
                assert!(!text.contains("server error"));
            }
            other => panic!("expected Refused, got {other:?}"),
        }
        assert_eq!(page.script_count(), 1);
    }

    #[test]
    fn comment_publish_non_200_html_body_is_not_exposed() {
        // 多 KB HTML/WAF 页：固定文案，不透出原始响应体到提示/错误事件。
        let huge_html = format!("<html>{}</html>", "x".repeat(4096));
        let page = MockPage::new(vec![Ok(serde_json::json!({
            "http": 403,
            "code": null,
            "text": huge_html,
            "passport": "",
            "verify": false
        })
        .to_string())]);
        match publish(&page, "aweme_id=v1&text=hi") {
            Err(WriteFailure::Refused { http, text }) => {
                assert_eq!(http, 403);
                assert_eq!(text, "评论发送失败（HTTP 403）");
                assert!(text.chars().count() <= 200);
            }
            other => panic!("expected Refused, got {other:?}"),
        }
        assert_eq!(page.script_count(), 1);
    }

    #[test]
    fn comment_publish_empty_or_non_json_is_unconfirmed_without_retry() {
        // 空响应（HTTP 200 code 0 text 空）。
        let page = MockPage::new(vec![
            Ok(r#"{"http":200,"code":0,"text":"","passport":"","verify":false}"#.to_string()),
            publish_ok_raw(),
        ]);
        match publish(&page, "aweme_id=v1&text=hi") {
            Err(WriteFailure::Unconfirmed(msg)) => assert_eq!(msg, MSG_COMMENT_UNCONFIRMED),
            other => panic!("expected Unconfirmed, got {other:?}"),
        }
        assert_eq!(page.script_count(), 1);

        // 非 JSON 响应文本。
        let page = MockPage::new(vec![
            Ok(serde_json::json!({
                "http": 200,
                "code": 0,
                "text": "<html>challenge</html>",
                "passport": "",
                "verify": false
            })
            .to_string()),
            publish_ok_raw(),
        ]);
        assert!(matches!(
            publish(&page, "aweme_id=v1&text=hi"),
            Err(WriteFailure::Unconfirmed(msg)) if msg == MSG_COMMENT_UNCONFIRMED
        ));
        assert_eq!(page.script_count(), 1);

        // eval 返回值本身无法解析为写回复。
        let page = MockPage::new(vec![Ok("not json".to_string()), publish_ok_raw()]);
        assert!(matches!(
            publish(&page, "aweme_id=v1&text=hi"),
            Err(WriteFailure::Unconfirmed(_))
        ));
        assert_eq!(page.script_count(), 1);
    }

    #[test]
    fn comment_publish_eval_timeout_and_errors_are_unconfirmed_without_retry() {
        let page = MockPage::new(vec![Err(WebPageError::Timeout), publish_ok_raw()]);
        match publish(&page, "aweme_id=v1&text=hi") {
            Err(WriteFailure::Unconfirmed(msg)) => assert_eq!(msg, MSG_COMMENT_UNCONFIRMED),
            other => panic!("expected Unconfirmed, got {other:?}"),
        }
        assert_eq!(page.script_count(), 1, "timeout must not retry publish");

        // 非超时 eval 错误同样不重试（请求可能已发出）。
        let page = MockPage::new(vec![
            Err(WebPageError::Unavailable("busy".into())),
            publish_ok_raw(),
        ]);
        match publish(&page, "aweme_id=v1&text=hi") {
            Err(WriteFailure::Unconfirmed(msg)) => assert_eq!(msg, MSG_COMMENT_UNCONFIRMED),
            other => panic!("expected Unconfirmed, got {other:?}"),
        }
        assert_eq!(page.script_count(), 1);
    }

    #[test]
    fn comment_publish_verify_captcha_returns_pending_once() {
        let page = MockPage::new(vec![
            Ok(r#"{"http":200,"code":null,"text":"","passport":"","verify":true}"#.to_string()),
            publish_ok_raw(),
        ]);
        match publish(&page, "aweme_id=v1&text=hi") {
            Err(WriteFailure::VerifyCaptcha { pending }) => {
                assert_eq!(pending.request.kind, WriteKind::Comment);
                assert_eq!(pending.request.endpoint, COMMENT_PUBLISH_PATH);
                assert!(pending.resend_js.contains("/aweme/v1/web/comment/publish"));
                assert!(pending.resend_js.contains("aweme_id=v1&text=hi"));
                for banned in [
                    "hasCaptcha",
                    "captcha",
                    "setTimeout",
                    "signingReady",
                    "notReady",
                ] {
                    assert!(
                        !pending.resend_js.contains(banned),
                        "comment resend js must not contain {banned}"
                    );
                }
            }
            other => panic!("expected VerifyCaptcha, got {other:?}"),
        }
        assert_eq!(page.script_count(), 1);
        assert_eq!(page.prepares.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn comment_publish_passport_returns_pending_resend_once() {
        let decision = r#"{"account_flow":"verify","url":"https://lf-douyin-pc-web.douyinstatic.com/obj/passport-fe/verify.js","event_params":{"verify_reason":"gateway_biz_verify","verify_scene":"/aweme/v1/web/comment/publish"},"verify_way_name_list":"mobile_sms_verify,qr_code_verify"}"#;
        let raw = serde_json::json!({
            "http": 200,
            "code": null,
            "text": "",
            "passport": decision,
            "verify": false
        })
        .to_string();
        let page = MockPage::new(vec![Ok(raw), publish_ok_raw()]);
        match publish(&page, "aweme_id=v1&text=hi") {
            Err(WriteFailure::VerifyPassport {
                scene,
                decision: got_decision,
                url,
                pending,
            }) => {
                assert_eq!(scene, "/aweme/v1/web/comment/publish");
                assert_eq!(got_decision, decision);
                assert!(url.is_some());
                assert_eq!(pending.request.kind, WriteKind::Comment);
                assert!(pending.resend_js.contains("/aweme/v1/web/comment/publish"));
                assert!(pending.resend_js.contains("aweme_id=v1&text=hi"));
                assert!(!pending.resend_js.contains("hasCaptcha"));
                assert!(!pending.resend_js.contains("setTimeout"));
                assert!(!pending.resend_js.contains("signingReady"));
            }
            other => panic!("expected VerifyPassport, got {other:?}"),
        }
        assert_eq!(page.script_count(), 1);
    }

    #[test]
    fn comment_publish_not_ready_code8_and_business_error_classification() {
        // notReady → NotSigned。
        let page = MockPage::new(vec![
            Ok(r#"{"http":0,"text":"","notReady":true}"#.to_string()),
            publish_ok_raw(),
        ]);
        assert!(matches!(
            publish(&page, "aweme_id=v1&text=hi"),
            Err(WriteFailure::NotSigned)
        ));
        assert_eq!(page.script_count(), 1);

        // code 8 → NeedLogin。
        let page = MockPage::new(vec![
            Ok(serde_json::json!({
                "http": 200,
                "code": 8,
                "text": r#"{"status_code":8,"status_msg":"用户未登录"}"#,
                "passport": "",
                "verify": false
            })
            .to_string()),
            publish_ok_raw(),
        ]);
        assert!(matches!(
            publish(&page, "aweme_id=v1&text=hi"),
            Err(WriteFailure::NeedLogin)
        ));
        assert_eq!(page.script_count(), 1);

        // HTTP 200 但 status_code 非 0：解析业务错误消息为 Refused。
        let page = MockPage::new(vec![
            Ok(serde_json::json!({
                "http": 200,
                "code": 5,
                "text": r#"{"status_code":5,"status_msg":"评论太频繁"}"#,
                "passport": "",
                "verify": false
            })
            .to_string()),
            publish_ok_raw(),
        ]);
        match publish(&page, "aweme_id=v1&text=hi") {
            Err(WriteFailure::Refused { http, text }) => {
                assert_eq!(http, 200);
                assert_eq!(text, "评论太频繁");
            }
            other => panic!("expected Refused, got {other:?}"),
        }
        assert_eq!(page.script_count(), 1);

        // 200 code 0 但响应内 status_code=8 → NeedLogin。
        let page = MockPage::new(vec![
            Ok(serde_json::json!({
                "http": 200,
                "code": 0,
                "text": r#"{"status_code":8,"status_msg":"用户未登录"}"#,
                "passport": "",
                "verify": false
            })
            .to_string()),
            publish_ok_raw(),
        ]);
        assert!(matches!(
            publish(&page, "aweme_id=v1&text=hi"),
            Err(WriteFailure::NeedLogin)
        ));
        assert_eq!(page.script_count(), 1);
    }

    #[test]
    fn comment_publish_prepare_failure_is_not_signed_without_eval() {
        let mut page = MockPage::new(vec![publish_ok_raw()]);
        page.fail_prepare = true;
        match publish(&page, "aweme_id=v1&text=hi") {
            Err(WriteFailure::NotSigned) => {}
            other => panic!("expected NotSigned failure, got {other:?}"),
        }
        assert_eq!(page.script_count(), 0);
    }

    fn reply_with_text(text: &str) -> WriteReply {
        WriteReply {
            http: 200,
            code: Some(0),
            text: text.to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn follow_status_validation() {
        assert_eq!(
            validate_follow_reply(
                &reply_with_text(r#"{"status_code":0,"follow_status":1}"#),
                true
            ),
            Ok(1)
        );
        assert!(validate_follow_reply(
            &reply_with_text(r#"{"status_code":0,"follow_status":0}"#),
            true
        )
        .is_err());
        assert_eq!(
            validate_follow_reply(
                &reply_with_text(r#"{"status_code":0,"follow_status":2}"#),
                true
            ),
            Ok(2)
        );
        assert!(validate_follow_reply(
            &reply_with_text(r#"{"status_code":0,"follow_status":9}"#),
            true
        )
        .is_err());
        assert!(validate_follow_reply(&reply_with_text("not json"), true).is_err());
        assert!(validate_follow_reply(&reply_with_text(r#"{"status_code":0}"#), true).is_err());
        assert_eq!(
            validate_follow_reply(
                &reply_with_text(r#"{"status_code":0,"follow_status":0}"#),
                false
            ),
            Ok(0)
        );
        assert!(validate_follow_reply(
            &reply_with_text(r#"{"status_code":0,"follow_status":1}"#),
            false
        )
        .is_err());
    }

    #[test]
    fn gate_serializes_and_interactive_prioritizes() {
        let gate = Arc::new(WriteGate::new());
        let (tx_acq, rx_acq) = mpsc::channel::<()>();
        let (tx_release, rx_release) = mpsc::channel::<()>();
        let (tx_order, rx_order) = mpsc::channel::<u8>();

        // A：先以 Background 持门。
        let gate_a = Arc::clone(&gate);
        let handle_a = thread::spawn(move || {
            let _guard = gate_a.lock(WritePriority::Background);
            tx_acq.send(()).unwrap();
            rx_release.recv().unwrap();
        });
        rx_acq.recv().unwrap();

        // B：Interactive 排队，必须先于后台 C 获得闸门。
        let gate_b = Arc::clone(&gate);
        let tx_b = tx_order.clone();
        let handle_b = thread::spawn(move || {
            let _guard = gate_b.lock(WritePriority::Interactive);
            tx_b.send(1).unwrap();
        });

        // 确定性等待 B 进入交互等待状态（interactive_waiting > 0），不依赖固定 sleep。
        let mut waited = 0usize;
        loop {
            let waiting = gate.lock_state().interactive_waiting;
            if waiting > 0 {
                break;
            }
            waited += 1;
            assert!(waited < 100_000, "interactive waiter never queued");
            thread::yield_now();
        }

        // C：Background 排队。
        let gate_c = Arc::clone(&gate);
        let tx_c = tx_order.clone();
        let handle_c = thread::spawn(move || {
            let _guard = gate_c.lock(WritePriority::Background);
            tx_c.send(2).unwrap();
        });
        drop(tx_order);

        // 释放 A：交互 B 必须先进入，后台 C 随后。
        tx_release.send(()).unwrap();
        let first = rx_order
            .recv_timeout(Duration::from_secs(5))
            .expect("first entrant");
        let second = rx_order
            .recv_timeout(Duration::from_secs(5))
            .expect("second entrant");
        assert_eq!(first, 1, "interactive write must precede background");
        assert_eq!(second, 2);

        handle_a.join().unwrap();
        handle_b.join().unwrap();
        handle_c.join().unwrap();
    }
}
