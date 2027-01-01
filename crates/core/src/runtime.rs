//! Core 播放编排运行时：UI 命令/事件通道、推荐流队列、预取、详情刷新容灾与历史续播。
//!
//! 线程模型：UI 通过 [`CoreHandle`] 发送 [`UiCommand`] 并从事件通道接收 [`CoreEvent`]；
//! core 线程独占设置、历史存储、媒体代理、播放器与预热会话，以约 5ms 周期非阻塞轮询。
//! 推荐流/详情抓取与预热播放器在短生命周期后台线程中创建（各自使用独立
//! [`DouyinClient::new`](mydouyin_api::client::DouyinClient::new) 或 [`Player`]），
//! 结果经内部 mpsc 回传 core 线程。

use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use mydouyin_api::auth::SelfProfile;
use mydouyin_api::client::DouyinClient;
use mydouyin_api::feed::{parse_feed, FeedItem, FEED_PATH};
use mydouyin_api::http::{ApiError, DEFAULT_PROFILE};
use mydouyin_api::web::{WebPage, WebPageError, WriteReply, WriteRequest};
use mydouyin_media::mf::VideoFrame;
use mydouyin_media::player::{Player, PlayerCommand, PlayerEvent, PlayerMeta, PlayerOptions};
use mydouyin_media::proxy::MediaProxy;
use mydouyin_web::login::login_interactive;
use mydouyin_web::write_page::WritePageHost;
use mydouyin_web::WebError;

use crate::accounts::{Account, AccountStore, Accounts};
use crate::cookies::{self, Cookie};
use crate::history::{resume_position_ms, HistoryEntry, HistoryStore};
use crate::settings::Settings;
use crate::verify::{
    cookies_from_pairs, execute_read, fetch_read_json_bytes as page_json_bytes, read_via_page,
    run_verification_cancellable, sync_web_cookies, verify_hint, verify_terminal_transition,
    write_failure_message, ReadPurpose, VerificationRequest, VerifyKind, VerifyOutcome,
    MSG_READ_CANCELLED, MSG_VERIFY_INCOMPLETE, ON_PAGE_WINDOW, RESEND_TIMEOUT, VERIFY_PAGE_TIMEOUT,
};
pub use crate::verify::{CommentDraft, ImageAttachment, InteractionSnapshot, WriteContext};
use crate::write::{send_write, PendingWrite, WriteFailure, WriteGate, DEFAULT_RETRY_DELAY};

const POLL_INTERVAL: Duration = Duration::from_millis(5);
const PROGRESS_SAVE_INTERVAL: Duration = Duration::from_secs(2);
const HISTORY_LIMIT: u32 = 50;
/// 预热会话等待 Ready + 首帧的上限（不含 `Player::start` 打开解码器的耗时）。
const WARM_WAIT_TIMEOUT: Duration = Duration::from_secs(10);
/// 预热失败后的重试冷却，避免持续失败时空转重建解码器。
const PREFETCH_BACKOFF: Duration = Duration::from_secs(5);
/// 剩余可播条目不超过该值时后台抓取下一页推荐流。
const LOW_QUEUE_WATERMARK: usize = 2;
/// 自动补页无新增/失败后的初始退避与上限（指数增长，防止空转刷网络）。
const FEED_RETRY_BACKOFF_BASE_MS: u64 = 5_000;
const FEED_RETRY_BACKOFF_MAX_MS: u64 = 30_000;
/// 队列无可播视频时的固定提示（不含 URL/token）。
pub const ERR_NO_PLAYABLE: &str = "推荐流暂无可用视频，请稍后重试或刷新推荐流";
pub const ERR_QUEUE_EXHAUSTED: &str = "队列已播放完毕，暂无更多视频，请稍后重试或刷新推荐流";
const REFERER: &str = "https://www.douyin.com/";
const SETTINGS_FILE: &str = "settings.json";
const HISTORY_FILE: &str = "history.db";
const META_TIMEOUT_POLL: Duration = Duration::from_millis(50);
/// 登录成功提示文案（UI 据此识别导入/扫码成功并关闭导入弹窗）。
pub const LOGIN_SUCCESS_MESSAGE: &str = "登录成功";
const MSG_LOGIN_QR_BUSY: &str = "请在弹出的登录窗口扫码登录";
const MSG_IMPORT_BUSY: &str = "正在验证 Cookie…";
const MSG_LOGIN_INVALID: &str = "Cookie 无效或已过期，请确认已在浏览器登录抖音后重新复制";
const MSG_CHECK_FAILED: &str = "验证 Cookie 失败，请检查网络后重试";
const MSG_STARTUP_INVALID: &str = "登录已失效，请重新登录或导入 Cookie";
const MSG_SESSION_HINT: &str = "登录状态可能已失效，请重新登录或导入 Cookie";
const LOGIN_TIMEOUT: Duration = Duration::from_secs(180);
/// 验证等待期间新写请求的固定提示。
const MSG_VERIFY_BUSY: &str = "正在等待验证完成";
/// 未登录时写操作的固定提示。
const MSG_WRITE_NEED_LOGIN: &str = "请先登录后再操作";
/// 同会话签名页正在关闭时的固定提示（阻止复用同一 WebView2 user_data_dir）。
const MSG_PAGE_DRAINING: &str = "该账号页面正在关闭，请稍后重试";
/// 登录/导入进行中提交写操作的固定提示。
const MSG_WRITE_LOGIN_BUSY: &str = "正在登录或导入账号，请稍后重试";
/// 账号切换导致过期写/验证结果被丢弃时的提示。
const MSG_ACCOUNT_SWITCHED: &str = "账号已切换，操作已取消";
/// 登录/读取线程等待旧签名页宿主退出（draining 清除）的上限。
const DRAIN_WAIT_TIMEOUT: Duration = Duration::from_secs(20);
/// 退出时等待后台关闭宿主的上限（不在 core 线程调用 page.close）。
const SHUTDOWN_DRAIN_WAIT: Duration = Duration::from_secs(5);

/// 供 UI 展示的账号视图（不含 Cookie 等敏感值）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountView {
    pub session: String,
    pub uid: String,
    pub sec_uid: String,
    pub name: String,
    pub avatar: String,
}

impl From<&Account> for AccountView {
    fn from(a: &Account) -> Self {
        Self {
            session: a.session.clone(),
            uid: a.uid.clone(),
            sec_uid: a.sec_uid.clone(),
            name: a.name.clone(),
            avatar: a.avatar.clone(),
        }
    }
}

#[derive(Debug, Clone)]
pub enum UiCommand {
    PlayPause,
    Next,
    Prev,
    Seek(i64),
    SeekBy(i64),
    SetRate(f32),
    SetVolume(f32),
    SetMuted(bool),
    ToggleLoop,
    SetQuality(String),
    SetFilterCommerce(bool),
    SetSkipLive(bool),
    SetPrefetch(bool),
    SetAutoplayNext(bool),
    /// aweme_id：后台拉取详情后播放。
    PlayHistory(String),
    RemoveHistory(String),
    ClearHistory,
    ReloadFeed,
    /// 打开扫码登录窗口；`add_account=true` 始终新建账号会话。
    OpenLogin {
        add_account: bool,
    },
    /// 提交粘贴的 Cookie 内容并在后台校验后保存。
    SubmitCookieImport {
        raw: String,
    },
    SwitchAccount {
        session: String,
    },
    RemoveAccount {
        session: String,
    },
    Logout,
    Shutdown,
}

pub enum CoreEvent {
    Settings(Settings),
    History(Vec<HistoryEntry>),
    Accounts {
        current: Option<AccountView>,
        list: Vec<AccountView>,
    },
    LoginState {
        busy: bool,
        message: Option<String>,
    },
    /// 写操作被抖音要求验证（弹出可见验证窗口）。
    VerifyRequired {
        kind: VerifyKind,
        scene: String,
        hint: String,
    },
    /// 验证状态更新（`active=true` 表示验证进行中；`false` 时 `message` 为结果提示）。
    VerifyState {
        active: bool,
        message: Option<String>,
    },
    /// 后台页面读取结果（Task 6 评论/回复/表情/弹幕读取消费；当前 UI 仅透传占位）。
    ReadData {
        purpose: ReadPurpose,
        result: Result<Vec<u8>, String>,
    },
    VideoStarted {
        id: String,
        desc: String,
        author: String,
        width: u32,
        height: u32,
        duration_ms: i64,
        has_audio: bool,
        hardware: bool,
        adapter: String,
        quality: String,
        qualities: Vec<String>,
        resumed_from_ms: i64,
    },
    Frame(Arc<VideoFrame>),
    Progress {
        position_ms: i64,
        duration_ms: i64,
    },
    PlaybackState {
        playing: bool,
        ended: bool,
        rate: f32,
        volume: f32,
        muted: bool,
        loop_one: bool,
    },
    Error(String),
}

pub struct CoreHandle {
    cmd_tx: Sender<UiCommand>,
    evt_rx: Receiver<CoreEvent>,
}

impl CoreHandle {
    /// 启动 core 线程：同步打开历史库与回环代理，异步拉取推荐流并自动起播首条可播视频。
    pub fn spawn(config_dir: PathBuf) -> Result<Self, String> {
        let history = HistoryStore::open(&config_dir.join(HISTORY_FILE))
            .map_err(|e| format!("open history: {e}"))?;
        let proxy = MediaProxy::start().map_err(|e| format!("start media proxy: {e}"))?;
        let settings = Settings::load(&config_dir.join(SETTINGS_FILE));
        let (cmd_tx, cmd_rx) = mpsc::channel::<UiCommand>();
        let (evt_tx, evt_rx) = mpsc::channel::<CoreEvent>();
        let (task_tx, task_rx) = mpsc::channel::<InternalEvent>();
        let state = CoreState::new(
            config_dir,
            settings,
            history,
            Arc::new(proxy),
            evt_tx,
            cmd_rx,
            task_tx,
            task_rx,
        );
        thread::Builder::new()
            .name("mydouyin-core".to_string())
            .spawn(move || run_core(state))
            .map_err(|e| format!("spawn core thread: {e}"))?;
        Ok(Self { cmd_tx, evt_rx })
    }

    pub fn send(&self, cmd: UiCommand) {
        let _ = self.cmd_tx.send(cmd);
    }

    pub fn try_recv(&self) -> Option<CoreEvent> {
        self.evt_rx.try_recv().ok()
    }

    pub fn recv_timeout(
        &self,
        timeout: Duration,
    ) -> Result<CoreEvent, std::sync::mpsc::RecvTimeoutError> {
        self.evt_rx.recv_timeout(timeout)
    }
}

// ---------------------------------------------------------------------------
// 纯逻辑（可离线单测）
// ---------------------------------------------------------------------------

fn keep_item(it: &FeedItem, filter_commerce: bool, skip_live: bool) -> bool {
    if it.is_live {
        // skip_live=true 丢弃；false 时保留标记，但 M1 不可播由编排层跳过。
        !skip_live
    } else {
        !(it.commerce && filter_commerce)
    }
}

pub fn filter_items(items: Vec<FeedItem>, filter_commerce: bool, skip_live: bool) -> Vec<FeedItem> {
    items
        .into_iter()
        .filter(|it| keep_item(it, filter_commerce, skip_live))
        .collect()
}

/// 一页抓取是否对当前过滤设置带来“有效进展”：去重后的新增原始条目中，
/// 至少存在一条未被商单/直播过滤且可播（非直播）的条目。
/// 新增项全被过滤时视为无进展（保持/推进退避，不重置耗尽提示）。
pub fn feed_page_made_progress(
    existing: &[FeedItem],
    raw: &[FeedItem],
    filter_commerce: bool,
    skip_live: bool,
) -> bool {
    let mut seen: HashSet<&str> = existing.iter().map(|it| it.id.as_str()).collect();
    raw.iter().any(|it| {
        seen.insert(it.id.as_str()) && !it.is_live && keep_item(it, filter_commerce, skip_live)
    })
}

/// 从 `from` 出发沿 `dir`（+1/-1）在范围 [0, len) 内寻找相邻的下一个非直播条目。
/// `from` 本身不参与匹配；只有直播条目或越界时返回 `None`。
pub fn next_playable_index(items: &[FeedItem], from: usize, dir: i32) -> Option<usize> {
    let step: i64 = if dir > 0 {
        1
    } else if dir < 0 {
        -1
    } else {
        return None;
    };
    if items.is_empty() || from >= items.len() {
        return None;
    }
    let len = items.len() as i64;
    let mut i = from as i64 + step;
    while i >= 0 && i < len {
        if !items[i as usize].is_live {
            return Some(i as usize);
        }
        i += step;
    }
    None
}

#[derive(Debug, PartialEq, Eq)]
pub enum RetryAction {
    RefreshDetail,
    Fail,
}

/// 本次条目是否已重试过：未重试过则刷新详情重试一次，否则直接失败。
pub fn retry_action(retried: bool) -> RetryAction {
    if retried {
        RetryAction::Fail
    } else {
        RetryAction::RefreshDetail
    }
}

/// 玩家事件错误是否致命：运行期音频错误（`audio:` 前缀）仅降级为视频静音继续播放，
/// 不应保存进度、销毁播放器、刷新详情或重启视频；视频/打开等错误仍按致命处理。
pub fn is_fatal_player_error(msg: &str) -> bool {
    !msg.starts_with("audio:")
}

/// `PlayHistory` 详情结果是否仍对应当前导航代次（未被后续用户导航覆盖）。
pub fn history_result_is_current(result_gen: u64, nav_gen: u64) -> bool {
    result_gen == nav_gen
}

/// 后台自动起播/自动连播闸门：存在未完成的 `PlayHistory` 请求时让位给用户点播。
/// `queued_history` 表示已排队但尚未发起详情抓取；`inflight_history_gen` 为在飞
/// `PlayHistory` 详情抓取的导航代次（仅当等于 `nav_gen` 时仍有效）。
pub fn background_autoplay_allowed(
    queued_history: bool,
    inflight_history_gen: Option<u64>,
    nav_gen: u64,
) -> bool {
    !(queued_history || inflight_history_gen.is_some_and(|gen| gen == nav_gen))
}

/// 队列无片可播的两种情形。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueueExhaustion {
    /// 没有当前播放且队列里没有可播条目（启动空页 / 全被过滤 / 全直播）。
    NoPlayable,
    /// 当前视频已播完、无下一条且开启了自动连播。
    EndOfQueue,
}

/// 判断当前是否处于“队列耗尽 / 无片可播”状态。
/// `has_current` 为是否有当前播放；`has_playable` 在有当前播放时表示是否存在下一条可播，
/// 无当前播放时表示队列里是否有首条可播。
pub fn detect_exhaustion(
    has_current: bool,
    ended: bool,
    autoplay_next: bool,
    has_playable: bool,
) -> Option<QueueExhaustion> {
    if !has_current {
        if has_playable {
            None
        } else {
            Some(QueueExhaustion::NoPlayable)
        }
    } else if ended && autoplay_next && !has_playable {
        Some(QueueExhaustion::EndOfQueue)
    } else {
        None
    }
}

/// 队列耗尽事件的固定用户提示文案（不含 URL/token）。
pub fn exhaustion_message(kind: QueueExhaustion) -> &'static str {
    match kind {
        QueueExhaustion::NoPlayable => ERR_NO_PLAYABLE,
        QueueExhaustion::EndOfQueue => ERR_QUEUE_EXHAUSTED,
    }
}

/// 自动补页连续无新增/失败时的退避时长：5s 起指数增长并封顶 30s。
pub fn feed_retry_backoff(streak: u32) -> Duration {
    let exp = streak.saturating_sub(1).min(8);
    let ms = FEED_RETRY_BACKOFF_BASE_MS
        .saturating_mul(1u64 << exp)
        .min(FEED_RETRY_BACKOFF_MAX_MS);
    Duration::from_millis(ms)
}

/// 后台自动补页闸门：无抓取在飞且已过退避截止时间才允许发起。
pub fn auto_fetch_allowed(
    fetch_pending: bool,
    reload_queued: bool,
    retry_at: Option<Instant>,
    now: Instant,
) -> bool {
    if fetch_pending || reload_queued {
        return false;
    }
    match retry_at {
        Some(t) => now >= t,
        None => true,
    }
}

fn effective_sec_uid(uid: &str, sec_uid: &str) -> String {
    if sec_uid.trim().is_empty() {
        uid.trim().to_string()
    } else {
        sec_uid.to_string()
    }
}

/// 登录成功时的账号状态更新（纯逻辑）：设置当前会话，构造账号并去重同身份旧会话。
pub fn apply_login_success(
    accounts: &Accounts,
    session: &str,
    uid: &str,
    sec_uid: &str,
    name: &str,
    avatar: &str,
) -> (Accounts, Vec<String>) {
    let mut next = accounts.clone();
    let account = Account {
        session: session.to_string(),
        uid: uid.to_string(),
        sec_uid: effective_sec_uid(uid, sec_uid),
        name: name.to_string(),
        avatar: avatar.to_string(),
    };
    let dropped = next.remember(account);
    next.current = session.to_string();
    (next.valid(), dropped)
}

/// Cookie 导入/登录匹配现有账号：优先按 sec_uid，缺失时按 uid。
pub fn matching_account_session(accounts: &Accounts, uid: &str, sec_uid: &str) -> Option<String> {
    accounts
        .list
        .iter()
        .find(|a| {
            if !sec_uid.trim().is_empty() && !a.sec_uid.trim().is_empty() {
                a.sec_uid == sec_uid
            } else {
                !uid.trim().is_empty() && a.uid == uid
            }
        })
        .map(|a| a.session.clone())
}

