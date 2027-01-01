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

use mydouyin_api::web::{
    build_resend_js, build_write_endpoint, build_write_js, parse_write_reply, passport_decision,
    WebPage, WebPageError, WritePriority, WriteReply, WriteRequest,
};

pub const WRITE_TIMEOUT: Duration = Duration::from_secs(30);
pub const DEFAULT_RETRY_DELAY: Duration = Duration::from_secs(1);
/// 写操作结果未确认（求值超时）：请求可能已经到达抖音，自动重试可能造成重复副作用。
pub const MSG_WRITE_UNCONFIRMED: &str = "写操作未确认，请刷新后确认";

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
    page.prepare_write()
        .map_err(|e| WriteFailure::Web(e.to_string()))?;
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

fn truncate_chars(s: &str, max: usize) -> String {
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
    use mydouyin_api::web::{WebPageError, WriteKind};
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{mpsc, Arc};
    use std::thread;

    struct MockPage {
        replies: Mutex<VecDeque<Result<String, WebPageError>>>,
        scripts: Mutex<Vec<String>>,
        prepares: AtomicUsize,
        fail_prepare: bool,
    }

    impl MockPage {
        fn new(replies: Vec<Result<String, WebPageError>>) -> Self {
            Self {
                replies: Mutex::new(replies.into()),
                scripts: Mutex::new(Vec::new()),
                prepares: AtomicUsize::new(0),
                fail_prepare: false,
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
            if self.fail_prepare {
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
    fn prepare_failure_is_web_failure() {
        let mut page = MockPage::new(vec![ok_reply()]);
        page.fail_prepare = true;
        let req = like_req(3);
        match send(&page, &req) {
            Err(WriteFailure::Web(msg)) => assert!(msg.contains("prepare failed")),
            other => panic!("expected Web failure, got {other:?}"),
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
