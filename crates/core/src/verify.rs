//! 验证兜底编排、页面读取窗口与 Cookie 同步续期。
//!
//! 参考 Go `internal/dy/write.go`（PassportError/Resend、pageFetch、syncCookies）与
//! `internal/dy/comment_publish.go`（评论验证码不自动重发）。
//!
//! 策略回顾：
//! - 可见验证流程由 `WebPage::run_verify_flow` 在真实抖音页面内完成（Passport 运行
//!   PassportVerifyJS，Captcha 轮询验证码并探测被扣留读取），只有 `passed == true`
//!   才视为验证通过；窗口关闭/失败/超时不重发、不延长窗口；
//! - Passport（身份验证）：通过后自动重发待完成写操作一次；
//! - Captcha（安全验证）：通过后评论遇验证码**不自动重发**（提示用户手动重发），
//!   其它写操作自动重发一次；验证通过后开启 180s 页内读取窗口；
//! - 任意路线的自动重发最多一次，不级联自动重发；
//! - 每次写/验证/页面操作后把页面 Cookie 同步回账号存储，但页面未登录快照绝不覆盖有效登录。
//!
//! 真实写操作与验证码/身份验证触发依赖真实账号与抖音风控，无法自动测试；本模块的纯逻辑与
//! mock 测试覆盖策略与协议分支，真实链路由 Task 10 人工验收。

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use mydouyin_api::comment::PublishMention;
use mydouyin_api::http::ApiError;
use mydouyin_api::web::{
    parse_write_reply, VerifyFlowMode, VerifyFlowResult, WebPage, WebPageError, WriteKind,
    WritePriority, WriteReply,
};

use crate::accounts::{is_valid_session, AccountStore, Accounts};
use crate::cookies::{self, Cookie};
use crate::write::{classify_reply, PendingWrite, ReplyOutcome, WriteFailure, WriteGate};

/// Captcha 验证通过后的页内读取窗口时长。
pub const ON_PAGE_WINDOW: Duration = Duration::from_secs(180);
/// 可见验证窗口最长等待时间（阻塞在 core 后台线程，不阻塞 UI/core 循环）。
pub const VERIFY_PAGE_TIMEOUT: Duration = Duration::from_secs(180);
/// 验证后续接重发单次 JS 求值超时。
pub const RESEND_TIMEOUT: Duration = Duration::from_secs(60);
/// 页内读取单次超时。
pub const READ_TIMEOUT: Duration = Duration::from_secs(20);
/// 读取任务被账号切换/取消时的固定错误文案（与写任务过期提示一致）。
pub const MSG_READ_CANCELLED: &str = "账号已切换，操作已取消";
/// 验证窗口失败时的固定提示。
pub const MSG_VERIFY_INCOMPLETE: &str = "验证未完成：请重试";
/// 验证窗口在截止时间内未被用户关闭（超时，不算验证通过）。
pub const MSG_VERIFY_TIMEOUT: &str = "验证未完成：超时";
/// 写操作 Captcha 验证流程使用的被扣留读取探测路径（已登录 profile/self）。
pub const WRITE_CAPTCHA_PROBE_PATH_QUERY: &str =
    "/aweme/v1/web/user/profile/self/?device_platform=webapp&aid=6383&channel=channel_pc_web";

/// 验证类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VerifyKind {
    /// 身份验证（短信或扫码）。
    Passport,
    /// 安全验证（验证码）。
    Captcha,
}

/// 一次待执行的验证请求（由写失败产生）。
#[derive(Debug, Clone)]
pub struct VerificationRequest {
    pub kind: VerifyKind,
    pub scene: String,
    /// 原始 `x-tt-verify-passport-decision` header（Passport 流程使用）。
    pub decision: String,
    /// `decision.url`（仅保留作展示/参考，不再直接导航到该资源地址）。
    pub url: Option<String>,
    /// Captcha 流程探测路径+query（写操作固定 profile/self；Passport 为空）。
    pub probe_path_query: String,
    pub pending: PendingWrite,
}

/// 验证执行结果。
#[derive(Debug)]
pub enum VerifyOutcome {
    /// 已完成可见验证并自动重发（成功或失败）。
    Resent(Result<WriteReply, WriteFailure>),
    /// 验证完成但按策略需用户手动重发（评论遇验证码）。
    ManualRetry(String),
    /// 验证未完成/失败提示（不自动重发）。
    Message(String),
}

/// 验证结束后的纯状态映射结果（供 runtime 发事件/回滚/开启读取窗口）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifyTransition {
    /// `VerifyState { active: false, message }` 的消息。
    pub message: Option<String>,
    /// 需要额外发送 `CoreEvent::Error` 的文案（无则不发）。
    pub error: Option<String>,
    /// 是否应用写成功状态（`Resent(Ok(_))`）。
    pub apply_success: bool,
    /// 是否开启/延长页内读取窗口。
    pub on_page_until: bool,
}

// ---------------------------------------------------------------------------
// 共享上下文类型（Task 5/7/8 复用；不得重复定义）
// ---------------------------------------------------------------------------

/// 当前视频互动状态快照（乐观更新前记录，失败回滚用）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InteractionSnapshot {
    pub aweme_id: String,
    pub liked: bool,
    pub saved: bool,
    pub follow_status: i64,
    pub like_count: i64,
}

/// 评论草稿中的图片附件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageAttachment {
    pub data: Vec<u8>,
    pub file_name: String,
    pub pasted: bool,
}

/// 评论发布草稿（Task 7 复用同一结构）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommentDraft {
    pub video_id: String,
    pub text: String,
    pub reply_id: Option<String>,
    pub reply_to_reply_id: Option<String>,
    pub mentions: Vec<PublishMention>,
    pub image: Option<ImageAttachment>,
}

/// 统一写操作上下文：写成功后据此后置状态/发事件，验证续接/失败时回滚。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WriteContext {
    Like {
        aweme_id: String,
        desired: bool,
        before: InteractionSnapshot,
    },
    Collect {
        aweme_id: String,
        aweme_type: i64,
        desired: bool,
        before: InteractionSnapshot,
    },
    Follow {
        aweme_id: String,
        author_uid: String,
        desired: bool,
        before: InteractionSnapshot,
    },
    CommentLike {
        video_id: String,
        comment_id: String,
        reply: bool,
        desired: bool,
        /// 乐观更新前的点赞状态与赞数（字段级回滚用，Task 6 评论赞）。
        before_liked: bool,
        before_likes: i64,
    },
    PublishComment {
        video_id: String,
        draft: CommentDraft,
    },
    Danmaku {
        video_id: String,
        text: String,
        at_ms: i64,
        uid: String,
    },
}

// ---------------------------------------------------------------------------
// 纯策略
// ---------------------------------------------------------------------------

/// 验证提示文案（不包含场景/URL 等敏感或长文本；场景由 UI 单独展示）。
pub fn verify_hint(kind: VerifyKind, _scene: &str) -> String {
    match kind {
        VerifyKind::Passport => {
            "抖音要求先完成身份验证（短信或扫码），请在弹出的验证窗口完成验证".to_string()
        }
        VerifyKind::Captcha => "抖音要求完成安全验证，请在弹出的验证窗口完成验证".to_string(),
    }
}

/// 可见验证完成后是否自动重发：Passport 全部自动重发；Captcha 仅评论不自动重发。
pub fn should_auto_resend(kind: VerifyKind, write_kind: WriteKind) -> bool {
    match kind {
        VerifyKind::Passport => true,
        VerifyKind::Captcha => write_kind != WriteKind::Comment,
    }
}

/// 当前是否处于页内读取窗口（`now < until`）。
pub fn read_via_page(on_page_until: Option<Instant>, now: Instant) -> bool {
    on_page_until.is_some_and(|t| now < t)
}

/// 分类页面读取的原始回复：验证/验证头/空文本 → Verify；403 → Js("HTTP 403")；
/// 其余非 200 → Js("HTTP N")；否则成功返回字节。
pub fn classify_page_fetch(
    http: u16,
    text: &str,
    verify: bool,
    verify_header: &str,
) -> Result<Vec<u8>, WebPageError> {
    if verify || !verify_header.trim().is_empty() || text.is_empty() {
        return Err(WebPageError::Verify);
    }
    if http == 403 {
        return Err(WebPageError::Js("HTTP 403".to_string()));
    }
    if http != 200 {
        return Err(WebPageError::Js(format!("HTTP {http}")));
    }
    Ok(text.as_bytes().to_vec())
}

/// 页内读取目标路径与 query（不含域名；`WebPage::page_get` 内部会拼上 douyin.com）。
pub fn page_read_target(path: &str, query: &str) -> String {
    format!("{path}?device_platform=webapp&aid=6383&channel=channel_pc_web&{query}")
}

/// 在签名页内读取 JSON 字节（20s 超时）；空响应视为需要验证。
///
/// 供 Task 6 评论/表情读取在后台线程使用（页面读取窗口内或验证后）。
pub fn fetch_read_json_bytes(
    page: &dyn WebPage,
    path: &str,
    query: &str,
) -> Result<Vec<u8>, WebPageError> {
    let target = page_read_target(path, query);
    let bytes = page.page_get(&target, READ_TIMEOUT)?;
    if bytes.is_empty() {
        return Err(WebPageError::Verify);
    }
    Ok(bytes)
}