/// OpenLogin 的目标会话：add_account 或当前账号不存在时新建，否则复用当前会话。
fn login_target_session(accounts: &Accounts, add_account: bool) -> String {
    if !add_account && accounts.index_of(&accounts.current).is_some() {
        accounts.current.clone()
    } else {
        accounts.new_session()
    }
}

/// 启动校验结果是否仍适用于当前账号状态：会话、账号代次一致且无登录进行中。
fn startup_outcome_applies(
    outcome_session: &str,
    outcome_generation: u64,
    current_session: &str,
    current_generation: u64,
    login_busy: bool,
) -> bool {
    !login_busy && outcome_session == current_session && outcome_generation == current_generation
}

fn is_auth_expired_api_error(e: &ApiError) -> bool {
    matches!(
        e,
        ApiError::Verify { .. } | ApiError::Empty { .. } | ApiError::StatusCode { code: 8, .. }
    )
}

/// 写任务结果是否仍适用于当前账号状态：会话与账号代次一致。
pub fn write_result_applies(
    outcome_session: &str,
    outcome_generation: u64,
    current_session: &str,
    current_generation: u64,
) -> bool {
    outcome_session == current_session && outcome_generation == current_generation
}

fn login_error_message(e: &WebError) -> String {
    match e {
        WebError::Timeout => "登录超时，请重试".to_string(),
        WebError::Closed => "登录窗口已关闭".to_string(),
        _ => "登录失败，请重试".to_string(),
    }
}

fn quality_names(item: &FeedItem) -> Vec<String> {
    let mut seen = HashSet::new();
    item.qualities
        .iter()
        .map(|q| q.name.trim().to_string())
        .filter(|name| !name.is_empty() && seen.insert(name.clone()))
        .collect()
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn feed_query(refresh_index: u32) -> String {
    format!(
        "count=10&refresh_index={refresh_index}&video_type_select=1&aweme_pc_rec_raw_data=%7B%7D&globalwid=&pull_type=0"
    )
}

fn video_started_event(
    item: &FeedItem,
    meta: Option<&PlayerMeta>,
    quality: &str,
    resumed_from_ms: i64,
    hardware: bool,
) -> CoreEvent {
    let (width, height, duration_ms, has_audio, adapter) = match meta {
        Some(m) => (
            if m.width > 0 { m.width } else { item.width },
            if m.height > 0 { m.height } else { item.height },
            if m.duration_ms > 0 {
                m.duration_ms
            } else {
                item.duration_ms
            },
            m.has_audio,
            m.adapter.clone(),
        ),
        None => (
            item.width,
            item.height,
            item.duration_ms,
            false,
            String::new(),
        ),
    };
    CoreEvent::VideoStarted {
        id: item.id.clone(),
        desc: item.desc.clone(),
        author: item.author.clone(),
        width,
        height,
        duration_ms,
        has_audio,
        hardware,
        adapter,
        quality: quality.to_string(),
        qualities: quality_names(item),
        resumed_from_ms,
    }
}

/// 写入一条历史进度并在成功时广播 `History(recent(50))`。
fn save_progress(
    history: &HistoryStore,
    evt_tx: &Sender<CoreEvent>,
    item: &FeedItem,
    duration_ms: i64,
    position_ms: i64,
) -> bool {
    let entry = HistoryEntry {
        aweme_id: item.id.clone(),
        title: item.desc.clone(),
        author: item.author.clone(),
        cover: item.cover.clone(),
        position_ms: position_ms.max(0),
        duration_ms: duration_ms.max(0),
        watched_at: now_unix(),
    };
    if history.upsert_progress(&entry).is_err() {
        return false;
    }
    if let Ok(recent) = history.recent(HISTORY_LIMIT) {
        let _ = evt_tx.send(CoreEvent::History(recent));
    }
    true
}

// ---------------------------------------------------------------------------
// 运行时内部状态
// ---------------------------------------------------------------------------

type FeedRx = Receiver<(Result<Vec<FeedItem>, String>, bool)>;
type DetailRx = Receiver<(String, Result<FeedItem, String>, bool)>;
type WarmRx = Receiver<Result<WarmSlot, String>>;
type AccountTaskRx = Receiver<AccountTask>;
type StartupRx = Receiver<(String, u64, StartupOutcome)>;

struct LoginPayload {
    uid: String,
    sec_uid: String,
    name: String,
    avatar: String,
    cookies: Vec<Cookie>,
}

enum ImportResult {
    Valid {
        profile: SelfProfile,
        cookies: Vec<Cookie>,
    },
    Invalid,
    ParseError(String),
    CheckFailed,
}

enum AccountTask {
    Login {
        session: String,
        result: Result<LoginPayload, String>,
    },
    Import {
        result: ImportResult,
    },
}

enum StartupOutcome {
    Valid(SelfProfile),
    Invalid,
    Inconclusive,
}

/// 写/验证/读取/页面后台线程回传 core 线程的内部事件。
enum InternalEvent {
    WriteDone {
        session: String,
        generation: u64,
        ctx: WriteContext,
        result: Result<WriteReply, WriteFailure>,
    },
    VerifyDone {
        session: String,
        generation: u64,
        ctx: WriteContext,
        outcome: VerifyOutcome,
    },
    /// 后台线程完成页面 Cookie 同步（core 据此刷新请求快照，不阻塞 core）。
    CookieSynced {
        session: String,
        generation: u64,
        changed: bool,
    },
    /// 后台关闭线程已把旧宿主彻底关闭（清除 draining 标记）。
    PageClosed { session: String, token: u64 },
    /// 读取任务需要打开可见验证窗口（无 PendingWrite；core 回 ack 确认未被占用/过期）。
    ReadVerifyStart {
        session: String,
        generation: u64,
        scene: String,
        cancel: Arc<AtomicBool>,
        ack: Sender<Result<(), String>>,
    },
    /// 读取任务的可见验证窗口已关闭（ok 表示窗口正常完成且未被取消）。
    ReadVerifyFinished {
        session: String,
        generation: u64,
        ok: bool,
    },
    /// 后台读取任务完成（结果写入队列并转发 `CoreEvent::ReadData`）。
    ReadDone {
        purpose: ReadPurpose,
        result: Result<Vec<u8>, String>,
    },
}

/// 进行中的可见验证上下文（同一时间最多一个；写验证或读取验证）。
///
/// `Write` 携带完整 `WriteContext`/`VerificationRequest`（含评论草稿图片等），同一时间
/// 只会存在一个，允许枚举大小差异以避免额外装箱层级。
#[allow(clippy::large_enum_variant)]
enum PendingVerification {
    Write {
        session: String,
        generation: u64,
        ctx: WriteContext,
        request: VerificationRequest,
        /// 账号切换/退出时置位，阻止验证窗口关闭后的过期自动重发。
        cancel: Arc<AtomicBool>,
    },
    /// 后台读取触发的可见验证（无 PendingWrite）。
    Read {
        session: String,
        generation: u64,
        cancel: Arc<AtomicBool>,
    },
}

impl PendingVerification {
    fn session(&self) -> &str {
        match self {
            PendingVerification::Write { session, .. }
            | PendingVerification::Read { session, .. } => session,
        }
    }

    fn generation(&self) -> u64 {
        match self {
            PendingVerification::Write { generation, .. }
            | PendingVerification::Read { generation, .. } => *generation,
        }
    }

    fn cancel_token(&self) -> &Arc<AtomicBool> {
        match self {
            PendingVerification::Write { cancel, .. }
            | PendingVerification::Read { cancel, .. } => cancel,
        }
    }

    fn is_read(&self) -> bool {
        matches!(self, PendingVerification::Read { .. })
    }
}

/// 每会话签名页宿主缓存与“正在排空关闭”会话集合。
///
/// 旧宿主关闭在后台线程执行（可能等待验证窗口结束/超时）；在宿主真正退出前，该会话
/// 处于 draining 状态，拒绝创建第二个共享同一 `user_data_dir` 的宿主或登录环境。
struct PageRegistry {
    pages: HashMap<String, Arc<WritePageHost>>,
    draining: HashMap<String, u64>,
}

impl PageRegistry {
    fn new() -> Self {
        Self {
            pages: HashMap::new(),
            draining: HashMap::new(),
        }
    }
}

/// 会话是否正在排空旧签名页宿主。
fn session_draining(draining: &HashMap<String, u64>, session: &str) -> bool {
    draining.contains_key(session)
}

/// 记录会话开始排空（返回用于匹配完成的 token）。
fn mark_draining(draining: &mut HashMap<String, u64>, session: &str, token: u64) {
    draining.insert(session.to_string(), token);
}

/// 仅当 token 匹配时清除 draining（过期关闭事件不得清除新的排空标记）。
fn clear_draining_if_token(draining: &mut HashMap<String, u64>, session: &str, token: u64) -> bool {
    if draining.get(session) == Some(&token) {
        draining.remove(session);
        true
    } else {
        false
    }
}

/// 删除账号对当前会话/待验证/账号代次的影响（纯逻辑，可离线单测）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RemoveAccountEffect {
    pub changed_current: bool,
    pub cancel_pending: bool,
    pub bump_generation: bool,
}

pub fn remove_account_effect(
    current: &str,
    removed: &str,
    pending_session: Option<&str>,
) -> RemoveAccountEffect {
    let changed_current = current == removed;
    let pending_removed = pending_session == Some(removed);
    RemoveAccountEffect {
        changed_current,
        cancel_pending: changed_current || pending_removed,
        bump_generation: changed_current,
    }
}

/// 共享签名页缓存辅助：取已有宿主或启动新宿主；draining 中的会话直接拒绝。
///
/// `WritePageHost::start` 仅启动 STA 线程（廉价），WebView2 与 Cookie 写入均在该线程
/// 内懒执行，因此不会阻塞 core 线程。
fn ensure_page_shared(
    registry: &Arc<Mutex<PageRegistry>>,
    store: &AccountStore,
    session: &str,
) -> Result<Arc<WritePageHost>, String> {
    let (page, created) = {
        let mut reg = registry.lock().unwrap_or_else(|e| e.into_inner());
        if session_draining(&reg.draining, session) {
            return Err(MSG_PAGE_DRAINING.to_string());
        }
        match reg.pages.get(session) {
            Some(page) => (page.clone(), false),
            None => {
                let dir = store.webview_dir(session)?;
                let page =
                    WritePageHost::start(dir).map_err(|e| format!("启动抖音网页失败：{e}"))?;
                reg.pages.insert(session.to_string(), page.clone());
                (page, true)
            }
        }
    };
    if created {
        push_cookies_blocking(&page, store, session);
    }
    Ok(page)
}

/// 把存储 Cookie 写入页面（后台线程调用；best-effort，不打印任何 Cookie 值）。
fn push_cookies_blocking(page: &WritePageHost, store: &AccountStore, session: &str) {
    let Ok(cookies) = store.load_cookies(session) else {
        return;
    };
    if cookies.is_empty() {
        return;
    }
    let pairs: Vec<(String, String)> = cookies.into_iter().map(|c| (c.name, c.value)).collect();
    if page.write_cookies(&pairs).is_err() {
        eprintln!("cookie sync to page failed");
    }
}

/// 后台读取任务懒获取签名页（仅在实际需要 page_get/可见验证时创建）。
struct ReadPageCache {
    registry: Arc<Mutex<PageRegistry>>,
    store: AccountStore,
    session: String,
    page: RefCell<Option<Arc<WritePageHost>>>,
}

impl ReadPageCache {
    fn new(registry: Arc<Mutex<PageRegistry>>, store: AccountStore, session: String) -> Self {
        Self {
            registry,
            store,
            session,
            page: RefCell::new(None),
        }
    }

    fn get(&self) -> Result<Arc<WritePageHost>, String> {
        if let Some(page) = self.page.borrow().clone() {
            return Ok(page);
        }
        let page = ensure_page_shared(&self.registry, &self.store, &self.session)?;
        *self.page.borrow_mut() = Some(page.clone());
        Ok(page)
    }

    fn current(&self) -> Option<Arc<WritePageHost>> {
        self.page.borrow().clone()
    }

    /// 不创建新宿主，仅返回已缓存（本次任务或其它任务已创建）的宿主。
    fn existing(&self) -> Option<Arc<WritePageHost>> {
        if let Some(page) = self.current() {
            return Some(page);
        }
        let reg = self.registry.lock().unwrap_or_else(|e| e.into_inner());
        reg.pages.get(&self.session).cloned()
    }
}

/// 后台线程等待同会话旧宿主排空完成（避免同一 `user_data_dir` 并发环境）。
fn wait_for_drain(registry: &Arc<Mutex<PageRegistry>>, session: &str, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        let draining = {
            let reg = registry.lock().unwrap_or_else(|e| e.into_inner());
            session_draining(&reg.draining, session)
        };
        if !draining {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(20));
    }
}

#[derive(Debug, Clone)]
enum DetailKind {
    Retry { item_id: String },
    PlayHistory { gen: u64 },
}

struct WarmSlot {
    item: FeedItem,
    player: Player,
    first_frame: Arc<VideoFrame>,
    meta: PlayerMeta,
    started_at: Instant,
}

struct CurrentPlayback {
    item: FeedItem,
    player: Player,
    retried: bool,
    last_position_ms: i64,
    last_saved_at: Instant,
    started_at: Instant,
    selected_quality: String,
    meta: Option<PlayerMeta>,
    video_started_sent: bool,
    duration_ms: i64,
    resumed_from_ms: i64,
}

struct CoreState {
    config_dir: PathBuf,
    settings: Settings,
    history: HistoryStore,
    evt_tx: Sender<CoreEvent>,
    cmd_rx: Receiver<UiCommand>,
    proxy: Arc<MediaProxy>,
    /// 全部抓取到的原始条目（含被过滤项），过滤器切换时据此重建队列。
    all_items: Vec<FeedItem>,
    /// 经过滤后的可导航队列；当前播放条目即便被过滤也会保留在队列中。
    items: Vec<FeedItem>,
    current_index: Option<usize>,
    current: Option<CurrentPlayback>,
    warm: Option<WarmSlot>,
    warm_pending: bool,
    warm_rx: Option<WarmRx>,
    warm_cancel: Arc<AtomicBool>,
    fetch_pending: bool,
    fetch_rx: Option<FeedRx>,
    reload_queued: bool,
    next_refresh_index: u32,
    /// 自动补页连续无新增/失败的次数（指数退避输入）。
    feed_empty_streak: u32,
    /// 自动补页退避截止时间；未到点不发起后台抓取（显式 Next/ReloadFeed 不受限）。
    auto_fetch_retry_at: Option<Instant>,
    /// 当前“无可播/队列耗尽”是否已上报 Error，避免退避重试期间重复刷屏。
    exhaustion_notified: bool,
    detail_inflight: Option<DetailKind>,
    detail_rx: Option<DetailRx>,
    /// 待完成的详情刷新重试：`(aweme_id, position_ms)`。
    retry_context: Option<(String, i64)>,
    /// 待开始的 `PlayHistory` 详情请求：`(aweme_id, nav_gen)`。
    queued_history: Option<(String, u64)>,
    /// `Next`/`Prev` 到达队尾但队列不足时的待推进方向。
    pending_advance: Option<i32>,
    prefetch_retry_after: Option<Instant>,
    playing: bool,
    ended: bool,
    /// 非预热切视频的命令接收时刻，用于首个 `Frame` 到达时记录 `switch_ms`。
    pending_switch: Option<Instant>,
    /// 播放导航代次：每开始一次新的选片（Next/Prev/PlayHistory/ReloadFeed）递增，
    /// 用于丢弃过期的异步详情结果。
    nav_gen: u64,
    /// 账号存储与当前账号状态。
    account_store: AccountStore,
    accounts: Accounts,
    logged_in_profile: Option<AccountView>,
    login_busy: bool,
    /// 账号状态代次：每次账号变更（登录/导入成功、切换/删除/退出、启动校验刷新）递增，
    /// 用于丢弃过期的启动校验结果。
    account_generation: u64,
    /// 当前账号 Cookie 请求头快照（无账号为 `None`），供抓取线程克隆使用。
    api_cookie_snapshot: Option<String>,
    account_rx: Option<AccountTaskRx>,
    startup_rx: Option<StartupRx>,
    /// 全局写操作串行闸门（写与验证续接共享）。
    write_gate: Arc<WriteGate>,
    /// 后台写/验证线程回传通道。
    task_tx: Sender<InternalEvent>,
    task_rx: Receiver<InternalEvent>,
    /// 每账号签名页宿主缓存与 draining 集合（与后台读写线程共享）。
    page_registry: Arc<Mutex<PageRegistry>>,
    /// 下一个 draining token（只增不减，避免过期关闭事件误清除新标记）。
    next_drain_token: u64,
    /// 当前进行中的验证（一次只允许一个；写验证或读取验证）。
    pending_verify: Option<PendingVerification>,
    /// Captcha 验证通过后的页内读取窗口截止时间。
    on_page_until: Option<Instant>,
    /// 账号代次共享镜像（供后台读取/同步线程判断账号是否已切换）。
    generation_shared: Arc<AtomicU64>,
    /// 已完成的后台读取结果队列（供 Task 6 消费）。
    read_results: VecDeque<(ReadPurpose, Result<Vec<u8>, String>)>,
}

impl CoreState {
    #[allow(clippy::too_many_arguments)]
    fn new(
        config_dir: PathBuf,
        settings: Settings,
        history: HistoryStore,
        proxy: Arc<MediaProxy>,
        evt_tx: Sender<CoreEvent>,
        cmd_rx: Receiver<UiCommand>,
        task_tx: Sender<InternalEvent>,
        task_rx: Receiver<InternalEvent>,
    ) -> Self {
        let account_store = AccountStore::new(config_dir.clone());
        let accounts = account_store.load_accounts();
        let logged_in_profile = accounts
            .list
            .iter()
            .find(|a| a.session == accounts.current)
            .map(AccountView::from);
        let api_cookie_snapshot = if accounts.current.is_empty() {
            None
        } else {
            account_store.cookie_header(&accounts.current)
        };
        Self {
            config_dir,
            settings,
            history,
            evt_tx,
            cmd_rx,
            proxy,
            all_items: Vec::new(),
            items: Vec::new(),
            current_index: None,
            current: None,
            warm: None,
            warm_pending: false,
            warm_rx: None,
            warm_cancel: Arc::new(AtomicBool::new(false)),
            fetch_pending: false,
            fetch_rx: None,
            reload_queued: false,
            next_refresh_index: 1,
            feed_empty_streak: 0,
            auto_fetch_retry_at: None,
            exhaustion_notified: false,
            detail_inflight: None,
            detail_rx: None,
            retry_context: None,
            queued_history: None,
            pending_advance: None,
            prefetch_retry_after: None,
            playing: false,
            ended: false,
            pending_switch: None,
            nav_gen: 0,
            account_store,
            accounts,
            logged_in_profile,
            login_busy: false,
            account_generation: 0,
            api_cookie_snapshot,
            account_rx: None,
            startup_rx: None,
            write_gate: Arc::new(WriteGate::new()),
            task_tx,
            task_rx,
            page_registry: Arc::new(Mutex::new(PageRegistry::new())),
            next_drain_token: 0,
            pending_verify: None,
            on_page_until: None,
            generation_shared: Arc::new(AtomicU64::new(0)),
            read_results: VecDeque::new(),
        }
    }

    fn settings_path(&self) -> PathBuf {
        self.config_dir.join(SETTINGS_FILE)
    }

    fn persist_settings(&mut self) {
        if let Err(e) = self.settings.save(&self.settings_path()) {
            let _ = self
                .evt_tx
                .send(CoreEvent::Error(format!("保存设置失败: {e}")));
        }
    }

    fn broadcast_settings(&self) {
        let _ = self.evt_tx.send(CoreEvent::Settings(self.settings.clone()));
        self.emit_playback_state();
    }

    fn emit_playback_state(&self) {
        let _ = self.evt_tx.send(CoreEvent::PlaybackState {
            playing: self.playing,
            ended: self.ended,
            rate: self.settings.default_rate,
            volume: self.settings.volume,
            muted: self.settings.muted,
            loop_one: self.settings.loop_one,
        });
    }

    fn emit_history(&self) {
        let recent = self.history.recent(HISTORY_LIMIT).unwrap_or_default();
        let _ = self.evt_tx.send(CoreEvent::History(recent));
    }

    fn emit_accounts(&self) {
        let list = self.accounts.list.iter().map(AccountView::from).collect();
        let _ = self.evt_tx.send(CoreEvent::Accounts {
            current: self.logged_in_profile.clone(),
            list,
        });
    }

    fn sync_logged_in_profile(&mut self) {
        self.logged_in_profile = self
            .accounts
            .list
            .iter()
            .find(|a| a.session == self.accounts.current)
            .map(AccountView::from);
    }

    fn refresh_cookie_snapshot(&mut self) {
        self.api_cookie_snapshot = if self.accounts.current.is_empty() {
            None
        } else {
            self.account_store.cookie_header(&self.accounts.current)
        };
    }

    fn set_login_state(&mut self, busy: bool, message: Option<String>) {
        self.login_busy = busy;
        let _ = self.evt_tx.send(CoreEvent::LoginState { busy, message });
    }

    /// 账号状态发生变更（登录/导入成功、切换/删除/退出、启动校验刷新）时递增代次。
    fn bump_account_generation(&mut self) {
        self.account_generation = self.account_generation.wrapping_add(1);
        self.generation_shared
            .store(self.account_generation, Ordering::Relaxed);
    }

    /// 带 Cookie 的读取请求失败时提示重登（不改变内部登录状态）。
    fn send_login_hint(&self, message: &str) {
        if !self.login_busy {
            let _ = self.evt_tx.send(CoreEvent::LoginState {
                busy: false,
                message: Some(message.to_string()),
            });
        }
    }

    // --- 写操作 / 验证编排 / 页面缓存 --------------------------------------

    fn cached_page(&self, session: &str) -> Option<Arc<WritePageHost>> {
        let reg = self.page_registry.lock().unwrap_or_else(|e| e.into_inner());
        reg.pages.get(session).cloned()
    }

    fn session_draining(&self, session: &str) -> bool {
        let reg = self.page_registry.lock().unwrap_or_else(|e| e.into_inner());
        session_draining(&reg.draining, session)
    }

    /// 后台线程把存储 Cookie 推入指定会话已有页面（best-effort，不在 core 线程阻塞）。
    fn push_cookies_to_page_async(&self, page: Arc<WritePageHost>, session: &str) {
        let store = self.account_store.clone();
        let session_owned = session.to_string();
        let spawned = thread::Builder::new()
            .name("mydouyin-cookie-push".to_string())
            .spawn(move || {
                push_cookies_blocking(page.as_ref(), &store, &session_owned);
            });
        if spawned.is_err() {
            eprintln!("cookie push thread failed");
        }
    }

    /// 若会话已有缓存的签名页，后台把存储 Cookie 推入页面（登录/导入/切换后调用）。
    fn sync_stored_cookies_to_page(&self, session: &str) {
        if let Some(page) = self.cached_page(session) {
            self.push_cookies_to_page_async(page, session);
        }
    }

    /// 关闭并移除指定会话的签名页宿主（后台线程执行真正 close/等待退出）。
    ///
    /// 旧宿主在真正退出前该会话保持 draining：期间拒绝同会话重建页面/登录/写入，
    /// 避免同一 `user_data_dir` 出现第二个 WebView2 环境。
    fn close_page(&mut self, session: &str) {
        self.next_drain_token = self.next_drain_token.wrapping_add(1);
        let token = self.next_drain_token;
        let page = {
            let mut reg = self.page_registry.lock().unwrap_or_else(|e| e.into_inner());
            let Some(page) = reg.pages.remove(session) else {
                return;
            };
            mark_draining(&mut reg.draining, session, token);
            page
        };
        let tx = self.task_tx.clone();
        let registry = self.page_registry.clone();
        let session_owned = session.to_string();
        let spawned = thread::Builder::new()
            .name("mydouyin-page-close".to_string())
            .spawn(move || {
                // 可能等待可见验证窗口结束/超时（最长 180s），因此必须在后台线程执行。
                page.close_and_join();
                drop(page);
                // 先直接清除共享 draining（core 退出等待时也能看到），再通知 core。
                {
                    let mut reg = registry.lock().unwrap_or_else(|e| e.into_inner());
                    let _ = clear_draining_if_token(&mut reg.draining, &session_owned, token);
                }
                let _ = tx.send(InternalEvent::PageClosed {
                    session: session_owned,
                    token,
                });
            });
        if spawned.is_err() {
            // 极端资源不足：无法创建后台关闭线程，清除 draining 避免同会话永久被拒。
            self.handle_page_closed(session, token);
        }
    }

    fn handle_page_closed(&mut self, session: &str, token: u64) {
        let mut reg = self.page_registry.lock().unwrap_or_else(|e| e.into_inner());
        let _ = clear_draining_if_token(&mut reg.draining, session, token);
    }

    fn close_all_pages(&mut self) {
        let sessions: Vec<String> = {
            let reg = self.page_registry.lock().unwrap_or_else(|e| e.into_inner());
            reg.pages.keys().cloned().collect()
        };
        for session in sessions {
            self.close_page(&session);
        }
    }