/// 将页面读取到的 `(name, value)` 归一为抖音域 `Cookie` 列表（跳过空名）。
pub fn cookies_from_pairs(pairs: &[(String, String)]) -> Vec<Cookie> {
    pairs
        .iter()
        .filter(|(name, _)| !name.trim().is_empty())
        .map(|(name, value)| Cookie {
            name: name.clone(),
            value: value.clone(),
            domain: ".douyin.com".into(),
            path: "/".into(),
            expires: 0,
            secure: false,
            http_only: false,
        })
        .collect()
}

fn same_cookie_values(a: &[Cookie], b: &[Cookie]) -> bool {
    let set = |list: &[Cookie]| -> BTreeSet<(String, String)> {
        list.iter()
            .map(|c| (c.name.clone(), c.value.clone()))
            .collect()
    };
    set(a) == set(b)
}

/// 后台线程从页面读取到的 Cookie 快照（只含 name/value，不携带存储状态）。
///
/// 后台线程**只允许**读取 `page.cookies()` 并把快照发回 core 线程；所有账号存储写入
/// 都由 core 线程在 [`apply_cookie_snapshot`] 中校验后执行，避免界面切换/删除账号后
/// 后台线程按过期状态覆盖当前镜像或复活已删除账号的 Cookie 文件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CookieSnapshot {
    pub session: String,
    /// 产生快照时的账号代次（core 用于丢弃过期快照）。
    pub generation: u64,
    pub pairs: Vec<(String, String)>,
}

/// 把已读取的页面 Cookie 写入存储（不修改 `accounts` 元数据）并返回是否变化：
///
/// - 页面快照缺少有效登录（无 `sessionid`）时**不覆盖**，返回 `Ok(false)`；
/// - 与已有会话 Cookie 的 name/value 集合相同（忽略顺序）时不重写，返回 `Ok(false)`；
/// - 否则仅覆盖该会话 Cookie 文件（若为当前会话同时刷新 `cookies.json` 镜像）；
/// - 仅应在 core 线程调用（写入串行化）。
pub fn apply_cookies_to_store(
    store: &AccountStore,
    accounts: &Accounts,
    session: &str,
    pairs: &[(String, String)],
) -> Result<bool, String> {
    if !is_valid_session(session) {
        return Err("账号会话名无效".to_string());
    }
    let new = cookies_from_pairs(pairs);
    // 页面未登录快照（例如验证页退出登录）不能覆盖有效登录。
    if !cookies::logged_in(&new) {
        return Ok(false);
    }
    let existing = store.load_cookies(session).unwrap_or_default();
    if same_cookie_values(&new, &existing) {
        return Ok(false);
    }
    let sync_mirror = accounts.current == session;
    store.save_cookies(session, &new, sync_mirror)?;
    Ok(true)
}

/// 在 core 线程应用后台页面 Cookie 快照（runtime 唯一使用的安全路径）：
///
/// - 代次不匹配（账号已切换/变更）→ 丢弃并返回 `Ok(false)`，不写任何文件；
/// - 会话已不在 `accounts.list`（账号已删除）→ 丢弃并返回 `Ok(false)`，不复活 Cookie 文件；
/// - 其余交给 [`apply_cookies_to_store`]（仅当前会话刷新镜像，未登录快照不覆盖）。
pub fn apply_cookie_snapshot(
    snapshot: &CookieSnapshot,
    store: &AccountStore,
    accounts: &Accounts,
    current_generation: u64,
) -> Result<bool, String> {
    if snapshot.generation != current_generation {
        return Ok(false);
    }
    if accounts.index_of(&snapshot.session).is_none() {
        return Ok(false);
    }
    apply_cookies_to_store(store, accounts, &snapshot.session, &snapshot.pairs)
}

/// 页面 Cookie 同步回账号存储并返回是否发生变化：
///
/// - 页面快照缺少有效登录（无 `sessionid`）时**不覆盖**，返回 `Ok(false)`；
/// - 与已有会话 Cookie 的 name/value 集合相同（忽略顺序）时不重写，返回 `Ok(false)`；
/// - 否则仅覆盖该会话 Cookie 文件（若为当前会话同时刷新 `cookies.json` 镜像），
///   不改动 `accounts.json` 元数据与当前会话；返回 `Ok(true)`。
///
/// 注意：仅供测试/诊断探针等显式单线程调用；runtime 后台线程必须只发送
/// [`CookieSnapshot`]，由 core 线程调用 [`apply_cookie_snapshot`]（防止 TOCTOU）。
pub fn sync_web_cookies(
    page: &dyn WebPage,
    store: &AccountStore,
    accounts: &mut Accounts,
    session: &str,
) -> Result<bool, String> {
    if !is_valid_session(session) {
        return Err("账号会话名无效".to_string());
    }
    let pairs = page.cookies().map_err(|e| e.to_string())?;
    apply_cookies_to_store(store, accounts, session, &pairs)
}

/// 写失败的中文摘要（不包含 Cookie/签名等敏感值）。
pub fn write_failure_message(failure: &WriteFailure) -> String {
    match failure {
        WriteFailure::NeedLogin => "抖音说没登录，请重新扫码登录".to_string(),
        WriteFailure::NotSigned => "抖音网页签名尚未就绪，请稍后重试".to_string(),
        WriteFailure::Refused { http, .. } => format!("抖音拒绝了操作（HTTP {http}）"),
        WriteFailure::RetriesExhausted(_) => "操作失败，请稍后重试".to_string(),
        WriteFailure::VerifyPassport { .. } => "抖音要求先完成身份验证，请重试".to_string(),
        WriteFailure::VerifyCaptcha { .. } => "抖音要求完成安全验证，请重试".to_string(),
        WriteFailure::Unconfirmed(msg) => msg.clone(),
        WriteFailure::Web(msg) => format!("抖音网页操作失败：{msg}"),
    }
}

/// 验证结果的策略归类。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VerificationEffect {
    /// 已自动重发且成功。
    Completed,
    /// 重发后仍要求验证（不再级联自动重发）。
    StillRequired,
    /// 验证完成但需用户手动重发（评论遇验证码）。
    ManualRetry(String),
    /// 验证未完成/重发失败。
    Failed(String),
}

/// 把 `VerifyOutcome` 归类为纯策略结果。
pub fn outcome_effect(outcome: &VerifyOutcome) -> VerificationEffect {
    match outcome {
        VerifyOutcome::Resent(Ok(_)) => VerificationEffect::Completed,
        VerifyOutcome::Resent(Err(WriteFailure::VerifyPassport { .. }))
        | VerifyOutcome::Resent(Err(WriteFailure::VerifyCaptcha { .. })) => {
            VerificationEffect::StillRequired
        }
        VerifyOutcome::Resent(Err(other)) => {
            VerificationEffect::Failed(write_failure_message(other))
        }
        VerifyOutcome::ManualRetry(msg) => VerificationEffect::ManualRetry(msg.clone()),
        VerifyOutcome::Message(msg) => VerificationEffect::Failed(msg.clone()),
    }
}

/// 验证结束后的状态迁移（纯逻辑，供 runtime 状态机与单测复用）。
pub fn verify_terminal_transition(kind: VerifyKind, outcome: &VerifyOutcome) -> VerifyTransition {
    match outcome_effect(outcome) {
        VerificationEffect::Completed => VerifyTransition {
            message: Some("验证完成".to_string()),
            error: None,
            apply_success: true,
            on_page_until: kind == VerifyKind::Captcha,
        },
        VerificationEffect::StillRequired => VerifyTransition {
            message: Some("仍需完成验证，请重试".to_string()),
            error: Some("仍需完成验证，请重试".to_string()),
            apply_success: false,
            on_page_until: false,
        },
        VerificationEffect::ManualRetry(msg) => VerifyTransition {
            message: Some(msg),
            error: None,
            apply_success: false,
            // 评论遇验证码：验证已通过，同样开启页面读取窗口。
            on_page_until: kind == VerifyKind::Captcha,
        },
        VerificationEffect::Failed(msg) => VerifyTransition {
            message: Some(msg.clone()),
            error: Some(msg),
            apply_success: false,
            on_page_until: false,
        },
    }
}

/// 把验证类型映射为可见页面的验证流程模式。
pub fn verify_flow_mode(req: &VerificationRequest) -> VerifyFlowMode {
    match req.kind {
        VerifyKind::Passport => VerifyFlowMode::Passport {
            decision: req.decision.clone(),
        },
        VerifyKind::Captcha => {
            let probe = if req.probe_path_query.trim().is_empty() {
                WRITE_CAPTCHA_PROBE_PATH_QUERY.to_string()
            } else {
                req.probe_path_query.clone()
            };
            VerifyFlowMode::Captcha {
                probe_path_query: probe,
            }
        }
    }
}

/// 合并可见验证流程结果与窗口错误为 `Ok(passed)` 或错误提示。
fn flow_outcome(result: Result<VerifyFlowResult, WebPageError>) -> Result<bool, String> {
    match result {
        Ok(VerifyFlowResult { passed: true, .. }) => Ok(true),
        Ok(VerifyFlowResult {
            passed: false,
            message,
        }) => Err(message
            .filter(|m| !m.trim().is_empty())
            .unwrap_or_else(|| MSG_VERIFY_INCOMPLETE.to_string())),
        Err(WebPageError::Timeout) => Err(MSG_VERIFY_TIMEOUT.to_string()),
        Err(_) => Err(MSG_VERIFY_INCOMPLETE.to_string()),
    }
}