    /// 退出时等待后台关闭线程完成（仅等待 draining 清空，不在 core 线程调用 page 方法）。
    fn wait_pages_drained(&self, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        loop {
            let pending = {
                let reg = self.page_registry.lock().unwrap_or_else(|e| e.into_inner());
                !reg.draining.is_empty()
            };
            if !pending || Instant::now() >= deadline {
                return;
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    /// 无条件取消进行中的验证状态（账号切换/删除当前/退出/登录成功时回滚并关闭 UI 验证态）。
    fn cancel_pending_verification(&mut self) {
        // 当前账号变更/验证取消时页内读取窗口即刻失效。
        self.on_page_until = None;
        let Some(pending) = self.pending_verify.take() else {
            return;
        };
        pending.cancel_token().store(true, Ordering::Relaxed);
        match pending {
            PendingVerification::Write { ctx, .. } => self.rollback_write_context(&ctx),
            PendingVerification::Read { .. } => {}
        }
        let _ = self.evt_tx.send(CoreEvent::VerifyState {
            active: false,
            message: Some("验证已取消".to_string()),
        });
    }

    /// 页面 → 账号存储 Cookie 同步（后台线程执行，不阻塞 core；结果经内部事件回传）。
    fn sync_session_cookies_async(&mut self, session: &str) {
        let Some(page) = self.cached_page(session) else {
            return;
        };
        let store = self.account_store.clone();
        let mut accounts = self.accounts.clone();
        let session_owned = session.to_string();
        let generation = self.account_generation;
        let gen_shared = self.generation_shared.clone();
        let tx = self.task_tx.clone();
        let spawned = thread::Builder::new()
            .name("mydouyin-cookie-sync".to_string())
            .spawn(move || {
                // 账号已切换时只写会话文件，不刷新可能属于新当前账号的 cookies.json 镜像。
                if gen_shared.load(Ordering::Relaxed) != generation {
                    accounts.current.clear();
                }
                let changed = matches!(
                    sync_web_cookies(page.as_ref(), &store, &mut accounts, &session_owned),
                    Ok(true)
                );
                let _ = tx.send(InternalEvent::CookieSynced {
                    session: session_owned,
                    generation,
                    changed,
                });
            });
        if spawned.is_err() {
            eprintln!("cookie sync thread failed");
        }
    }

    fn handle_cookie_synced(&mut self, session: &str, generation: u64, changed: bool) {
        if changed && session == self.accounts.current && generation == self.account_generation {
            self.refresh_cookie_snapshot();
        }
    }

    /// 开启或延长页内读取窗口（已有更晚截止时间时保留更晚者）。
    fn extend_on_page_window(&mut self, now: Instant) {
        let until = now + ON_PAGE_WINDOW;
        if !read_via_page(self.on_page_until, until) {
            self.on_page_until = Some(until);
        }
    }

    /// 当前是否处于页内读取窗口。
    fn page_read_window_open(&self, now: Instant) -> bool {
        read_via_page(self.on_page_until, now)
    }

    /// 取走已完成的后台读取结果（Task 6 可消费此队列；core 同时发出 `CoreEvent::ReadData`）。
    #[allow(dead_code)]
    pub fn drain_read_results(&mut self) -> Vec<(ReadPurpose, Result<Vec<u8>, String>)> {
        self.read_results.drain(..).collect()
    }

    fn push_read_result(&mut self, purpose: ReadPurpose, result: Result<Vec<u8>, String>) {
        self.read_results
            .push_back((purpose.clone(), result.clone()));
        let _ = self.evt_tx.send(CoreEvent::ReadData { purpose, result });
    }

    /// 后台页面读取任务（Task 6 评论/回复/表情/弹幕读取入口）。
    ///
    /// 全流程在后台线程执行，不阻塞 core 循环：
    /// - 未处于页内读取窗口时先走直接 HTTP（当前账号 Cookie 快照）；
    /// - 页内读取窗口内或触发可见验证后经签名页 `page_get` 读取；
    /// - 直接 HTTP 返回 `Verify/Empty/NotJson/Status 403` 或页内读取返回 `Verify` 时，
    ///   发出 `VerifyRequired{Captcha}` 并后台打开可见验证窗口，完成后开启 180s 页内读取
    ///   窗口并重试读取一次；
    /// - 成功/验证窗口关闭后后台同步页面 Cookie 到账号存储；
    /// - 结果经 `InternalEvent::ReadDone` 回到 core：写入 `read_results` 队列并发出
    ///   `CoreEvent::ReadData { purpose, result }`。
    #[allow(dead_code)]
    pub fn start_read_task(&mut self, path: String, query: String, purpose: ReadPurpose) {
        let session = self.accounts.current.clone();
        if session.is_empty() || self.accounts.index_of(&session).is_none() {
            self.push_read_result(purpose, Err(MSG_WRITE_NEED_LOGIN.to_string()));
            return;
        }
        if self.pending_verify.is_some() {
            self.push_read_result(purpose, Err(MSG_VERIFY_BUSY.to_string()));
            return;
        }
        if self.login_busy {
            self.push_read_result(purpose, Err(MSG_WRITE_LOGIN_BUSY.to_string()));
            return;
        }
        if self.session_draining(&session) {
            self.push_read_result(purpose, Err(MSG_PAGE_DRAINING.to_string()));
            return;
        }
        let on_page = self.page_read_window_open(Instant::now());
        let generation = self.account_generation;
        let gen_shared = self.generation_shared.clone();
        let cookie_header = self.api_cookie_snapshot.clone();
        let config_dir = self.config_dir.clone();
        let store = self.account_store.clone();
        let accounts_snapshot = self.accounts.clone();
        let registry = self.page_registry.clone();
        let tx = self.task_tx.clone();
        let purpose_thread = purpose.clone();
        let spawned = thread::Builder::new()
            .name("mydouyin-read".to_string())
            .spawn(move || {
                let cache = ReadPageCache::new(registry, store.clone(), session.clone());
                let cancel = Arc::new(AtomicBool::new(false));
                let is_cancelled = || {
                    cancel.load(Ordering::Relaxed)
                        || gen_shared.load(Ordering::Relaxed) != generation
                };
                let direct = || -> Result<Vec<u8>, ApiError> {
                    if cancel.load(Ordering::Relaxed)
                        || gen_shared.load(Ordering::Relaxed) != generation
                    {
                        return Err(ApiError::Other(MSG_READ_CANCELLED.to_string()));
                    }
                    let mut client = DouyinClient::new(DEFAULT_PROFILE, config_dir.clone());
                    if let Some(header) = cookie_header.as_deref() {
                        client.set_cookies(header.to_string());
                    } else {
                        client.ensure_anonymous()?;
                    }
                    let res = client.get_raw(&path, &query);
                    if cancel.load(Ordering::Relaxed)
                        || gen_shared.load(Ordering::Relaxed) != generation
                    {
                        return Err(ApiError::Other(MSG_READ_CANCELLED.to_string()));
                    }
                    res
                };
                let page_get = |p: &str, q: &str| -> Result<Vec<u8>, WebPageError> {
                    if cancel.load(Ordering::Relaxed)
                        || gen_shared.load(Ordering::Relaxed) != generation
                    {
                        return Err(WebPageError::Unavailable(MSG_READ_CANCELLED.to_string()));
                    }
                    let page = cache.get().map_err(WebPageError::Unavailable)?;
                    if cancel.load(Ordering::Relaxed)
                        || gen_shared.load(Ordering::Relaxed) != generation
                    {
                        return Err(WebPageError::Unavailable(MSG_READ_CANCELLED.to_string()));
                    }
                    let res = page_json_bytes(page.as_ref(), p, q);
                    if cancel.load(Ordering::Relaxed)
                        || gen_shared.load(Ordering::Relaxed) != generation
                    {
                        return Err(WebPageError::Unavailable(MSG_READ_CANCELLED.to_string()));
                    }
                    res
                };
                let on_verify_required = || -> Result<(), String> {
                    if cancel.load(Ordering::Relaxed)
                        || gen_shared.load(Ordering::Relaxed) != generation
                    {
                        return Err(MSG_READ_CANCELLED.to_string());
                    }
                    let (ack_tx, ack_rx) = mpsc::channel::<Result<(), String>>();
                    tx.send(InternalEvent::ReadVerifyStart {
                        session: session.clone(),
                        generation,
                        scene: path.clone(),
                        cancel: cancel.clone(),
                        ack: ack_tx,
                    })
                    .map_err(|_| MSG_VERIFY_INCOMPLETE.to_string())?;
                    match ack_rx.recv_timeout(Duration::from_secs(2)) {
                        Ok(reply) => reply,
                        Err(_) => Err(MSG_VERIFY_INCOMPLETE.to_string()),
                    }
                };
                let open_verify = || -> Result<(), String> {
                    let page = match cache.get() {
                        Ok(page) => page,
                        Err(msg) => {
                            let _ = tx.send(InternalEvent::ReadVerifyFinished {
                                session: session.clone(),
                                generation,
                                ok: false,
                            });
                            return Err(msg);
                        }
                    };
                    if cancel.load(Ordering::Relaxed)
                        || gen_shared.load(Ordering::Relaxed) != generation
                    {
                        let _ = tx.send(InternalEvent::ReadVerifyFinished {
                            session: session.clone(),
                            generation,
                            ok: false,
                        });
                        return Err(MSG_READ_CANCELLED.to_string());
                    }
                    let res = page.open_verify_page(None, VERIFY_PAGE_TIMEOUT);
                    let cancelled = cancel.load(Ordering::Relaxed)
                        || gen_shared.load(Ordering::Relaxed) != generation;
                    let ok = res.is_ok() && !cancelled;
                    let _ = tx.send(InternalEvent::ReadVerifyFinished {
                        session: session.clone(),
                        generation,
                        ok,
                    });
                    if res.is_err() {
                        return Err(MSG_VERIFY_INCOMPLETE.to_string());
                    }
                    if cancelled {
                        return Err(MSG_READ_CANCELLED.to_string());
                    }
                    Ok(())
                };
                let sync_cookies = || {
                    let Some(page) = cache.existing() else {
                        return;
                    };
                    let mut accounts = accounts_snapshot.clone();
                    if gen_shared.load(Ordering::Relaxed) != generation {
                        accounts.current.clear();
                    }
                    let changed = matches!(
                        sync_web_cookies(page.as_ref(), &store, &mut accounts, &session),
                        Ok(true)
                    );
                    let _ = tx.send(InternalEvent::CookieSynced {
                        session: session.clone(),
                        generation,
                        changed,
                    });
                };
                let execution = execute_read(
                    &path,
                    &query,
                    on_page,
                    is_cancelled,
                    direct,
                    page_get,
                    on_verify_required,
                    open_verify,
                    sync_cookies,
                );
                let _ = tx.send(InternalEvent::ReadDone {
                    purpose: purpose_thread,
                    result: execution.result,
                });
            });
        if spawned.is_err() {
            self.push_read_result(purpose, Err("读取线程启动失败，请稍后重试".to_string()));
        }
    }

    /// 统一写入口（Task 5/7/8 的点赞/收藏/关注/评论/弹幕均经此提交）：
    /// 未登录/验证中/登录中/页面关闭中直接报错并回滚；页面创建、Cookie 推送、prepare 与写
    /// 请求全部在后台线程执行，不在 core 线程阻塞；结果回传 core 线程。
    #[allow(dead_code)]
    fn submit_write(&mut self, ctx: WriteContext, request: WriteRequest) {
        if self.pending_verify.is_some() {
            self.rollback_write_context(&ctx);
            let _ = self
                .evt_tx
                .send(CoreEvent::Error(MSG_VERIFY_BUSY.to_string()));
            return;
        }
        if self.login_busy {
            self.rollback_write_context(&ctx);
            let _ = self
                .evt_tx
                .send(CoreEvent::Error(MSG_WRITE_LOGIN_BUSY.to_string()));
            return;
        }
        let session = self.accounts.current.clone();
        if session.is_empty() || self.accounts.index_of(&session).is_none() {
            self.rollback_write_context(&ctx);
            let _ = self
                .evt_tx
                .send(CoreEvent::Error(MSG_WRITE_NEED_LOGIN.to_string()));
            return;
        }
        if self.session_draining(&session) {
            self.rollback_write_context(&ctx);
            let _ = self
                .evt_tx
                .send(CoreEvent::Error(MSG_PAGE_DRAINING.to_string()));
            return;
        }
        let gate = self.write_gate.clone();
        let tx = self.task_tx.clone();
        let generation = self.account_generation;
        let gen_shared = self.generation_shared.clone();
        let registry = self.page_registry.clone();
        let store = self.account_store.clone();
        let ctx_thread = ctx.clone();
        let session_thread = session.clone();
        let spawned = thread::Builder::new()
            .name("mydouyin-write".to_string())
            .spawn(move || {
                let stale = || gen_shared.load(Ordering::Relaxed) != generation;
                let result = if stale() {
                    Err(WriteFailure::Web(MSG_ACCOUNT_SWITCHED.to_string()))
                } else {
                    match ensure_page_shared(&registry, &store, &session_thread) {
                        Ok(page) if !stale() => {
                            send_write(page.as_ref(), &gate, &request, DEFAULT_RETRY_DELAY)
                        }
                        Ok(_) => Err(WriteFailure::Web(MSG_ACCOUNT_SWITCHED.to_string())),
                        Err(msg) => Err(WriteFailure::Web(msg)),
                    }
                };
                let _ = tx.send(InternalEvent::WriteDone {
                    session: session_thread,
                    generation,
                    ctx: ctx_thread,
                    result,
                });
            });
        if spawned.is_err() {
            self.rollback_write_context(&ctx);
            let _ = self.evt_tx.send(CoreEvent::Error(
                "写操作线程启动失败，请稍后重试".to_string(),
            ));
        }
    }

    fn poll_internal(&mut self) {
        loop {
            match self.task_rx.try_recv() {
                Ok(InternalEvent::WriteDone {
                    session,
                    generation,
                    ctx,
                    result,
                }) => self.handle_write_done(&session, generation, ctx, result),
                Ok(InternalEvent::VerifyDone {
                    session,
                    generation,
                    ctx,
                    outcome,
                }) => self.handle_verify_done(&session, generation, ctx, outcome),
                Ok(InternalEvent::CookieSynced {
                    session,
                    generation,
                    changed,
                }) => self.handle_cookie_synced(&session, generation, changed),
                Ok(InternalEvent::PageClosed { session, token }) => {
                    self.handle_page_closed(&session, token)
                }
                Ok(InternalEvent::ReadVerifyStart {
                    session,
                    generation,
                    scene,
                    cancel,
                    ack,
                }) => self.handle_read_verify_start(session, generation, scene, cancel, ack),
                Ok(InternalEvent::ReadVerifyFinished {
                    session,
                    generation,
                    ok,
                }) => self.handle_read_verify_finished(&session, generation, ok),
                Ok(InternalEvent::ReadDone { purpose, result }) => {
                    self.push_read_result(purpose, result)
                }
                Err(TryRecvError::Empty) | Err(TryRecvError::Disconnected) => break,
            }
        }
    }

    fn handle_write_done(
        &mut self,
        session: &str,
        generation: u64,
        ctx: WriteContext,
        result: Result<WriteReply, WriteFailure>,
    ) {
        if !write_result_applies(
            session,
            generation,
            &self.accounts.current,
            self.account_generation,
        ) {
            // 过期写结果不得让 Task 5 乐观状态滞留。
            self.rollback_write_context(&ctx);
            // 后台线程可能在切换后为旧会话新建了缓存宿主：清理它，避免残留。
            if session != self.accounts.current {
                self.close_page(session);
            }
            let _ = self
                .evt_tx
                .send(CoreEvent::Error(MSG_ACCOUNT_SWITCHED.to_string()));
            return;
        }
        // 任何写操作完成后都在后台线程同步页面续期后的 Cookie（不阻塞 core）。
        self.sync_session_cookies_async(session);
        match result {
            Ok(reply) => self.apply_write_success(&ctx, &reply),
            Err(WriteFailure::VerifyPassport {
                scene,
                decision,
                url,
                pending,
            }) => {
                self.begin_verification(
                    session,
                    ctx,
                    VerifyKind::Passport,
                    scene,
                    decision,
                    url,
                    pending,
                );
            }
            Err(WriteFailure::VerifyCaptcha { pending }) => {
                self.begin_verification(
                    session,
                    ctx,
                    VerifyKind::Captcha,
                    String::new(),
                    String::new(),
                    None,
                    pending,
                );
            }
            Err(failure) => {
                let msg = write_failure_message(&failure);
                self.rollback_write_context(&ctx);
                let _ = self.evt_tx.send(CoreEvent::Error(msg));
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn begin_verification(
        &mut self,
        session: &str,
        ctx: WriteContext,
        kind: VerifyKind,
        scene: String,
        decision: String,
        url: Option<String>,
        pending: PendingWrite,
    ) {
        if self.pending_verify.is_some() {
            self.rollback_write_context(&ctx);
            let _ = self
                .evt_tx
                .send(CoreEvent::Error(MSG_VERIFY_BUSY.to_string()));
            return;
        }
        let Some(page) = self.cached_page(session) else {
            self.rollback_write_context(&ctx);
            let msg = MSG_VERIFY_INCOMPLETE.to_string();
            let _ = self.evt_tx.send(CoreEvent::VerifyState {
                active: false,
                message: Some(msg.clone()),
            });
            let _ = self.evt_tx.send(CoreEvent::Error(msg));
            return;
        };
        let hint = verify_hint(kind, &scene);
        let _ = self.evt_tx.send(CoreEvent::VerifyRequired {
            kind,
            scene: scene.clone(),
            hint: hint.clone(),
        });
        let _ = self.evt_tx.send(CoreEvent::VerifyState {
            active: true,
            message: Some(hint),
        });
        let request = VerificationRequest {
            kind,
            scene,
            decision,
            url,
            pending,
        };
        let generation = self.account_generation;
        let session_thread = session.to_string();
        let page_thread = page;
        let gate = self.write_gate.clone();
        let tx = self.task_tx.clone();
        let req_thread = request.clone();
        let ctx_thread = ctx.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_thread = cancel.clone();
        let spawned = thread::Builder::new()
            .name("mydouyin-verify".to_string())
            .spawn(move || {
                let outcome = run_verification_cancellable(
                    page_thread.as_ref(),
                    &gate,
                    &req_thread,
                    RESEND_TIMEOUT,
                    Some(&cancel_thread),
                );
                let _ = tx.send(InternalEvent::VerifyDone {
                    session: session_thread,
                    generation,
                    ctx: ctx_thread,
                    outcome,
                });
            });
        match spawned {
            Ok(_) => {
                self.pending_verify = Some(PendingVerification::Write {
                    session: session.to_string(),
                    generation,
                    ctx,
                    request,
                    cancel,
                });
            }
            Err(_) => {
                self.rollback_write_context(&ctx);
                let msg = MSG_VERIFY_INCOMPLETE.to_string();
                let _ = self.evt_tx.send(CoreEvent::VerifyState {
                    active: false,
                    message: Some(msg.clone()),
                });
                let _ = self.evt_tx.send(CoreEvent::Error(msg));
            }
        }
    }

    fn handle_verify_done(
        &mut self,
        session: &str,
        generation: u64,
        ctx: WriteContext,
        outcome: VerifyOutcome,
    ) {
        // 过期/已取消的验证结果不得误取走当前进行中的验证上下文。
        let matches_pending = self.pending_verify.as_ref().is_some_and(|p| {
            !p.is_read() && p.session() == session && p.generation() == generation
        });
        if !matches_pending {
            return;
        }
        let Some(pending) = self.pending_verify.take() else {
            return;
        };
        let PendingVerification::Write { request, .. } = pending else {
            return;
        };
        let transition = verify_terminal_transition(request.kind, &outcome);
        if !write_result_applies(
            session,
            generation,
            &self.accounts.current,
            self.account_generation,
        ) {
            // 仍要关闭 UI 验证模态，避免界面卡在验证中。
            self.rollback_write_context(&ctx);
            let _ = self.evt_tx.send(CoreEvent::VerifyState {
                active: false,
                message: Some(MSG_ACCOUNT_SWITCHED.to_string()),
            });
            return;
        }
        self.sync_session_cookies_async(session);
        if transition.on_page_until {
            self.extend_on_page_window(Instant::now());
        }
        let _ = self.evt_tx.send(CoreEvent::VerifyState {
            active: false,
            message: transition.message,
        });
        if transition.apply_success {
            if let VerifyOutcome::Resent(Ok(reply)) = outcome {
                self.apply_write_success(&ctx, &reply);
            }
        } else {
            self.rollback_write_context(&ctx);
        }
        if let Some(err) = transition.error {
            let _ = self.evt_tx.send(CoreEvent::Error(err));
        }
    }

    fn handle_read_verify_start(
        &mut self,
        session: String,
        generation: u64,
        scene: String,
        cancel: Arc<AtomicBool>,
        ack: Sender<Result<(), String>>,
    ) {
        if self.pending_verify.is_some() {
            let _ = ack.send(Err(MSG_VERIFY_BUSY.to_string()));
            return;
        }
        if !write_result_applies(
            &session,
            generation,
            &self.accounts.current,
            self.account_generation,
        ) {
            let _ = ack.send(Err(MSG_READ_CANCELLED.to_string()));
            return;
        }
        if self.session_draining(&session) {
            let _ = ack.send(Err(MSG_PAGE_DRAINING.to_string()));
            return;
        }
        let hint = verify_hint(VerifyKind::Captcha, &scene);
        self.pending_verify = Some(PendingVerification::Read {
            session,
            generation,
            cancel,
        });
        let _ = self.evt_tx.send(CoreEvent::VerifyRequired {
            kind: VerifyKind::Captcha,
            scene,
            hint: hint.clone(),
        });
        let _ = self.evt_tx.send(CoreEvent::VerifyState {
            active: true,
            message: Some(hint),
        });
        let _ = ack.send(Ok(()));
    }

    fn handle_read_verify_finished(&mut self, session: &str, generation: u64, ok: bool) {
        let matches_pending = self
            .pending_verify
            .as_ref()
            .is_some_and(|p| p.is_read() && p.session() == session && p.generation() == generation);
        if !matches_pending {
            return;
        }
        self.pending_verify.take();
        if !write_result_applies(
            session,
            generation,
            &self.accounts.current,
            self.account_generation,
        ) {
            let _ = self.evt_tx.send(CoreEvent::VerifyState {
                active: false,
                message: Some("验证已取消".to_string()),
            });
            return;
        }
        if ok {
            self.extend_on_page_window(Instant::now());
            let _ = self.evt_tx.send(CoreEvent::VerifyState {
                active: false,
                message: Some("验证完成".to_string()),
            });
        } else {
            let _ = self.evt_tx.send(CoreEvent::VerifyState {
                active: false,
                message: Some(MSG_VERIFY_INCOMPLETE.to_string()),
            });
        }
    }

    /// 写成功后的统一收尾（Task 5/7/8 在此按 `ctx` 应用乐观状态并发送对应事件）。
    fn apply_write_success(&mut self, ctx: &WriteContext, reply: &WriteReply) {
        let _ = (ctx, reply);
    }

    /// 写失败/验证未完成时的状态回滚（Task 5/7/8 在此发送回滚事件）。
    fn rollback_write_context(&mut self, ctx: &WriteContext) {
        let _ = ctx;
    }

    // --- 账号命令 -----------------------------------------------------------

    fn cmd_open_login(&mut self, add_account: bool) {
        if self.login_busy {
            return;
        }
        let session = login_target_session(&self.accounts, add_account);
        // 验证进行中且目标会话正在使用同一 WebView2 环境时拒绝登录，避免并发环境冲突。
        if self
            .pending_verify
            .as_ref()
            .is_some_and(|p| p.session() == session)
        {
            self.set_login_state(false, Some("请先完成当前验证后再登录".to_string()));
            return;
        }
        // 登录前关闭并移除该会话已有签名页宿主（同一 user_data_dir 避免跨线程重复环境）。
        self.close_page(&session);
        let webview_dir = match self.account_store.webview_dir(&session) {
            Ok(dir) => dir,
            Err(_) => {
                self.set_login_state(false, Some("登录窗口启动失败，请重试".to_string()));
                return;
            }
        };
        self.set_login_state(true, Some(MSG_LOGIN_QR_BUSY.to_string()));
        let session_thread = session.clone();
        let registry_thread = self.page_registry.clone();
        let (tx, rx) = mpsc::channel::<AccountTask>();
        let spawned = thread::Builder::new()
            .name("mydouyin-login".to_string())
            .spawn(move || {
                // 等待旧签名页宿主真正退出（draining 清除）后再创建登录 WebView2 环境。
                if !wait_for_drain(&registry_thread, &session_thread, DRAIN_WAIT_TIMEOUT) {
                    let _ = tx.send(AccountTask::Login {
                        session: session_thread,
                        result: Err(MSG_PAGE_DRAINING.to_string()),
                    });
                    return;
                }
                let result = login_interactive(&webview_dir, LOGIN_TIMEOUT)
                    .map(|res| LoginPayload {
                        uid: res.uid,
                        sec_uid: res.sec_uid,
                        name: res.nickname,
                        avatar: res.avatar,
                        cookies: cookies_from_pairs(&res.cookies),
                    })
                    .map_err(|e| login_error_message(&e));
                let _ = tx.send(AccountTask::Login {
                    session: session_thread,
                    result,
                });
            });
        match spawned {
            Ok(_) => self.account_rx = Some(rx),
            Err(_) => self.set_login_state(false, Some("登录窗口启动失败，请重试".to_string())),
        }
    }

    fn cmd_submit_cookie_import(&mut self, raw: String) {
        if self.login_busy {
            return;
        }
        self.set_login_state(true, Some(MSG_IMPORT_BUSY.to_string()));
        let cfg = self.config_dir.clone();
        let (tx, rx) = mpsc::channel::<AccountTask>();
        let spawned = thread::Builder::new()
            .name("mydouyin-cookie-import".to_string())
            .spawn(move || {
                let result = match cookies::parse_import(&raw) {
                    Err(e) => ImportResult::ParseError(e.to_string()),
                    Ok(cs) => {
                        let header = cookies::cookie_header(&cs);
                        let mut client = DouyinClient::new(DEFAULT_PROFILE, cfg);
                        match client.check_login(&header) {
                            Ok(Some(profile)) => ImportResult::Valid {
                                profile,
                                cookies: cs,
                            },
                            Ok(None) => ImportResult::Invalid,
                            Err(_) => ImportResult::CheckFailed,
                        }
                    }
                };
                let _ = tx.send(AccountTask::Import { result });
            });
        match spawned {
            Ok(_) => self.account_rx = Some(rx),
            Err(_) => self.set_login_state(false, Some("导入失败，请稍后重试".to_string())),
        }
    }

    fn cmd_switch_account(&mut self, session: &str) {
        if self.login_busy || self.accounts.index_of(session).is_none() {
            return;
        }
        let mut updated = self.accounts.clone();
        let previous = self.accounts.current.clone();
        match self.account_store.switch(&mut updated, session) {
            Ok(()) => {
                self.accounts = updated;
                // 先置取消/清除页内读取窗口，再后台关闭旧页面。
                self.cancel_pending_verification();
                self.close_page(&previous);
                self.sync_stored_cookies_to_page(&self.accounts.current);
                self.bump_account_generation();
                self.sync_logged_in_profile();
                self.refresh_cookie_snapshot();
                self.emit_accounts();
                self.cmd_reload_feed();
            }
            Err(e) => {
                let _ = self
                    .evt_tx
                    .send(CoreEvent::Error(format!("切换账号失败: {e}")));
            }
        }
    }

    fn cmd_remove_account(&mut self, session: &str) {
        if self.login_busy || self.accounts.index_of(session).is_none() {
            return;
        }
        let pending_session = self
            .pending_verify
            .as_ref()
            .map(|p| p.session().to_string());
        let effect =
            remove_account_effect(&self.accounts.current, session, pending_session.as_deref());
        let mut updated = self.accounts.clone();
        match self.account_store.remove(&mut updated, session) {
            Ok(_) => {
                self.accounts = updated;
                // 仅当删除的是当前账号（或待验证账号）时才取消验证/清理读取窗口；
                // 删除其它账号不影响当前账号进行中的写/验证与代次。
                if effect.cancel_pending {
                    self.cancel_pending_verification();
                }
                self.close_page(session);
                self.sync_stored_cookies_to_page(&self.accounts.current);
                if effect.bump_generation {
                    self.bump_account_generation();
                }
                self.sync_logged_in_profile();
                self.refresh_cookie_snapshot();
                self.emit_accounts();
                if effect.changed_current {
                    self.cmd_reload_feed();
                }
            }
            Err(e) => {
                let _ = self
                    .evt_tx
                    .send(CoreEvent::Error(format!("删除账号失败: {e}")));
            }
        }
    }

    fn cmd_logout(&mut self) {
        if self.login_busy {
            return;
        }
        let mut updated = self.accounts.clone();
        let previous = self.accounts.current.clone();
        match self.account_store.logout(&mut updated) {
            Ok(()) => {
                self.accounts = updated;
                self.cancel_pending_verification();
                self.close_page(&previous);
                self.sync_stored_cookies_to_page(&self.accounts.current);
                self.bump_account_generation();
                self.sync_logged_in_profile();
                self.refresh_cookie_snapshot();
                self.emit_accounts();
                self.cmd_reload_feed();
            }
            Err(e) => {
                let _ = self
                    .evt_tx
                    .send(CoreEvent::Error(format!("退出登录失败: {e}")));
            }
        }
    }

    fn finish_account_login(
        &mut self,
        session: String,
        profile: &SelfProfile,
        cookies: &[Cookie],
        invalid_msg: &str,
    ) {
        if profile.uid.trim().is_empty() || !cookies::logged_in(cookies) {
            self.set_login_state(false, Some(invalid_msg.to_string()));
            return;
        }
        let mut updated = self.accounts.clone();
        let previous = self.accounts.current.clone();
        let account = Account {
            session: session.clone(),
            uid: profile.uid.clone(),
            sec_uid: effective_sec_uid(&profile.uid, &profile.sec_uid),
            name: profile.nickname.clone(),
            avatar: profile.avatar.clone(),
        };
        match self.account_store.upsert(&mut updated, account, cookies) {
            Ok(dropped) => {
                self.accounts = updated;
                self.cancel_pending_verification();
                if previous != session {
                    self.close_page(&previous);
                }
                for old in &dropped {
                    self.close_page(old);
                }
                self.sync_stored_cookies_to_page(&session);
                self.bump_account_generation();
                self.sync_logged_in_profile();
                self.refresh_cookie_snapshot();
                self.emit_accounts();
                self.set_login_state(false, Some(LOGIN_SUCCESS_MESSAGE.to_string()));
                self.cmd_reload_feed();
            }
            Err(e) => {
                self.set_login_state(false, Some(format!("保存账号失败: {e}")));
            }
        }
    }

    fn handle_import_result(&mut self, result: ImportResult) {
        match result {
            ImportResult::Valid { profile, cookies } => {
                if profile.uid.trim().is_empty() || !cookies::logged_in(&cookies) {
                    self.set_login_state(false, Some(MSG_LOGIN_INVALID.to_string()));
                    return;
                }
                let session =
                    matching_account_session(&self.accounts, &profile.uid, &profile.sec_uid)
                        .unwrap_or_else(|| self.accounts.new_session());
                self.finish_account_login(session, &profile, &cookies, MSG_LOGIN_INVALID);
            }
            ImportResult::Invalid => {
                self.set_login_state(false, Some(MSG_LOGIN_INVALID.to_string()));
            }
            ImportResult::ParseError(msg) => {
                self.set_login_state(false, Some(msg));
            }
            ImportResult::CheckFailed => {
                self.set_login_state(false, Some(MSG_CHECK_FAILED.to_string()));
            }
        }
    }

    fn handle_account_task(&mut self, task: AccountTask) {
        match task {
            AccountTask::Login { session, result } => match result {
                Ok(payload) => {
                    let profile = SelfProfile {
                        uid: payload.uid,
                        sec_uid: payload.sec_uid,
                        nickname: payload.name,
                        avatar: payload.avatar,
                    };
                    self.finish_account_login(
                        session,
                        &profile,
                        &payload.cookies,
                        "登录失败，请重试",
                    );
                }
                Err(msg) => self.set_login_state(false, Some(msg)),
            },
            AccountTask::Import { result } => self.handle_import_result(result),
        }
    }

    fn poll_account_task(&mut self) {
        let Some(rx) = self.account_rx.as_ref() else {
            return;
        };
        match rx.try_recv() {
            Ok(task) => {
                self.account_rx = None;
                self.handle_account_task(task);
            }
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => {
                self.account_rx = None;
                if self.login_busy {
                    self.set_login_state(false, Some("账号操作异常中断，请重试".to_string()));
                }
            }
        }
    }

    fn start_startup_check(&mut self) {
        if self.accounts.index_of(&self.accounts.current).is_none() {
            return;
        }
        let Some(header) = self.api_cookie_snapshot.clone().filter(|c| !c.is_empty()) else {
            return;
        };
        let session = self.accounts.current.clone();
        let generation = self.account_generation;
        let cfg = self.config_dir.clone();
        let (tx, rx) = mpsc::channel::<(String, u64, StartupOutcome)>();
        let spawned = thread::Builder::new()
            .name("mydouyin-login-check".to_string())
            .spawn(move || {
                let mut client = DouyinClient::new(DEFAULT_PROFILE, cfg);
                let outcome = match client.check_login(&header) {
                    Ok(Some(profile)) => StartupOutcome::Valid(profile),
                    Ok(None) => StartupOutcome::Invalid,
                    Err(_) => StartupOutcome::Inconclusive,
                };
                let _ = tx.send((session, generation, outcome));
            });
        if spawned.is_ok() {
            self.startup_rx = Some(rx);
        }
    }

    fn poll_startup_check(&mut self) {
        let Some(rx) = self.startup_rx.as_ref() else {
            return;
        };
        match rx.try_recv() {
            Ok((session, generation, outcome)) => {
                self.startup_rx = None;
                self.handle_startup_outcome(session, generation, outcome);
            }
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => {
                self.startup_rx = None;
            }
        }
    }

    fn handle_startup_outcome(
        &mut self,
        session: String,
        generation: u64,
        outcome: StartupOutcome,
    ) {
        if !startup_outcome_applies(
            &session,
            generation,
            &self.accounts.current,
            self.account_generation,
            self.login_busy,
        ) {
            return;
        }
        match outcome {
            StartupOutcome::Valid(profile) => {
                if profile.uid.trim().is_empty() {
                    self.handle_startup_logout();
                    return;
                }
                let Some(idx) = self.accounts.index_of(&session) else {
                    return;
                };
                let existing = &self.accounts.list[idx];
                let updated = Account {
                    session: session.clone(),
                    uid: profile.uid.clone(),
                    sec_uid: effective_sec_uid(&profile.uid, &profile.sec_uid),
                    name: profile.nickname.clone(),
                    avatar: profile.avatar.clone(),
                };
                if updated != *existing {
                    self.accounts.list[idx] = updated;
                    self.bump_account_generation();
                    if let Err(e) = self.account_store.save_accounts(&self.accounts) {
                        let _ = self
                            .evt_tx
                            .send(CoreEvent::Error(format!("保存账号信息失败: {e}")));
                    }
                    self.sync_logged_in_profile();
                    self.emit_accounts();
                }
            }
            StartupOutcome::Invalid => self.handle_startup_logout(),
            // 网络/验证错误：保守保留原登录态，不打扰用户。
            StartupOutcome::Inconclusive => {}
        }
    }

    fn handle_startup_logout(&mut self) {
        let mut updated = self.accounts.clone();
        let previous = self.accounts.current.clone();
        match self.account_store.logout(&mut updated) {
            Ok(()) => {
                self.accounts = updated;
                self.cancel_pending_verification();
                self.close_page(&previous);
                self.sync_stored_cookies_to_page(&self.accounts.current);
                self.bump_account_generation();
                self.sync_logged_in_profile();
                self.refresh_cookie_snapshot();
                self.emit_accounts();
                self.set_login_state(false, Some(MSG_STARTUP_INVALID.to_string()));
                self.cmd_reload_feed();
            }
            Err(e) => {
                let _ = self
                    .evt_tx
                    .send(CoreEvent::Error(format!("清除失效登录失败: {e}")));
                self.set_login_state(false, Some(MSG_STARTUP_INVALID.to_string()));
            }
        }
    }

    // --- 命令处理 -----------------------------------------------------------

    /// 返回 `true` 表示收到 `Shutdown` 或命令通道断开。
    fn handle_command(&mut self, cmd: UiCommand) -> bool {
        match cmd {
            UiCommand::PlayPause => self.cmd_play_pause(),
            UiCommand::Next => {
                let cmd_at = Instant::now();
                self.cmd_next_prev(1, cmd_at);
            }
            UiCommand::Prev => {
                let cmd_at = Instant::now();
                self.cmd_next_prev(-1, cmd_at);
            }
            UiCommand::Seek(ms) => self.cmd_seek(ms),
            UiCommand::SeekBy(delta) => {
                if let Some(cur) = self.current.as_ref() {
                    let target = cur.last_position_ms.saturating_add(delta).max(0);
                    self.cmd_seek(target);
                }
            }
            UiCommand::SetRate(rate) => {
                self.settings.default_rate = rate;
                self.settings = self.settings.normalized();
                self.persist_settings();
                if let Some(cur) = self.current.as_ref() {
                    cur.player
                        .send(PlayerCommand::SetRate(self.settings.default_rate));
                }
                self.broadcast_settings();
            }
            UiCommand::SetVolume(volume) => {
                self.settings.volume = volume;
                self.settings = self.settings.normalized();
                self.persist_settings();
                if let Some(cur) = self.current.as_ref() {
                    cur.player
                        .send(PlayerCommand::SetVolume(self.settings.volume));
                }
                self.broadcast_settings();
            }
            UiCommand::SetMuted(muted) => {
                self.settings.muted = muted;
                self.settings = self.settings.normalized();
                self.persist_settings();
                if let Some(cur) = self.current.as_ref() {
                    cur.player
                        .send(PlayerCommand::SetMuted(self.settings.muted));
                }
                self.broadcast_settings();
            }
            UiCommand::ToggleLoop => {
                self.settings.loop_one = !self.settings.loop_one;
                self.settings = self.settings.normalized();
                self.persist_settings();
                // 单集循环由编排层在 Ended 时决定（见 handle_ended），可即时切换，无需重建 Player。
                self.broadcast_settings();
            }
            UiCommand::SetQuality(quality) => {
                self.settings.quality = quality;
                self.settings = self.settings.normalized();
                self.persist_settings();
                self.broadcast_settings();
                // 清晰度偏好变化会影响下一条视频的选档，旧预热会话必须丢弃。
                self.drop_warm();
                self.apply_quality_change();
            }
            UiCommand::SetFilterCommerce(enabled) => {
                self.settings.filter_commerce = enabled;
                self.settings = self.settings.normalized();
                self.persist_settings();
                self.broadcast_settings();
                self.drop_warm();
                self.rebuild_queue(None);
            }
            UiCommand::SetSkipLive(skip) => {
                self.settings.skip_live = skip;
                self.settings = self.settings.normalized();
                self.persist_settings();
                self.broadcast_settings();
                self.drop_warm();
                self.rebuild_queue(None);
            }
            UiCommand::SetPrefetch(enabled) => {
                self.settings.prefetch = enabled;
                self.settings = self.settings.normalized();
                self.persist_settings();
                self.broadcast_settings();
                if !enabled {
                    self.drop_warm();
                }
            }
            UiCommand::SetAutoplayNext(enabled) => {
                self.settings.autoplay_next = enabled;
                self.settings = self.settings.normalized();
                self.persist_settings();
                self.broadcast_settings();
            }
            UiCommand::PlayHistory(aweme_id) => {
                self.nav_gen = self.nav_gen.wrapping_add(1);
                let gen = self.nav_gen;
                self.retry_context = None;
                self.pending_advance = None;
                self.queued_history = Some((aweme_id, gen));
            }
            UiCommand::RemoveHistory(aweme_id) => {
                let _ = self.history.remove(&aweme_id);
                self.emit_history();
            }
            UiCommand::ClearHistory => {
                let _ = self.history.clear();
                self.emit_history();
            }
            UiCommand::ReloadFeed => self.cmd_reload_feed(),
            UiCommand::OpenLogin { add_account } => self.cmd_open_login(add_account),
            UiCommand::SubmitCookieImport { raw } => self.cmd_submit_cookie_import(raw),
            UiCommand::SwitchAccount { session } => self.cmd_switch_account(&session),
            UiCommand::RemoveAccount { session } => self.cmd_remove_account(&session),
            UiCommand::Logout => self.cmd_logout(),
            UiCommand::Shutdown => return true,
        }
        false
    }

    fn cmd_play_pause(&mut self) {
        if self.current.is_none() {
            return;
        }
        if self.ended {
            if let Some(cur) = self.current.as_mut() {
                cur.player.send(PlayerCommand::Seek(0));
                cur.player.send(PlayerCommand::Play);
                cur.last_position_ms = 0;
            }
            self.ended = false;
            self.playing = true;
            self.emit_playback_state();
            return;
        }
        if self.playing {
            if let Some(cur) = self.current.as_mut() {
                cur.player.send(PlayerCommand::Pause);
            }
            self.playing = false;
            self.save_current_now();
            self.emit_playback_state();
        } else {
            if let Some(cur) = self.current.as_mut() {
                cur.player.send(PlayerCommand::Play);
            }
            self.playing = true;
            self.emit_playback_state();
        }
    }

    fn cmd_seek(&mut self, target_ms: i64) {
        let target = target_ms.max(0);
        let was_ended = self.ended;
        if let Some(cur) = self.current.as_mut() {
            cur.player.send(PlayerCommand::Seek(target));
            cur.last_position_ms = target;
        } else {
            return;
        }
        if was_ended {
            self.ended = false;
            self.playing = true;
            self.emit_playback_state();
        }
    }

    fn cmd_next_prev(&mut self, dir: i32, cmd_at: Instant) {
        if let Some(idx) = self.next_index(dir) {
            self.switch_to_index(idx, cmd_at, true, true);
            return;
        }
        // 队列该方向没有可播条目：记录待推进方向并拉取下一页。
        self.pending_advance = Some(dir);
        if !self.fetch_pending && !self.reload_queued {
            self.start_feed_fetch();
        }
    }

    fn cmd_reload_feed(&mut self) {
        self.nav_gen = self.nav_gen.wrapping_add(1);
        self.retry_context = None;
        self.queued_history = None;
        self.pending_advance = None;
        self.save_and_stop_current();
        self.drop_warm();
        self.all_items.clear();
        self.items.clear();
        self.current_index = None;
        self.next_refresh_index = 1;
        self.feed_empty_streak = 0;
        self.auto_fetch_retry_at = None;
        self.exhaustion_notified = false;
        self.prefetch_retry_after = None;
        if self.fetch_pending {
            self.reload_queued = true;
        } else {
            self.start_feed_fetch();
        }
    }

    fn apply_quality_change(&mut self) {
        let Some((item, quality, position_ms, retried)) = self.current.as_ref().map(|c| {
            (
                c.item.clone(),
                c.selected_quality.clone(),
                c.last_position_ms,
                c.retried,
            )
        }) else {
            return;
        };
        let new_quality = item
            .select(&self.settings.quality, false)
            .map(|(_, _, name)| name);
        if new_quality.as_deref() == Some(quality.as_str()) {
            return;
        }
        self.drop_warm();
        let Some(cur) = self.current.take() else {
            return;
        };
        save_progress(
            &self.history,
            &self.evt_tx,
            &cur.item,
            cur.duration_ms,
            cur.last_position_ms,
        );
        cur.player.send(PlayerCommand::Stop);
        drop(cur.player);
        self.playing = false;
        self.ended = false;
        self.pending_switch = None;
        let idx = self.current_index;
        self.begin_play(item, idx, position_ms, retried, None);
    }

    fn save_current_now(&mut self) {
        let Some((item, duration_ms, position_ms)) = self
            .current
            .as_ref()
            .map(|c| (c.item.clone(), c.duration_ms, c.last_position_ms))
        else {
            return;
        };
        if save_progress(&self.history, &self.evt_tx, &item, duration_ms, position_ms) {
            if let Some(cur) = self.current.as_mut() {
                cur.last_saved_at = Instant::now();
            }
        }
    }

    fn save_and_stop_current(&mut self) {
        if let Some(cur) = self.current.take() {
            save_progress(
                &self.history,
                &self.evt_tx,
                &cur.item,
                cur.duration_ms,
                cur.last_position_ms,
            );
            cur.player.send(PlayerCommand::Stop);
            drop(cur.player);
        }
        self.playing = false;
        self.ended = false;
        self.pending_switch = None;
    }

    // --- 队列 / 选片 ---------------------------------------------------------

    fn inflight_history_gen(&self) -> Option<u64> {
        match self.detail_inflight {
            Some(DetailKind::PlayHistory { gen }) => Some(gen),
            _ => None,
        }
    }

    /// 是否存在尚未完成的 `PlayHistory` 用户点播请求（已排队或在飞且代次有效）。
    /// 后台自动起播/自动连播必须让位，避免递增 `nav_gen` 丢弃历史详情结果。
    fn history_request_pending(&self) -> bool {
        !background_autoplay_allowed(
            self.queued_history.is_some(),
            self.inflight_history_gen(),
            self.nav_gen,
        )
    }

    fn start_ms_for(&self, item: &FeedItem) -> i64 {
        let entry = self.history.get(&item.id).ok().flatten();
        resume_position_ms(entry.as_ref())
    }

    fn first_playable_index(&self) -> Option<usize> {
        self.items.iter().position(|it| !it.is_live)
    }

    fn next_index(&self, dir: i32) -> Option<usize> {
        if let Some(idx) = self.current_index {
            next_playable_index(&self.items, idx, dir)
        } else if dir > 0 {
            self.first_playable_index()
        } else {
            None
        }
    }

    fn remaining_playable(&self) -> usize {
        let start = self.current_index.map(|i| i + 1).unwrap_or(0);
        self.items
            .iter()
            .skip(start)
            .filter(|it| !it.is_live)
            .count()
    }

    fn upsert_all_item(&mut self, item: FeedItem) {
        if let Some(pos) = self.all_items.iter().position(|it| it.id == item.id) {
            self.all_items[pos] = item;
        } else {
            self.all_items.push(item);
        }
    }

    /// 按当前过滤设置从 `all_items` 重建 `items`，并保留当前条目在队列中的位置。
    fn rebuild_queue(&mut self, keep_id: Option<&str>) {
        let current_id = keep_id
            .map(str::to_string)
            .or_else(|| self.current.as_ref().map(|c| c.item.id.clone()))
            .or_else(|| {
                self.current_index
                    .and_then(|i| self.items.get(i).map(|it| it.id.clone()))
            });
        let mut filtered = filter_items(
            self.all_items.clone(),
            self.settings.filter_commerce,
            self.settings.skip_live,
        );
        if let Some(id) = current_id.as_deref() {
            if !filtered.iter().any(|it| it.id == id) {
                if let Some(raw_pos) = self.all_items.iter().position(|it| it.id == id) {
                    let item = self.all_items[raw_pos].clone();
                    let insert_at = self.all_items[..raw_pos]
                        .iter()
                        .filter(|it| {
                            keep_item(it, self.settings.filter_commerce, self.settings.skip_live)
                        })
                        .count();
                    filtered.insert(insert_at.min(filtered.len()), item);
                }
            }
        }
        self.items = filtered;
        self.current_index = current_id.and_then(|id| self.items.iter().position(|it| it.id == id));
    }

    fn switch_to_index(&mut self, idx: usize, cmd_at: Instant, allow_warm: bool, log_switch: bool) {
        let Some(target) = self.items.get(idx).cloned() else {
            return;
        };
        if target.is_live {
            eprintln!("skip live item");
            return;
        }
        self.nav_gen = self.nav_gen.wrapping_add(1);
        self.retry_context = None;
        self.queued_history = None;
        self.pending_advance = None;
        if allow_warm && self.warm.as_ref().is_some_and(|w| w.item.id == target.id) {
            if let Some(warm) = self.warm.take() {
                self.promote_warm(idx, cmd_at, warm, log_switch);
                return;
            }
        }
        self.drop_warm();
        self.save_and_stop_current();
        let start_ms = self.start_ms_for(&target);
        let switch_at = if log_switch { Some(cmd_at) } else { None };
        self.begin_play(target, Some(idx), start_ms, false, switch_at);
    }

    fn begin_play(
        &mut self,
        item: FeedItem,
        idx: Option<usize>,
        start_ms: i64,
        retried: bool,
        switch_cmd_at: Option<Instant>,
    ) {
        if item.is_live {
            self.fail_playback(idx, "直播暂不支持播放".to_string());
            return;
        }
        let Some((url, backups, selected_quality)) = item.select(&self.settings.quality, false)
        else {
            self.on_play_failed(
                item,
                idx,
                start_ms,
                retried,
                "没有可播放的清晰度地址".to_string(),
            );
            return;
        };
        let mut upstreams = Vec::with_capacity(1 + backups.len());
        upstreams.push(url);
        upstreams.extend(backups);
        let opts = PlayerOptions {
            upstreams,
            referer: REFERER.to_string(),
            start_ms,
            rate: self.settings.default_rate,
            volume: self.settings.volume,
            muted: self.settings.muted,
            autoplay: true,
            // 单集循环由编排层在 Ended 时处理，保证 ToggleLoop 即时生效。
            loop_one: false,
        };
        match Player::start(&self.proxy, opts) {
            Ok(player) => {
                let now = Instant::now();
                let duration_ms = item.duration_ms;
                self.current = Some(CurrentPlayback {
                    item,
                    player,
                    retried,
                    last_position_ms: start_ms,
                    last_saved_at: now,
                    started_at: now,
                    selected_quality,
                    meta: None,
                    video_started_sent: false,
                    duration_ms,
                    resumed_from_ms: start_ms,
                });
                if let Some(i) = idx {
                    self.current_index = Some(i);
                }
                self.playing = true;
                self.ended = false;
                self.exhaustion_notified = false;
                self.pending_switch = switch_cmd_at;
                self.emit_playback_state();
            }
            Err(e) => {
                self.on_play_failed(item, idx, start_ms, retried, format!("起播失败: {e}"));
            }
        }
    }

    fn fail_playback(&mut self, idx: Option<usize>, msg: String) {
        if let Some(i) = idx {
            self.current_index = Some(i);
        }
        self.playing = false;
        self.ended = false;
        self.pending_switch = None;
        self.retry_context = None;
        let _ = self.evt_tx.send(CoreEvent::Error(msg));
        self.emit_playback_state();
    }

    fn on_play_failed(
        &mut self,
        item: FeedItem,
        idx: Option<usize>,
        position_ms: i64,
        retried: bool,
        msg: String,
    ) {
        self.pending_switch = None;
        self.playing = false;
        self.ended = false;
        if let Some(i) = idx {
            self.current_index = Some(i);
        }
        match retry_action(retried) {
            RetryAction::RefreshDetail => {
                // 第一次失败：后台拉取详情刷新 URL，成功后从 position_ms 重试一次。
                self.retry_context = Some((item.id, position_ms));
                self.emit_playback_state();
            }
            RetryAction::Fail => {
                self.retry_context = None;
                let _ = self.evt_tx.send(CoreEvent::Error(msg));
                self.emit_playback_state();
            }
        }
    }

    fn handle_player_error(&mut self, msg: String) {
        if !is_fatal_player_error(&msg) {
            // 运行期音频错误：视频继续静音播放，不拆会话、不保存/刷新/重启。
            eprintln!("non-fatal player error: {msg}");
            return;
        }
        let Some(cur) = self.current.take() else {
            return;
        };
        save_progress(
            &self.history,
            &self.evt_tx,
            &cur.item,
            cur.duration_ms,
            cur.last_position_ms,
        );
        cur.player.send(PlayerCommand::Stop);
        drop(cur.player);
        let idx = self.current_index;
        let position_ms = cur.last_position_ms;
        let retried = cur.retried;
        let item = cur.item;
        self.on_play_failed(item, idx, position_ms, retried, format!("播放失败: {msg}"));
    }

    fn promote_warm(&mut self, idx: usize, cmd_at: Instant, warm: WarmSlot, log_switch: bool) {
        let WarmSlot {
            item,
            player,
            first_frame,
            meta,
            started_at,
        } = warm;
        let selected_quality = item
            .select(&self.settings.quality, false)
            .map(|(_, _, name)| name)
            .unwrap_or_else(|| "智能".to_string());
        let start_ms = self.start_ms_for(&item);
        let old = self.current.take();
        if let Some(cur) = old.as_ref() {
            save_progress(
                &self.history,
                &self.evt_tx,
                &cur.item,
                cur.duration_ms,
                cur.last_position_ms,
            );
            cur.player.send(PlayerCommand::Stop);
        }
        let now = Instant::now();
        let duration_ms = if meta.duration_ms > 0 {
            meta.duration_ms
        } else {
            item.duration_ms
        };
        let cur = CurrentPlayback {
            item,
            player,
            retried: false,
            last_position_ms: start_ms,
            last_saved_at: now,
            started_at: now,
            selected_quality: selected_quality.clone(),
            meta: Some(meta.clone()),
            video_started_sent: true,
            duration_ms,
            resumed_from_ms: start_ms,
        };
        // 预热期间以静音 0 音量运行，晋级时恢复当前设置再起播。
        cur.player
            .send(PlayerCommand::SetRate(self.settings.default_rate));
        cur.player
            .send(PlayerCommand::SetVolume(self.settings.volume));
        cur.player
            .send(PlayerCommand::SetMuted(self.settings.muted));
        cur.player.send(PlayerCommand::Play);
        let hardware = first_frame.from_dxgi_surface;
        let started = video_started_event(
            &cur.item,
            cur.meta.as_ref(),
            &selected_quality,
            start_ms,
            hardware,
        );
        self.current = Some(cur);
        self.current_index = Some(idx);
        self.playing = true;
        self.ended = false;
        self.exhaustion_notified = false;
        self.pending_switch = None;
        self.retry_context = None;
        let _ = self.evt_tx.send(started);
        let _ = self.evt_tx.send(CoreEvent::Frame(first_frame));
        self.emit_playback_state();
        if log_switch {
            let elapsed = cmd_at.elapsed();
            eprintln!(
                "switch_ms={} warm=true warm_age_ms={}",
                elapsed.as_millis(),
                started_at.elapsed().as_millis()
            );
        }
        drop(old);
    }

    // --- 当前播放器事件 -----------------------------------------------------

    fn poll_current(&mut self) {
        loop {
            let evt = self.current.as_ref().and_then(|c| c.player.try_recv());
            let Some(evt) = evt else {
                break;
            };
            match evt {
                PlayerEvent::Ready(meta) => {
                    if let Some(cur) = self.current.as_mut() {
                        if meta.duration_ms > 0 {
                            cur.duration_ms = meta.duration_ms;
                        }
                        cur.meta = Some(meta);
                    }
                }
                PlayerEvent::Frame(frame) => self.handle_frame(frame),
                PlayerEvent::Progress {
                    position_ms,
                    duration_ms,
                } => self.handle_progress(position_ms, duration_ms),
                PlayerEvent::Ended => self.handle_ended(),
                PlayerEvent::Error(msg) => self.handle_player_error(msg),
            }
        }
    }

    fn handle_frame(&mut self, frame: VideoFrame) {
        let Some(cur) = self.current.as_ref() else {
            return;
        };
        let started_event = if cur.video_started_sent {
            None
        } else {
            Some(video_started_event(
                &cur.item,
                cur.meta.as_ref(),
                &cur.selected_quality,
                cur.resumed_from_ms,
                frame.from_dxgi_surface,
            ))
        };
        let mut switch_log = None;
        if let Some(ev) = started_event {
            if let Some(cur) = self.current.as_mut() {
                cur.video_started_sent = true;
            }
            if let Some(cmd_at) = self.pending_switch.take() {
                let since_player = self
                    .current
                    .as_ref()
                    .map(|c| c.started_at.elapsed())
                    .unwrap_or_default();
                switch_log = Some((cmd_at.elapsed(), since_player));
            }
            let _ = self.evt_tx.send(ev);
        }
        let _ = self.evt_tx.send(CoreEvent::Frame(Arc::new(frame)));
        if let Some((elapsed, since_player)) = switch_log {
            eprintln!(
                "switch_ms={} warm=false first_frame_ms={}",
                elapsed.as_millis(),
                since_player.as_millis()
            );
        }
    }

    fn handle_progress(&mut self, position_ms: i64, duration_ms: i64) {
        if let Some(cur) = self.current.as_mut() {
            cur.last_position_ms = position_ms;
            if duration_ms > 0 {
                cur.duration_ms = duration_ms;
            }
        }
        let _ = self.evt_tx.send(CoreEvent::Progress {
            position_ms,
            duration_ms,
        });
        let due = self
            .current
            .as_ref()
            .is_some_and(|c| c.last_saved_at.elapsed() >= PROGRESS_SAVE_INTERVAL);
        if due {
            if let Some((item, dur)) = self
                .current
                .as_ref()
                .map(|c| (c.item.clone(), c.duration_ms))
            {
                if save_progress(&self.history, &self.evt_tx, &item, dur, position_ms) {
                    if let Some(cur) = self.current.as_mut() {
                        cur.last_saved_at = Instant::now();
                    }
                }
            }
        }
    }

    fn handle_ended(&mut self) {
        if self.current.is_none() {
            return;
        }
        if let Some(cur) = self.current.as_mut() {
            let dur = if cur.duration_ms > 0 {
                cur.duration_ms
            } else {
                cur.item.duration_ms
            };
            if dur > 0 {
                cur.last_position_ms = dur;
            }
        }
        if let Some((item, dur, pos)) = self
            .current
            .as_ref()
            .map(|c| (c.item.clone(), c.duration_ms, c.last_position_ms))
        {
            save_progress(&self.history, &self.evt_tx, &item, dur, pos);
        }
        if let Some(cur) = self.current.as_mut() {
            cur.last_saved_at = Instant::now();
        }
        if self.settings.loop_one {
            if let Some(cur) = self.current.as_mut() {
                cur.player.send(PlayerCommand::Seek(0));
                cur.player.send(PlayerCommand::Play);
                cur.last_position_ms = 0;
            }
            self.ended = false;
            self.playing = true;
            self.emit_playback_state();
            return;
        }
        self.ended = true;
        self.playing = false;
        self.emit_playback_state();
        if self.settings.autoplay_next && !self.history_request_pending() {
            if let Some(idx) = self.next_index(1) {
                self.switch_to_index(idx, Instant::now(), true, true);
            } else {
                self.pending_advance = Some(1);
                if !self.request_auto_feed() {
                    // 退避等待中或无在飞抓取：立即上报队列耗尽，避免静默停在 ended。
                    self.check_exhausted();
                }
            }
        }
    }

    /// 后台自动补页：满足闸门时发起抓取并返回 `true`（含已有抓取在飞或排队重抓）；
    /// 处于退避等待期返回 `false`。
    fn request_auto_feed(&mut self) -> bool {
        if self.fetch_pending || self.reload_queued {
            return true;
        }
        if !auto_fetch_allowed(
            self.fetch_pending,
            self.reload_queued,
            self.auto_fetch_retry_at,
            Instant::now(),
        ) {
            return false;
        }
        self.auto_fetch_retry_at = None;
        self.start_feed_fetch();
        self.fetch_pending
    }

    fn note_feed_stall(&mut self) {
        self.feed_empty_streak = self.feed_empty_streak.saturating_add(1);
        self.auto_fetch_retry_at =
            Some(Instant::now() + feed_retry_backoff(self.feed_empty_streak));
    }

    /// 队列无片可播时发送一次固定文案的 `CoreEvent::Error`（同一耗尽周期不重复刷屏）。
    fn check_exhausted(&mut self) {
        if self.history_request_pending()
            || self.retry_context.is_some()
            || self.detail_inflight.is_some()
        {
            return;
        }
        let has_current = self.current.is_some();
        let has_playable = if has_current {
            self.next_index(1).is_some()
        } else {
            self.first_playable_index().is_some()
        };
        let Some(kind) = detect_exhaustion(
            has_current,
            self.ended,
            self.settings.autoplay_next,
            has_playable,
        ) else {
            return;
        };
        if self.exhaustion_notified {
            return;
        }
        self.exhaustion_notified = true;
        let _ = self
            .evt_tx
            .send(CoreEvent::Error(exhaustion_message(kind).to_string()));
    }

    // --- 推荐流抓取 ---------------------------------------------------------

    fn start_feed_fetch(&mut self) {
        if self.fetch_pending {
            return;
        }
        let refresh_index = self.next_refresh_index;
        self.next_refresh_index = self.next_refresh_index.saturating_add(1);
        let cfg = self.config_dir.clone();
        let cookie = self.api_cookie_snapshot.clone().filter(|c| !c.is_empty());
        let (tx, rx) = mpsc::channel::<(Result<Vec<FeedItem>, String>, bool)>();
        let spawned = thread::Builder::new()
            .name("mydouyin-feed".to_string())
            .spawn(move || {
                let mut client = DouyinClient::new(DEFAULT_PROFILE, cfg);
                let signed = cookie.is_some();
                if let Some(c) = cookie {
                    client.set_cookies(c);
                }
                let extra = feed_query(refresh_index);
                let raw = client
                    .get_raw(FEED_PATH, &extra)
                    .and_then(|bytes| parse_feed(&bytes));
                let auth_expired = signed && raw.as_ref().is_err_and(is_auth_expired_api_error);
                let result = raw.map_err(|e| e.to_string());
                let _ = tx.send((result, auth_expired));
            });
        match spawned {
            Ok(_) => {
                self.fetch_pending = true;
                self.fetch_rx = Some(rx);
            }
            Err(e) => {
                self.note_feed_stall();
                let _ = self
                    .evt_tx
                    .send(CoreEvent::Error(format!("抓取线程启动失败: {e}")));
            }
        }
    }

    fn poll_fetch(&mut self) {
        let Some(rx) = self.fetch_rx.as_ref() else {
            return;
        };
        match rx.try_recv() {
            Ok((result, auth_expired)) => {
                self.fetch_rx = None;
                self.fetch_pending = false;
                if self.reload_queued {
                    self.reload_queued = false;
                    self.start_feed_fetch();
                    return;
                }
                if auth_expired {
                    self.send_login_hint(MSG_SESSION_HINT);
                }
                self.handle_feed_result(result);
            }
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => {
                self.fetch_rx = None;
                self.fetch_pending = false;
                if self.reload_queued {
                    self.reload_queued = false;
                    self.start_feed_fetch();
                    return;
                }
                self.handle_feed_result(Err("推荐流工作线程异常退出".to_string()));
            }
        }
    }

    fn handle_feed_result(&mut self, result: Result<Vec<FeedItem>, String>) {
        match result {
            Ok(raw) => {
                // 原始新增仍并入 all_items（供切换过滤开关后重建队列），
                // 但只有过滤后“可播的新增”才算进展，避免全被过滤的页面重置退避后空转抓取。
                let made_progress = feed_page_made_progress(
                    &self.all_items,
                    &raw,
                    self.settings.filter_commerce,
                    self.settings.skip_live,
                );
                for item in raw {
                    if !self.all_items.iter().any(|x| x.id == item.id) {
                        self.all_items.push(item);
                    }
                }
                if made_progress {
                    // 有新可播内容：清空退避与耗尽提示状态。
                    self.feed_empty_streak = 0;
                    self.auto_fetch_retry_at = None;
                    self.exhaustion_notified = false;
                } else {
                    // 空页/全是重复页/新增全被过滤：指数退避后允许再次后台重试，避免空转又不至于永久阻塞。
                    self.note_feed_stall();
                }
                self.rebuild_queue(None);
                self.after_queue_change();
            }
            Err(e) => {
                self.note_feed_stall();
                let _ = self
                    .evt_tx
                    .send(CoreEvent::Error(format!("推荐流加载失败: {e}")));
            }
        }
    }

    fn after_queue_change(&mut self) {
        if let Some(dir) = self.pending_advance {
            if let Some(idx) = self.next_index(dir) {
                self.pending_advance = None;
                self.switch_to_index(idx, Instant::now(), true, true);
                return;
            }
        }
        if self.current.is_none()
            && self.current_index.is_none()
            && self.retry_context.is_none()
            && !self.history_request_pending()
        {
            if let Some(idx) = self.first_playable_index() {
                self.switch_to_index(idx, Instant::now(), false, false);
                return;
            }
        }
        if self.ended
            && self.settings.autoplay_next
            && self.current.is_some()
            && !self.history_request_pending()
        {
            if let Some(idx) = self.next_index(1) {
                self.switch_to_index(idx, Instant::now(), true, true);
                return;
            }
        }
        // 启动空页 / 队尾补页仍无新增且无可播条目：明确上报 Error，不静默停住。
        self.check_exhausted();
    }

    fn maybe_fetch_more(&mut self) {
        if self.remaining_playable() > LOW_QUEUE_WATERMARK {
            return;
        }
        self.request_auto_feed();
    }

    // --- 预热（预取） -------------------------------------------------------

    fn maybe_start_prefetch(&mut self) {
        if !self.settings.prefetch || self.warm.is_some() || self.warm_pending {
            return;
        }
        if self.retry_context.is_some() || self.detail_inflight.is_some() {
            return;
        }
        if let Some(t) = self.prefetch_retry_after {
            if Instant::now() < t {
                return;
            }
            self.prefetch_retry_after = None;
        }
        let Some(cur) = self.current.as_ref() else {
            return;
        };
        if !cur.video_started_sent || self.ended {
            return;
        }
        let Some(idx) = self.next_index(1) else {
            return;
        };
        let Some(target) = self.items.get(idx).cloned() else {
            return;
        };
        if target.is_live {
            return;
        }
        let Some((url, backups, _)) = target.select(&self.settings.quality, false) else {
            return;
        };
        let start_ms = self.start_ms_for(&target);
        let mut upstreams = Vec::with_capacity(1 + backups.len());
        upstreams.push(url);
        upstreams.extend(backups);
        let opts = PlayerOptions {
            upstreams,
            referer: REFERER.to_string(),
            start_ms,
            rate: self.settings.default_rate,
            // 预热期间静音 0 音量：为取首帧短暂 Play 时不会出声。
            volume: 0.0,
            muted: true,
            autoplay: false,
            loop_one: false,
        };
        let proxy = self.proxy.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        self.warm_cancel = cancel.clone();
        let (tx, rx) = mpsc::channel::<Result<WarmSlot, String>>();
        let item = target;
        let spawned = thread::Builder::new()
            .name("mydouyin-warm".to_string())
            .spawn(move || {
                let result = build_warm(proxy, opts, item, cancel);
                let _ = tx.send(result);
            });
        match spawned {
            Ok(_) => {
                self.warm_pending = true;
                self.warm_rx = Some(rx);
            }
            Err(e) => {
                eprintln!("prefetch thread spawn failed: {e}");
                self.prefetch_retry_after = Some(Instant::now() + PREFETCH_BACKOFF);
            }
        }
    }

    fn poll_warm(&mut self) {
        if let Some(rx) = self.warm_rx.as_ref() {
            let result = match rx.try_recv() {
                Ok(result) => Some(result),
                Err(TryRecvError::Empty) => None,
                Err(TryRecvError::Disconnected) => Some(Err("预热工作线程异常退出".to_string())),
            };
            if let Some(result) = result {
                self.warm_pending = false;
                self.warm_rx = None;
                match result {
                    Ok(slot) => {
                        let still_next = self
                            .next_index(1)
                            .and_then(|i| self.items.get(i))
                            .is_some_and(|it| it.id == slot.item.id);
                        if self.settings.prefetch
                            && self.warm.is_none()
                            && still_next
                            && self.current.is_some()
                        {
                            self.warm = Some(slot);
                        }
                        // 否则 slot 被 drop（含取消/过期）。
                    }
                    Err(_) => {
                        eprintln!("prefetch failed");
                        self.prefetch_retry_after = Some(Instant::now() + PREFETCH_BACKOFF);
                    }
                }
            }
        }
        let mut drop_it = false;
        if let Some(warm) = self.warm.as_ref() {
            while let Some(evt) = warm.player.try_recv() {
                if matches!(evt, PlayerEvent::Error(_)) {
                    drop_it = true;
                }
            }
        }
        if drop_it {
            self.drop_warm();
            self.prefetch_retry_after = Some(Instant::now() + PREFETCH_BACKOFF);
        }
    }

    fn drop_warm(&mut self) {
        if let Some(warm) = self.warm.take() {
            drop(warm);
        }
        if self.warm_pending {
            self.warm_cancel.store(true, Ordering::Relaxed);
            self.warm_pending = false;
            self.warm_rx = None;
        }
    }

    // --- 详情抓取与重试 -----------------------------------------------------

    fn maybe_start_detail(&mut self) {
        if self.detail_inflight.is_some() {
            return;
        }
        if let Some((item_id, _position_ms)) = self.retry_context.clone() {
            let kind = DetailKind::Retry {
                item_id: item_id.clone(),
            };
            self.spawn_detail(kind, &item_id);
            return;
        }
        if let Some((aweme_id, gen)) = self.queued_history.take() {
            self.spawn_detail(DetailKind::PlayHistory { gen }, &aweme_id);
        }
    }

    fn spawn_detail(&mut self, kind: DetailKind, aweme_id: &str) {
        let cfg = self.config_dir.clone();
        let id_thread = aweme_id.to_string();
        let cookie = self.api_cookie_snapshot.clone().filter(|c| !c.is_empty());
        let (tx, rx) = mpsc::channel::<(String, Result<FeedItem, String>, bool)>();
        let spawned = thread::Builder::new()
            .name("mydouyin-detail".to_string())
            .spawn(move || {
                let mut client = DouyinClient::new(DEFAULT_PROFILE, cfg);
                let signed = cookie.is_some();
                if let Some(c) = cookie {
                    client.set_cookies(c);
                }
                let raw = client.fetch_detail(&id_thread);
                let auth_expired = signed && raw.as_ref().is_err_and(is_auth_expired_api_error);
                let result = raw.map_err(|e| e.to_string());
                let _ = tx.send((id_thread, result, auth_expired));
            });
        match spawned {
            Ok(_) => {
                self.detail_inflight = Some(kind);
                self.detail_rx = Some(rx);
            }
            Err(e) => {
                match &kind {
                    DetailKind::Retry { item_id } => {
                        if self
                            .retry_context
                            .as_ref()
                            .is_some_and(|(id, _)| id == item_id)
                        {
                            self.retry_context = None;
                        }
                    }
                    DetailKind::PlayHistory { .. } => {}
                }
                let _ = self
                    .evt_tx
                    .send(CoreEvent::Error(format!("详情线程启动失败: {e}")));
            }
        }
    }

    fn poll_detail(&mut self) {
        let Some(rx) = self.detail_rx.as_ref() else {
            return;
        };
        match rx.try_recv() {
            Ok((aweme_id, result, auth_expired)) => {
                self.detail_rx = None;
                let kind = self.detail_inflight.take();
                if auth_expired {
                    self.send_login_hint(MSG_SESSION_HINT);
                }
                self.handle_detail_result(aweme_id, result, kind);
            }
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => {
                self.detail_rx = None;
                let kind = self.detail_inflight.take();
                self.handle_detail_disconnected(kind);
            }
        }
    }

    fn handle_detail_result(
        &mut self,
        aweme_id: String,
        result: Result<FeedItem, String>,
        kind: Option<DetailKind>,
    ) {
        match kind {
            Some(DetailKind::Retry { item_id }) => {
                let Some((ctx_id, position_ms)) = self.retry_context.clone() else {
                    return;
                };
                if ctx_id != item_id || item_id != aweme_id {
                    return;
                }
                self.retry_context = None;
                match result {
                    Ok(item) => {
                        self.upsert_all_item(item.clone());
                        self.rebuild_queue(Some(&item.id));
                        let idx = self.items.iter().position(|it| it.id == item.id);
                        self.begin_play(item, idx, position_ms, true, None);
                    }
                    Err(e) => {
                        let _ = self
                            .evt_tx
                            .send(CoreEvent::Error(format!("刷新详情失败: {e}")));
                        self.playing = false;
                        self.ended = false;
                        self.pending_switch = None;
                        self.emit_playback_state();
                    }
                }
            }
            Some(DetailKind::PlayHistory { gen }) => {
                if !history_result_is_current(gen, self.nav_gen) {
                    return;
                }
                match result {
                    Ok(item) => self.play_history_item(item),
                    Err(e) => {
                        let _ = self
                            .evt_tx
                            .send(CoreEvent::Error(format!("加载视频详情失败: {e}")));
                    }
                }
            }
            None => {}
        }
    }

    fn handle_detail_disconnected(&mut self, kind: Option<DetailKind>) {
        match kind {
            Some(DetailKind::Retry { item_id }) => {
                if self
                    .retry_context
                    .as_ref()
                    .is_some_and(|(id, _)| *id == item_id)
                {
                    self.retry_context = None;
                    let _ = self.evt_tx.send(CoreEvent::Error(
                        "刷新详情失败: 工作线程异常退出".to_string(),
                    ));
                    self.playing = false;
                    self.ended = false;
                    self.pending_switch = None;
                    self.emit_playback_state();
                }
            }
            Some(DetailKind::PlayHistory { gen })
                if history_result_is_current(gen, self.nav_gen) =>
            {
                let _ = self.evt_tx.send(CoreEvent::Error(
                    "加载视频详情失败: 工作线程异常退出".to_string(),
                ));
            }
            Some(DetailKind::PlayHistory { .. }) => {}
            None => {}
        }
    }

    fn play_history_item(&mut self, item: FeedItem) {
        if item.is_live {
            let _ = self
                .evt_tx
                .send(CoreEvent::Error("直播暂不支持播放".to_string()));
            return;
        }
        if let Some(pos) = self.all_items.iter().position(|it| it.id == item.id) {
            self.all_items[pos] = item.clone();
        } else {
            let insert_at = self
                .current
                .as_ref()
                .and_then(|c| {
                    self.all_items
                        .iter()
                        .position(|it| it.id == c.item.id)
                        .map(|p| p + 1)
                })
                .unwrap_or(self.all_items.len());
            self.all_items
                .insert(insert_at.min(self.all_items.len()), item.clone());
        }
        self.rebuild_queue(Some(&item.id));
        let Some(idx) = self.items.iter().position(|it| it.id == item.id) else {
            return;
        };
        self.switch_to_index(idx, Instant::now(), true, false);
    }

    // --- 生命周期 -----------------------------------------------------------

    fn cleanup(&mut self) {
        if let Some(cur) = self.current.take() {
            save_progress(
                &self.history,
                &self.evt_tx,
                &cur.item,
                cur.duration_ms,
                cur.last_position_ms,
            );
            cur.player.send(PlayerCommand::Stop);
            drop(cur.player);
        }
        self.drop_warm();
        self.close_all_pages();
        self.wait_pages_drained(SHUTDOWN_DRAIN_WAIT);
        if let Err(e) = self.settings.save(&self.settings_path()) {
            eprintln!("save settings failed: {e}");
        }
    }
}

/// 预热线程：以 `autoplay:false` 启动播放器，等待 `Ready`，随后短暂 Play 取得首帧并立即 Pause。
/// 预热播放器创建时已静音且音量为 0，取帧过程不会出声；取消标志置位时丢弃播放器退出。
fn build_warm(
    proxy: Arc<MediaProxy>,
    opts: PlayerOptions,
    item: FeedItem,
    cancel: Arc<AtomicBool>,
) -> Result<WarmSlot, String> {
    let player = Player::start(&proxy, opts).map_err(|e| e.to_string())?;
    if cancel.load(Ordering::Relaxed) {
        return Err("cancelled".to_string());
    }
    let deadline = Instant::now() + WARM_WAIT_TIMEOUT;
    let meta = loop {
        if cancel.load(Ordering::Relaxed) {
            return Err("cancelled".to_string());
        }
        let now = Instant::now();
        if now >= deadline {
            return Err("warm ready timeout".to_string());
        }
        let wait = (deadline - now).min(META_TIMEOUT_POLL);
        match player.recv_timeout(wait) {
            Ok(PlayerEvent::Ready(meta)) => break meta,
            Ok(PlayerEvent::Error(e)) => return Err(e),
            Ok(PlayerEvent::Ended) => return Err("ended before ready".to_string()),
            Ok(_) => {}
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return Err("player closed".to_string()),
        }
    };
    // autoplay:false 的播放器不会主动解码帧：短暂 Play 取首帧后立即 Pause。
    player.send(PlayerCommand::Play);
    let first_frame = loop {
        if cancel.load(Ordering::Relaxed) {
            return Err("cancelled".to_string());
        }
        let now = Instant::now();
        if now >= deadline {
            return Err("warm frame timeout".to_string());
        }
        let wait = (deadline - now).min(META_TIMEOUT_POLL);
        match player.recv_timeout(wait) {
            Ok(PlayerEvent::Frame(frame)) => break Arc::new(frame),
            Ok(PlayerEvent::Error(e)) => return Err(e),
            Ok(PlayerEvent::Ended) => return Err("ended before first frame".to_string()),
            Ok(_) => {}
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return Err("player closed".to_string()),
        }
    };
    player.send(PlayerCommand::Pause);
    Ok(WarmSlot {
        item,
        player,
        first_frame,
        meta,
        started_at: Instant::now(),
    })
}

fn run_core(mut state: CoreState) {
    let _ = state
        .evt_tx
        .send(CoreEvent::Settings(state.settings.clone()));
    state.emit_history();
    state.emit_accounts();
    state.start_startup_check();
    state.start_feed_fetch();
    loop {
        let mut shutdown = false;
        loop {
            match state.cmd_rx.try_recv() {
                Ok(cmd) => {
                    if state.handle_command(cmd) {
                        shutdown = true;
                    }
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    shutdown = true;
                    break;
                }
            }
        }
        if shutdown {
            break;
        }
        state.poll_current();
        state.poll_account_task();
        state.poll_startup_check();
        state.poll_internal();
        state.poll_warm();
        state.poll_fetch();
        state.poll_detail();
        state.maybe_start_detail();
        state.maybe_start_prefetch();
        state.maybe_fetch_more();
        thread::sleep(POLL_INTERVAL);
    }
    state.cleanup();
}

#[cfg(test)]
mod tests {
    use super::*;
    use mydouyin_api::feed::{Quality, VideoCodec};

    fn item(id: &str, is_live: bool, commerce: bool) -> FeedItem {
        FeedItem {
            id: id.to_string(),
            desc: String::new(),
            author: String::new(),
            author_avatar: String::new(),
            cover: String::new(),
            play_url: if is_live {
                String::new()
            } else {
                format!("https://v.example/{id}")
            },
            backup_urls: Vec::new(),
            duration_ms: 0,
            width: 0,
            height: 0,
            qualities: Vec::new(),
            is_live,
            live_room_id: None,
            commerce,
            likes: 0,
            comments: 0,
        }
    }

    fn ids(items: Vec<FeedItem>) -> Vec<String> {
        items.into_iter().map(|it| it.id).collect()
    }

    #[test]
    fn filter_items_respects_commerce_and_live_switches() {
        let items = vec![
            item("v1", false, false),
            item("v2", false, true),
            item("l1", true, false),
            item("l2", true, true),
        ];
        assert_eq!(ids(filter_items(items.clone(), true, true)), vec!["v1"]);
        assert_eq!(
            ids(filter_items(items.clone(), false, true)),
            vec!["v1", "v2"]
        );
        // skip_live=false 时直播条目保留（含标记为商单的直播卡片）。
        assert_eq!(
            ids(filter_items(items.clone(), true, false)),
            vec!["v1", "l1", "l2"]
        );
        assert_eq!(
            ids(filter_items(items, false, false)),
            vec!["v1", "v2", "l1", "l2"]
        );
    }

    #[test]
    fn next_playable_index_skips_live_and_respects_bounds() {
        let items = vec![
            item("v1", false, false),
            item("l1", true, false),
            item("v2", false, false),
            item("l2", true, false),
        ];
        assert_eq!(next_playable_index(&items, 0, 1), Some(2));
        assert_eq!(next_playable_index(&items, 1, 1), Some(2));
        assert_eq!(next_playable_index(&items, 2, 1), None);
        assert_eq!(next_playable_index(&items, 3, 1), None);
        assert_eq!(next_playable_index(&items, 2, -1), Some(0));
        assert_eq!(next_playable_index(&items, 3, -1), Some(2));
        assert_eq!(next_playable_index(&items, 0, -1), None);
        assert_eq!(next_playable_index(&items, 0, 0), None);
        assert_eq!(next_playable_index(&items, 99, 1), None);
        assert_eq!(next_playable_index(&[], 0, 1), None);

        let live_only = vec![item("l1", true, false), item("l2", true, false)];
        assert_eq!(next_playable_index(&live_only, 0, 1), None);
        assert_eq!(next_playable_index(&live_only, 1, -1), None);

        // 起始位置本身直播且相邻条目可播。
        let head_live = vec![item("l1", true, false), item("v2", false, false)];
        assert_eq!(next_playable_index(&head_live, 0, 1), Some(1));
    }

    #[test]
    fn retry_action_only_retries_once() {
        assert_eq!(retry_action(false), RetryAction::RefreshDetail);
        assert_eq!(retry_action(true), RetryAction::Fail);
    }

    #[test]
    fn player_error_classification_audio_is_non_fatal() {
        assert!(!is_fatal_player_error("audio: WASAPI buffer stalled"));
        assert!(!is_fatal_player_error("audio: source reader failed"));
        assert!(is_fatal_player_error("video: decoder failed"));
        assert!(is_fatal_player_error("video seek: seek failed"));
        assert!(is_fatal_player_error("open: network failed"));
        assert!(is_fatal_player_error("播放失败: open failed"));
    }

    #[test]
    fn background_autoplay_yields_to_pending_play_history() {
        // 无历史点播：自动起播/自动连播允许执行。
        assert!(background_autoplay_allowed(false, None, 3));
        // 已排队但尚未发起详情抓取的 PlayHistory：后台自动起播必须让位。
        assert!(!background_autoplay_allowed(true, None, 3));
        // 在飞 PlayHistory 详情结果代次匹配当前导航：后台自动推进必须让位。
        assert!(!background_autoplay_allowed(false, Some(3), 3));
        // 在飞结果已被后续用户导航覆盖（代次过期）：不再阻塞自动起播。
        assert!(background_autoplay_allowed(false, Some(2), 3));
        // 详情结果代次校验：仅匹配当前导航代次的结果才会被应用。
        assert!(history_result_is_current(3, 3));
        assert!(!history_result_is_current(2, 3));
    }

    #[test]
    fn detect_exhaustion_reports_startup_empty_and_end_of_queue() {
        // 启动空页 / 队列全是直播或被过滤：无当前播放且无可播条目。
        assert_eq!(
            detect_exhaustion(false, false, true, false),
            Some(QueueExhaustion::NoPlayable)
        );
        assert_eq!(
            detect_exhaustion(false, false, false, false),
            Some(QueueExhaustion::NoPlayable)
        );
        // 启动时有可播条目：正常起播，不报耗尽。
        assert_eq!(detect_exhaustion(false, false, true, true), None);
        // 播完且无下一条且开启自动连播：队列耗尽。
        assert_eq!(
            detect_exhaustion(true, true, true, false),
            Some(QueueExhaustion::EndOfQueue)
        );
        // 关闭自动连播时播完属正常停止，不报错。
        assert_eq!(detect_exhaustion(true, true, false, false), None);
        // 正在播放，或 ended 但仍有下一条：不报错。
        assert_eq!(detect_exhaustion(true, false, true, false), None);
        assert_eq!(detect_exhaustion(true, true, true, true), None);
        // 固定提示文案且不含 URL/token。
        assert_eq!(
            exhaustion_message(QueueExhaustion::NoPlayable),
            ERR_NO_PLAYABLE
        );
        assert_eq!(
            exhaustion_message(QueueExhaustion::EndOfQueue),
            ERR_QUEUE_EXHAUSTED
        );
        assert!(!ERR_NO_PLAYABLE.contains("http"));
        assert!(!ERR_QUEUE_EXHAUSTED.contains("http"));
    }

    #[test]
    fn feed_retry_backoff_grows_and_caps() {
        assert_eq!(feed_retry_backoff(0), Duration::from_secs(5));
        assert_eq!(feed_retry_backoff(1), Duration::from_secs(5));
        assert_eq!(feed_retry_backoff(2), Duration::from_secs(10));
        assert_eq!(feed_retry_backoff(3), Duration::from_secs(20));
        assert_eq!(feed_retry_backoff(4), Duration::from_secs(30));
        assert_eq!(feed_retry_backoff(u32::MAX), Duration::from_secs(30));

        let now = Instant::now();
        assert!(auto_fetch_allowed(false, false, None, now));
        assert!(!auto_fetch_allowed(true, false, None, now));
        assert!(!auto_fetch_allowed(false, true, None, now));
        assert!(auto_fetch_allowed(false, false, Some(now), now));
        assert!(!auto_fetch_allowed(
            false,
            false,
            Some(now + Duration::from_secs(5)),
            now
        ));
    }

    #[test]
    fn feed_page_progress_requires_unfiltered_playable_additions() {
        let existing = vec![item("v0", false, false)];
        // 新增全被商单/直播过滤：无进展（不重置退避/耗尽提示）。
        let filtered = vec![item("c1", false, true), item("l1", true, false)];
        assert!(!feed_page_made_progress(&existing, &filtered, true, true));
        // 关闭跳过直播时直播条目虽保留在 all_items，但不可播，仍不算进展。
        assert!(!feed_page_made_progress(
            &existing,
            &[item("l1", true, false)],
            true,
            false
        ));
        // 全是已有重复条目：无进展。
        assert!(!feed_page_made_progress(
            &existing,
            &[item("v0", false, false)],
            true,
            true
        ));
        // 存在未过滤的新可播条目：有进展（重置退避）。
        let fresh = vec![item("c1", false, true), item("v1", false, false)];
        assert!(feed_page_made_progress(&existing, &fresh, true, true));
        // 页面内重复的新条目只按去重后判断，仍算有进展。
        assert!(feed_page_made_progress(
            &existing,
            &[item("v2", false, false), item("v2", false, false)],
            true,
            true
        ));
    }

    #[test]
    fn quality_names_dedup_preserves_order() {
        let mut it = item("v", false, false);
        it.qualities = vec![
            Quality {
                name: "1080P".into(),
                codec: VideoCodec::H264,
                url: "u".into(),
                backup_urls: Vec::new(),
                size: 1,
                width: 1920,
                height: 1080,
            },
            Quality {
                name: "720P".into(),
                codec: VideoCodec::H264,
                url: "u".into(),
                backup_urls: Vec::new(),
                size: 1,
                width: 1280,
                height: 720,
            },
            Quality {
                name: "1080P".into(),
                codec: VideoCodec::H264,
                url: "u".into(),
                backup_urls: Vec::new(),
                size: 1,
                width: 1920,
                height: 1080,
            },
        ];
        assert_eq!(quality_names(&it), vec!["1080P", "720P"]);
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

    #[test]
    fn apply_login_success_adds_updates_and_dedupes() {
        let empty = Accounts::default();
        let (next, dropped) = apply_login_success(&empty, "s1", "100", "SEC1", "alice", "a.png");
        assert!(dropped.is_empty());
        assert_eq!(next.current, "s1");
        assert_eq!(next.list.len(), 1);
        assert_eq!(next.list[0].sec_uid, "SEC1");

        // 同会话重新登录：更新元数据且不去重。
        let (next2, dropped) = apply_login_success(&next, "s1", "100", "SEC1", "alice2", "b.png");
        assert!(dropped.is_empty());
        assert_eq!(next2.list.len(), 1);
        assert_eq!(next2.list[0].name, "alice2");

        // 同 sec_uid 新会话：替换旧会话并返回被丢弃 session。
        let (next3, dropped) = apply_login_success(&next2, "s2", "100", "SEC1", "alice3", "");
        assert_eq!(dropped, vec!["s1"]);
        assert_eq!(next3.current, "s2");
        assert_eq!(next3.list.len(), 1);
        assert_eq!(next3.list[0].session, "s2");

        // 不同账号：追加为新账号，当前切到新账号。
        let (next4, dropped) = apply_login_success(&next3, "s3", "200", "SEC2", "bob", "");
        assert!(dropped.is_empty());
        assert_eq!(next4.current, "s3");
        assert_eq!(next4.list.len(), 2);

        // 空 sec_uid 回退为 uid（兼容旧账号/资料缺字段）。
        let (next5, _) = apply_login_success(&empty, "s9", "77", "", "n", "");
        assert_eq!(next5.list[0].sec_uid, "77");
    }

    #[test]
    fn startup_outcome_applies_only_for_current_generation_and_session() {
        assert!(startup_outcome_applies("s1", 3, "s1", 3, false));
        // 账号变更后捕获的旧代次结果必须丢弃（例如用户重新导入/重扫同一会话后旧 Invalid 到达）。
        assert!(!startup_outcome_applies("s1", 2, "s1", 3, false));
        // 会话不一致（启动校验期间切换了账号）。
        assert!(!startup_outcome_applies("s1", 3, "s2", 3, false));
        // 登录/导入进行中不应用启动校验结果。
        assert!(!startup_outcome_applies("s1", 3, "s1", 3, true));
    }

    #[test]
    fn matching_account_session_prefers_sec_uid_then_uid() {
        let accs = Accounts {
            current: "s1".into(),
            list: vec![
                account("s1", "1", "SEC1", "one"),
                account("s2", "2", "SEC2", "two"),
            ],
        };
        assert_eq!(
            matching_account_session(&accs, "999", "SEC2"),
            Some("s2".into())
        );
        // sec_uid 不同但 uid 相同：两者均有 sec_uid 时以 sec_uid 为准，不匹配。
        assert_eq!(matching_account_session(&accs, "1", "OTHER"), None);
        // 入参 sec_uid 为空时按 uid 匹配。
        assert_eq!(matching_account_session(&accs, "1", ""), Some("s1".into()));
        assert_eq!(matching_account_session(&accs, "404", "NONE"), None);
    }

    #[test]
    fn login_target_session_reuses_current_unless_adding() {
        let empty = Accounts::default();
        let new_from_empty = login_target_session(&empty, false);
        assert!(new_from_empty.starts_with("douyin-account-"));

        let accs = Accounts {
            current: "cur".into(),
            list: vec![account("cur", "1", "SEC1", "one")],
        };
        assert_eq!(login_target_session(&accs, false), "cur");
        let added = login_target_session(&accs, true);
        assert_ne!(added, "cur");
        assert!(added.starts_with("douyin-account-"));

        // current 失效（不在列表）时即使 add_account=false 也新建。
        let broken = Accounts {
            current: "missing".into(),
            list: vec![account("cur", "1", "SEC1", "one")],
        };
        let s = login_target_session(&broken, false);
        assert_ne!(s, "cur");
        assert_ne!(s, "missing");
    }

    #[test]
    fn account_view_maps_fields_and_auth_error_classification() {
        let a = account("s1", "10", "SEC10", "alice");
        let view = AccountView::from(&a);
        assert_eq!(view.session, "s1");
        assert_eq!(view.uid, "10");
        assert_eq!(view.sec_uid, "SEC10");
        assert_eq!(view.name, "alice");

        assert!(is_auth_expired_api_error(&ApiError::Verify {
            path: "/x".into()
        }));
        assert!(is_auth_expired_api_error(&ApiError::Empty {
            path: "/x".into()
        }));
        assert!(is_auth_expired_api_error(&ApiError::StatusCode {
            path: "/x".into(),
            code: 8
        }));
        assert!(!is_auth_expired_api_error(&ApiError::StatusCode {
            path: "/x".into(),
            code: 5
        }));
        assert!(!is_auth_expired_api_error(&ApiError::NotJson {
            path: "/x".into()
        }));
    }

    #[test]
    fn write_result_applies_requires_matching_session_and_generation() {
        assert!(write_result_applies("s1", 3, "s1", 3));
        assert!(!write_result_applies("s1", 2, "s1", 3));
        assert!(!write_result_applies("s1", 3, "s2", 3));
        assert!(!write_result_applies("s1", 3, "s1", 4));
    }

    #[test]
    fn cookies_from_pairs_normalizes_domain_and_skips_empty_names() {
        let pairs = vec![
            ("sessionid".to_string(), "secret".to_string()),
            ("".to_string(), "ignored".to_string()),
        ];
        let cs = cookies_from_pairs(&pairs);
        assert_eq!(cs.len(), 1);
        assert_eq!(cs[0].name, "sessionid");
        assert_eq!(cs[0].domain, ".douyin.com");
        assert_eq!(cs[0].path, "/");
        assert!(cookies::logged_in(&cs));
    }
    #[test]
    fn draining_gate_blocks_recreate_until_matching_close_completes() {
        let mut draining: HashMap<String, u64> = HashMap::new();
        assert!(!session_draining(&draining, "s1"));
        mark_draining(&mut draining, "s1", 7);
        assert!(session_draining(&draining, "s1"));
        assert!(!session_draining(&draining, "s2"));
        // 过期关闭事件 token 不匹配：不得清除新的 draining 标记。
        assert!(!clear_draining_if_token(&mut draining, "s1", 6));
        assert!(session_draining(&draining, "s1"));
        // 匹配 token 才清除。
        assert!(clear_draining_if_token(&mut draining, "s1", 7));
        assert!(!session_draining(&draining, "s1"));
        // 再次排空使用新 token。
        mark_draining(&mut draining, "s1", 8);
        assert!(!clear_draining_if_token(&mut draining, "s1", 7));
        assert!(session_draining(&draining, "s1"));
        assert!(clear_draining_if_token(&mut draining, "s1", 8));
        assert!(!session_draining(&draining, "s1"));
    }

    #[test]
    fn remove_account_effect_only_affects_current_or_pending_session() {
        // 删除非当前、非待验证账号：不取消验证、不递增代次、不切 feed。
        let other = remove_account_effect("s1", "s2", Some("s1"));
        assert_eq!(
            other,
            RemoveAccountEffect {
                changed_current: false,
                cancel_pending: false,
                bump_generation: false,
            }
        );
        // 删除当前账号：取消验证、递增代次并切 feed。
        let current = remove_account_effect("s1", "s1", Some("s1"));
        assert_eq!(
            current,
            RemoveAccountEffect {
                changed_current: true,
                cancel_pending: true,
                bump_generation: true,
            }
        );
        // 无待验证时删除当前账号仍需取消（清理状态）并递增代次。
        let current_no_pending = remove_account_effect("s1", "s1", None);
        assert!(current_no_pending.cancel_pending);
        assert!(current_no_pending.bump_generation);
        // 极端：待验证会话非当前但被删除：只取消、不递增代次。
        let pending_removed = remove_account_effect("s1", "s2", Some("s2"));
        assert_eq!(
            pending_removed,
            RemoveAccountEffect {
                changed_current: false,
                cancel_pending: true,
                bump_generation: false,
            }
        );
    }
}