/// 执行可见验证流程并在需要时续接重发；由 core 后台线程调用。
///
/// - 先调用 `page.run_verify_flow`（Passport 在可见页面运行 PassportVerifyJS；Captcha
///   在可见页面轮询验证码并探测被扣留读取）；只有 `passed == true` 才视为验证通过；
///   `passed == false`、超时或其它错误均返回 `Message(...)`，不重发、不延长窗口；
/// - Passport 全部、Captcha 非评论：仅在重发阶段持有 `WriteGate(Interactive)`，调用
///   `eval_js(resend_js)` 一次并按 `classify_reply` 分类，不级联重试；
/// - Captcha + 评论：不发出任何 JS，返回 `ManualRetry` 提示用户重新发送评论。
pub fn run_verification(
    page: &dyn WebPage,
    gate: &WriteGate,
    req: &VerificationRequest,
    resend_timeout: Duration,
) -> VerifyOutcome {
    run_verification_cancellable(page, gate, req, resend_timeout, None)
}

/// 同 [`run_verification`]，但允许账号切换/退出时置位 `cancel` 以阻止过期的自动重发
/// （不中断已打开的可见验证窗口；完成/失败后不再重发）。
pub fn run_verification_cancellable(
    page: &dyn WebPage,
    gate: &WriteGate,
    req: &VerificationRequest,
    resend_timeout: Duration,
    cancel: Option<&AtomicBool>,
) -> VerifyOutcome {
    let mode = verify_flow_mode(req);
    let result = page.run_verify_flow(&mode, VERIFY_PAGE_TIMEOUT);
    if let Err(msg) = flow_outcome(result) {
        return VerifyOutcome::Message(msg);
    }
    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return VerifyOutcome::Message("验证已取消".to_string());
    }
    if !should_auto_resend(req.kind, req.pending.request.kind) {
        return VerifyOutcome::ManualRetry("验证已通过，请重新点击发送评论".to_string());
    }
    let _guard = gate.lock(WritePriority::Interactive);
    let raw = match page.eval_js(&req.pending.resend_js, resend_timeout) {
        Ok(raw) => raw,
        // 重发求值超时同样结果未知：不重试，避免重复副作用。
        Err(WebPageError::Timeout) => {
            return VerifyOutcome::Resent(Err(WriteFailure::Unconfirmed(
                crate::write::MSG_WRITE_UNCONFIRMED.to_string(),
            )));
        }
        Err(e) => return VerifyOutcome::Resent(Err(WriteFailure::Web(e.to_string()))),
    };
    let reply = match parse_write_reply(&raw) {
        Ok(reply) => reply,
        Err(e) => return VerifyOutcome::Resent(Err(WriteFailure::Web(e.to_string()))),
    };
    match classify_reply(&reply, &req.pending.request, &req.pending.resend_js) {
        ReplyOutcome::Success => VerifyOutcome::Resent(Ok(reply)),
        ReplyOutcome::Fatal(failure) => VerifyOutcome::Resent(Err(failure)),
        // 验证后续接只发一次，不再自动重试。
        ReplyOutcome::Retry(msg) => VerifyOutcome::Resent(Err(WriteFailure::RetriesExhausted(msg))),
    }
}

// ---------------------------------------------------------------------------
// 页内读取任务编排（Task 6 消费）
// ---------------------------------------------------------------------------

/// 后台读取目的（Task 6 评论/回复/表情/弹幕读取用来关联结果）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadPurpose {
    Comments {
        video_id: String,
        cursor: i64,
        insert_id: String,
    },
    Replies {
        video_id: String,
        comment_id: String,
        cursor: i64,
        insert_id: String,
    },
    Emojis,
    Danmaku {
        video_id: String,
        from_ms: i64,
        to_ms: i64,
    },
    Other(String),
}

/// 一次后台读取的最终结果。
#[derive(Debug)]
pub struct ReadExecution {
    /// 成功返回响应字节，失败返回中文错误摘要。
    pub result: Result<Vec<u8>, String>,
    /// 本次读取是否触发并完成了可见验证（成功后应开启/延长页内读取窗口）。
    pub verified: bool,
}

/// 直接 HTTP 读取错误是否应触发可见验证后重试：
/// `Verify` / `Empty` / `NotJson` / `Status 403`。
pub fn read_needs_verify(error: &ApiError) -> bool {
    matches!(
        error,
        ApiError::Verify { .. }
            | ApiError::Empty { .. }
            | ApiError::NotJson { .. }
            | ApiError::Status { status: 403, .. }
    )
}

fn cancelled_read() -> ReadExecution {
    ReadExecution {
        result: Err(MSG_READ_CANCELLED.to_string()),
        verified: false,
    }
}

fn verify_and_retry_read<G, H, V, S>(
    path: &str,
    query: &str,
    cancelled: &mut impl FnMut() -> bool,
    page_get: &mut G,
    on_verify_required: &mut H,
    open_verify: &mut V,
    sync_cookies: &mut S,
) -> ReadExecution
where
    G: FnMut(&str, &str) -> Result<Vec<u8>, WebPageError>,
    H: FnMut() -> Result<(), String>,
    V: FnMut(&str) -> Result<(), String>,
    S: FnMut(),
{
    if cancelled() {
        return cancelled_read();
    }
    if let Err(msg) = on_verify_required() {
        return ReadExecution {
            result: Err(msg),
            verified: false,
        };
    }
    if cancelled() {
        return cancelled_read();
    }
    let probe_path_query = page_read_target(path, query);
    if let Err(msg) = open_verify(&probe_path_query) {
        return ReadExecution {
            result: Err(msg),
            verified: false,
        };
    }
    if cancelled() {
        return cancelled_read();
    }
    // 验证窗口关闭后先同步续期 Cookie，再通过签名页重试读取一次（不循环）。
    sync_cookies();
    match page_get(path, query) {
        Ok(bytes) if !cancelled() => {
            // 读取成功后再次同步（读取本身也可能续期 Cookie）。
            sync_cookies();
            ReadExecution {
                result: Ok(bytes),
                verified: true,
            }
        }
        Ok(_) => cancelled_read(),
        Err(e) => ReadExecution {
            result: Err(e.to_string()),
            verified: true,
        },
    }
}

/// 后台读取编排（纯逻辑，可在无 WebView2/网络时用闭包 mock 单测）：
///
/// - `on_page=true`（页内读取窗口内）：直接走 `page_get`；`Verify` 时打开可见验证窗口，
///   完成后延长窗口并重试一次；
/// - `on_page=false`：先走直接 HTTP；遇到 `Verify/Empty/NotJson/Status 403` 先尝试
///   隐藏签名页 `page_get` 一次（楼中楼等接口直连缺 ticket guard 常返回空/非 JSON，页面
///   签名即可成功）；只有页面也返回 `Verify` 时才打开可见验证窗口，完成后重试一次
///   `page_get`；其它错误直接返回；
/// - 成功后调用 `sync_cookies` 同步页面续期 Cookie（后台线程执行，不在 core 线程）。
#[allow(clippy::too_many_arguments)]
pub fn execute_read<C, D, G, H, V, S>(
    path: &str,
    query: &str,
    on_page: bool,
    mut cancelled: C,
    mut direct: D,
    mut page_get: G,
    mut on_verify_required: H,
    mut open_verify: V,
    mut sync_cookies: S,
) -> ReadExecution
where
    C: FnMut() -> bool,
    D: FnMut() -> Result<Vec<u8>, ApiError>,
    G: FnMut(&str, &str) -> Result<Vec<u8>, WebPageError>,
    H: FnMut() -> Result<(), String>,
    V: FnMut(&str) -> Result<(), String>,
    S: FnMut(),
{
    if cancelled() {
        return cancelled_read();
    }
    if on_page {
        return match page_get(path, query) {
            Ok(bytes) if !cancelled() => {
                sync_cookies();
                ReadExecution {
                    result: Ok(bytes),
                    verified: false,
                }
            }
            Ok(_) => cancelled_read(),
            Err(WebPageError::Verify) => verify_and_retry_read(
                path,
                query,
                &mut cancelled,
                &mut page_get,
                &mut on_verify_required,
                &mut open_verify,
                &mut sync_cookies,
            ),
            Err(e) => ReadExecution {
                result: Err(e.to_string()),
                verified: false,
            },
        };
    }
    match direct() {
        Ok(bytes) if !cancelled() => {
            sync_cookies();
            ReadExecution {
                result: Ok(bytes),
                verified: false,
            }
        }
        Ok(_) => cancelled_read(),
        Err(err) if read_needs_verify(&err) => match page_get(path, query) {
            Ok(bytes) if !cancelled() => {
                sync_cookies();
                ReadExecution {
                    result: Ok(bytes),
                    verified: true,
                }
            }
            Ok(_) => cancelled_read(),
            Err(WebPageError::Verify) => verify_and_retry_read(
                path,
                query,
                &mut cancelled,
                &mut page_get,
                &mut on_verify_required,
                &mut open_verify,
                &mut sync_cookies,
            ),
            Err(e) => ReadExecution {
                result: Err(e.to_string()),
                verified: false,
            },
        },
        Err(err) => ReadExecution {
            result: Err(err.to_string()),
            verified: false,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mydouyin_api::web::WriteRequest;
    use std::collections::VecDeque;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use std::sync::Mutex;

    const ALL_WRITE_KINDS: [WriteKind; 7] = [
        WriteKind::Like,
        WriteKind::Collect,
        WriteKind::Follow,
        WriteKind::Comment,
        WriteKind::CommentLike,
        WriteKind::Danmaku,
        WriteKind::Other,
    ];

    // --- mocks ---

    struct MockCookiePage {
        cookies: Result<Vec<(String, String)>, WebPageError>,
    }

    impl MockCookiePage {
        fn new(pairs: &[(&str, &str)]) -> Self {
            Self {
                cookies: Ok(pairs
                    .iter()
                    .map(|(n, v)| (n.to_string(), v.to_string()))
                    .collect()),
            }
        }
    }

    impl WebPage for MockCookiePage {
        fn eval_js(&self, _js: &str, _timeout: Duration) -> Result<String, WebPageError> {
            Err(WebPageError::Unavailable("eval unused".into()))
        }

        fn prepare_write(&self) -> Result<(), WebPageError> {
            Ok(())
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
            self.cookies.clone()
        }

        fn write_cookies(&self, _cookies: &[(String, String)]) -> Result<(), WebPageError> {
            Ok(())
        }

        fn close(&self) {}
    }

    struct MockPage {
        open_result: Mutex<Option<Result<(), WebPageError>>>,
        open_calls: AtomicUsize,
        open_url: Mutex<Option<Option<String>>>,
        open_timeout_ms: AtomicU64,
        flow_result: Mutex<Option<Result<VerifyFlowResult, WebPageError>>>,
        flow_calls: AtomicUsize,
        flow_mode: Mutex<Option<VerifyFlowMode>>,
        flow_timeout_ms: AtomicU64,
        eval_replies: Mutex<VecDeque<Result<String, WebPageError>>>,
        eval_calls: AtomicUsize,
        eval_scripts: Mutex<Vec<String>>,
        eval_timeout_ms: AtomicU64,
        page_get_replies: Mutex<VecDeque<Result<Vec<u8>, WebPageError>>>,
        page_get_targets: Mutex<Vec<String>>,
        page_get_timeout_ms: AtomicU64,
    }

    impl MockPage {
        fn new() -> Self {
            Self {
                open_result: Mutex::new(None),
                open_calls: AtomicUsize::new(0),
                open_url: Mutex::new(None),
                open_timeout_ms: AtomicU64::new(0),
                flow_result: Mutex::new(None),
                flow_calls: AtomicUsize::new(0),
                flow_mode: Mutex::new(None),
                flow_timeout_ms: AtomicU64::new(0),
                eval_replies: Mutex::new(VecDeque::new()),
                eval_calls: AtomicUsize::new(0),
                eval_scripts: Mutex::new(Vec::new()),
                eval_timeout_ms: AtomicU64::new(0),
                page_get_replies: Mutex::new(VecDeque::new()),
                page_get_targets: Mutex::new(Vec::new()),
                page_get_timeout_ms: AtomicU64::new(0),
            }
        }

        fn with_flow(self, result: Result<VerifyFlowResult, WebPageError>) -> Self {
            *self.flow_result.lock().unwrap() = Some(result);
            self
        }

        fn with_eval(self, reply: Result<String, WebPageError>) -> Self {
            self.eval_replies.lock().unwrap().push_back(reply);
            self
        }

        fn with_page_get(self, reply: Result<Vec<u8>, WebPageError>) -> Self {
            self.page_get_replies.lock().unwrap().push_back(reply);
            self
        }
    }

    impl WebPage for MockPage {
        fn eval_js(&self, js: &str, timeout: Duration) -> Result<String, WebPageError> {
            self.eval_calls.fetch_add(1, Ordering::SeqCst);
            self.eval_scripts.lock().unwrap().push(js.to_string());
            self.eval_timeout_ms
                .store(timeout.as_millis() as u64, Ordering::SeqCst);
            self.eval_replies
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| Err(WebPageError::Unavailable("no scripted reply".into())))
        }

        fn prepare_write(&self) -> Result<(), WebPageError> {
            Ok(())
        }

        fn page_get(
            &self,
            path_and_query: &str,
            timeout: Duration,
        ) -> Result<Vec<u8>, WebPageError> {
            self.page_get_targets
                .lock()
                .unwrap()
                .push(path_and_query.to_string());
            self.page_get_timeout_ms
                .store(timeout.as_millis() as u64, Ordering::SeqCst);
            self.page_get_replies
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(Err(WebPageError::Verify))
        }

        fn open_verify_page(
            &self,
            url: Option<&str>,
            timeout: Duration,
        ) -> Result<(), WebPageError> {
            self.open_calls.fetch_add(1, Ordering::SeqCst);
            *self.open_url.lock().unwrap() = Some(url.map(str::to_string));
            self.open_timeout_ms
                .store(timeout.as_millis() as u64, Ordering::SeqCst);
            self.open_result.lock().unwrap().take().unwrap_or(Ok(()))
        }

        fn run_verify_flow(
            &self,
            mode: &VerifyFlowMode,
            timeout: Duration,
        ) -> Result<VerifyFlowResult, WebPageError> {
            self.flow_calls.fetch_add(1, Ordering::SeqCst);
            *self.flow_mode.lock().unwrap() = Some(mode.clone());
            self.flow_timeout_ms
                .store(timeout.as_millis() as u64, Ordering::SeqCst);
            self.flow_result
                .lock()
                .unwrap()
                .take()
                .unwrap_or(Ok(VerifyFlowResult {
                    passed: true,
                    message: None,
                }))
        }

        fn cookies(&self) -> Result<Vec<(String, String)>, WebPageError> {
            Ok(Vec::new())
        }

        fn write_cookies(&self, _cookies: &[(String, String)]) -> Result<(), WebPageError> {
            Ok(())
        }

        fn close(&self) {}
    }

    fn temp_dir(tag: &str) -> PathBuf {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "mydouyin-verify-test-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn account(session: &str, uid: &str) -> crate::accounts::Account {
        crate::accounts::Account {
            session: session.into(),
            uid: uid.into(),
            sec_uid: format!("SEC{uid}"),
            name: format!("user{uid}"),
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

    fn like_pending() -> PendingWrite {
        PendingWrite {
            request: WriteRequest::form(
                "/aweme/v1/web/commit/item/digg/",
                String::new(),
                "aweme_id=1&item_type=0&type=1".to_string(),
                WriteKind::Like,
                3,
            ),
            resend_js: "resend-js-marker".to_string(),
        }
    }

    fn comment_pending() -> PendingWrite {
        PendingWrite {
            request: WriteRequest::form(
                "/aweme/v1/web/comment/publish/",
                String::new(),
                "aweme_id=1&text=hi".to_string(),
                WriteKind::Comment,
                1,
            ),
            resend_js: "comment-resend-js".to_string(),
        }
    }

    fn request(kind: VerifyKind, pending: PendingWrite) -> VerificationRequest {
        VerificationRequest {
            kind,
            scene: "/aweme/v1/web/commit/item/digg/".to_string(),
            decision: r#"{"account_flow":"verify"}"#.to_string(),
            url: Some("https://cdn.example/verify.js".to_string()),
            probe_path_query: if kind == VerifyKind::Captcha {
                WRITE_CAPTCHA_PROBE_PATH_QUERY.to_string()
            } else {
                String::new()
            },
            pending,
        }
    }

    fn failed_flow(message: &str) -> Result<VerifyFlowResult, WebPageError> {
        Ok(VerifyFlowResult {
            passed: false,
            message: Some(message.to_string()),
        })
    }

    fn ok_reply_raw() -> String {
        r#"{"http":200,"code":0,"text":"{\"status_code\":0}","passport":"","verify":false}"#
            .to_string()
    }

    #[test]
    fn should_auto_resend_matrix() {
        for kind in ALL_WRITE_KINDS {
            assert!(
                should_auto_resend(VerifyKind::Passport, kind),
                "Passport must auto-resend for {kind:?}"
            );
        }
        assert!(!should_auto_resend(VerifyKind::Captcha, WriteKind::Comment));
        for kind in ALL_WRITE_KINDS {
            if kind != WriteKind::Comment {
                assert!(
                    should_auto_resend(VerifyKind::Captcha, kind),
                    "Captcha must auto-resend for {kind:?}"
                );
            }
        }
    }

    #[test]
    fn verify_hint_strings() {
        assert_eq!(
            verify_hint(VerifyKind::Passport, "/aweme/v1/web/comment/publish"),
            "抖音要求先完成身份验证（短信或扫码），请在弹出的验证窗口完成验证"
        );
        assert_eq!(
            verify_hint(VerifyKind::Captcha, ""),
            "抖音要求完成安全验证，请在弹出的验证窗口完成验证"
        );
        assert_eq!(ON_PAGE_WINDOW, Duration::from_secs(180));
    }

    #[test]
    fn read_via_page_boundaries() {
        let now = Instant::now();
        assert!(!read_via_page(None, now));
        assert!(!read_via_page(Some(now), now));
        assert!(!read_via_page(Some(now - Duration::from_millis(1)), now));
        assert!(read_via_page(Some(now + Duration::from_millis(1)), now));
        assert!(read_via_page(Some(now + ON_PAGE_WINDOW), now));
    }

    #[test]
    fn classify_page_fetch_branches() {
        assert!(matches!(
            classify_page_fetch(200, "{}", true, ""),
            Err(WebPageError::Verify)
        ));
        assert!(matches!(
            classify_page_fetch(200, "{}", false, r#"{"verify":1}"#),
            Err(WebPageError::Verify)
        ));
        assert!(matches!(
            classify_page_fetch(200, "", false, "   "),
            Err(WebPageError::Verify)
        ));
        match classify_page_fetch(403, "forbidden", false, "") {
            Err(WebPageError::Js(msg)) => assert_eq!(msg, "HTTP 403"),
            other => panic!("expected Js(HTTP 403), got {other:?}"),
        }
        match classify_page_fetch(500, "oops", false, "") {
            Err(WebPageError::Js(msg)) => assert_eq!(msg, "HTTP 500"),
            other => panic!("expected Js(HTTP 500), got {other:?}"),
        }
        assert_eq!(
            classify_page_fetch(200, r#"{"status_code":0}"#, false, "  ").unwrap(),
            br#"{"status_code":0}"#.to_vec()
        );
    }

    #[test]
    fn page_read_target_and_fetch_read_json_bytes() {
        assert_eq!(
            page_read_target("/aweme/v1/web/comment/list/", "aweme_id=1&cursor=0"),
            "/aweme/v1/web/comment/list/?device_platform=webapp&aid=6383&channel=channel_pc_web&aweme_id=1&cursor=0"
        );

        let page = MockPage::new().with_page_get(Ok(b"{\"ok\":1}".to_vec()));
        let bytes = fetch_read_json_bytes(&page, "/aweme/v1/web/comment/list/", "aweme_id=1")
            .expect("page read");
        assert_eq!(bytes, b"{\"ok\":1}".to_vec());
        assert_eq!(page.page_get_timeout_ms.load(Ordering::SeqCst), 20_000);
        assert_eq!(
            page.page_get_targets.lock().unwrap().as_slice(),
            &["/aweme/v1/web/comment/list/?device_platform=webapp&aid=6383&channel=channel_pc_web&aweme_id=1".to_string()]
        );

        let verify = MockPage::new().with_page_get(Err(WebPageError::Verify));
        assert!(matches!(
            fetch_read_json_bytes(&verify, "/x", "q=1"),
            Err(WebPageError::Verify)
        ));

        let empty = MockPage::new().with_page_get(Ok(Vec::new()));
        assert!(matches!(
            fetch_read_json_bytes(&empty, "/x", "q=1"),
            Err(WebPageError::Verify)
        ));
    }

    #[test]
    fn sync_web_cookies_writes_valid_and_never_overwrites_with_logged_out() {
        let dir = temp_dir("sync");
        let store = AccountStore::new(&dir);
        let mut accs = Accounts {
            current: "s1".into(),
            list: vec![account("s1", "1")],
        };
        store
            .upsert(&mut accs, account("s1", "1"), &sample_cookies("old_secret"))
            .unwrap();
        let before_list = accs.list.clone();
        let before_current = accs.current.clone();

        // 有效新 Cookie：写入会话文件 + 当前镜像，且不改账号元数据。
        let page = MockCookiePage::new(&[("sessionid", "new_secret"), ("ttwid", "tt2")]);
        assert!(sync_web_cookies(&page, &store, &mut accs, "s1").unwrap());
        let loaded = store.load_cookies("s1").unwrap();
        assert_eq!(
            loaded,
            vec![
                Cookie {
                    name: "sessionid".into(),
                    value: "new_secret".into(),
                    domain: ".douyin.com".into(),
                    path: "/".into(),
                    expires: 0,
                    secure: false,
                    http_only: false,
                },
                Cookie {
                    name: "ttwid".into(),
                    value: "tt2".into(),
                    domain: ".douyin.com".into(),
                    path: "/".into(),
                    expires: 0,
                    secure: false,
                    http_only: false,
                },
            ]
        );
        assert_eq!(
            store.cookie_header("s1").unwrap(),
            "sessionid=new_secret; ttwid=tt2"
        );
        assert_eq!(accs.current, before_current);
        assert_eq!(accs.list, before_list);

        // DPAPI 落盘：磁盘字节不含明文 sessionid。
        for path in [
            store.account_cookies_path("s1").unwrap(),
            store.current_cookies_path(),
        ] {
            let raw = std::fs::read(&path).unwrap();
            assert!(
                !raw.windows("new_secret".len()).any(|w| w == b"new_secret"),
                "plaintext cookie leaked to {path:?}"
            );
        }
        // 镜像内容确实同步为新 Cookie（经 DPAPI 解密读取）。
        let mirror_raw = crate::secure::read_private(&store.current_cookies_path()).unwrap();
        let mirror: Vec<Cookie> = serde_json::from_slice(&mirror_raw).unwrap();
        assert_eq!(
            cookies::cookie_header(&mirror),
            "sessionid=new_secret; ttwid=tt2"
        );

        // 相同 name/value 集合（顺序不同）：返回 false，不重写。
        let same = MockCookiePage::new(&[("ttwid", "tt2"), ("sessionid", "new_secret")]);
        assert!(!sync_web_cookies(&same, &store, &mut accs, "s1").unwrap());

        // 页面未登录快照（缺 sessionid）：不覆盖已有有效登录。
        let logged_out = MockCookiePage::new(&[("ttwid", "tt3")]);
        assert!(!sync_web_cookies(&logged_out, &store, &mut accs, "s1").unwrap());
        assert_eq!(
            store.cookie_header("s1").unwrap(),
            "sessionid=new_secret; ttwid=tt2"
        );

        // 非法会话名拒绝。
        assert!(sync_web_cookies(&page, &store, &mut accs, "../bad").is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sync_web_cookies_non_current_updates_session_only() {
        let dir = temp_dir("sync-noncurrent");
        let store = AccountStore::new(&dir);
        let mut accs = Accounts::default();
        store
            .upsert(&mut accs, account("s1", "1"), &sample_cookies("one"))
            .unwrap();
        store
            .upsert(&mut accs, account("s2", "2"), &sample_cookies("two"))
            .unwrap();
        store.switch(&mut accs, "s1").unwrap();
        assert_eq!(accs.current, "s1");
        assert_eq!(
            store.cookie_header("s1").unwrap(),
            "sessionid=one; ttwid=tt"
        );

        let page = MockCookiePage::new(&[("sessionid", "two-renewed"), ("ttwid", "tt")]);
        assert!(sync_web_cookies(&page, &store, &mut accs, "s2").unwrap());
        assert_eq!(
            store.cookie_header("s2").unwrap(),
            "sessionid=two-renewed; ttwid=tt"
        );
        // 非当前会话的同步不覆盖当前镜像。
        assert_eq!(
            store.cookie_header("s1").unwrap(),
            "sessionid=one; ttwid=tt"
        );
        let mirror_raw = crate::secure::read_private(&store.current_cookies_path()).unwrap();
        let mirror: Vec<Cookie> = serde_json::from_slice(&mirror_raw).unwrap();
        assert_eq!(cookies::cookie_header(&mirror), "sessionid=one; ttwid=tt");
        assert_eq!(accs.current, "s1");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn apply_cookie_snapshot_ignores_stale_generation_and_removed_account() {
        let dir = temp_dir("snapshot-safe");
        let store = AccountStore::new(&dir);
        let mut accs = Accounts::default();
        store
            .upsert(&mut accs, account("s1", "1"), &sample_cookies("one"))
            .unwrap();
        store
            .upsert(&mut accs, account("s2", "2"), &sample_cookies("two"))
            .unwrap();
        store.switch(&mut accs, "s1").unwrap();

        // 代次过期的快照：完全忽略（不写会话文件、不覆盖当前镜像）。
        let stale = CookieSnapshot {
            session: "s2".into(),
            generation: 1,
            pairs: vec![
                ("sessionid".into(), "stale-secret".into()),
                ("ttwid".into(), "x".into()),
            ],
        };
        assert!(!apply_cookie_snapshot(&stale, &store, &accs, 2).unwrap());
        assert_eq!(
            store.cookie_header("s2").unwrap(),
            "sessionid=two; ttwid=tt"
        );
        let mirror_raw = crate::secure::read_private(&store.current_cookies_path()).unwrap();
        let mirror: Vec<Cookie> = serde_json::from_slice(&mirror_raw).unwrap();
        assert_eq!(cookies::cookie_header(&mirror), "sessionid=one; ttwid=tt");

        // 删除账号后：匹配代次的有效快照也不得复活其 Cookie 文件/目录。
        let removed_path = store.account_cookies_path("s2").unwrap();
        store.remove(&mut accs, "s2").unwrap();
        assert!(!removed_path.exists());
        let revive = CookieSnapshot {
            session: "s2".into(),
            generation: 2,
            pairs: vec![
                ("sessionid".into(), "resurrect".into()),
                ("ttwid".into(), "x".into()),
            ],
        };
        assert!(!apply_cookie_snapshot(&revive, &store, &accs, 2).unwrap());
        assert!(
            !removed_path.exists(),
            "removed account cookies file must not be recreated"
        );

        // 匹配代次且账号存在：更新当前账号会话文件与镜像。
        let fresh = CookieSnapshot {
            session: "s1".into(),
            generation: 2,
            pairs: vec![
                ("sessionid".into(), "renewed".into()),
                ("ttwid".into(), "tt".into()),
            ],
        };
        assert!(apply_cookie_snapshot(&fresh, &store, &accs, 2).unwrap());
        assert_eq!(
            store.cookie_header("s1").unwrap(),
            "sessionid=renewed; ttwid=tt"
        );
        let mirror_raw = crate::secure::read_private(&store.current_cookies_path()).unwrap();
        let mirror: Vec<Cookie> = serde_json::from_slice(&mirror_raw).unwrap();
        assert_eq!(
            cookies::cookie_header(&mirror),
            "sessionid=renewed; ttwid=tt"
        );
        // 页面未登录快照仍不覆盖。
        let logged_out = CookieSnapshot {
            session: "s1".into(),
            generation: 2,
            pairs: vec![("ttwid".into(), "tt".into())],
        };
        assert!(!apply_cookie_snapshot(&logged_out, &store, &accs, 2).unwrap());
        assert_eq!(
            store.cookie_header("s1").unwrap(),
            "sessionid=renewed; ttwid=tt"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn passport_verification_resends_once_and_succeeds() {
        let page = MockPage::new().with_eval(Ok(ok_reply_raw()));
        let gate = WriteGate::new();
        let req = request(VerifyKind::Passport, like_pending());
        let outcome = run_verification(&page, &gate, &req, RESEND_TIMEOUT);
        match outcome {
            VerifyOutcome::Resent(Ok(reply)) => {
                assert_eq!(reply.http, 200);
                assert_eq!(reply.code, Some(0));
            }
            other => panic!("expected Resent(Ok), got {other:?}"),
        }
        assert_eq!(page.flow_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            *page.flow_mode.lock().unwrap(),
            Some(VerifyFlowMode::Passport {
                decision: r#"{"account_flow":"verify"}"#.to_string()
            })
        );
        assert_eq!(page.flow_timeout_ms.load(Ordering::SeqCst), 180_000);
        assert_eq!(page.open_calls.load(Ordering::SeqCst), 0);
        assert_eq!(page.eval_calls.load(Ordering::SeqCst), 1);
        assert_eq!(page.eval_scripts.lock().unwrap()[0], "resend-js-marker");
        assert_eq!(page.eval_timeout_ms.load(Ordering::SeqCst), 60_000);
    }

    #[test]
    fn passport_resend_verify_again_is_still_required_without_cascade() {
        let decision = r#"{"account_flow":"verify","event_params":{"verify_scene":"/aweme/v1/web/commit/item/digg/"}}"#;
        let raw = serde_json::json!({"http": 200, "text": "", "passport": decision}).to_string();
        let page = MockPage::new()
            .with_eval(Ok(raw))
            .with_eval(Ok(ok_reply_raw()));
        let gate = WriteGate::new();
        let req = request(VerifyKind::Passport, like_pending());
        let outcome = run_verification(&page, &gate, &req, RESEND_TIMEOUT);
        match &outcome {
            VerifyOutcome::Resent(Err(WriteFailure::VerifyPassport { scene, .. })) => {
                assert_eq!(scene, "/aweme/v1/web/commit/item/digg/");
            }
            other => panic!("expected Resent(Err(VerifyPassport)), got {other:?}"),
        }
        // 只重发一次，不级联自动重发。
        assert_eq!(page.eval_calls.load(Ordering::SeqCst), 1);
        let transition = verify_terminal_transition(VerifyKind::Passport, &outcome);
        assert!(!transition.apply_success);
        assert!(!transition.on_page_until);
        assert_eq!(transition.message.as_deref(), Some("仍需完成验证，请重试"));
        assert_eq!(transition.error.as_deref(), Some("仍需完成验证，请重试"));
    }

    #[test]
    fn passport_resend_need_login_maps_failure() {
        let page = MockPage::new().with_eval(Ok(
            r#"{"http":200,"code":8,"text":"please login"}"#.to_string()
        ));
        let gate = WriteGate::new();
        let req = request(VerifyKind::Passport, like_pending());
        let outcome = run_verification(&page, &gate, &req, RESEND_TIMEOUT);
        assert!(matches!(
            outcome,
            VerifyOutcome::Resent(Err(WriteFailure::NeedLogin))
        ));
        assert_eq!(page.eval_calls.load(Ordering::SeqCst), 1);
        let transition = verify_terminal_transition(VerifyKind::Passport, &outcome);
        assert_eq!(
            transition.error.as_deref(),
            Some("抖音说没登录，请重新扫码登录")
        );
        assert_eq!(
            transition.message.as_deref(),
            Some("抖音说没登录，请重新扫码登录")
        );
    }

    #[test]
    fn passport_resend_retry_is_exhausted_without_retry_loop() {
        let page = MockPage::new().with_eval(Ok(r#"{"http":500,"text":"x"}"#.to_string()));
        let gate = WriteGate::new();
        let req = request(VerifyKind::Passport, like_pending());
        let outcome = run_verification(&page, &gate, &req, RESEND_TIMEOUT);
        match outcome {
            VerifyOutcome::Resent(Err(WriteFailure::RetriesExhausted(msg))) => {
                assert!(msg.contains("HTTP 500"));
            }
            other => panic!("expected RetriesExhausted, got {other:?}"),
        }
        assert_eq!(page.eval_calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn passport_resend_web_error_maps_to_web_failure() {
        let page = MockPage::new().with_eval(Err(WebPageError::Unavailable("boom".into())));
        let gate = WriteGate::new();
        let req = request(VerifyKind::Passport, like_pending());
        let outcome = run_verification(&page, &gate, &req, RESEND_TIMEOUT);
        assert!(matches!(
            outcome,
            VerifyOutcome::Resent(Err(WriteFailure::Web(_)))
        ));
    }

    #[test]
    fn passport_resend_eval_timeout_is_unconfirmed_without_retry() {
        let page = MockPage::new().with_eval(Err(WebPageError::Timeout));
        let gate = WriteGate::new();
        let req = request(VerifyKind::Passport, like_pending());
        let outcome = run_verification(&page, &gate, &req, RESEND_TIMEOUT);
        match &outcome {
            VerifyOutcome::Resent(Err(WriteFailure::Unconfirmed(msg))) => {
                assert_eq!(msg, crate::write::MSG_WRITE_UNCONFIRMED);
            }
            other => panic!("expected Unconfirmed, got {other:?}"),
        }
        assert_eq!(
            page.eval_calls.load(Ordering::SeqCst),
            1,
            "no cascade retry"
        );
        let transition = verify_terminal_transition(VerifyKind::Passport, &outcome);
        assert!(!transition.apply_success);
        assert_eq!(
            transition.error.as_deref(),
            Some(crate::write::MSG_WRITE_UNCONFIRMED)
        );
    }

    #[test]
    fn passport_failed_unavailable_and_closed_do_not_resend() {
        for (case, flow, want_msg) in [
            (
                "failed",
                failed_flow("验证未通过或已取消"),
                "验证未通过或已取消",
            ),
            (
                "unavailable",
                failed_flow("抖音身份验证组件不可用，请稍后重试"),
                "抖音身份验证组件不可用，请稍后重试",
            ),
            (
                "failed-empty-msg",
                Ok(VerifyFlowResult {
                    passed: false,
                    message: None,
                }),
                MSG_VERIFY_INCOMPLETE,
            ),
        ] {
            let page = MockPage::new()
                .with_flow(flow)
                .with_eval(Ok(ok_reply_raw()));
            let gate = WriteGate::new();
            let req = request(VerifyKind::Passport, like_pending());
            let outcome = run_verification(&page, &gate, &req, RESEND_TIMEOUT);
            match &outcome {
                VerifyOutcome::Message(msg) => assert_eq!(msg, want_msg, "case {case}"),
                other => panic!("expected Message for {case}, got {other:?}"),
            }
            assert_eq!(page.eval_calls.load(Ordering::SeqCst), 0, "case {case}");
            let transition = verify_terminal_transition(VerifyKind::Captcha, &outcome);
            assert!(!transition.apply_success);
            assert!(!transition.on_page_until);
        }

        // 窗口被关闭（Closed）同样不算通过，不重发、不延长窗口。
        let page = MockPage::new()
            .with_flow(Err(WebPageError::Closed))
            .with_eval(Ok(ok_reply_raw()));
        let gate = WriteGate::new();
        let req = request(VerifyKind::Captcha, like_pending());
        let outcome = run_verification(&page, &gate, &req, RESEND_TIMEOUT);
        match &outcome {
            VerifyOutcome::Message(msg) => assert_eq!(msg, MSG_VERIFY_INCOMPLETE),
            other => panic!("expected Message for closed, got {other:?}"),
        }
        assert_eq!(page.eval_calls.load(Ordering::SeqCst), 0);
        let transition = verify_terminal_transition(VerifyKind::Captcha, &outcome);
        assert!(!transition.apply_success);
        assert!(!transition.on_page_until);
        assert_eq!(transition.error.as_deref(), Some(MSG_VERIFY_INCOMPLETE));
    }

    #[test]
    fn open_verify_timeout_returns_timeout_message_without_resend() {
        let page = MockPage::new()
            .with_flow(Err(WebPageError::Timeout))
            .with_eval(Ok(ok_reply_raw()));
        let gate = WriteGate::new();
        let req = request(VerifyKind::Passport, like_pending());
        let outcome = run_verification(&page, &gate, &req, RESEND_TIMEOUT);
        match &outcome {
            VerifyOutcome::Message(msg) => assert_eq!(msg, MSG_VERIFY_TIMEOUT),
            other => panic!("expected Message(超时), got {other:?}"),
        }
        assert_eq!(page.flow_calls.load(Ordering::SeqCst), 1);
        assert_eq!(page.open_calls.load(Ordering::SeqCst), 0);
        assert_eq!(page.eval_calls.load(Ordering::SeqCst), 0);
        let transition = verify_terminal_transition(VerifyKind::Captcha, &outcome);
        assert!(!transition.apply_success);
        assert!(!transition.on_page_until);
        assert_eq!(transition.error.as_deref(), Some(MSG_VERIFY_TIMEOUT));
    }

    #[test]
    fn captcha_comment_never_evaluates_resend_js() {
        let page = MockPage::new().with_eval(Ok(ok_reply_raw()));
        let gate = WriteGate::new();
        let req = request(VerifyKind::Captcha, comment_pending());
        let outcome = run_verification(&page, &gate, &req, RESEND_TIMEOUT);
        match &outcome {
            VerifyOutcome::ManualRetry(msg) => {
                assert_eq!(msg, "验证已通过，请重新点击发送评论");
            }
            other => panic!("expected ManualRetry, got {other:?}"),
        }
        assert_eq!(page.flow_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            *page.flow_mode.lock().unwrap(),
            Some(VerifyFlowMode::Captcha {
                probe_path_query: WRITE_CAPTCHA_PROBE_PATH_QUERY.to_string()
            })
        );
        assert_eq!(page.open_calls.load(Ordering::SeqCst), 0);
        assert_eq!(page.eval_calls.load(Ordering::SeqCst), 0);
        let transition = verify_terminal_transition(VerifyKind::Captcha, &outcome);
        assert!(!transition.apply_success);
        assert!(transition.on_page_until);
        assert!(transition.error.is_none());
        assert_eq!(
            transition.message.as_deref(),
            Some("验证已通过，请重新点击发送评论")
        );
    }

    #[test]
    fn captcha_like_auto_resends_and_opens_page_window() {
        let page = MockPage::new().with_eval(Ok(ok_reply_raw()));
        let gate = WriteGate::new();
        let req = request(VerifyKind::Captcha, like_pending());
        let outcome = run_verification(&page, &gate, &req, RESEND_TIMEOUT);
        assert!(matches!(outcome, VerifyOutcome::Resent(Ok(_))));
        assert_eq!(page.eval_calls.load(Ordering::SeqCst), 1);
        let transition = verify_terminal_transition(VerifyKind::Captcha, &outcome);
        assert!(transition.apply_success);
        assert!(transition.on_page_until);
        assert_eq!(transition.message.as_deref(), Some("验证完成"));
    }

    #[test]
    fn open_verify_page_error_returns_message_without_resend() {
        let page = MockPage::new()
            .with_flow(Err(WebPageError::Unavailable(
                "verify window failed".into(),
            )))
            .with_eval(Ok(ok_reply_raw()));
        let gate = WriteGate::new();
        let req = request(VerifyKind::Passport, like_pending());
        let outcome = run_verification(&page, &gate, &req, RESEND_TIMEOUT);
        match &outcome {
            VerifyOutcome::Message(msg) => assert_eq!(msg, "验证未完成：请重试"),
            other => panic!("expected Message, got {other:?}"),
        }
        assert_eq!(page.flow_calls.load(Ordering::SeqCst), 1);
        assert_eq!(page.open_calls.load(Ordering::SeqCst), 0);
        assert_eq!(page.eval_calls.load(Ordering::SeqCst), 0);
        let transition = verify_terminal_transition(VerifyKind::Passport, &outcome);
        assert!(!transition.apply_success);
        assert!(!transition.on_page_until);
        assert_eq!(transition.error.as_deref(), Some("验证未完成：请重试"));
    }

    #[test]
    fn run_verification_cancellable_skips_stale_resend() {
        let page = MockPage::new().with_eval(Ok(ok_reply_raw()));
        let gate = WriteGate::new();
        let req = request(VerifyKind::Passport, like_pending());
        let cancel = AtomicBool::new(true);
        let outcome =
            run_verification_cancellable(&page, &gate, &req, RESEND_TIMEOUT, Some(&cancel));
        match &outcome {
            VerifyOutcome::Message(msg) => assert_eq!(msg, "验证已取消"),
            other => panic!("expected Message(验证已取消), got {other:?}"),
        }
        assert_eq!(page.flow_calls.load(Ordering::SeqCst), 1);
        assert_eq!(page.open_calls.load(Ordering::SeqCst), 0);
        assert_eq!(page.eval_calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn verify_terminal_transition_matrix() {
        // Passport 成功重发：不开启页面读取窗口。
        let ok = VerifyOutcome::Resent(Ok(WriteReply {
            http: 200,
            code: Some(0),
            text: "{\"status_code\":0}".into(),
            ..Default::default()
        }));
        let t = verify_terminal_transition(VerifyKind::Passport, &ok);
        assert_eq!(
            t,
            VerifyTransition {
                message: Some("验证完成".into()),
                error: None,
                apply_success: true,
                on_page_until: false,
            }
        );
        // Captcha 成功重发：开启页面读取窗口。
        let t = verify_terminal_transition(VerifyKind::Captcha, &ok);
        assert!(t.apply_success);
        assert!(t.on_page_until);
        assert_eq!(t.message.as_deref(), Some("验证完成"));

        // 再次要求验证：不应用、不开启窗口、发 Error。
        let again = VerifyOutcome::Resent(Err(WriteFailure::VerifyCaptcha {
            pending: like_pending(),
        }));
        let t = verify_terminal_transition(VerifyKind::Captcha, &again);
        assert_eq!(
            t,
            VerifyTransition {
                message: Some("仍需完成验证，请重试".into()),
                error: Some("仍需完成验证，请重试".into()),
                apply_success: false,
                on_page_until: false,
            }
        );

        // 评论验证码 ManualRetry：不应用、不报错、开启页面读取窗口。
        let manual = VerifyOutcome::ManualRetry("验证已通过，请重新点击发送评论".into());
        let t = verify_terminal_transition(VerifyKind::Captcha, &manual);
        assert_eq!(
            t,
            VerifyTransition {
                message: Some("验证已通过，请重新点击发送评论".into()),
                error: None,
                apply_success: false,
                on_page_until: true,
            }
        );

        // 未完成提示：不应用、不开启窗口、发 Error。
        let msg = VerifyOutcome::Message("验证未完成：请重试".into());
        let t = verify_terminal_transition(VerifyKind::Passport, &msg);
        assert_eq!(
            t,
            VerifyTransition {
                message: Some("验证未完成：请重试".into()),
                error: Some("验证未完成：请重试".into()),
                apply_success: false,
                on_page_until: false,
            }
        );
    }

    #[test]
    fn write_failure_messages_are_chinese_and_sanitized() {
        assert_eq!(
            write_failure_message(&WriteFailure::NeedLogin),
            "抖音说没登录，请重新扫码登录"
        );
        assert_eq!(
            write_failure_message(&WriteFailure::NotSigned),
            "抖音网页签名尚未就绪，请稍后重试"
        );
        assert_eq!(
            write_failure_message(&WriteFailure::Refused {
                http: 403,
                text: "secret-body".into()
            }),
            "抖音拒绝了操作（HTTP 403）"
        );
        assert!(!write_failure_message(&WriteFailure::Refused {
            http: 403,
            text: "secret-body".into()
        })
        .contains("secret-body"));
        assert_eq!(
            write_failure_message(&WriteFailure::RetriesExhausted(
                "抖音没接受（HTTP 500）：x".into()
            )),
            "操作失败，请稍后重试"
        );
        assert!(
            write_failure_message(&WriteFailure::Web("等待抖音网页超时".into()))
                .contains("等待抖音网页超时")
        );
        assert_eq!(
            write_failure_message(&WriteFailure::Unconfirmed(
                crate::write::MSG_WRITE_UNCONFIRMED.into()
            )),
            crate::write::MSG_WRITE_UNCONFIRMED
        );
    }
    // --- 后台读取编排（纯闭包 mock） ---

    use std::cell::{Cell, RefCell};
    use std::rc::Rc;

    struct ReadMocks {
        direct: RefCell<VecDeque<Result<Vec<u8>, ApiError>>>,
        page_get: RefCell<VecDeque<Result<Vec<u8>, WebPageError>>>,
        direct_calls: Cell<usize>,
        page_get_calls: Cell<usize>,
        page_get_targets: RefCell<Vec<String>>,
        verify_required: Cell<usize>,
        open_verify: RefCell<VecDeque<Result<(), String>>>,
        open_probes: RefCell<Vec<String>>,
        open_calls: Cell<usize>,
        sync_calls: Cell<usize>,
        cancelled: Cell<bool>,
    }

    impl ReadMocks {
        fn new() -> Rc<Self> {
            Rc::new(Self {
                direct: RefCell::new(VecDeque::new()),
                page_get: RefCell::new(VecDeque::new()),
                direct_calls: Cell::new(0),
                page_get_calls: Cell::new(0),
                page_get_targets: RefCell::new(Vec::new()),
                verify_required: Cell::new(0),
                open_verify: RefCell::new(VecDeque::new()),
                open_probes: RefCell::new(Vec::new()),
                open_calls: Cell::new(0),
                sync_calls: Cell::new(0),
                cancelled: Cell::new(false),
            })
        }

        fn run(self: &Rc<Self>, path: &str, query: &str, on_page: bool) -> ReadExecution {
            let direct_m = Rc::clone(self);
            let page_m = Rc::clone(self);
            let req_m = Rc::clone(self);
            let open_m = Rc::clone(self);
            let sync_m = Rc::clone(self);
            let cancel_m = Rc::clone(self);
            execute_read(
                path,
                query,
                on_page,
                move || cancel_m.cancelled.get(),
                move || {
                    direct_m.direct_calls.set(direct_m.direct_calls.get() + 1);
                    direct_m
                        .direct
                        .borrow_mut()
                        .pop_front()
                        .unwrap_or_else(|| Err(ApiError::Other("no direct reply".into())))
                },
                move |p, q| {
                    page_m.page_get_calls.set(page_m.page_get_calls.get() + 1);
                    page_m
                        .page_get_targets
                        .borrow_mut()
                        .push(format!("{p}?{q}"));
                    page_m
                        .page_get
                        .borrow_mut()
                        .pop_front()
                        .unwrap_or(Err(WebPageError::Verify))
                },
                move || {
                    req_m.verify_required.set(req_m.verify_required.get() + 1);
                    Ok(())
                },
                move |probe: &str| {
                    open_m.open_calls.set(open_m.open_calls.get() + 1);
                    open_m.open_probes.borrow_mut().push(probe.to_string());
                    open_m
                        .open_verify
                        .borrow_mut()
                        .pop_front()
                        .unwrap_or(Ok(()))
                },
                move || sync_m.sync_calls.set(sync_m.sync_calls.get() + 1),
            )
        }
    }

    #[test]
    fn read_direct_success_syncs_cookies_without_page_access() {
        let m = ReadMocks::new();
        m.direct
            .borrow_mut()
            .push_back(Ok(b"{\"comments\":[]}".to_vec()));
        let exec = m.run("/aweme/v1/web/comment/list/", "aweme_id=1", false);
        assert_eq!(exec.result.unwrap(), b"{\"comments\":[]}");
        assert!(!exec.verified);
        assert_eq!(m.direct_calls.get(), 1);
        assert_eq!(m.page_get_calls.get(), 0);
        assert_eq!(m.open_calls.get(), 0);
        assert_eq!(m.verify_required.get(), 0);
        assert_eq!(m.sync_calls.get(), 1);
    }

    #[test]
    fn read_on_page_window_uses_page_get_and_skips_direct_http() {
        let m = ReadMocks::new();
        m.page_get
            .borrow_mut()
            .push_back(Ok(b"{\"ok\":1}".to_vec()));
        let exec = m.run("/aweme/v1/web/comment/list/", "aweme_id=1", true);
        assert_eq!(exec.result.unwrap(), b"{\"ok\":1}");
        assert!(!exec.verified);
        assert_eq!(m.direct_calls.get(), 0);
        assert_eq!(m.page_get_calls.get(), 1);
        assert_eq!(
            m.page_get_targets.borrow().as_slice(),
            &["/aweme/v1/web/comment/list/?aweme_id=1".to_string()]
        );
        assert_eq!(m.sync_calls.get(), 1);
    }

    #[test]
    fn read_direct_verify_tries_hidden_page_before_visible_window() {
        for err in [
            ApiError::Verify { path: "/x".into() },
            ApiError::Empty { path: "/x".into() },
            ApiError::NotJson { path: "/x".into() },
            ApiError::Status {
                path: "/x".into(),
                status: 403,
            },
        ] {
            let m = ReadMocks::new();
            m.direct.borrow_mut().push_back(Err(err));
            m.page_get
                .borrow_mut()
                .push_back(Ok(b"{\"ok\":2}".to_vec()));
            let exec = m.run("/aweme/v1/web/comment/list/", "aweme_id=1", false);
            assert_eq!(exec.result.unwrap(), b"{\"ok\":2}");
            assert!(
                exec.verified,
                "hidden page read success extends page window"
            );
            assert_eq!(m.direct_calls.get(), 1);
            assert_eq!(m.page_get_calls.get(), 1);
            assert_eq!(
                m.verify_required.get(),
                0,
                "no visible verify for page-fixable read"
            );
            assert_eq!(m.open_calls.get(), 0);
            assert_eq!(m.sync_calls.get(), 1);
        }
    }

    #[test]
    fn read_direct_verify_then_page_verify_opens_window_and_retries_once() {
        let m = ReadMocks::new();
        m.direct
            .borrow_mut()
            .push_back(Err(ApiError::Verify { path: "/x".into() }));
        m.page_get.borrow_mut().push_back(Err(WebPageError::Verify));
        m.page_get
            .borrow_mut()
            .push_back(Ok(b"{\"ok\":2}".to_vec()));
        let exec = m.run("/aweme/v1/web/comment/list/", "aweme_id=1", false);
        assert_eq!(exec.result.unwrap(), b"{\"ok\":2}");
        assert!(exec.verified);
        assert_eq!(m.direct_calls.get(), 1);
        assert_eq!(m.page_get_calls.get(), 2, "fallback + retry after verify");
        assert_eq!(m.verify_required.get(), 1);
        assert_eq!(m.open_calls.get(), 1);
        assert_eq!(
            m.open_probes.borrow().as_slice(),
            &["/aweme/v1/web/comment/list/?device_platform=webapp&aid=6383&channel=channel_pc_web&aweme_id=1".to_string()]
        );
        assert_eq!(m.sync_calls.get(), 2, "verify close + success");
    }

    #[test]
    fn read_non_verify_direct_error_returns_error_without_window() {
        let m = ReadMocks::new();
        m.direct.borrow_mut().push_back(Err(ApiError::Status {
            path: "/x".into(),
            status: 500,
        }));
        let exec = m.run("/aweme/v1/web/comment/list/", "aweme_id=1", false);
        assert!(exec.result.is_err());
        assert!(!exec.verified);
        assert_eq!(m.direct_calls.get(), 1);
        assert_eq!(m.open_calls.get(), 0);
        assert_eq!(m.page_get_calls.get(), 0);
        assert_eq!(m.sync_calls.get(), 0);
    }

    #[test]
    fn read_page_window_verify_opens_window_and_retries_once() {
        let m = ReadMocks::new();
        m.page_get.borrow_mut().push_back(Err(WebPageError::Verify));
        m.page_get
            .borrow_mut()
            .push_back(Ok(b"{\"ok\":3}".to_vec()));
        let exec = m.run("/aweme/v1/web/comment/list/", "aweme_id=1", true);
        assert_eq!(exec.result.unwrap(), b"{\"ok\":3}");
        assert!(exec.verified);
        assert_eq!(m.direct_calls.get(), 0);
        assert_eq!(m.verify_required.get(), 1);
        assert_eq!(m.open_calls.get(), 1);
        assert_eq!(
            m.open_probes.borrow().as_slice(),
            &["/aweme/v1/web/comment/list/?device_platform=webapp&aid=6383&channel=channel_pc_web&aweme_id=1".to_string()]
        );
        assert_eq!(m.page_get_calls.get(), 2, "initial + one retry only");
        assert_eq!(m.sync_calls.get(), 2);
    }

    #[test]
    fn read_verify_retry_failure_returns_error_without_second_retry() {
        let m = ReadMocks::new();
        m.direct
            .borrow_mut()
            .push_back(Err(ApiError::Verify { path: "/x".into() }));
        m.page_get.borrow_mut().push_back(Err(WebPageError::Verify));
        let exec = m.run("/aweme/v1/web/comment/list/", "aweme_id=1", false);
        assert!(exec.result.is_err());
        assert!(exec.verified);
        assert_eq!(m.verify_required.get(), 1);
        assert_eq!(m.open_calls.get(), 1);
        assert_eq!(
            m.page_get_calls.get(),
            2,
            "hidden page fallback + one retry after verify, no cascade"
        );
        assert_eq!(m.sync_calls.get(), 1, "verify close still syncs cookies");
    }

    #[test]
    fn read_open_verify_failure_returns_error_without_retry() {
        let m = ReadMocks::new();
        m.direct
            .borrow_mut()
            .push_back(Err(ApiError::Verify { path: "/x".into() }));
        m.open_verify
            .borrow_mut()
            .push_back(Err(MSG_VERIFY_INCOMPLETE.to_string()));
        let exec = m.run("/aweme/v1/web/comment/list/", "aweme_id=1", false);
        assert_eq!(exec.result.unwrap_err(), MSG_VERIFY_INCOMPLETE);
        assert!(!exec.verified);
        assert_eq!(m.open_calls.get(), 1);
        assert_eq!(
            m.page_get_calls.get(),
            1,
            "hidden page fallback before verify"
        );
        assert_eq!(m.sync_calls.get(), 0);
    }

    #[test]
    fn read_verify_required_rejection_aborts_before_opening_window() {
        // on_verify_required 由 mock run 固定返回 Ok；单独构造拒绝路径。
        let cancel = Cell::new(false);
        let opened = Cell::new(0);
        let exec = execute_read(
            "/x",
            "q=1",
            false,
            || cancel.get(),
            || Err(ApiError::Verify { path: "/x".into() }),
            |_, _| Err(WebPageError::Verify),
            || Err("账号已切换，操作已取消".to_string()),
            |_| {
                opened.set(opened.get() + 1);
                Ok(())
            },
            || {},
        );
        assert_eq!(exec.result.unwrap_err(), "账号已切换，操作已取消");
        assert!(!exec.verified);
        assert_eq!(opened.get(), 0);
    }

    #[test]
    fn read_cancelled_task_returns_switch_error_without_io() {
        let m = ReadMocks::new();
        m.cancelled.set(true);
        let exec = m.run("/aweme/v1/web/comment/list/", "aweme_id=1", false);
        assert_eq!(exec.result.unwrap_err(), MSG_READ_CANCELLED);
        assert!(!exec.verified);
        assert_eq!(m.direct_calls.get(), 0);
        assert_eq!(m.page_get_calls.get(), 0);
        assert_eq!(m.sync_calls.get(), 0);
    }
}
