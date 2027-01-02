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
use mydouyin_api::comment::{
    build_comment_publish_body, comments_query, parse_comments, parse_emojis,
    parse_published_comment, parse_published_full_comment, parse_replies, replies_query,
    CommentImage, COMMENTS_PATH, EMOJI_PATH, REPLIES_PATH,
};
pub use mydouyin_api::comment::{Comment, CommentPic, Emoji, PublishMention, PublishedComment};
pub use mydouyin_api::danmaku::Danmaku;
use mydouyin_api::danmaku::{danmaku_query, danmaku_send_request, parse_danmaku, DANMAKU_PATH};
use mydouyin_api::feed::{parse_feed, FeedItem, FEED_PATH};
use mydouyin_api::http::{ApiError, DEFAULT_PROFILE};
use mydouyin_api::upload::{
    parse_upload_auth, upload_comment_image, COMMENT_UPLOAD_AUTH_JS, IMAGEX_GATEWAY_DEFAULT,
    MSG_UPLOAD_AUTH_NEED_LOGIN,
};
pub use mydouyin_api::upload::{
    probe_image, ImageMeta, MAX_COMMENT_IMAGE_BYTES, MSG_IMAGE_EMPTY, MSG_IMAGE_TOO_LARGE,
};
use mydouyin_api::web::{
    VerifyFlowMode, WebPage, WebPageError, WritePriority, WriteReply, WriteRequest,
};
use mydouyin_api::write_ops::{
    collect_request, comment_digg_request, follow_request, like_request,
};
use mydouyin_media::mf::VideoFrame;
use mydouyin_media::player::{Player, PlayerCommand, PlayerEvent, PlayerMeta, PlayerOptions};
use mydouyin_media::proxy::MediaProxy;
use mydouyin_web::login::login_interactive;
use mydouyin_web::write_page::WritePageHost;
use mydouyin_web::WebError;

use crate::accounts::{Account, AccountStore, Accounts};
use crate::comments::{
    comment_read_error, reset_comments_pending_video, CommentState, ReplyState,
    MSG_COMMENT_LOGIN_REQUIRED, MSG_COMMENT_NEED_LOGIN,
};
use crate::cookies::{self, Cookie};
use crate::history::{resume_position_ms, HistoryEntry, HistoryStore};
use crate::images::{download_image, is_image_url, ImageCache, MAX_CONCURRENT_IMAGE_DOWNLOADS};
use crate::settings::Settings;
use crate::verify::{
    apply_cookie_snapshot, cookies_from_pairs, execute_read,
    fetch_read_json_bytes as page_json_bytes, read_via_page, run_verification_cancellable,
    verify_hint, verify_terminal_transition, write_failure_message, CookieSnapshot, ReadPurpose,
    VerificationRequest, VerifyKind, VerifyOutcome, MSG_READ_CANCELLED, MSG_VERIFY_INCOMPLETE,
    MSG_VERIFY_TIMEOUT, ON_PAGE_WINDOW, RESEND_TIMEOUT, VERIFY_PAGE_TIMEOUT,
    WRITE_CAPTCHA_PROBE_PATH_QUERY,
};
pub use crate::verify::{CommentDraft, ImageAttachment, InteractionSnapshot, WriteContext};
use crate::write::{
    send_comment_publish, send_write, truncate_chars, validate_follow_reply, PendingWrite,
    WriteFailure, WriteGate, DEFAULT_RETRY_DELAY, MSG_COMMENT_UNCONFIRMED,
};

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
/// 未登录时点击互动（点赞/收藏/关注）的固定提示（引导打开账号菜单）。
pub const MSG_INTERACTION_NEED_LOGIN: &str =
    "请先登录后再操作（可在右上角账号菜单扫码或导入 Cookie）";
/// 未登录发布评论的固定提示。
pub const MSG_COMMENT_PUBLISH_NEED_LOGIN: &str = "请先登录后发表评论";
/// 评论发布进行中的固定提示（同时用于防并发忽略新请求）。
pub const MSG_COMMENT_PUBLISH_BUSY: &str = "正在发布评论…";
/// 评论正文与图片均为空提示。
pub const MSG_COMMENT_PUBLISH_EMPTY: &str = "请输入评论内容或添加图片";
/// 评论发布缺少视频 ID 提示。
pub const MSG_COMMENT_PUBLISH_NO_VIDEO: &str = "缺少视频 ID";
/// 评论发布线程启动失败提示。
const MSG_COMMENT_PUBLISH_SPAWN_FAILED: &str = "评论发布线程启动失败，请稍后重试";
/// 弹幕拉取窗口长度（毫秒；参考 Go 每 32 秒一个窗口）。
pub const DANMAKU_WINDOW_MS: i64 = 32_000;
/// 单视频弹幕缓存上限（超出时保留较晚的条目）。
pub const DANMAKU_CACHE_LIMIT: usize = 2000;
/// 单条弹幕正文最大字符数（按字符计）。
pub const DANMAKU_MAX_CHARS: usize = 100;
/// 未登录发送弹幕的固定提示。
pub const MSG_DANMAKU_NEED_LOGIN: &str = "请先登录后发送弹幕";
/// 弹幕正文为空提示。
pub const MSG_DANMAKU_EMPTY: &str = "请输入弹幕内容";
/// 弹幕正文超长提示。
pub const MSG_DANMAKU_TOO_LONG: &str = "弹幕内容过长（最多 100 字）";
/// 发送弹幕缺少视频 ID 提示。
pub const MSG_DANMAKU_NO_VIDEO: &str = "缺少视频 ID";
/// 当前账号缺少数字用户 ID 提示。
pub const MSG_DANMAKU_NO_UID: &str = "当前账号缺少用户 ID，请重新登录";
/// 获取传图凭证的单次 JS eval 超时。
const UPLOAD_AUTH_TIMEOUT: Duration = Duration::from_secs(15);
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
/// 读取触发的验证窗口已关闭、正在重试读取的中性提示（不宣称验证完成）。
const MSG_VERIFY_PASSED_RETRYING: &str = "验证已通过，正在重试";
/// 读取触发验证的挂起超时（验证窗口 180s + 窗口清理/事件回传余量 30s），
/// 超过后清理 pending_verify，避免读取线程异常导致写入/读取永久被拒。
const READ_VERIFY_EXPIRY: Duration = Duration::from_secs(210);
/// `read_results` 队列上限（超出时丢弃最旧结果；`CoreEvent::ReadData` 仍逐个发出）。
const READ_RESULTS_LIMIT: usize = 64;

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
    /// 点赞 / 取消点赞（当前视频乐观更新后经写闸门提交）。
    ToggleLike,
    /// 收藏 / 取消收藏。
    ToggleCollect,
    /// 关注 / 取消关注。
    ToggleFollow,
    /// 打开评论抽屉（重置评论状态并后台加载第一页与表情）。
    OpenComments,
    /// 关闭评论抽屉。
    CloseComments,
    /// 加载下一页评论。
    LoadMoreComments,
    /// 加载某条评论的楼中楼回复第一页。
    LoadReplies {
        comment_id: String,
    },
    /// 加载某条评论的更多回复。
    LoadMoreReplies {
        comment_id: String,
    },
    /// 评论点赞/取消点赞（乐观更新后经写闸门提交）。
    ToggleCommentLike {
        comment_id: String,
        reply: bool,
    },
    /// 发布评论/回复/带图评论（不自动重试；结果经 `CommentPublished`/`CommentPublishState` 回传）。
    PublishComment {
        draft: CommentDraft,
    },
    /// 请求下载公共图片（头像/评论图/表情），不携带 Cookie。
    FetchImage {
        url: String,
    },
    /// 发送弹幕（`at_ms` 为视频内出现时间毫秒；经写闸门提交，成功并入缓存广播）。
    SendDanmaku {
        text: String,
        at_ms: i64,
    },
    /// 开关弹幕显示：持久化设置、广播 `Settings` 并清理/恢复弹幕拉取。
    SetDanmakuEnabled(bool),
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
    /// 账号已切换/代次过期的读取结果不会交付旧账号数据，而是以“账号已切换，操作已取消”
    /// 错误结束该任务。
    ReadData {
        purpose: ReadPurpose,
        result: Result<Vec<u8>, String>,
    },
    VideoStarted {
        id: String,
        desc: String,
        author: String,
        /// 作者数字 UID（空表示字段缺失，UI 据此禁用关注按钮）。
        author_uid: String,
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
    /// 当前视频互动状态（乐观更新或回滚后均发出，供 UI 刷新按钮与计数）。
    Interaction(InteractionSnapshot),
    /// 评论列表页结果/状态快照（`items` 为累计后的完整当前列表；`reset` 表示首屏重置）。
    Comments {
        video_id: String,
        reset: bool,
        items: Vec<Comment>,
        has_more: bool,
        loading: bool,
        error: Option<String>,
    },
    /// 某条评论的楼中楼回复列表/错误。
    Replies {
        comment_id: String,
        items: Vec<Comment>,
        has_more: bool,
        error: Option<String>,
    },
    /// 表情列表（全局缓存）。
    Emojis {
        items: Vec<Emoji>,
    },
    /// 评论点赞字段更新（乐观更新/成功/回滚均发出）。
    CommentLikeUpdated {
        comment_id: String,
        liked: bool,
        likes: i64,
    },
    /// 评论发布成功（`comment.text` 为空时已用草稿文本兜底）。
    CommentPublished {
        video_id: String,
        comment: PublishedComment,
    },
    /// 评论发布忙碌/提示状态（`busy=true` 时 UI 禁用发送；失败/手动重试时携带中文消息）。
    CommentPublishState {
        busy: bool,
        message: Option<String>,
    },
    /// 公共图片下载结果（`bytes` 为空表示失败/非法 URL，供 UI 显示占位）。
    Image {
        url: String,
        bytes: Vec<u8>,
    },
    /// 当前视频弹幕快照（`items` 为该视频已缓存并按 `at_ms` 升序的完整列表；
    /// 切换视频或关闭弹幕时以空列表通知清理）。
    Danmaku {
        video_id: String,
        items: Vec<Danmaku>,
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

/// 导航方向在无目标时的行为：无论是否到达队首/队尾，只有向前（Next）才拉取下一页；
/// `Prev` 在队首绝不触发 feed fetch。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NextPrevAction {
    Switch,
    FetchFeed,
    Ignore,
}

pub fn next_prev_action(has_target: bool, dir: i32) -> NextPrevAction {
    if has_target {
        NextPrevAction::Switch
    } else if dir > 0 {
        NextPrevAction::FetchFeed
    } else {
        NextPrevAction::Ignore
    }
}

/// 周期进度持久化闸门：仅在实际播放（playing && !ended）、距上次保存达到间隔且
/// 位置发生改变时才写历史库（避免暂停/结束状态每 2s 重复 upsert/广播）。
pub fn progress_should_persist(
    playing: bool,
    ended: bool,
    since_last_save: Duration,
    interval: Duration,
    position_ms: i64,
    last_saved_position_ms: i64,
) -> bool {
    playing && !ended && since_last_save >= interval && position_ms != last_saved_position_ms
}

/// 冷启动/切视频异步打开播放器的代数跟踪：
/// - `start()` 生成新的最新代次（旧代次结果自动过期；打开中收到 Next 再次 start 即取消旧目标）；
/// - `take_if_current(gen)` 仅接受仍为最新的结果并清空 pending；
/// - `cancel()` 使所有在途结果过期（Shutdown/清理/预热晋级）。
#[derive(Debug, Default)]
struct OpenGeneration {
    next: u64,
    pending: Option<u64>,
}

impl OpenGeneration {
    fn start(&mut self) -> u64 {
        self.next = self.next.wrapping_add(1);
        self.pending = Some(self.next);
        self.next
    }

    fn cancel(&mut self) {
        self.pending = None;
    }

    fn take_if_current(&mut self, gen: u64) -> bool {
        if self.pending == Some(gen) {
            self.pending = None;
            true
        } else {
            false
        }
    }
}

/// 异步打开在途时清晰度偏好变化的处理决策。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PendingQualityDecision {
    Keep,
    Restart,
}

/// 在途打开请求已按 `selected_quality` 选档：仅当新偏好选出的档位不同（或无可用档位）
/// 时才取消旧打开并以新清晰度重启同一目标，避免无谓取消在途打开。
fn pending_quality_decision(
    selected_quality: &str,
    new_quality: Option<&str>,
) -> PendingQualityDecision {
    if new_quality == Some(selected_quality) {
        PendingQualityDecision::Keep
    } else {
        PendingQualityDecision::Restart
    }
}

/// 提取在途打开请求的重启目标元数据：清晰度变更重启时沿用目标索引、起播位置、
/// 重试标记与切换计时，仅让 `begin_play` 按新设置重新选档。
fn pending_restart_target(
    pending: &PendingOpen,
) -> (FeedItem, Option<usize>, i64, bool, Option<Instant>) {
    (
        pending.item.clone(),
        pending.idx,
        pending.start_ms,
        pending.retried,
        pending.switch_cmd_at,
    )
}

/// 读取验证窗口关闭/读取完成后是否回填未标记的弹幕窗口：
/// - 窗口关闭（`ok=true`）时不立即回填，避免用户未通过验证时关闭窗口立刻再次弹验证；
/// - 仅当验证后的重试读取成功（`verified && Ok`）才回填未标记窗口（不重置已请求记录）；
/// - 验证未完成/失败仅补拉未标记窗口，不重置记录。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DanmakuBackfill {
    None,
    UnmarkedWindows,
}

pub fn read_verify_danmaku_backfill(ok: bool) -> DanmakuBackfill {
    if ok {
        DanmakuBackfill::None
    } else {
        DanmakuBackfill::UnmarkedWindows
    }
}

pub fn read_done_danmaku_backfill(verified: bool, result_ok: bool) -> DanmakuBackfill {
    if read_done_extends_window(verified, result_ok) {
        DanmakuBackfill::UnmarkedWindows
    } else {
        DanmakuBackfill::None
    }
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

/// 读取任务的通用未登录提示映射为评论区专用提示；其它错误原样保留。
fn normalize_comment_read_error(message: String) -> String {
    if message == MSG_WRITE_NEED_LOGIN {
        MSG_COMMENT_LOGIN_REQUIRED.to_string()
    } else {
        message
    }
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

/// 互动切换类型（点赞 / 收藏 / 关注）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InteractionToggle {
    Like,
    Collect,
    Follow,
}

/// 按 before/desired 计算点赞数（取消点赞不低于 0；状态未变化时计数不变）。
pub fn toggled_like_count(before_liked: bool, before_count: i64, desired: bool) -> i64 {
    match (before_liked, desired) {
        (false, true) => before_count.saturating_add(1),
        (true, false) => before_count.saturating_sub(1).max(0),
        _ => before_count,
    }
}

/// 计算乐观互动状态：返回 `(新快照, desired)`。
///
/// - Like：`liked = !before.liked`，`like_count ± 1`；
/// - Collect：`saved = !before.saved`；
/// - Follow：`desired = follow_status == 0`，乐观 `follow_status = 1|0`（权威值以回复为准）。
pub fn optimistic_interaction(
    before: &InteractionSnapshot,
    toggle: InteractionToggle,
) -> (InteractionSnapshot, bool) {
    let mut next = before.clone();
    let desired = match toggle {
        InteractionToggle::Like => {
            let desired = !before.liked;
            next.liked = desired;
            next.like_count = toggled_like_count(before.liked, before.like_count, desired);
            desired
        }
        InteractionToggle::Collect => {
            let desired = !before.saved;
            next.saved = desired;
            desired
        }
        InteractionToggle::Follow => {
            let desired = before.follow_status == 0;
            next.follow_status = if desired { 1 } else { 0 };
            desired
        }
    };
    (next, desired)
}

/// 切换视频时的互动快照：同一视频（清晰度切换/详情重试）保留当前会话状态，
/// 其它情况按条目解析字段初始化。
pub fn interaction_for_item(
    current: Option<&InteractionSnapshot>,
    item: &FeedItem,
) -> InteractionSnapshot {
    if let Some(snapshot) = current {
        if snapshot.aweme_id == item.id {
            return snapshot.clone();
        }
    }
    InteractionSnapshot {
        aweme_id: item.id.clone(),
        liked: item.liked,
        saved: item.saved,
        follow_status: item.follow_status,
        like_count: item.likes,
    }
}

/// 关注乐观值：期望关注 → 1，期望取消 → 0。
fn optimistic_follow_status(desired: bool) -> i64 {
    if desired {
        1
    } else {
        0
    }
}

/// 把写成功应用到当前互动快照（字段级：仅当 `ctx` 对应同一 `aweme_id` 且当前字段
/// 仍等于该操作产生的乐观期望时才应用，避免并发兄弟操作互相覆盖）。
///
/// - Like：仅当 `liked == desired` 且 `like_count` 仍为乐观计数时应用（保持
///   `liked = desired`、`like_count` 按 `before → desired`）；
/// - Collect：仅当 `saved == desired` 时保持 `saved = desired`；
/// - Follow：校验回复 `follow_status` 与 `desired` 一致后，仅当当前仍为乐观
///   `1|0` 时更新，否则返回中文错误原因（调用方负责回滚乐观状态并提示）。
pub fn apply_interaction_success(
    current: &mut InteractionSnapshot,
    ctx: &WriteContext,
    reply: &WriteReply,
) -> Result<(), String> {
    match ctx {
        WriteContext::Like {
            aweme_id,
            desired,
            before,
        } => {
            if current.aweme_id == *aweme_id {
                let expected = toggled_like_count(before.liked, before.like_count, *desired);
                if current.liked == *desired && current.like_count == expected {
                    current.liked = *desired;
                    current.like_count = expected;
                }
            }
            Ok(())
        }
        WriteContext::Collect {
            aweme_id, desired, ..
        } => {
            if current.aweme_id == *aweme_id && current.saved == *desired {
                current.saved = *desired;
            }
            Ok(())
        }
        WriteContext::Follow {
            aweme_id, desired, ..
        } => {
            let status = validate_follow_reply(reply, *desired)?;
            if current.aweme_id == *aweme_id
                && current.follow_status == optimistic_follow_status(*desired)
            {
                current.follow_status = status;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

/// 互动写失败/验证失败回滚（字段级）：仅当 snapshot 仍对应同一视频且该操作拥有的
/// 字段仍等于乐观期望值时，才回滚到 `before` 的对应字段；其它字段（包括并发的
/// 点赞/收藏/关注结果）不被覆盖。返回是否发生回滚。
///
/// - Like：`liked` 与 `like_count`；
/// - Collect：`saved`；
/// - Follow：`follow_status`。
pub fn rollback_interaction(current: &mut InteractionSnapshot, ctx: &WriteContext) -> bool {
    match ctx {
        WriteContext::Like {
            aweme_id,
            desired,
            before,
        } => {
            if current.aweme_id != *aweme_id {
                return false;
            }
            let expected = toggled_like_count(before.liked, before.like_count, *desired);
            if current.liked != *desired || current.like_count != expected {
                return false;
            }
            current.liked = before.liked;
            current.like_count = before.like_count;
            true
        }
        WriteContext::Collect {
            aweme_id,
            desired,
            before,
            ..
        } => {
            if current.aweme_id != *aweme_id || current.saved != *desired {
                return false;
            }
            current.saved = before.saved;
            true
        }
        WriteContext::Follow {
            aweme_id,
            desired,
            before,
            ..
        } => {
            if current.aweme_id != *aweme_id
                || current.follow_status != optimistic_follow_status(*desired)
            {
                return false;
            }
            current.follow_status = before.follow_status;
            true
        }
        _ => false,
    }
}

/// 读取验证启动守卫（纯逻辑，可离线单测）：返回 Err(固定中文提示)。
fn read_verify_start_guard(
    pending_busy: bool,
    login_busy: bool,
    draining: bool,
    applies: bool,
) -> Result<(), &'static str> {
    if pending_busy {
        return Err(MSG_VERIFY_BUSY);
    }
    if login_busy {
        return Err(MSG_WRITE_LOGIN_BUSY);
    }
    if !applies {
        return Err(MSG_READ_CANCELLED);
    }
    if draining {
        return Err(MSG_PAGE_DRAINING);
    }
    Ok(())
}

/// 弹幕拉取资格（纯逻辑，可离线单测）：已登录、无待完成验证、非登录中、
/// 当前会话不处于 draining。与 `start_read_task` 的前置守卫保持一致，只有可实际
/// 派发时才允许规划并标记窗口，避免不可派发时窗口被永久记为“已请求”。
pub fn danmaku_fetch_eligible(
    has_login: bool,
    verify_pending: bool,
    login_busy: bool,
    draining: bool,
) -> bool {
    has_login && !verify_pending && !login_busy && !draining
}

/// 记录已派发的弹幕窗口：仅当 `start_read_task` 实际受理（`accepted`）时才写入
/// 已请求集合，被拒/未派发时返回 `false` 且不标记，确保之后可重新规划。
pub fn record_danmaku_requested(
    accepted: bool,
    requested: &mut HashSet<i64>,
    from_ms: i64,
) -> bool {
    if !accepted {
        return false;
    }
    requested.insert(from_ms)
}

/// 清除指定视频（当前视频）的已请求窗口记录，返回是否确有记录被清除；
/// 用于登录完成/验证结束后让此前被跳过或失败的窗口可回填。
pub fn reset_danmaku_requested(
    requested: &mut HashMap<String, HashSet<i64>>,
    video_id: &str,
) -> bool {
    if video_id.is_empty() {
        return false;
    }
    requested.remove(video_id).is_some()
}

/// 读取验证后重试成功才延长页内读取窗口（仅 `verified && result.is_ok()`）。
fn read_done_extends_window(verified: bool, result_ok: bool) -> bool {
    verified && result_ok
}

/// 有界写入读取结果队列：超过上限时丢弃最旧条目（`CoreEvent::ReadData` 仍逐个发出）。
fn push_read_result_bounded(
    queue: &mut VecDeque<(ReadPurpose, Result<Vec<u8>, String>)>,
    item: (ReadPurpose, Result<Vec<u8>, String>),
    limit: usize,
) {
    while queue.len() >= limit {
        queue.pop_front();
    }
    queue.push_back(item);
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

/// 校验并归一评论草稿（纯逻辑，可离线单测）：
/// - 视频 ID 非空；正文去除首尾空白；
/// - 正文与图片均为空 → 提示输入内容或添加图片；
/// - 图片存在时要求非空、≤10MB 且魔数/尺寸可探测。
///
/// 登录/验证中/页面关闭中等运行期守卫由 `cmd_publish_comment` 负责。
pub fn validate_comment_draft(draft: &CommentDraft) -> Result<CommentDraft, String> {
    let video_id = draft.video_id.trim().to_string();
    if video_id.is_empty() {
        return Err(MSG_COMMENT_PUBLISH_NO_VIDEO.to_string());
    }
    let text = draft.text.trim().to_string();
    if text.is_empty() && draft.image.is_none() {
        return Err(MSG_COMMENT_PUBLISH_EMPTY.to_string());
    }
    if let Some(img) = &draft.image {
        if img.data.is_empty() {
            return Err(MSG_IMAGE_EMPTY.to_string());
        }
        if img.data.len() > MAX_COMMENT_IMAGE_BYTES {
            return Err(MSG_IMAGE_TOO_LARGE.to_string());
        }
        probe_image(&img.data)?;
    }
    Ok(CommentDraft {
        video_id,
        text,
        reply_id: draft.reply_id.clone(),
        reply_to_reply_id: draft.reply_to_reply_id.clone(),
        mentions: draft.mentions.clone(),
        image: draft.image.clone(),
    })
}

fn comment_publish_parse_error_message(err: &ApiError) -> String {
    match err {
        ApiError::StatusCode { code: 8, .. } => "抖音说没登录，请重新扫码登录".to_string(),
        ApiError::Other(msg) => msg.clone(),
        _ => MSG_COMMENT_UNCONFIRMED.to_string(),
    }
}

/// 解析评论发布成功响应并兜底正文（纯逻辑）：`comment.text` 为空时使用草稿文本。
pub fn published_comment_from_reply(
    reply_text: &str,
    draft_text: &str,
) -> Result<PublishedComment, String> {
    match parse_published_comment(reply_text.as_bytes()) {
        Ok(mut published) => {
            if published.text.is_empty() {
                published.text = draft_text.to_string();
            }
            Ok(published)
        }
        Err(err) => Err(comment_publish_parse_error_message(&err)),
    }
}

/// 评论发布失败中文摘要：Refused 保留服务端业务消息（非空时，限制 200 字），Web 原样透出图片/页面错误；
/// 续接重发的模糊失败（重试耗尽/未确认）与首次发布一致提示先刷新确认，避免手动重试重复发帖。
pub fn publish_failure_message(failure: &WriteFailure) -> String {
    match failure {
        WriteFailure::NeedLogin => "抖音说没登录，请重新扫码登录".to_string(),
        WriteFailure::Refused { text, .. } if !text.trim().is_empty() => {
            truncate_chars(text.trim(), 200)
        }
        WriteFailure::Refused { http, .. } => format!("抖音拒绝了评论（HTTP {http}）"),
        WriteFailure::Web(msg) => msg.clone(),
        // Passport 验证后续接重发只发一次：重试耗尽/未确认都无法判断是否已发出，不得提示“稍后重试”。
        WriteFailure::RetriesExhausted(_) | WriteFailure::Unconfirmed(_) => {
            MSG_COMMENT_UNCONFIRMED.to_string()
        }
        other => write_failure_message(other),
    }
}

/// 发布成功后是否把新评论写进当前评论列表（仅面板打开且当前展示同一视频）。
pub fn should_apply_published_to_comments(
    comments_open: bool,
    comments_video_id: &str,
    published_video_id: &str,
) -> bool {
    comments_open && comments_video_id == published_video_id
}

// ---------------------------------------------------------------------------
// 弹幕纯逻辑（Task 8）
// ---------------------------------------------------------------------------

/// 弹幕窗口起点：向下对齐到 [`DANMAKU_WINDOW_MS`] 边界（负进度按 0）。
pub fn danmaku_window_start(position_ms: i64) -> i64 {
    (position_ms.max(0) / DANMAKU_WINDOW_MS) * DANMAKU_WINDOW_MS
}

/// 计算当前应拉取的弹幕窗口（当前窗口 + 下一窗口）：
/// - 弹幕关闭或视频 ID 为空 → 不拉取；
/// - 已请求过的窗口起点跳过（避免进度推进/失败时重复拉取）；
/// - 已知时长时跳过起点不早于视频末尾的窗口。
///
/// 返回值按窗口起点升序，每项为 `[from_ms, to_ms)`（`to_ms = from_ms + 32000`）。
pub fn danmaku_fetch_plan(
    enabled: bool,
    video_id: &str,
    position_ms: i64,
    duration_ms: i64,
    requested: &HashSet<i64>,
) -> Vec<(i64, i64)> {
    if !enabled || video_id.trim().is_empty() {
        return Vec::new();
    }
    let start = danmaku_window_start(position_ms);
    let mut out = Vec::new();
    for offset in [0, DANMAKU_WINDOW_MS] {
        let from = start + offset;
        if duration_ms > 0 && from >= duration_ms {
            continue;
        }
        if requested.contains(&from) {
            continue;
        }
        out.push((from, from + DANMAKU_WINDOW_MS));
    }
    out
}

/// 合并弹幕窗口结果：按 `(at_ms, text)` 去重追加，按 `at_ms` 稳定升序排序，
/// 超过 `limit` 条时丢弃最早的条目（保留最近 `limit` 条）；空文本跳过。
/// 返回合并后的完整列表。
pub fn merge_danmaku(
    existing: &mut Vec<Danmaku>,
    incoming: Vec<Danmaku>,
    limit: usize,
) -> Vec<Danmaku> {
    for item in incoming {
        if item.text.trim().is_empty() {
            continue;
        }
        if existing
            .iter()
            .any(|d| d.at_ms == item.at_ms && d.text == item.text)
        {
            continue;
        }
        existing.push(item);
    }
    existing.sort_by_key(|d| d.at_ms);
    if limit > 0 && existing.len() > limit {
        let excess = existing.len() - limit;
        existing.drain(..excess);
    }
    existing.clone()
}

/// 校验并归一弹幕正文：trim 后非空且字符数 ≤ [`DANMAKU_MAX_CHARS`]。
pub fn validate_danmaku_text(text: &str) -> Result<String, String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err(MSG_DANMAKU_EMPTY.to_string());
    }
    if trimmed.chars().count() > DANMAKU_MAX_CHARS {
        return Err(MSG_DANMAKU_TOO_LONG.to_string());
    }
    Ok(trimmed.to_string())
}

/// 把弹幕出现时间钳制到 `[0, duration_ms]`（时长未知/非正时仅保证非负）。
pub fn clamp_danmaku_at_ms(at_ms: i64, duration_ms: i64) -> i64 {
    if duration_ms > 0 {
        at_ms.clamp(0, duration_ms)
    } else {
        at_ms.max(0)
    }
}

/// 发送弹幕的前置校验与写请求构造（纯逻辑，可离线单测）：
/// - 未登录 → [`MSG_DANMAKU_NEED_LOGIN`]；
/// - 正文空/超长 → [`MSG_DANMAKU_EMPTY`] / [`MSG_DANMAKU_TOO_LONG`]；
/// - 缺少视频 ID → [`MSG_DANMAKU_NO_VIDEO`]；缺少账号数字 ID → [`MSG_DANMAKU_NO_UID`]；
/// - `at_ms` 钳制到视频时长内；返回 `(WriteContext::Danmaku, WriteRequest)`。
pub fn plan_danmaku_send(
    logged_in: bool,
    video_id: Option<&str>,
    uid: &str,
    text: &str,
    at_ms: i64,
    duration_ms: i64,
) -> Result<(WriteContext, WriteRequest), String> {
    if !logged_in {
        return Err(MSG_DANMAKU_NEED_LOGIN.to_string());
    }
    let text = validate_danmaku_text(text)?;
    let video_id = video_id.map(str::trim).unwrap_or("");
    if video_id.is_empty() {
        return Err(MSG_DANMAKU_NO_VIDEO.to_string());
    }
    let uid = uid.trim();
    if uid.is_empty() {
        return Err(MSG_DANMAKU_NO_UID.to_string());
    }
    let at_ms = clamp_danmaku_at_ms(at_ms, duration_ms);
    let ctx = WriteContext::Danmaku {
        video_id: video_id.to_string(),
        text: text.clone(),
        at_ms,
        uid: uid.to_string(),
    };
    let request = danmaku_send_request(video_id, uid, at_ms, &text);
    Ok((ctx, request))
}

/// 将写成功的弹幕并入该视频缓存并返回合并后的列表（供当前视频广播 `Danmaku`）。
pub fn merge_danmaku_success(
    cache: &mut HashMap<String, Vec<Danmaku>>,
    video_id: &str,
    at_ms: i64,
    text: &str,
    limit: usize,
) -> Vec<Danmaku> {
    let entries = cache.entry(video_id.to_string()).or_default();
    merge_danmaku(
        entries,
        vec![Danmaku {
            at_ms,
            text: text.to_string(),
        }],
        limit,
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
        author_uid: item.author_uid.clone(),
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
    /// 后台线程只读取页面 Cookie 并把快照回传 core；所有存储写入都在 core 线程校验后执行。
    CookieSnapshot {
        session: String,
        generation: u64,
        pairs: Vec<(String, String)>,
    },
    /// 后台关闭线程已把旧宿主彻底关闭（清除 draining 标记）。
    PageClosed { session: String, token: u64 },
    /// 读取任务需要打开可见验证窗口（无 PendingWrite；core 回 ack 确认未被占用/过期）。
    ReadVerifyStart {
        session: String,
        generation: u64,
        token: u64,
        scene: String,
        cancel: Arc<AtomicBool>,
        ack: Sender<Result<(), String>>,
    },
    /// 读取线程等待 ack 超时：清理可能已安装但无人消费的 pending_verify（按 token 匹配）。
    ReadVerifyAbort {
        session: String,
        generation: u64,
        token: u64,
    },
    /// 读取任务的可见验证窗口已关闭（ok 表示窗口被用户关闭且未被取消；message 为失败提示）。
    ReadVerifyFinished {
        session: String,
        generation: u64,
        token: u64,
        ok: bool,
        message: Option<String>,
    },
    /// 后台读取任务完成（携带 session/generation/是否完成验证；core 校验后再交付）。
    ReadDone {
        session: String,
        generation: u64,
        purpose: ReadPurpose,
        result: Result<Vec<u8>, String>,
        verified: bool,
    },
    /// 后台线程已完成（或失败）冷打开播放器：core 按代数丢弃过期结果，成功则接管 Player。
    PlayerOpened {
        gen: u64,
        result: Result<Player, String>,
    },
    /// 后台公共图片下载完成（bytes 为空表示失败）。
    ImageDone { url: String, bytes: Vec<u8> },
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
        token: u64,
        cancel: Arc<AtomicBool>,
        /// 挂起过期时间：超时后由 core 清理，避免异常读取线程永久占用验证槽。
        expires_at: Instant,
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

    /// 是否匹配指定的读取验证（session/generation/token 全部一致）。
    fn matches_read(&self, session: &str, generation: u64, token: u64) -> bool {
        matches!(
            self,
            PendingVerification::Read {
                session: s,
                generation: g,
                token: t,
                ..
            } if s == session && *g == generation && *t == token
        )
    }

    /// 读取验证挂起是否已过期（非读取验证返回 false）。
    fn read_expired(&self, now: Instant) -> bool {
        matches!(
            self,
            PendingVerification::Read { expires_at, .. } if now >= *expires_at
        )
    }
}

/// 每会话签名页宿主的生命周期状态（与后台读写线程共享）。
///
/// - `pages`：已创建可复用的宿主；
/// - `draining`：关闭/生命周期切换中（值为尚未完成的关闭 token 集合）。即使没有缓存页面，
///   `close_page` 也会进入 draining，防止其返回后后台线程又为同一 `user_data_dir` 创建
///   新宿主，与登录/切换后的 WebView2 环境冲突；
/// - `opening`：正在创建宿主的后台线程计数。draining 会保持到在途创建结束；创建者在
///   创建后必须复核 draining（脚本在此窗口内可能进入关闭/登录保留），若已进入则自行
///   在后台线程关闭新宿主后再结束 opening；
/// - `reserved`：登录等显式保留（期间拒绝创建页面，但不阻塞登录线程自身的
///   `wait_for_drain`）。
#[derive(Default)]
struct PageRegistry {
    pages: HashMap<String, Arc<WritePageHost>>,
    draining: HashMap<String, HashSet<u64>>,
    opening: HashMap<String, usize>,
    reserved: HashMap<String, usize>,
}

impl PageRegistry {
    fn new() -> Self {
        Self::default()
    }

    /// 会话是否处于 draining（关闭任务未完成，或在途创建尚未退出）。
    fn is_draining(&self, session: &str) -> bool {
        self.draining.contains_key(session)
    }

    /// 是否禁止为该会话创建新宿主（draining 或登录保留）。
    fn creation_blocked(&self, session: &str) -> bool {
        self.draining.contains_key(session) || self.reserved.get(session).copied().unwrap_or(0) > 0
    }

    fn opening_count(&self, session: &str) -> usize {
        self.opening.get(session).copied().unwrap_or(0)
    }

    /// 生命周期关闭：无论是否缓存有页面都标记 draining，并移除缓存页面。
    fn begin_close(&mut self, session: &str, token: u64) -> Option<Arc<WritePageHost>> {
        self.draining
            .entry(session.to_string())
            .or_default()
            .insert(token);
        self.pages.remove(session)
    }

    /// 该关闭 token 是否已可安全清理 `user_data_dir`：没有其它关闭 token 且没有在途创建。
    fn cleanup_ready(&mut self, session: &str, token: u64) -> bool {
        match self.draining.get(session) {
            None => true,
            Some(tokens) => {
                tokens.len() == 1 && tokens.contains(&token) && self.opening_count(session) == 0
            }
        }
    }

    /// 标记某个关闭 token 已完成；仅当无其它关闭 token 且无在途创建时结束 draining。
    fn finish_close(&mut self, session: &str, token: u64) -> bool {
        let Some(tokens) = self.draining.get_mut(session) else {
            return false;
        };
        tokens.remove(&token);
        let empty = tokens.is_empty();
        if empty && self.opening_count(session) == 0 {
            self.draining.remove(session);
            true
        } else {
            false
        }
    }

    /// 登记一个在途创建（调用方须确认 `!creation_blocked` 且无其它在途创建）。
    fn begin_opening(&mut self, session: &str) {
        *self.opening.entry(session.to_string()).or_insert(0) += 1;
    }

    /// 结束一个在途创建；返回 draining 是否因此清空。
    fn finish_opening(&mut self, session: &str) -> bool {
        if let Some(count) = self.opening.get_mut(session) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                self.opening.remove(session);
            }
        }
        let drained = self.opening_count(session) == 0
            && self
                .draining
                .get(session)
                .is_some_and(|tokens| tokens.is_empty());
        if drained {
            self.draining.remove(session);
        }
        drained
    }

    /// 登录保留：期间拒绝创建页面（但不阻止登录线程等待旧宿主 draining 结束）。
    fn reserve(&mut self, session: &str) {
        *self.reserved.entry(session.to_string()).or_insert(0) += 1;
    }

    fn release(&mut self, session: &str) {
        if let Some(count) = self.reserved.get_mut(session) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                self.reserved.remove(session);
            }
        }
    }
}

/// 单调递增的 draining token（核心与后台线程共用，避免过期完成事件误清除新标记）。
static DRAIN_TOKEN_SEQ: AtomicU64 = AtomicU64::new(1);

fn next_drain_token() -> u64 {
    DRAIN_TOKEN_SEQ.fetch_add(1, Ordering::Relaxed)
}

/// 单调递增的读取验证 token（用于 ack/abort/finished 精确匹配）。
static READ_VERIFY_TOKEN_SEQ: AtomicU64 = AtomicU64::new(1);

fn next_read_verify_token() -> u64 {
    READ_VERIFY_TOKEN_SEQ.fetch_add(1, Ordering::Relaxed)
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

/// 共享签名页缓存辅助：取已有宿主或启动新宿主（返回 `(page, created)`）。
///
/// 生命周期安全：
/// - 创建登记/复核均在 registry 锁内进行，`close_page`/登录保留不会被遗漏；
/// - 创建宿主在锁外进行；若期间会话进入 draining/登录保留，创建者在当前后台线程
///   先关闭新宿主，再清除在途创建标记（保证登录的 `wait_for_drain` 不会提前放行）；
/// - 初始 Cookie 推送使用调用方传入的克隆 Cookie（后台线程只读页面，不读写账号存储）。
fn ensure_page_shared(
    registry: &Arc<Mutex<PageRegistry>>,
    store: &AccountStore,
    session: &str,
    cookie_pairs: &[(String, String)],
) -> Result<(Arc<WritePageHost>, bool), String> {
    let deadline = Instant::now() + DRAIN_WAIT_TIMEOUT;
    loop {
        let start_create = {
            let mut reg = registry.lock().unwrap_or_else(|e| e.into_inner());
            if reg.creation_blocked(session) {
                return Err(MSG_PAGE_DRAINING.to_string());
            }
            if let Some(page) = reg.pages.get(session) {
                return Ok((page.clone(), false));
            }
            if reg.opening_count(session) > 0 {
                false
            } else {
                reg.begin_opening(session);
                true
            }
        };
        if !start_create {
            if Instant::now() >= deadline {
                return Err(MSG_PAGE_DRAINING.to_string());
            }
            thread::sleep(Duration::from_millis(10));
            continue;
        }
        let created = (|| -> Result<Arc<WritePageHost>, String> {
            let dir = store.webview_dir(session)?;
            WritePageHost::start(dir).map_err(|e| format!("启动抖音网页失败：{e}"))
        })();
        let new_page = match created {
            Ok(page) => page,
            Err(e) => {
                let mut reg = registry.lock().unwrap_or_else(|e| e.into_inner());
                reg.finish_opening(session);
                return Err(e);
            }
        };
        enum Finalize {
            Installed,
            Aborted,
            Existing(Arc<WritePageHost>),
        }
        let fin = {
            let mut reg = registry.lock().unwrap_or_else(|e| e.into_inner());
            if reg.creation_blocked(session) {
                Finalize::Aborted
            } else if let Some(page) = reg.pages.get(session) {
                Finalize::Existing(page.clone())
            } else {
                reg.pages.insert(session.to_string(), new_page.clone());
                Finalize::Installed
            }
        };
        match fin {
            Finalize::Aborted => {
                // 已在后台线程：先关闭新宿主，再清在途标记（可能同时清除 draining）。
                new_page.close_and_join();
                let mut reg = registry.lock().unwrap_or_else(|e| e.into_inner());
                reg.finish_opening(session);
                return Err(MSG_PAGE_DRAINING.to_string());
            }
            Finalize::Existing(page) => {
                new_page.close_and_join();
                let mut reg = registry.lock().unwrap_or_else(|e| e.into_inner());
                reg.finish_opening(session);
                if reg.creation_blocked(session) {
                    return Err(MSG_PAGE_DRAINING.to_string());
                }
                return Ok((page, false));
            }
            Finalize::Installed => {
                if !cookie_pairs.is_empty() && new_page.write_cookies(cookie_pairs).is_err() {
                    eprintln!("cookie sync to page failed");
                }
                // Cookie 推送可能耗时；期间 core 可能已关闭/保留该会话，必须复核。
                let (blocked, removed_from_cache) = {
                    let mut reg = registry.lock().unwrap_or_else(|e| e.into_inner());
                    let blocked = reg.is_draining(session) || reg.creation_blocked(session);
                    if blocked {
                        let still = reg
                            .pages
                            .get(session)
                            .is_some_and(|p| Arc::ptr_eq(p, &new_page));
                        if still {
                            reg.pages.remove(session);
                        }
                        (true, still)
                    } else {
                        (false, false)
                    }
                };
                if blocked {
                    if removed_from_cache {
                        new_page.close_and_join();
                    }
                    let mut reg = registry.lock().unwrap_or_else(|e| e.into_inner());
                    reg.finish_opening(session);
                    return Err(MSG_PAGE_DRAINING.to_string());
                }
                let mut reg = registry.lock().unwrap_or_else(|e| e.into_inner());
                // 释放锁到重新获取之间 close_page 可能已移除页面并开始关闭。
                if reg.is_draining(session) || reg.creation_blocked(session) {
                    reg.finish_opening(session);
                    return Err(MSG_PAGE_DRAINING.to_string());
                }
                reg.finish_opening(session);
                return Ok((new_page, true));
            }
        }
    }
}

/// 后台任务发现“刚创建的页面”所属会话已过期/切换时：移出缓存并在当前后台线程关闭。
///
/// 关闭期间临时标记 draining，避免另一后台线程并发创建同一 `user_data_dir` 的新宿主。
fn discard_created_page(
    registry: &Arc<Mutex<PageRegistry>>,
    session: &str,
    page: Arc<WritePageHost>,
) {
    let token = next_drain_token();
    let removed = {
        let mut reg = registry.lock().unwrap_or_else(|e| e.into_inner());
        let matches = reg
            .pages
            .get(session)
            .is_some_and(|p| Arc::ptr_eq(p, &page));
        // registry 与当前线程各持一个 Arc；若已有其它任务拿到同一页面（例如切换回该
        // 会话后新任务复用），不再关闭它，避免关闭正在使用的页面。
        if matches && Arc::strong_count(&page) <= 2 {
            let _ = reg.begin_close(session, token);
            true
        } else {
            false
        }
    };
    if removed {
        page.close_and_join();
        let mut reg = registry.lock().unwrap_or_else(|e| e.into_inner());
        reg.finish_close(session, token);
    }
}

/// 传图凭证页面 eval 返回（`{http, text}`）。
#[derive(serde::Deserialize)]
struct UploadAuthReply {
    http: u16,
    #[serde(default)]
    text: String,
}

/// 构造 ImageX 直传 HTTP client：独立、无 Cookie（reqwest 未启用 cookie store）、60s 超时，
/// 不复用带账号 Cookie 的客户端。
fn build_imagex_client() -> Result<reqwest::blocking::Client, String> {
    reqwest::blocking::Client::builder()
        .connect_timeout(Duration::from_secs(8))
        .timeout(Duration::from_secs(60))
        .use_rustls_tls()
        .build()
        .map_err(|e| format!("图片上传客户端初始化失败：{}", e.without_url()))
}

/// 评论发布后台执行（在后台线程调用，不阻塞 core）：
/// 1. 带图时：在写闸门下于签名页获取上传凭证（不缓存/不日志）→ 释放闸门 → 无 Cookie 的
///    ImageX apply/upload/commit 三步直传（不跨 ImageX HTTP 持闸门）；
/// 2. 构造发布表单 body → [`send_comment_publish`]（单次 eval，不自动重试）。
#[allow(clippy::result_large_err)]
fn run_comment_publish(
    page: &dyn WebPage,
    gate: &WriteGate,
    draft: &CommentDraft,
    user_id: &str,
) -> Result<WriteReply, WriteFailure> {
    let mut image: Option<CommentImage> = None;
    if let Some(att) = &draft.image {
        let meta = probe_image(&att.data).map_err(WriteFailure::Web)?;
        let raw = {
            let _guard = gate.lock(WritePriority::Interactive);
            page.eval_js(COMMENT_UPLOAD_AUTH_JS, UPLOAD_AUTH_TIMEOUT)
        }
        .map_err(|e| WriteFailure::Web(format!("获取传图凭证失败：{e}")))?;
        let reply: UploadAuthReply = serde_json::from_str(&raw)
            .map_err(|_| WriteFailure::Web("传图凭证回复解析失败".to_string()))?;
        if reply.http != 200 {
            return Err(WriteFailure::Web(format!(
                "获取传图凭证失败（HTTP {}）",
                reply.http
            )));
        }
        let auth = parse_upload_auth(reply.text.as_bytes()).map_err(|msg| {
            if msg == MSG_UPLOAD_AUTH_NEED_LOGIN {
                WriteFailure::NeedLogin
            } else {
                WriteFailure::Web(msg)
            }
        })?;
        let client = build_imagex_client().map_err(WriteFailure::Web)?;
        let file_name = if att.file_name.trim().is_empty() {
            "comment.jpg"
        } else {
            att.file_name.as_str()
        };
        // 临时凭证只用于本次直传，不缓存、不打印（`UploadAuth` 的 Debug 已脱敏）。
        let uploaded = upload_comment_image(
            IMAGEX_GATEWAY_DEFAULT,
            &client,
            &auth,
            &att.data,
            file_name,
            user_id,
            meta,
        )
        .map_err(WriteFailure::Web)?;
        image = Some(uploaded);
    }
    let body = build_comment_publish_body(
        &draft.video_id,
        &draft.text,
        draft.reply_id.as_deref(),
        draft.reply_to_reply_id.as_deref(),
        &draft.mentions,
        image.as_ref(),
        draft.image.as_ref().is_some_and(|i| i.pasted),
    );
    send_comment_publish(page, gate, &body)
}

/// 后台页面关闭任务：关闭旧宿主（可能等待验证窗口结束/超时）并清除 draining。
///
/// 使用 RAII 守卫：即使关闭过程 panic，也会按 token 清除 draining 并通知 core。
fn run_page_close(
    page: Option<Arc<WritePageHost>>,
    remove_dir: Option<PathBuf>,
    registry: Arc<Mutex<PageRegistry>>,
    session: String,
    token: u64,
    tx: Sender<InternalEvent>,
) {
    struct FinishGuard {
        registry: Arc<Mutex<PageRegistry>>,
        session: String,
        token: u64,
        tx: Sender<InternalEvent>,
    }
    impl Drop for FinishGuard {
        fn drop(&mut self) {
            {
                let mut reg = self.registry.lock().unwrap_or_else(|e| e.into_inner());
                let _ = reg.finish_close(&self.session, self.token);
            }
            let _ = self.tx.send(InternalEvent::PageClosed {
                session: self.session.clone(),
                token: self.token,
            });
        }
    }
    let _guard = FinishGuard {
        registry: registry.clone(),
        session: session.clone(),
        token,
        tx,
    };
    if let Some(page) = page {
        page.close_and_join();
        drop(page);
    }
    if let Some(dir) = remove_dir {
        // 等待其它关闭 token / 在途创建全部排空后再删除 WebView2 目录，避免删除仍被
        // 占用的 profile 文件导致残留或误删正在创建的宿主；超时则放弃删除避免破坏运行中宿主。
        if wait_cleanup_ready(&registry, &session, token, DRAIN_WAIT_TIMEOUT) {
            let _ = std::fs::remove_dir_all(&dir);
        } else {
            eprintln!("webview dir cleanup skipped: session still draining");
        }
    }
}

/// 等待指定关闭 token 成为唯一未完成的清理（其它关闭/在途创建均已结束）。
fn wait_cleanup_ready(
    registry: &Arc<Mutex<PageRegistry>>,
    session: &str,
    token: u64,
    timeout: Duration,
) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        let ready = {
            let mut reg = registry.lock().unwrap_or_else(|e| e.into_inner());
            reg.cleanup_ready(session, token)
        };
        if ready {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(10));
    }
}

/// 后台读取任务懒获取签名页（仅在实际需要 page_get/可见验证时创建）。
struct ReadPageCache {
    registry: Arc<Mutex<PageRegistry>>,
    store: AccountStore,
    session: String,
    /// 本次任务开始时克隆的存储 Cookie（后台线程不读取账号存储）。
    cookies: Vec<(String, String)>,
    page: RefCell<Option<Arc<WritePageHost>>>,
}

impl ReadPageCache {
    fn new(
        registry: Arc<Mutex<PageRegistry>>,
        store: AccountStore,
        session: String,
        cookies: Vec<(String, String)>,
    ) -> Self {
        Self {
            registry,
            store,
            session,
            cookies,
            page: RefCell::new(None),
        }
    }

    /// 获取（或创建）页面；返回 `(page, created)`，`created=true` 时过期任务需负责清理。
    fn get(&self) -> Result<(Arc<WritePageHost>, bool), String> {
        if let Some(page) = self.page.borrow().clone() {
            return Ok((page, false));
        }
        let (page, created) =
            ensure_page_shared(&self.registry, &self.store, &self.session, &self.cookies)?;
        *self.page.borrow_mut() = Some(page.clone());
        Ok((page, created))
    }

    fn clear(&self) {
        *self.page.borrow_mut() = None;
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
            reg.is_draining(session)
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
    /// 上次成功持久化的播放位置（位置未变化时不重复写库）。
    last_saved_position_ms: i64,
    started_at: Instant,
    selected_quality: String,
    meta: Option<PlayerMeta>,
    video_started_sent: bool,
    duration_ms: i64,
    resumed_from_ms: i64,
}

/// 冷启动/切视频的在途播放器打开请求（结果经 [`InternalEvent::PlayerOpened`] 回 core）。
struct PendingOpen {
    gen: u64,
    item: FeedItem,
    idx: Option<usize>,
    start_ms: i64,
    retried: bool,
    switch_cmd_at: Option<Instant>,
    selected_quality: String,
}

/// 当前视频的互动写请求元数据（不进入 `InteractionSnapshot`）。
#[derive(Debug, Clone, PartialEq, Eq)]
struct InteractionMeta {
    aweme_type: i64,
    author_uid: String,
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
    /// 非预热冷打开播放器的代数跟踪与在途请求（异步打开，不阻塞 core 线程）。
    open_gen: OpenGeneration,
    pending_open: Option<PendingOpen>,
    /// 退出标志：Shutdown 后后台打开线程自行丢弃迟到结果，避免阻塞 core 退出。
    shutdown_flag: Arc<AtomicBool>,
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
    /// 每账号签名页宿主缓存与生命周期状态（与后台读写线程共享）。
    page_registry: Arc<Mutex<PageRegistry>>,
    /// 登录期间被保留（禁止创建页面）的会话（用于登录结束/失败时释放保留）。
    login_reserved_session: Option<String>,
    /// 当前进行中的验证（一次只允许一个；写验证或读取验证）。
    pending_verify: Option<PendingVerification>,
    /// Captcha 验证通过后的页内读取窗口截止时间。
    on_page_until: Option<Instant>,
    /// 账号代次共享镜像（供后台读取/同步线程判断账号是否已切换）。
    generation_shared: Arc<AtomicU64>,
    /// 已完成的后台读取结果队列（供 Task 6 消费）。
    read_results: VecDeque<(ReadPurpose, Result<Vec<u8>, String>)>,
    /// 当前视频互动元数据（aweme_type/author_uid），用于构造点赞/收藏/关注写请求。
    interaction_meta: Option<InteractionMeta>,
    /// 当前视频互动状态快照（当前会话权威值；乐观更新/回滚均广播 `Interaction`）。
    interaction: Option<InteractionSnapshot>,
    /// 评论抽屉开关状态。
    comments_open: bool,
    /// 当前视频评论区状态（评论/回复/表情/评论赞 pending）。
    comments: CommentState,
    /// 评论发布是否进行中（含图片上传与验证等待；防并发重复发布）。
    comments_publish_busy: bool,
    /// 公共图片内存缓存（头像/评论图/表情）。
    image_cache: ImageCache,
    /// 正在下载/排队中的图片 URL 集合（同一 URL 并发去重）。
    image_inflight: HashSet<String>,
    /// 超出并发上限、等待下载槽位的图片 URL（FIFO）。
    image_queue: VecDeque<String>,
    /// 当前运行的图片下载线程数（<= MAX_CONCURRENT_IMAGE_DOWNLOADS）。
    image_active: usize,
    /// 弹幕当前所属视频 ID（切换视频时清理缓存并广播空快照）。
    danmaku_video_id: String,
    /// 按视频缓存的弹幕（按窗口去重追加，单视频限制 `DANMAKU_CACHE_LIMIT` 条）。
    danmaku_cache: HashMap<String, Vec<Danmaku>>,
    /// 每视频已请求过的弹幕窗口起点（避免进度推进/失败时重复拉取）。
    danmaku_requested: HashMap<String, HashSet<i64>>,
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
            open_gen: OpenGeneration::default(),
            pending_open: None,
            shutdown_flag: Arc::new(AtomicBool::new(false)),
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
            login_reserved_session: None,
            pending_verify: None,
            on_page_until: None,
            generation_shared: Arc::new(AtomicU64::new(0)),
            read_results: VecDeque::new(),
            interaction_meta: None,
            interaction: None,
            comments_open: false,
            comments: CommentState::default(),
            comments_publish_busy: false,
            image_cache: ImageCache::new(),
            image_inflight: HashSet::new(),
            image_queue: VecDeque::new(),
            image_active: 0,
            danmaku_video_id: String::new(),
            danmaku_cache: HashMap::new(),
            danmaku_requested: HashMap::new(),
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

    /// 广播当前互动快照（乐观更新、写成功、回滚、切换视频均调用）。
    fn emit_interaction(&self) {
        if let Some(snapshot) = self.interaction.clone() {
            let _ = self.evt_tx.send(CoreEvent::Interaction(snapshot));
        }
    }

    /// 当前视频元数据建立时初始化互动快照并广播；同一视频（清晰度切换/详情重试）
    /// 保留当前会话互动状态，不被解析时的旧值覆盖。
    fn begin_interaction(&mut self, item: &FeedItem) {
        self.interaction_meta = Some(InteractionMeta {
            aweme_type: item.aweme_type,
            author_uid: item.author_uid.clone(),
        });
        self.interaction = Some(interaction_for_item(self.interaction.as_ref(), item));
        self.emit_interaction();
        // 评论状态随视频切换重置；面板打开时自动加载新视频的评论第一页。
        if self.comments.video_id != item.id {
            if self.comments_open {
                self.open_comments_for(&item.id.clone());
            } else {
                self.reset_comments_for_video(&item.id);
            }
        }
        // 弹幕随视频切换清理缓存并广播空快照（新视频在 VideoStarted 后重新拉取）。
        if self.danmaku_video_id != item.id {
            self.danmaku_video_id = item.id.clone();
            self.clear_danmaku(&item.id);
        }
    }

    /// 当前是否存在有效登录账号。
    fn has_login(&self) -> bool {
        !self.accounts.current.is_empty()
            && self.accounts.index_of(&self.accounts.current).is_some()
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

    /// 评论发布状态收尾：关闭 busy 并广播 `CommentPublishState`。
    fn finish_publish_state(&mut self, message: Option<String>) {
        self.comments_publish_busy = false;
        let _ = self.evt_tx.send(CoreEvent::CommentPublishState {
            busy: false,
            message,
        });
    }

    /// 发布前置校验/启动失败：关闭 busy、广播状态与 `Error`。
    fn fail_publish_immediate(&mut self, message: String) {
        self.finish_publish_state(Some(message.clone()));
        let _ = self.evt_tx.send(CoreEvent::Error(message));
    }

    fn cached_page(&self, session: &str) -> Option<Arc<WritePageHost>> {
        let reg = self.page_registry.lock().unwrap_or_else(|e| e.into_inner());
        reg.pages.get(session).cloned()
    }

    fn session_draining(&self, session: &str) -> bool {
        let reg = self.page_registry.lock().unwrap_or_else(|e| e.into_inner());
        reg.is_draining(session)
    }

    /// 登录保留会话：期间后台线程的 `ensure_page_shared` 拒绝为该会话创建页面。
    fn reserve_login_session(&mut self, session: &str) {
        {
            let mut reg = self.page_registry.lock().unwrap_or_else(|e| e.into_inner());
            reg.reserve(session);
        }
        self.login_reserved_session = Some(session.to_string());
    }

    fn release_login_reservation(&mut self, session: &str) {
        {
            let mut reg = self.page_registry.lock().unwrap_or_else(|e| e.into_inner());
            reg.release(session);
        }
        if self.login_reserved_session.as_deref() == Some(session) {
            self.login_reserved_session = None;
        }
    }

    fn release_current_login_reservation(&mut self) {
        if let Some(session) = self.login_reserved_session.take() {
            let mut reg = self.page_registry.lock().unwrap_or_else(|e| e.into_inner());
            reg.release(&session);
        }
    }

    /// 在 core 线程读取存储 Cookie（克隆为 name/value 对），供后台线程推入页面/新建页面使用。
    fn stored_cookie_pairs(&self, session: &str) -> Vec<(String, String)> {
        self.account_store
            .load_cookies(session)
            .map(|list| {
                list.into_iter()
                    .map(|c| (c.name, c.value))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default()
    }

    /// 后台线程把克隆后的存储 Cookie 推入指定会话已有页面（best-effort，不读写账号存储）。
    fn push_cookies_to_page_async(&self, page: Arc<WritePageHost>, pairs: Vec<(String, String)>) {
        if pairs.is_empty() {
            return;
        }
        let spawned = thread::Builder::new()
            .name("mydouyin-cookie-push".to_string())
            .spawn(move || {
                if page.write_cookies(&pairs).is_err() {
                    eprintln!("cookie sync to page failed");
                }
            });
        if spawned.is_err() {
            eprintln!("cookie push thread failed");
        }
    }

    /// 若会话已有缓存的签名页，后台把存储 Cookie 推入页面（登录/导入/切换后调用）。
    fn sync_stored_cookies_to_page(&self, session: &str) {
        if let Some(page) = self.cached_page(session) {
            let pairs = self.stored_cookie_pairs(session);
            self.push_cookies_to_page_async(page, pairs);
        }
    }

    /// 关闭并移除指定会话的签名页宿主（后台线程执行真正 close/等待退出）。
    ///
    /// 即使当前没有缓存页面也会为该会话进入 draining：防止关闭返回后，之前已提交但尚未
    /// 开始创建页面的后台写/读线程又为同一 `user_data_dir` 创建第二个 WebView2 环境。
    fn close_page(&mut self, session: &str) {
        self.close_page_impl(session, None);
    }

    /// 关闭并排空会话页面宿主，然后在同一后台关闭线程中删除其 WebView2 数据目录
    /// （账号删除/退出/去重替换时使用；必须先 close_and_join 再删目录）。
    fn close_page_and_remove(&mut self, session: &str) {
        let dir = self.account_store.webview_dir(session).ok();
        self.close_page_impl(session, dir);
    }

    fn close_page_impl(&mut self, session: &str, remove_dir: Option<PathBuf>) {
        let token = next_drain_token();
        let page = {
            let mut reg = self.page_registry.lock().unwrap_or_else(|e| e.into_inner());
            reg.begin_close(session, token)
        };
        let tx = self.task_tx.clone();
        let registry = self.page_registry.clone();
        let session_owned = session.to_string();
        let page_for_spawn = page.clone();
        let spawned = thread::Builder::new()
            .name("mydouyin-page-close".to_string())
            .spawn(move || {
                // 可能等待可见验证窗口结束/超时（最长 180s），因此必须在后台线程执行。
                run_page_close(
                    page_for_spawn,
                    remove_dir,
                    registry,
                    session_owned,
                    token,
                    tx,
                );
            });
        if spawned.is_err() {
            // 极端资源不足：无法创建后台关闭线程。发送 Close 后泄漏宿主 Arc，避免在 core
            // 线程 Join/等待阻塞；STA 线程收到 Close 后自行销毁 WebView2 并退出。
            // 仍在途的创建者会看到 draining 并自行关闭新宿主。目录清理失败不阻塞核心。
            if let Some(page) = page {
                page.request_close_no_wait();
                std::mem::forget(page);
            }
            self.handle_page_closed(session, token);
        }
    }

    fn handle_page_closed(&mut self, session: &str, token: u64) {
        let mut reg = self.page_registry.lock().unwrap_or_else(|e| e.into_inner());
        let _ = reg.finish_close(session, token);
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
            PendingVerification::Write { ctx, .. } => {
                let publish = matches!(ctx, WriteContext::PublishComment { .. });
                self.rollback_write_context(&ctx);
                if publish {
                    self.finish_publish_state(Some("验证已取消".to_string()));
                }
            }
            PendingVerification::Read { .. } => {}
        }
        let _ = self.evt_tx.send(CoreEvent::VerifyState {
            active: false,
            message: Some("验证已取消".to_string()),
        });
    }

    /// 页面 → 账号存储 Cookie 同步（后台线程只读取 `page.cookies()` 并把快照发回 core；
    /// 所有存储写入在 core 线程校验代次/账号存在后执行，避免 TOCTOU 覆盖镜像或复活已删账号）。
    fn sync_session_cookies_async(&mut self, session: &str) {
        let Some(page) = self.cached_page(session) else {
            return;
        };
        let session_owned = session.to_string();
        let generation = self.account_generation;
        let tx = self.task_tx.clone();
        let spawned = thread::Builder::new()
            .name("mydouyin-cookie-read".to_string())
            .spawn(move || {
                if let Ok(pairs) = page.cookies() {
                    let _ = tx.send(InternalEvent::CookieSnapshot {
                        session: session_owned,
                        generation,
                        pairs,
                    });
                }
            });
        if spawned.is_err() {
            eprintln!("cookie sync thread failed");
        }
    }

    fn handle_cookie_snapshot(
        &mut self,
        session: &str,
        generation: u64,
        pairs: Vec<(String, String)>,
    ) {
        let snapshot = CookieSnapshot {
            session: session.to_string(),
            generation,
            pairs,
        };
        match apply_cookie_snapshot(
            &snapshot,
            &self.account_store,
            &self.accounts,
            self.account_generation,
        ) {
            Ok(true) if session == self.accounts.current => self.refresh_cookie_snapshot(),
            Ok(_) => {}
            Err(_) => eprintln!("cookie snapshot apply failed"),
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
        push_read_result_bounded(
            &mut self.read_results,
            (purpose.clone(), result.clone()),
            READ_RESULTS_LIMIT,
        );
        let _ = self.evt_tx.send(CoreEvent::ReadData {
            purpose: purpose.clone(),
            result: result.clone(),
        });
        self.handle_comment_read(purpose, result);
    }

    /// 后台页面读取任务（Task 6 评论/回复/表情/弹幕读取入口）。
    ///
    /// 全流程在后台线程执行，不阻塞 core 循环：
    /// - 未处于页内读取窗口时先走直接 HTTP（当前账号 Cookie 快照）；
    /// - 页内读取窗口内或触发可见验证后经签名页 `page_get` 读取；
    /// - 直接 HTTP 返回 `Verify/Empty/NotJson/Status 403` 或页内读取返回 `Verify` 时，
    ///   发出 `VerifyRequired{Captcha}` 并后台打开可见验证窗口，用户关闭窗口后重试读取
    ///   一次；只有重试成功（`ReadDone{verified:true}` 且成功）才在 core 线程延长 180s
    ///   页内读取窗口；
    /// - 后台线程只读取页面 Cookie 并发送 `CookieSnapshot` 快照，不写账号存储；
    /// - 结果经 `InternalEvent::ReadDone` 回到 core：校验 session/generation 后才写入
    ///   `read_results` 队列并发出 `CoreEvent::ReadData { purpose, result }`（过期结果以
    ///   取消错误结束，不交付旧账号数据）。
    ///
    /// 返回值：是否实际派发了后台读取任务（被前置守卫拒绝或线程启动失败时为 `false`，
    /// 此时结果已按 `purpose` 以错误收尾；弹幕拉取据此只在实际派发时标记已请求窗口）。
    #[allow(dead_code)]
    pub fn start_read_task(&mut self, path: String, query: String, purpose: ReadPurpose) -> bool {
        let session = self.accounts.current.clone();
        if session.is_empty() || self.accounts.index_of(&session).is_none() {
            self.push_read_result(purpose, Err(MSG_WRITE_NEED_LOGIN.to_string()));
            return false;
        }
        if self.pending_verify.is_some() {
            self.push_read_result(purpose, Err(MSG_VERIFY_BUSY.to_string()));
            return false;
        }
        if self.login_busy {
            self.push_read_result(purpose, Err(MSG_WRITE_LOGIN_BUSY.to_string()));
            return false;
        }
        if self.session_draining(&session) {
            self.push_read_result(purpose, Err(MSG_PAGE_DRAINING.to_string()));
            return false;
        }
        let on_page = self.page_read_window_open(Instant::now());
        let generation = self.account_generation;
        let gen_shared = self.generation_shared.clone();
        let cookie_header = self.api_cookie_snapshot.clone();
        let config_dir = self.config_dir.clone();
        let store = self.account_store.clone();
        let cookie_pairs = self.stored_cookie_pairs(&session);
        let registry = self.page_registry.clone();
        let tx = self.task_tx.clone();
        let purpose_thread = purpose.clone();
        let spawned = thread::Builder::new()
            .name("mydouyin-read".to_string())
            .spawn(move || {
                let cache = ReadPageCache::new(
                    registry.clone(),
                    store.clone(),
                    session.clone(),
                    cookie_pairs,
                );
                let cancel = Arc::new(AtomicBool::new(false));
                let is_cancelled = || {
                    cancel.load(Ordering::Relaxed)
                        || gen_shared.load(Ordering::Relaxed) != generation
                };
                // 获取页面；若获取期间/之后会话已过期且页面是本次新建的，则在后台线程关闭。
                let fetch_page = || -> Result<Arc<WritePageHost>, String> {
                    let (page, created) = cache.get()?;
                    if is_cancelled() {
                        if created {
                            cache.clear();
                            discard_created_page(&registry, &session, page);
                        }
                        return Err(MSG_READ_CANCELLED.to_string());
                    }
                    Ok(page)
                };
                let direct = || -> Result<Vec<u8>, ApiError> {
                    if is_cancelled() {
                        return Err(ApiError::Other(MSG_READ_CANCELLED.to_string()));
                    }
                    let mut client = DouyinClient::new(DEFAULT_PROFILE, config_dir.clone());
                    if let Some(header) = cookie_header.as_deref() {
                        client.set_cookies(header.to_string());
                    } else {
                        client.ensure_anonymous()?;
                    }
                    let res = client.get_raw(&path, &query);
                    if is_cancelled() {
                        return Err(ApiError::Other(MSG_READ_CANCELLED.to_string()));
                    }
                    res
                };
                let page_get = |p: &str, q: &str| -> Result<Vec<u8>, WebPageError> {
                    if is_cancelled() {
                        return Err(WebPageError::Unavailable(MSG_READ_CANCELLED.to_string()));
                    }
                    let page = fetch_page().map_err(WebPageError::Unavailable)?;
                    if is_cancelled() {
                        return Err(WebPageError::Unavailable(MSG_READ_CANCELLED.to_string()));
                    }
                    let res = page_json_bytes(page.as_ref(), p, q);
                    if is_cancelled() {
                        return Err(WebPageError::Unavailable(MSG_READ_CANCELLED.to_string()));
                    }
                    res
                };
                let verify_token = RefCell::new(0u64);
                let on_verify_required = || -> Result<(), String> {
                    if is_cancelled() {
                        return Err(MSG_READ_CANCELLED.to_string());
                    }
                    let token = next_read_verify_token();
                    *verify_token.borrow_mut() = token;
                    let (ack_tx, ack_rx) = mpsc::channel::<Result<(), String>>();
                    tx.send(InternalEvent::ReadVerifyStart {
                        session: session.clone(),
                        generation,
                        token,
                        scene: path.clone(),
                        cancel: cancel.clone(),
                        ack: ack_tx,
                    })
                    .map_err(|_| MSG_VERIFY_INCOMPLETE.to_string())?;
                    match ack_rx.recv_timeout(Duration::from_secs(2)) {
                        Ok(reply) => reply,
                        Err(_) => {
                            // core 可能在超时后才安装 pending_verify：按 token 撤销它，
                            // 避免验证槽永久占用（写入/读取一直被拒）。
                            let _ = tx.send(InternalEvent::ReadVerifyAbort {
                                session: session.clone(),
                                generation,
                                token,
                            });
                            Err(MSG_VERIFY_INCOMPLETE.to_string())
                        }
                    }
                };
                let open_verify = |probe_path_query: &str| -> Result<(), String> {
                    let token = *verify_token.borrow();
                    let page = match fetch_page() {
                        Ok(page) => page,
                        Err(msg) => {
                            let _ = tx.send(InternalEvent::ReadVerifyFinished {
                                session: session.clone(),
                                generation,
                                token,
                                ok: false,
                                message: Some(msg.clone()),
                            });
                            return Err(msg);
                        }
                    };
                    if is_cancelled() {
                        let _ = tx.send(InternalEvent::ReadVerifyFinished {
                            session: session.clone(),
                            generation,
                            token,
                            ok: false,
                            message: Some(MSG_READ_CANCELLED.to_string()),
                        });
                        return Err(MSG_READ_CANCELLED.to_string());
                    }
                    let mode = VerifyFlowMode::Captcha {
                        probe_path_query: probe_path_query.to_string(),
                    };
                    let res = page.run_verify_flow(&mode, VERIFY_PAGE_TIMEOUT);
                    let cancelled = is_cancelled();
                    let (passed, message) = match &res {
                        Ok(flow) if flow.passed => (true, None),
                        Ok(flow) => (
                            false,
                            Some(
                                flow.message
                                    .clone()
                                    .unwrap_or_else(|| MSG_VERIFY_INCOMPLETE.to_string()),
                            ),
                        ),
                        Err(WebPageError::Timeout) => (false, Some(MSG_VERIFY_TIMEOUT.to_string())),
                        Err(_) => (false, Some(MSG_VERIFY_INCOMPLETE.to_string())),
                    };
                    let ok = passed && !cancelled;
                    let _ = tx.send(InternalEvent::ReadVerifyFinished {
                        session: session.clone(),
                        generation,
                        token,
                        ok,
                        message: message.clone(),
                    });
                    if cancelled {
                        return Err(MSG_READ_CANCELLED.to_string());
                    }
                    if !passed {
                        return Err(message.unwrap_or_else(|| MSG_VERIFY_INCOMPLETE.to_string()));
                    }
                    Ok(())
                };
                let sync_cookies = || {
                    let Some(page) = cache.existing() else {
                        return;
                    };
                    // 后台线程只读取页面 Cookie 并把快照发回 core；不写账号存储。
                    if let Ok(pairs) = page.cookies() {
                        let _ = tx.send(InternalEvent::CookieSnapshot {
                            session: session.clone(),
                            generation,
                            pairs,
                        });
                    }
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
                    session: session.clone(),
                    generation,
                    purpose: purpose_thread,
                    result: execution.result,
                    verified: execution.verified,
                });
            });
        if spawned.is_err() {
            self.push_read_result(purpose, Err("读取线程启动失败，请稍后重试".to_string()));
            return false;
        }
        true
    }

    /// 统一写入口（Task 5/7/8 的点赞/收藏/关注/评论/弹幕均经此提交）：
    /// 未登录/验证中/登录中/页面关闭中直接报错并回滚；页面创建、Cookie 推送、prepare 与写
    /// 请求全部在后台线程执行，不在 core 线程阻塞；结果回传 core 线程。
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
        let cookie_pairs = self.stored_cookie_pairs(&session);
        let ctx_thread = ctx.clone();
        let session_thread = session.clone();
        let spawned = thread::Builder::new()
            .name("mydouyin-write".to_string())
            .spawn(move || {
                let stale = || gen_shared.load(Ordering::Relaxed) != generation;
                let result = if stale() {
                    Err(WriteFailure::Web(MSG_ACCOUNT_SWITCHED.to_string()))
                } else {
                    match ensure_page_shared(&registry, &store, &session_thread, &cookie_pairs) {
                        Ok((page, _)) if !stale() => {
                            send_write(page.as_ref(), &gate, &request, DEFAULT_RETRY_DELAY)
                        }
                        Ok((page, created)) => {
                            // 创建页面后账号已切换：新建页面在后台线程关闭，避免残留旧会话宿主。
                            if created {
                                discard_created_page(&registry, &session_thread, page);
                            }
                            Err(WriteFailure::Web(MSG_ACCOUNT_SWITCHED.to_string()))
                        }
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
                Ok(InternalEvent::CookieSnapshot {
                    session,
                    generation,
                    pairs,
                }) => self.handle_cookie_snapshot(&session, generation, pairs),
                Ok(InternalEvent::PageClosed { session, token }) => {
                    self.handle_page_closed(&session, token)
                }
                Ok(InternalEvent::ReadVerifyStart {
                    session,
                    generation,
                    token,
                    scene,
                    cancel,
                    ack,
                }) => self.handle_read_verify_start(session, generation, token, scene, cancel, ack),
                Ok(InternalEvent::ReadVerifyAbort {
                    session,
                    generation,
                    token,
                }) => self.handle_read_verify_abort(&session, generation, token),
                Ok(InternalEvent::ReadVerifyFinished {
                    session,
                    generation,
                    token,
                    ok,
                    message,
                }) => self.handle_read_verify_finished(&session, generation, token, ok, message),
                Ok(InternalEvent::ReadDone {
                    session,
                    generation,
                    purpose,
                    result,
                    verified,
                }) => self.handle_read_done(&session, generation, purpose, result, verified),
                Ok(InternalEvent::PlayerOpened { gen, result }) => {
                    self.handle_player_opened(gen, result)
                }
                Ok(InternalEvent::ImageDone { url, bytes }) => self.handle_image_done(url, bytes),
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
        let is_publish = matches!(ctx, WriteContext::PublishComment { .. });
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
            if is_publish {
                self.finish_publish_state(Some(MSG_ACCOUNT_SWITCHED.to_string()));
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
                let msg = if is_publish {
                    publish_failure_message(&failure)
                } else {
                    write_failure_message(&failure)
                };
                self.rollback_write_context(&ctx);
                if is_publish {
                    self.finish_publish_state(Some(msg.clone()));
                }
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
        let is_publish = matches!(ctx, WriteContext::PublishComment { .. });
        if self.pending_verify.is_some() {
            self.rollback_write_context(&ctx);
            if is_publish {
                self.finish_publish_state(Some(MSG_VERIFY_BUSY.to_string()));
            }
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
            if is_publish {
                self.finish_publish_state(Some(msg.clone()));
            }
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
            probe_path_query: if kind == VerifyKind::Captcha {
                WRITE_CAPTCHA_PROBE_PATH_QUERY.to_string()
            } else {
                String::new()
            },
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
                if is_publish {
                    self.finish_publish_state(Some(msg.clone()));
                }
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
        let is_publish = matches!(ctx, WriteContext::PublishComment { .. });
        let mut transition = verify_terminal_transition(request.kind, &outcome);
        if is_publish {
            // 评论续接重发失败时优先展示业务消息（status_msg/未确认提示）。
            if let VerifyOutcome::Resent(Err(failure)) = &outcome {
                let msg = publish_failure_message(failure);
                transition.message = Some(msg.clone());
                transition.error = Some(msg);
            }
        }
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
            if is_publish {
                self.finish_publish_state(Some(MSG_ACCOUNT_SWITCHED.to_string()));
            }
            self.maybe_fetch_danmaku();
            return;
        }
        self.sync_session_cookies_async(session);
        if transition.on_page_until {
            self.extend_on_page_window(Instant::now());
        }
        let _ = self.evt_tx.send(CoreEvent::VerifyState {
            active: false,
            message: transition.message.clone(),
        });
        if transition.apply_success {
            if let VerifyOutcome::Resent(Ok(reply)) = outcome {
                self.apply_write_success(&ctx, &reply);
            }
        } else {
            self.rollback_write_context(&ctx);
            if is_publish {
                // 评论遇验证码（ManualRetry）或验证失败/未完成：草稿保留，解除 busy 并提示。
                self.finish_publish_state(transition.message.clone());
            }
        }
        if let Some(err) = transition.error {
            let _ = self.evt_tx.send(CoreEvent::Error(err));
        }
        // 验证槽已释放：补拉验证期间被跳过（未标记）的弹幕窗口。
        self.maybe_fetch_danmaku();
    }

    fn handle_read_verify_start(
        &mut self,
        session: String,
        generation: u64,
        token: u64,
        scene: String,
        cancel: Arc<AtomicBool>,
        ack: Sender<Result<(), String>>,
    ) {
        let applies = write_result_applies(
            &session,
            generation,
            &self.accounts.current,
            self.account_generation,
        );
        let draining = self.session_draining(&session);
        if let Err(msg) = read_verify_start_guard(
            self.pending_verify.is_some(),
            self.login_busy,
            draining,
            applies,
        ) {
            let _ = ack.send(Err(msg.to_string()));
            return;
        }
        let hint = verify_hint(VerifyKind::Captcha, &scene);
        self.pending_verify = Some(PendingVerification::Read {
            session: session.clone(),
            generation,
            token,
            cancel,
            expires_at: Instant::now() + READ_VERIFY_EXPIRY,
        });
        // 读取线程可能在 ack 返回前已超时放弃等待：此时撤销刚安装的 pending，不弹验证 UI。
        if ack.send(Ok(())).is_err() {
            self.pending_verify.take();
            return;
        }
        let _ = self.evt_tx.send(CoreEvent::VerifyRequired {
            kind: VerifyKind::Captcha,
            scene,
            hint: hint.clone(),
        });
        let _ = self.evt_tx.send(CoreEvent::VerifyState {
            active: true,
            message: Some(hint),
        });
    }

    /// 读取线程等待 ack 超时：按 token 清理匹配的 pending_verify 并关闭验证 UI 状态。
    fn handle_read_verify_abort(&mut self, session: &str, generation: u64, token: u64) {
        let matches = self
            .pending_verify
            .as_ref()
            .is_some_and(|p| p.matches_read(session, generation, token));
        if !matches {
            return;
        }
        if let Some(pending) = self.pending_verify.take() {
            pending.cancel_token().store(true, Ordering::Relaxed);
        }
        let _ = self.evt_tx.send(CoreEvent::VerifyState {
            active: false,
            message: Some(MSG_VERIFY_INCOMPLETE.to_string()),
        });
        // 验证槽已释放：补拉验证期间被跳过（未标记）的弹幕窗口。
        self.maybe_fetch_danmaku();
    }

    /// 读取验证挂起过期清理（读取线程异常未发送 finished 时释放验证槽）。
    fn expire_pending_read_verify(&mut self, now: Instant) {
        let expired = self
            .pending_verify
            .as_ref()
            .is_some_and(|p| p.read_expired(now));
        if !expired {
            return;
        }
        if let Some(pending) = self.pending_verify.take() {
            pending.cancel_token().store(true, Ordering::Relaxed);
        }
        let _ = self.evt_tx.send(CoreEvent::VerifyState {
            active: false,
            message: Some(MSG_VERIFY_TIMEOUT.to_string()),
        });
        // 验证槽已释放：补拉验证期间被跳过（未标记）的弹幕窗口。
        self.maybe_fetch_danmaku();
    }

    fn handle_read_verify_finished(
        &mut self,
        session: &str,
        generation: u64,
        token: u64,
        ok: bool,
        message: Option<String>,
    ) {
        let matches_pending = self
            .pending_verify
            .as_ref()
            .is_some_and(|p| p.matches_read(session, generation, token));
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
            // 可见验证流程已返回 passed=true；页内读取窗口仍延后到重试 page_get 成功
            // （`handle_read_done(verified=true, Ok)`）再开启，避免把失败重试当成功。
            let _ = self.evt_tx.send(CoreEvent::VerifyState {
                active: false,
                message: Some(MSG_VERIFY_PASSED_RETRYING.to_string()),
            });
        } else {
            let _ = self.evt_tx.send(CoreEvent::VerifyState {
                active: false,
                message: Some(message.unwrap_or_else(|| MSG_VERIFY_INCOMPLETE.to_string())),
            });
        }
        // 验证窗口关闭（ok=true）后不立即重置/回填弹幕：若用户未真正通过验证，重试读取
        // 会再次触发验证，立即回填会造成验证弹窗循环。回填延后到 ReadDone(verified && Ok)；
        // 验证未完成时只补拉未标记窗口（不重置已请求记录）。
        match read_verify_danmaku_backfill(ok) {
            DanmakuBackfill::None => {}
            DanmakuBackfill::UnmarkedWindows => self.maybe_fetch_danmaku(),
        }
    }

    /// 读取任务完成：校验账号代次（过期结果不交付旧账号数据），验证后重试成功才延长
    /// 页内读取窗口，然后交付结果。
    fn handle_read_done(
        &mut self,
        session: &str,
        generation: u64,
        purpose: ReadPurpose,
        result: Result<Vec<u8>, String>,
        verified: bool,
    ) {
        if !write_result_applies(
            session,
            generation,
            &self.accounts.current,
            self.account_generation,
        ) {
            // 过期读取结果：不交付旧账号数据，以取消错误结束该读取任务。
            self.push_read_result(purpose, Err(MSG_READ_CANCELLED.to_string()));
            return;
        }
        if read_done_extends_window(verified, result.is_ok()) {
            self.extend_on_page_window(Instant::now());
        }
        let backfill = read_done_danmaku_backfill(verified, result.is_ok());
        self.push_read_result(purpose, result);
        // 验证后的重试读取成功：按当前进度回填验证期间未标记的弹幕窗口（不重置已请求记录）。
        if backfill == DanmakuBackfill::UnmarkedWindows {
            self.maybe_fetch_danmaku();
        }
    }

    /// 写成功后的统一收尾（按 `ctx` 应用乐观状态/权威值并广播 `Interaction`/评论赞事件）。
    fn apply_write_success(&mut self, ctx: &WriteContext, reply: &WriteReply) {
        if let WriteContext::CommentLike {
            video_id,
            comment_id,
            reply: is_reply,
            desired,
            before_liked,
            before_likes,
        } = ctx
        {
            if self.comments.video_id == *video_id {
                if let Some((liked, likes)) = self.comments.complete_comment_like_success(
                    comment_id,
                    *is_reply,
                    *desired,
                    *before_liked,
                    *before_likes,
                ) {
                    let _ = self.evt_tx.send(CoreEvent::CommentLikeUpdated {
                        comment_id: comment_id.clone(),
                        liked,
                        likes,
                    });
                }
            }
            return;
        }
        if let WriteContext::PublishComment { video_id, draft } = ctx {
            match published_comment_from_reply(&reply.text, &draft.text) {
                Ok(published) => {
                    self.comments_publish_busy = false;
                    let _ = self.evt_tx.send(CoreEvent::CommentPublishState {
                        busy: false,
                        message: None,
                    });
                    let _ = self.evt_tx.send(CoreEvent::CommentPublished {
                        video_id: video_id.clone(),
                        comment: published.clone(),
                    });
                    let apply_to_panel = should_apply_published_to_comments(
                        self.comments_open,
                        &self.comments.video_id,
                        video_id,
                    );
                    if !apply_to_panel {
                        return;
                    }
                    if published.id.is_empty() {
                        self.open_comments_for(video_id);
                        return;
                    }
                    let parent_id = draft
                        .reply_id
                        .as_deref()
                        .map(str::trim)
                        .filter(|v| !v.is_empty() && *v != "0")
                        .map(str::to_string);
                    let (reply_to_name, reply_to_reply_id) = match &parent_id {
                        Some(_) => {
                            let target = draft
                                .reply_to_reply_id
                                .as_deref()
                                .map(str::trim)
                                .filter(|v| !v.is_empty() && *v != "0")
                                .map(str::to_string);
                            let name = target
                                .as_deref()
                                .and_then(|tid| self.comments.find_comment(tid, true))
                                .map(|c| c.author.clone())
                                .unwrap_or_default();
                            (name, target.unwrap_or_default())
                        }
                        None => (String::new(), String::new()),
                    };
                    match parse_published_full_comment(
                        reply.text.as_bytes(),
                        &draft.text,
                        &reply_to_name,
                        &reply_to_reply_id,
                    ) {
                        Ok(full) => {
                            self.comments
                                .add_published_comment(full, parent_id.as_deref());
                            if let Some(pid) = &parent_id {
                                if let Some(rs) = self.comments.replies.get(pid) {
                                    let _ = self.evt_tx.send(CoreEvent::Replies {
                                        comment_id: pid.clone(),
                                        items: rs.items.clone(),
                                        has_more: rs.has_more,
                                        error: None,
                                    });
                                }
                            }
                            self.emit_comments(false);
                        }
                        Err(_) => {
                            // 响应缺少完整 comment 时回退重拉第一页兜底。
                            self.open_comments_for(video_id);
                        }
                    }
                }
                Err(msg) => {
                    self.finish_publish_state(Some(msg.clone()));
                    let _ = self.evt_tx.send(CoreEvent::Error(msg));
                }
            }
            return;
        }
        if let WriteContext::Danmaku {
            video_id,
            text,
            at_ms,
            ..
        } = ctx
        {
            // 成功：并入当前视频缓存并广播最新快照（立即可见）；已切到其它视频则不改可见集合。
            if self.danmaku_video_id == *video_id
                && self.current_video_id().as_deref() == Some(video_id.as_str())
            {
                let merged = merge_danmaku_success(
                    &mut self.danmaku_cache,
                    video_id,
                    *at_ms,
                    text,
                    DANMAKU_CACHE_LIMIT,
                );
                let _ = self.evt_tx.send(CoreEvent::Danmaku {
                    video_id: video_id.clone(),
                    items: merged,
                });
            }
            return;
        }
        let aweme_id = match ctx {
            WriteContext::Like { aweme_id, .. }
            | WriteContext::Collect { aweme_id, .. }
            | WriteContext::Follow { aweme_id, .. } => aweme_id.clone(),
            // 其它写操作（评论发布/弹幕）由 Task 7/8 在此扩展。
            _ => return,
        };
        let Some(mut current) = self.interaction.clone() else {
            return;
        };
        // 已切换到其它视频：旧视频的写成功不覆盖当前展示状态。
        if current.aweme_id != aweme_id {
            return;
        }
        match apply_interaction_success(&mut current, ctx, reply) {
            Ok(()) => {
                self.interaction = Some(current);
                self.emit_interaction();
            }
            Err(msg) => {
                // 关注回复与期望不一致：回滚乐观状态并提示中文原因。
                self.rollback_write_context(ctx);
                let _ = self.evt_tx.send(CoreEvent::Error(msg));
            }
        }
    }

    /// 写失败/验证未完成/Unconfirmed/账号切换时的互动与评论赞状态回滚（字段级）。
    fn rollback_write_context(&mut self, ctx: &WriteContext) {
        if let WriteContext::CommentLike {
            video_id,
            comment_id,
            reply,
            desired,
            before_liked,
            before_likes,
        } = ctx
        {
            if self.comments.video_id == *video_id {
                if let Some((liked, likes)) = self.comments.rollback_comment_like(
                    comment_id,
                    *reply,
                    *desired,
                    *before_liked,
                    *before_likes,
                ) {
                    let _ = self.evt_tx.send(CoreEvent::CommentLikeUpdated {
                        comment_id: comment_id.clone(),
                        liked,
                        likes,
                    });
                }
            }
            return;
        }
        let Some(mut current) = self.interaction.clone() else {
            return;
        };
        if rollback_interaction(&mut current, ctx) {
            self.interaction = Some(current);
            self.emit_interaction();
        }
    }

    // --- 评论区 / 公共图片 ---------------------------------------------------

    /// 切换视频时重置评论状态（保留全局表情缓存）。
    fn reset_comments_for_video(&mut self, video_id: &str) {
        let emojis = std::mem::take(&mut self.comments.emojis);
        let emojis_loaded = self.comments.emojis_loaded;
        self.comments = CommentState {
            video_id: video_id.to_string(),
            emojis,
            emojis_loaded,
            ..CommentState::default()
        };
    }

    /// 当前视频 ID（优先互动快照，其次当前播放条目）。
    fn current_video_id(&self) -> Option<String> {
        if let Some(snapshot) = self.interaction.as_ref() {
            if !snapshot.aweme_id.trim().is_empty() {
                return Some(snapshot.aweme_id.clone());
            }
        }
        self.current
            .as_ref()
            .map(|c| c.item.id.clone())
            .filter(|id| !id.trim().is_empty())
    }

    fn emit_comments(&self, reset: bool) {
        let _ = self.evt_tx.send(CoreEvent::Comments {
            video_id: self.comments.video_id.clone(),
            reset,
            items: self.comments.items.clone(),
            has_more: self.comments.has_more,
            loading: self.comments.loading,
            error: self.comments.error.clone(),
        });
    }

    /// 表情列表全局只加载一次；先标记已请求避免重复打开面板并发拉取，失败时复位。
    fn ensure_emojis(&mut self) {
        if self.comments.emojis_loaded {
            return;
        }
        self.comments.emojis_loaded = true;
        self.start_read_task(EMOJI_PATH.to_string(), String::new(), ReadPurpose::Emojis);
    }

    /// 打开评论面板：重置状态、发 loading 事件、后台加载第一页评论与（如未加载）表情。
    fn open_comments_for(&mut self, video_id: &str) {
        if video_id.trim().is_empty() {
            return;
        }
        self.comments_open = true;
        self.comments.reset_for_video(video_id);
        self.emit_comments(true);
        self.start_read_task(
            COMMENTS_PATH.to_string(),
            comments_query(video_id, 0, ""),
            ReadPurpose::Comments {
                video_id: video_id.to_string(),
                cursor: 0,
                insert_id: String::new(),
            },
        );
        self.ensure_emojis();
    }

    fn cmd_open_comments(&mut self) {
        if let Some(video_id) = self.current_video_id() {
            self.open_comments_for(&video_id);
            return;
        }
        // 尚无当前视频（启动加载/空队列）：记录面板已打开并立即回一个非 loading 的
        // 空状态，结束 UI 的加载占位；视频开始后 `begin_interaction` 会按
        // `comments_open` 自动加载新视频评论第一页。
        self.comments_open = true;
        reset_comments_pending_video(&mut self.comments);
        self.emit_comments(true);
        self.ensure_emojis();
    }

    fn cmd_close_comments(&mut self) {
        self.comments_open = false;
        self.comments.loading = false;
    }

    fn cmd_load_more_comments(&mut self) {
        if !self.comments_open
            || self.comments.loading
            || !self.comments.has_more
            || self.comments.video_id.is_empty()
        {
            return;
        }
        let video_id = self.comments.video_id.clone();
        let cursor = self.comments.cursor;
        self.comments.loading = true;
        self.comments.error = None;
        self.emit_comments(false);
        self.start_read_task(
            COMMENTS_PATH.to_string(),
            comments_query(&video_id, cursor, ""),
            ReadPurpose::Comments {
                video_id,
                cursor,
                insert_id: String::new(),
            },
        );
    }

    fn cmd_load_replies(&mut self, comment_id: &str) {
        if !self.comments_open || comment_id.is_empty() || self.comments.video_id.is_empty() {
            return;
        }
        let video_id = self.comments.video_id.clone();
        let entry = self
            .comments
            .replies
            .entry(comment_id.to_string())
            .or_default();
        if entry.loading {
            return;
        }
        *entry = ReplyState {
            loading: true,
            ..ReplyState::default()
        };
        self.start_read_task(
            REPLIES_PATH.to_string(),
            replies_query(&video_id, comment_id, 0, ""),
            ReadPurpose::Replies {
                video_id,
                comment_id: comment_id.to_string(),
                cursor: 0,
                insert_id: String::new(),
            },
        );
    }

    fn cmd_load_more_replies(&mut self, comment_id: &str) {
        if !self.comments_open || comment_id.is_empty() || self.comments.video_id.is_empty() {
            return;
        }
        let video_id = self.comments.video_id.clone();
        let cursor = {
            let Some(entry) = self.comments.replies.get_mut(comment_id) else {
                return;
            };
            if entry.loading || !entry.has_more || entry.cursor <= 0 {
                return;
            }
            entry.loading = true;
            entry.error = None;
            entry.cursor
        };
        self.start_read_task(
            REPLIES_PATH.to_string(),
            replies_query(&video_id, comment_id, cursor, ""),
            ReadPurpose::Replies {
                video_id,
                comment_id: comment_id.to_string(),
                cursor,
                insert_id: String::new(),
            },
        );
    }

    fn cmd_toggle_comment_like(&mut self, comment_id: &str, reply: bool) {
        if comment_id.is_empty() || self.comments.video_id.is_empty() {
            return;
        }
        if !self.has_login() {
            let _ = self
                .evt_tx
                .send(CoreEvent::Error(MSG_COMMENT_NEED_LOGIN.to_string()));
            return;
        }
        let Some(change) = self.comments.optimistic_comment_like(comment_id, reply) else {
            return;
        };
        let _ = self.evt_tx.send(CoreEvent::CommentLikeUpdated {
            comment_id: comment_id.to_string(),
            liked: change.desired,
            likes: change.after_likes,
        });
        let video_id = self.comments.video_id.clone();
        let ctx = WriteContext::CommentLike {
            video_id: video_id.clone(),
            comment_id: comment_id.to_string(),
            reply,
            desired: change.desired,
            before_liked: change.before_liked,
            before_likes: change.before_likes,
        };
        let request = comment_digg_request(&video_id, comment_id, reply, change.desired);
        self.submit_write(ctx, request);
    }

    /// 发布评论/回复/带图评论：前置校验后启动后台线程（不阻塞 core）；发布期间忽略
    /// 并发请求；图片上传与发布均不自动重试。
    fn cmd_publish_comment(&mut self, draft: CommentDraft) {
        if !self.has_login() {
            self.fail_publish_immediate(MSG_COMMENT_PUBLISH_NEED_LOGIN.to_string());
            return;
        }
        let draft = match validate_comment_draft(&draft) {
            Ok(d) => d,
            Err(msg) => {
                self.fail_publish_immediate(msg);
                return;
            }
        };
        if self.comments_publish_busy {
            // 发布进行中：忽略并提示，避免重复发帖。
            let _ = self.evt_tx.send(CoreEvent::CommentPublishState {
                busy: true,
                message: Some(MSG_COMMENT_PUBLISH_BUSY.to_string()),
            });
            return;
        }
        if self.pending_verify.is_some() {
            self.fail_publish_immediate(MSG_VERIFY_BUSY.to_string());
            return;
        }
        if self.login_busy {
            self.fail_publish_immediate(MSG_WRITE_LOGIN_BUSY.to_string());
            return;
        }
        let session = self.accounts.current.clone();
        if session.is_empty() || self.accounts.index_of(&session).is_none() {
            self.fail_publish_immediate(MSG_COMMENT_PUBLISH_NEED_LOGIN.to_string());
            return;
        }
        if self.session_draining(&session) {
            self.fail_publish_immediate(MSG_PAGE_DRAINING.to_string());
            return;
        }
        let user_id = self
            .accounts
            .list
            .iter()
            .find(|a| a.session == session)
            .map(|a| a.uid.clone())
            .unwrap_or_default();
        self.comments_publish_busy = true;
        let _ = self.evt_tx.send(CoreEvent::CommentPublishState {
            busy: true,
            message: Some(MSG_COMMENT_PUBLISH_BUSY.to_string()),
        });
        let ctx = WriteContext::PublishComment {
            video_id: draft.video_id.clone(),
            draft: draft.clone(),
        };
        let gate = self.write_gate.clone();
        let tx = self.task_tx.clone();
        let generation = self.account_generation;
        let gen_shared = self.generation_shared.clone();
        let registry = self.page_registry.clone();
        let store = self.account_store.clone();
        let cookie_pairs = self.stored_cookie_pairs(&session);
        let session_thread = session.clone();
        let ctx_thread = ctx.clone();
        let spawned = thread::Builder::new()
            .name("mydouyin-comment-publish".to_string())
            .spawn(move || {
                let stale = || gen_shared.load(Ordering::Relaxed) != generation;
                let result = if stale() {
                    Err(WriteFailure::Web(MSG_ACCOUNT_SWITCHED.to_string()))
                } else {
                    match ensure_page_shared(&registry, &store, &session_thread, &cookie_pairs) {
                        Ok((page, _)) if !stale() => {
                            run_comment_publish(page.as_ref(), &gate, &draft, &user_id)
                        }
                        Ok((page, created)) => {
                            // 创建页面后账号已切换：新建页面在后台线程关闭。
                            if created {
                                discard_created_page(&registry, &session_thread, page);
                            }
                            Err(WriteFailure::Web(MSG_ACCOUNT_SWITCHED.to_string()))
                        }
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
            self.fail_publish_immediate(MSG_COMMENT_PUBLISH_SPAWN_FAILED.to_string());
        }
    }

    fn cmd_fetch_image(&mut self, url: String) {
        if !is_image_url(&url) {
            let _ = self.evt_tx.send(CoreEvent::Image {
                url,
                bytes: Vec::new(),
            });
            return;
        }
        if let Some(bytes) = self.image_cache.get(&url) {
            let _ = self.evt_tx.send(CoreEvent::Image {
                url,
                bytes: bytes.to_vec(),
            });
            return;
        }
        // 同一 URL 并发去重（含排队中）；不同 URL 由 `spawn_next_image_downloads`
        // 限制并发线程数，超出上限的进入 FIFO 队列，完成一个再补一个。
        if !self.image_inflight.insert(url.clone()) {
            return;
        }
        self.image_queue.push_back(url);
        self.spawn_next_image_downloads();
    }

    /// 在并发上限内启动排队中的图片下载；线程创建失败按空字节失败回包并继续下一个。
    fn spawn_next_image_downloads(&mut self) {
        while self.image_active < MAX_CONCURRENT_IMAGE_DOWNLOADS {
            let Some(url) = self.image_queue.pop_front() else {
                break;
            };
            self.image_active += 1;
            let tx = self.task_tx.clone();
            let url_thread = url.clone();
            let spawned = thread::Builder::new()
                .name("mydouyin-image".to_string())
                .spawn(move || {
                    let bytes = download_image(&url_thread);
                    let _ = tx.send(InternalEvent::ImageDone {
                        url: url_thread,
                        bytes,
                    });
                });
            if spawned.is_err() {
                self.image_active = self.image_active.saturating_sub(1);
                self.image_inflight.remove(&url);
                let _ = self.evt_tx.send(CoreEvent::Image {
                    url,
                    bytes: Vec::new(),
                });
            }
        }
    }

    fn handle_image_done(&mut self, url: String, bytes: Vec<u8>) {
        self.image_active = self.image_active.saturating_sub(1);
        self.image_inflight.remove(&url);
        if !bytes.is_empty() {
            self.image_cache.insert(url.clone(), bytes.clone());
        }
        let _ = self.evt_tx.send(CoreEvent::Image { url, bytes });
        self.spawn_next_image_downloads();
    }

    // --- 弹幕（Task 8） -------------------------------------------------------

    /// 清理弹幕缓存/请求记录并广播空快照（关闭弹幕/视频切换时调用；进行中的读取结果
    /// 会因视频 ID/开关守卫被丢弃）。
    fn clear_danmaku(&mut self, video_id: &str) {
        self.danmaku_cache.clear();
        self.danmaku_requested.clear();
        let _ = self.evt_tx.send(CoreEvent::Danmaku {
            video_id: video_id.to_string(),
            items: Vec::new(),
        });
    }

    /// 账号切换/删除/退出时清理弹幕缓存与已请求窗口记录，避免旧账号弹幕残留。
    fn clear_danmaku_on_account_change(&mut self) {
        let video_id = if !self.danmaku_video_id.is_empty() {
            self.danmaku_video_id.clone()
        } else {
            self.current_video_id().unwrap_or_default()
        };
        if video_id.is_empty() {
            self.danmaku_cache.clear();
            self.danmaku_requested.clear();
        } else {
            self.clear_danmaku(&video_id);
        }
    }

    /// 当前是否具备弹幕读取资格（已登录/待完成验证/非登录中/会话未 draining）。
    fn danmaku_can_fetch(&self) -> bool {
        let session = &self.accounts.current;
        if session.is_empty() || self.accounts.index_of(session).is_none() {
            return false;
        }
        danmaku_fetch_eligible(
            self.has_login(),
            self.pending_verify.is_some(),
            self.login_busy,
            self.session_draining(session),
        )
    }

    /// 清除当前视频的已请求窗口记录（登录完成/验证结束后让此前被跳过或失败的窗口可回填）。
    fn reset_current_danmaku_requests(&mut self) {
        let video_id = self.danmaku_video_id.clone();
        reset_danmaku_requested(&mut self.danmaku_requested, &video_id);
    }

    /// 登录完成/验证（成功）结束后回填当前视频弹幕：清除已请求窗口记录并按当前进度
    /// 重新规划拉取（当前无播放/暂不可派发时 `maybe_fetch_danmaku` 自然跳过）。
    fn resume_danmaku_after_auth(&mut self) {
        self.reset_current_danmaku_requests();
        self.maybe_fetch_danmaku();
    }

    /// `VideoStarted` 之后重发当前视频已缓存的弹幕快照：UI 收到 `VideoStarted` 会清空
    /// 叠加层，同视频重播/失败重试时（缓存与已请求记录仍在）据此立即恢复显示。
    fn rebroadcast_cached_danmaku(&mut self) {
        if !self.settings.danmaku_enabled {
            return;
        }
        let video_id = self.danmaku_video_id.clone();
        if video_id.is_empty() {
            return;
        }
        let Some(items) = self.danmaku_cache.get(&video_id) else {
            return;
        };
        if items.is_empty() {
            return;
        }
        let items = items.clone();
        let _ = self.evt_tx.send(CoreEvent::Danmaku { video_id, items });
    }

    /// 按当前进度规划并启动弹幕窗口后台拉取（复用 Task 4/6 读取兜底任务；不阻塞 core）。
    ///
    /// 仅在弹幕开启、当前视频已向 UI 发出 `VideoStarted` 且具备读取资格
    /// （[`danmaku_fetch_eligible`]）时生效：未登录/待验证/登录中/draining 时不规划、
    /// 不标记窗口（后续登录完成或验证结束后可回填）；窗口起点只在 `start_read_task`
    /// 实际受理时记录，失败/验证中不会在每次进度事件重复触发（避免刷请求/弹窗）。
    fn maybe_fetch_danmaku(&mut self) {
        if !self.settings.danmaku_enabled {
            return;
        }
        let Some(cur) = self.current.as_ref() else {
            return;
        };
        // VideoStarted 尚未发出时拉取结果可能先于 UI 建立当前视频元数据而被丢弃。
        if !cur.video_started_sent {
            return;
        }
        let video_id = cur.item.id.clone();
        if video_id.trim().is_empty() || video_id != self.danmaku_video_id {
            return;
        }
        if !self.danmaku_can_fetch() {
            return;
        }
        let position_ms = cur.last_position_ms;
        let duration_ms = cur.duration_ms;
        let plan = {
            let requested = self.danmaku_requested.entry(video_id.clone()).or_default();
            danmaku_fetch_plan(true, &video_id, position_ms, duration_ms, requested)
        };
        for (from, to) in plan {
            let accepted = self.start_read_task(
                DANMAKU_PATH.to_string(),
                danmaku_query(&video_id, duration_ms, from, to),
                ReadPurpose::Danmaku {
                    video_id: video_id.clone(),
                    from_ms: from,
                    to_ms: to,
                },
            );
            let requested = self.danmaku_requested.entry(video_id.clone()).or_default();
            record_danmaku_requested(accepted, requested, from);
        }
    }

    /// 开关弹幕：持久化设置、广播 `Settings`；关闭时清理缓存并广播空快照，开启时
    /// 清理已请求窗口记录并按当前进度立即拉取。
    fn cmd_set_danmaku_enabled(&mut self, enabled: bool) {
        self.settings.danmaku_enabled = enabled;
        self.settings = self.settings.normalized();
        self.persist_settings();
        self.broadcast_settings();
        if enabled {
            if let Some(set) = self.danmaku_requested.get_mut(&self.danmaku_video_id) {
                set.clear();
            }
            self.maybe_fetch_danmaku();
        } else {
            let video_id = if !self.danmaku_video_id.is_empty() {
                self.danmaku_video_id.clone()
            } else {
                self.current_video_id().unwrap_or_default()
            };
            self.clear_danmaku(&video_id);
        }
    }

    /// 发送弹幕：校验（登录/正文/视频/账号 UID）后经统一写闸门提交（`WriteContext::Danmaku`）。
    fn cmd_send_danmaku(&mut self, text: String, at_ms: i64) {
        let session = self.accounts.current.clone();
        let uid = self
            .accounts
            .list
            .iter()
            .find(|a| a.session == session)
            .map(|a| a.uid.clone())
            .unwrap_or_default();
        let video_id = self.current_video_id();
        let duration_ms = self.current.as_ref().map(|c| c.duration_ms).unwrap_or(0);
        match plan_danmaku_send(
            self.has_login(),
            video_id.as_deref(),
            &uid,
            &text,
            at_ms,
            duration_ms,
        ) {
            Ok((ctx, request)) => self.submit_write(ctx, request),
            Err(msg) => {
                let _ = self.evt_tx.send(CoreEvent::Error(msg));
            }
        }
    }

    /// 处理后台读取任务返回的评论/回复/表情/弹幕原始字节（在 core 线程解析并更新状态/事件）。
    fn handle_comment_read(&mut self, purpose: ReadPurpose, result: Result<Vec<u8>, String>) {
        match purpose {
            ReadPurpose::Comments {
                video_id, cursor, ..
            } => {
                if !self.comments_open || self.comments.video_id != video_id {
                    return;
                }
                let first_page = cursor == 0;
                match result {
                    Ok(bytes) => match parse_comments(&bytes) {
                        Ok(page) => {
                            self.comments.apply_comments_page(page, first_page);
                            self.emit_comments(first_page);
                        }
                        Err(err) => self.fail_comments_read(comment_read_error(&err, false)),
                    },
                    Err(msg) => self.fail_comments_read(normalize_comment_read_error(msg)),
                }
            }
            ReadPurpose::Replies {
                video_id,
                comment_id,
                cursor,
                ..
            } => {
                if !self.comments_open || self.comments.video_id != video_id {
                    return;
                }
                let first_page = cursor == 0;
                match result {
                    Ok(bytes) => match parse_replies(&bytes) {
                        Ok(page) => {
                            self.comments
                                .apply_replies_page(&comment_id, page, first_page);
                            let reply = self
                                .comments
                                .replies
                                .get(&comment_id)
                                .cloned()
                                .unwrap_or_default();
                            let _ = self.evt_tx.send(CoreEvent::Replies {
                                comment_id,
                                items: reply.items,
                                has_more: reply.has_more,
                                error: None,
                            });
                        }
                        Err(err) => {
                            self.fail_replies_read(&comment_id, comment_read_error(&err, true))
                        }
                    },
                    Err(msg) => {
                        self.fail_replies_read(&comment_id, normalize_comment_read_error(msg))
                    }
                }
            }
            ReadPurpose::Emojis => match result {
                Ok(bytes) => match parse_emojis(&bytes) {
                    Ok(emojis) => {
                        self.comments.emojis = emojis.clone();
                        self.comments.emojis_loaded = true;
                        let _ = self.evt_tx.send(CoreEvent::Emojis { items: emojis });
                    }
                    Err(_) => {
                        self.comments.emojis_loaded = false;
                    }
                },
                Err(_) => {
                    self.comments.emojis_loaded = false;
                }
            },
            ReadPurpose::Danmaku {
                video_id,
                from_ms,
                to_ms,
            } => {
                // 后台弹幕拉取失败/解析失败静默忽略（不打断播放、不刷 Error 横幅）。
                let Ok(bytes) = result else {
                    return;
                };
                let Ok(items) = parse_danmaku(&bytes, from_ms, to_ms) else {
                    return;
                };
                if !self.settings.danmaku_enabled
                    || self.danmaku_video_id != video_id
                    || self.current_video_id().as_deref() != Some(video_id.as_str())
                {
                    return;
                }
                let entries = self.danmaku_cache.entry(video_id.clone()).or_default();
                let merged = merge_danmaku(entries, items, DANMAKU_CACHE_LIMIT);
                let _ = self.evt_tx.send(CoreEvent::Danmaku {
                    video_id,
                    items: merged,
                });
            }
            _ => {}
        }
    }

    fn fail_comments_read(&mut self, message: String) {
        self.comments.loading = false;
        self.comments.error = Some(message);
        self.emit_comments(false);
    }

    fn fail_replies_read(&mut self, comment_id: &str, message: String) {
        self.comments.fail_replies(comment_id, message.clone());
        let reply = self
            .comments
            .replies
            .get(comment_id)
            .cloned()
            .unwrap_or_default();
        let _ = self.evt_tx.send(CoreEvent::Replies {
            comment_id: comment_id.to_string(),
            items: reply.items,
            has_more: reply.has_more,
            error: Some(message),
        });
    }

    // --- 账号命令 -----------------------------------------------------------

    // --- 互动命令（点赞 / 收藏 / 关注 / 评论开关）---------------------------

    /// 当前视频互动是否可操作：有当前视频且字段未缺失。
    fn interaction_before(&mut self) -> Option<InteractionSnapshot> {
        let before = self.interaction.clone()?;
        if before.aweme_id.trim().is_empty() {
            return None;
        }
        if !self.has_login() {
            // 未登录：提示打开账号菜单，不改变状态、不提交写请求。
            let _ = self
                .evt_tx
                .send(CoreEvent::Error(MSG_INTERACTION_NEED_LOGIN.to_string()));
            return None;
        }
        Some(before)
    }

    fn cmd_toggle_like(&mut self) {
        let Some(before) = self.interaction_before() else {
            return;
        };
        let (next, desired) = optimistic_interaction(&before, InteractionToggle::Like);
        self.interaction = Some(next);
        self.emit_interaction();
        let ctx = WriteContext::Like {
            aweme_id: before.aweme_id.clone(),
            desired,
            before: before.clone(),
        };
        let request = like_request(&before.aweme_id, desired);
        self.submit_write(ctx, request);
    }

    fn cmd_toggle_collect(&mut self) {
        let Some(before) = self.interaction_before() else {
            return;
        };
        let Some(meta) = self.interaction_meta.clone() else {
            return;
        };
        let (next, desired) = optimistic_interaction(&before, InteractionToggle::Collect);
        self.interaction = Some(next);
        self.emit_interaction();
        let ctx = WriteContext::Collect {
            aweme_id: before.aweme_id.clone(),
            aweme_type: meta.aweme_type,
            desired,
            before: before.clone(),
        };
        let request = collect_request(&before.aweme_id, meta.aweme_type, desired);
        self.submit_write(ctx, request);
    }

    fn cmd_toggle_follow(&mut self) {
        let Some(before) = self.interaction_before() else {
            return;
        };
        let Some(meta) = self.interaction_meta.clone() else {
            return;
        };
        if meta.author_uid.trim().is_empty() {
            // 作者 UID 缺失：忽略（UI 同时禁用关注按钮）。
            return;
        }
        let (next, desired) = optimistic_interaction(&before, InteractionToggle::Follow);
        self.interaction = Some(next);
        self.emit_interaction();
        let ctx = WriteContext::Follow {
            aweme_id: before.aweme_id.clone(),
            author_uid: meta.author_uid.clone(),
            desired,
            before: before.clone(),
        };
        let request = follow_request(&meta.author_uid, desired);
        self.submit_write(ctx, request);
    }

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
        // 异常残留的旧保留先释放（正常路径在登录结束/失败时已释放）。
        self.release_current_login_reservation();
        // 登录前：先保留该会话（期间拒绝任何后台线程创建页面），再关闭/排空旧宿主，
        // 避免旧宿主仍存活或后台写/读线程在 close 后新建第二个 WebView2 环境。
        self.reserve_login_session(&session);
        self.close_page(&session);
        let webview_dir = match self.account_store.webview_dir(&session) {
            Ok(dir) => dir,
            Err(_) => {
                self.release_login_reservation(&session);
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
            Err(_) => {
                self.release_login_reservation(&session);
                self.set_login_state(false, Some("登录窗口启动失败，请重试".to_string()));
            }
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
                // 先置取消/清除页内读取窗口并递增代次，再后台关闭旧页面：保证后台写/读
                // 线程在 draining 清除后创建页面时也已看到代次变化并自行清理。
                self.cancel_pending_verification();
                self.bump_account_generation();
                self.clear_danmaku_on_account_change();
                self.close_page(&previous);
                self.sync_stored_cookies_to_page(&self.accounts.current);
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
                // 代次先于关闭递增，避免后台过期任务在 draining 清除后新建旧会话页面。
                if effect.bump_generation {
                    self.bump_account_generation();
                }
                if effect.changed_current {
                    self.clear_danmaku_on_account_change();
                }
                self.close_page_and_remove(session);
                self.sync_stored_cookies_to_page(&self.accounts.current);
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
                self.bump_account_generation();
                self.clear_danmaku_on_account_change();
                if !previous.is_empty() {
                    self.close_page_and_remove(&previous);
                }
                self.sync_stored_cookies_to_page(&self.accounts.current);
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
                // 先递增代次再关闭旧页面，避免过期后台任务在 draining 清除后新建旧宿主。
                self.bump_account_generation();
                if previous != session && !dropped.contains(&previous) {
                    self.close_page(&previous);
                }
                for old in &dropped {
                    self.close_page_and_remove(old);
                }
                if previous != session {
                    self.clear_danmaku_on_account_change();
                }
                self.sync_stored_cookies_to_page(&session);
                self.sync_logged_in_profile();
                self.refresh_cookie_snapshot();
                self.emit_accounts();
                self.set_login_state(false, Some(LOGIN_SUCCESS_MESSAGE.to_string()));
                self.cmd_reload_feed();
                // 登录完成：清除当前视频已请求弹幕窗口记录，让此前未登录错过的窗口可回填。
                self.resume_danmaku_after_auth();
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
            AccountTask::Login { session, result } => {
                // 登录结束（成功或失败）即释放该会话的登录保留，允许随后创建签名页。
                self.release_login_reservation(&session);
                match result {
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
                }
            }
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
                // 线程异常退出也必须释放登录保留，避免该会话永久无法创建页面。
                self.release_current_login_reservation();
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
                self.bump_account_generation();
                self.clear_danmaku_on_account_change();
                if !previous.is_empty() {
                    self.close_page_and_remove(&previous);
                }
                self.sync_stored_cookies_to_page(&self.accounts.current);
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
                self.after_queue_change();
            }
            UiCommand::SetSkipLive(skip) => {
                self.settings.skip_live = skip;
                self.settings = self.settings.normalized();
                self.persist_settings();
                self.broadcast_settings();
                self.drop_warm();
                self.rebuild_queue(None);
                self.after_queue_change();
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
                self.after_queue_change();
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
            UiCommand::ToggleLike => self.cmd_toggle_like(),
            UiCommand::ToggleCollect => self.cmd_toggle_collect(),
            UiCommand::ToggleFollow => self.cmd_toggle_follow(),
            UiCommand::OpenComments => self.cmd_open_comments(),
            UiCommand::CloseComments => self.cmd_close_comments(),
            UiCommand::LoadMoreComments => self.cmd_load_more_comments(),
            UiCommand::LoadReplies { comment_id } => self.cmd_load_replies(&comment_id),
            UiCommand::LoadMoreReplies { comment_id } => self.cmd_load_more_replies(&comment_id),
            UiCommand::ToggleCommentLike { comment_id, reply } => {
                self.cmd_toggle_comment_like(&comment_id, reply)
            }
            UiCommand::PublishComment { draft } => self.cmd_publish_comment(draft),
            UiCommand::FetchImage { url } => self.cmd_fetch_image(url),
            UiCommand::SendDanmaku { text, at_ms } => self.cmd_send_danmaku(text, at_ms),
            UiCommand::SetDanmakuEnabled(enabled) => self.cmd_set_danmaku_enabled(enabled),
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
        // 拖动到尚未拉取的时间段时按新进度预取弹幕窗口（已请求窗口跳过）。
        self.maybe_fetch_danmaku();
        if was_ended {
            self.ended = false;
            self.playing = true;
            self.emit_playback_state();
        }
    }

    fn cmd_next_prev(&mut self, dir: i32, cmd_at: Instant) {
        let idx = self.next_index(dir);
        match next_prev_action(idx.is_some(), dir) {
            NextPrevAction::Switch => {
                if let Some(idx) = idx {
                    self.switch_to_index(idx, cmd_at, true, true);
                }
            }
            NextPrevAction::FetchFeed => {
                // 队列前方（Next）没有可播条目：记录待推进方向并拉取下一页。
                self.pending_advance = Some(dir);
                if !self.fetch_pending && !self.reload_queued {
                    self.start_feed_fetch();
                }
            }
            NextPrevAction::Ignore => {
                // Prev 在队首（或无效方向）：不拉取推荐流。
            }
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
        // 冷打开在途时 `current` 为 None：若用户在此期间切换清晰度，不能静默丢弃，
        // 应取消旧打开并以新清晰度重启同一目标（保留索引/起播位置/重试/切换计时）。
        if self.current.is_none() {
            let Some(pending) = self.pending_open.as_ref() else {
                return;
            };
            let new_quality = pending
                .item
                .select(&self.settings.quality, media_hevc_ok())
                .map(|(_, _, name)| name);
            if pending_quality_decision(&pending.selected_quality, new_quality.as_deref())
                == PendingQualityDecision::Keep
            {
                return;
            }
            let (item, idx, start_ms, retried, switch_cmd_at) = pending_restart_target(pending);
            self.drop_warm();
            self.cancel_pending_open();
            self.begin_play(item, idx, start_ms, retried, switch_cmd_at);
            return;
        }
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
            .select(&self.settings.quality, media_hevc_ok())
            .map(|(_, _, name)| name);
        if new_quality.as_deref() == Some(quality.as_str()) {
            return;
        }
        self.drop_warm();
        self.cancel_pending_open();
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
        stop_player_off_core(cur.player);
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
                cur.last_saved_position_ms = position_ms;
            }
        }
    }

    fn save_and_stop_current(&mut self) {
        self.cancel_pending_open();
        if let Some(cur) = self.current.take() {
            save_progress(
                &self.history,
                &self.evt_tx,
                &cur.item,
                cur.duration_ms,
                cur.last_position_ms,
            );
            stop_player_off_core(cur.player);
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
                self.cancel_pending_open();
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

    fn cancel_pending_open(&mut self) {
        self.open_gen.cancel();
        self.pending_open = None;
    }

    fn begin_play(
        &mut self,
        item: FeedItem,
        idx: Option<usize>,
        start_ms: i64,
        retried: bool,
        switch_cmd_at: Option<Instant>,
    ) {
        // 新的目标/重试使之前仍在途的打开结果过期。
        self.cancel_pending_open();
        if item.is_live {
            self.fail_playback(idx, "直播暂不支持播放".to_string());
            return;
        }
        let Some((url, backups, selected_quality)) =
            item.select(&self.settings.quality, media_hevc_ok())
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
        // 冷打开不在 core 线程调用 `Player::start`：生成新代次并交给后台线程，
        // 完成结果经 `InternalEvent::PlayerOpened` 回 core（旧代次/已取消结果丢弃）。
        let gen = self.open_gen.start();
        self.pending_open = Some(PendingOpen {
            gen,
            item,
            idx,
            start_ms,
            retried,
            switch_cmd_at,
            selected_quality,
        });
        // 打开期间即占住目标索引，避免 feed 结果/队列重建把当前目标覆盖或重复起播。
        if let Some(i) = idx {
            self.current_index = Some(i);
        }
        self.playing = false;
        self.ended = false;
        self.pending_switch = None;
        self.emit_playback_state();
        let proxy = self.proxy.clone();
        let tx = self.task_tx.clone();
        let shutdown = self.shutdown_flag.clone();
        let spawned = thread::Builder::new()
            .name("mydouyin-open".to_string())
            .spawn(move || {
                let result = Player::start(&proxy, opts).map_err(|e| e.to_string());
                if shutdown.load(Ordering::Relaxed) {
                    // core 正在退出：直接在本后台线程 drop（off-core）。
                    drop(result);
                    return;
                }
                if let Err(err) = tx.send(InternalEvent::PlayerOpened { gen, result }) {
                    // core 已退出：在该后台线程（off-core）安全 drop Player。
                    drop(err.0);
                }
            });
        if let Err(e) = spawned {
            // 线程启动失败：按一次普通打开失败处理（保留 detail 刷新重试一次逻辑）。
            self.open_gen.cancel();
            if let Some(pending) = self.pending_open.take() {
                self.on_play_failed(
                    pending.item,
                    pending.idx,
                    pending.start_ms,
                    pending.retried,
                    format!("起播失败: {e}"),
                );
            }
        }
    }

    /// 后台打开完成：仅接受当前代次的结果；过期/取消结果在有界外线程丢弃 Player。
    fn handle_player_opened(&mut self, gen: u64, result: Result<Player, String>) {
        if !self.open_gen.take_if_current(gen) {
            discard_player_result(result);
            return;
        }
        let Some(pending) = self.pending_open.take() else {
            discard_player_result(result);
            return;
        };
        if pending.gen != gen {
            discard_player_result(result);
            return;
        }
        match result {
            Ok(player) => {
                // 打开期间设置可能已变化：接管后立即同步当前倍速/音量/静音。
                player.send(PlayerCommand::SetRate(self.settings.default_rate));
                player.send(PlayerCommand::SetVolume(self.settings.volume));
                player.send(PlayerCommand::SetMuted(self.settings.muted));
                let now = Instant::now();
                let duration_ms = pending.item.duration_ms;
                let interaction_item = pending.item.clone();
                self.current = Some(CurrentPlayback {
                    item: pending.item,
                    player,
                    retried: pending.retried,
                    last_position_ms: pending.start_ms,
                    last_saved_at: now,
                    last_saved_position_ms: pending.start_ms,
                    started_at: now,
                    selected_quality: pending.selected_quality,
                    meta: None,
                    video_started_sent: false,
                    duration_ms,
                    resumed_from_ms: pending.start_ms,
                });
                if let Some(i) = pending.idx {
                    self.current_index = Some(i);
                }
                self.begin_interaction(&interaction_item);
                self.playing = true;
                self.ended = false;
                self.exhaustion_notified = false;
                self.pending_switch = pending.switch_cmd_at;
                self.emit_playback_state();
            }
            Err(e) => {
                self.on_play_failed(
                    pending.item,
                    pending.idx,
                    pending.start_ms,
                    pending.retried,
                    format!("起播失败: {e}"),
                );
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
        stop_player_off_core(cur.player);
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
            .select(&self.settings.quality, media_hevc_ok())
            .map(|(_, _, name)| name)
            .unwrap_or_else(|| "智能".to_string());
        let start_ms = self.start_ms_for(&item);
        if let Some(cur) = self.current.take() {
            save_progress(
                &self.history,
                &self.evt_tx,
                &cur.item,
                cur.duration_ms,
                cur.last_position_ms,
            );
            stop_player_off_core(cur.player);
        }
        let now = Instant::now();
        let duration_ms = if meta.duration_ms > 0 {
            meta.duration_ms
        } else {
            item.duration_ms
        };
        let operation_item = item.clone();
        let cur = CurrentPlayback {
            item,
            player,
            retried: false,
            last_position_ms: start_ms,
            last_saved_at: now,
            last_saved_position_ms: start_ms,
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
        self.begin_interaction(&operation_item);
        self.playing = true;
        self.ended = false;
        self.exhaustion_notified = false;
        self.pending_switch = None;
        self.retry_context = None;
        let _ = self.evt_tx.send(started);
        let _ = self.evt_tx.send(CoreEvent::Frame(first_frame));
        self.rebroadcast_cached_danmaku();
        self.maybe_fetch_danmaku();
        self.emit_playback_state();
        if log_switch {
            let elapsed = cmd_at.elapsed();
            eprintln!(
                "switch_ms={} warm=true warm_age_ms={}",
                elapsed.as_millis(),
                started_at.elapsed().as_millis()
            );
        }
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
            // 同视频重播/重试：UI 已按 VideoStarted 清空叠加层，重发已缓存弹幕快照。
            self.rebroadcast_cached_danmaku();
            // VideoStarted 之后（且弹幕开启时）按当前进度拉取当前/下一 32s 窗口。
            self.maybe_fetch_danmaku();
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
        // 播放进度推进时预取当前/下一弹幕窗口（已请求窗口跳过，不阻塞 core）。
        self.maybe_fetch_danmaku();
        // 仅在播放中、位置变化且达到保存间隔时持久化：暂停/结束（仍会收到 250ms
        // Progress 事件）不再每 2s 重复 upsert 与广播 History。
        let due = self.current.as_ref().is_some_and(|c| {
            progress_should_persist(
                self.playing,
                self.ended,
                c.last_saved_at.elapsed(),
                PROGRESS_SAVE_INTERVAL,
                position_ms,
                c.last_saved_position_ms,
            )
        });
        if due {
            if let Some((item, dur)) = self
                .current
                .as_ref()
                .map(|c| (c.item.clone(), c.duration_ms))
            {
                if save_progress(&self.history, &self.evt_tx, &item, dur, position_ms) {
                    if let Some(cur) = self.current.as_mut() {
                        cur.last_saved_at = Instant::now();
                        cur.last_saved_position_ms = position_ms;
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
            cur.last_saved_position_ms = cur.last_position_ms;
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
        // 推荐流仍有在飞抓取/等待重抓时不判定耗尽，避免过滤开关/自动连播切换时
        // 在首屏结果返回前误报“暂无可用视频”。
        if self.fetch_pending || self.reload_queued {
            return;
        }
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
            && self.pending_open.is_none()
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
        let Some((url, backups, _)) = target.select(&self.settings.quality, media_hevc_ok()) else {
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
                if warm_event_is_fatal(&evt) {
                    drop_it = true;
                } else if let PlayerEvent::Error(msg) = evt {
                    // 运行期音频错误只降级静音视频，不丢弃预热会话。
                    eprintln!("warm non-fatal player error ignored: {msg}");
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
        // 关闭时取消在途冷打开，并把已到达的打开结果（含 Player）在有界外线程丢弃，
        // 避免 core 退出时阻塞或泄漏线程/音频端点。
        self.shutdown_flag.store(true, Ordering::Relaxed);
        self.cancel_pending_open();
        while let Ok(evt) = self.task_rx.try_recv() {
            if let InternalEvent::PlayerOpened { result, .. } = evt {
                discard_player_result(result);
            }
        }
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

/// 当前机器是否具备硬件 HEVC 解码能力（OnceLock 缓存；失败安全回退 `false`）。
fn media_hevc_ok() -> bool {
    mydouyin_media::codec::hevc_hardware_available()
}

/// 预热播放器事件是否致命：运行期 `audio:` 错误仅降级静音，视频/打开等错误才丢弃预热。
fn warm_event_is_fatal(evt: &PlayerEvent) -> bool {
    matches!(evt, PlayerEvent::Error(msg) if is_fatal_player_error(msg))
}

/// 发送 Stop 后在后台线程 drop 播放器：避免旧 Player 的有界等待（最长 2.5s）阻塞 core 线程。
fn stop_player_off_core(player: Player) {
    player.send(PlayerCommand::Stop);
    let spawned = thread::Builder::new()
        .name("mydouyin-stop".to_string())
        .spawn(move || drop(player));
    if let Err(e) = spawned {
        eprintln!("stop player thread spawn failed: {e}");
    }
}

/// 在后台线程丢弃过期/取消的打开结果（含已创建的 Player），不阻塞 core 线程。
fn discard_player_result(result: Result<Player, String>) {
    let Ok(player) = result else {
        return;
    };
    let spawned = thread::Builder::new()
        .name("mydouyin-drop".to_string())
        .spawn(move || drop(player));
    if let Err(e) = spawned {
        eprintln!("discard player thread spawn failed: {e}");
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
            Ok(PlayerEvent::Error(e)) if !is_fatal_player_error(&e) => {
                eprintln!("warm non-fatal player error ignored: {e}");
            }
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
            Ok(PlayerEvent::Error(e)) if !is_fatal_player_error(&e) => {
                eprintln!("warm non-fatal player error ignored: {e}");
            }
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
        state.expire_pending_read_verify(Instant::now());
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
            author_uid: format!("uid-{id}"),
            author_sec_uid: String::new(),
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
            aweme_type: 0,
            follow_status: 0,
            liked: false,
            saved: false,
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
    fn warm_audio_error_does_not_discard_prefetch_slot() {
        // 预热播放器收到音频错误：非致命，不丢弃预热会话。
        assert!(!warm_event_is_fatal(&PlayerEvent::Error(
            "audio: WASAPI buffer stalled".to_string()
        )));
        // 视频/打开错误仍然致命，需要丢弃预热并退避重试。
        assert!(warm_event_is_fatal(&PlayerEvent::Error(
            "video: decoder failed".to_string()
        )));
        assert!(!warm_event_is_fatal(&PlayerEvent::Ended));
        assert!(!warm_event_is_fatal(&PlayerEvent::Progress {
            position_ms: 0,
            duration_ms: 0,
        }));
    }

    #[test]
    fn prev_at_head_does_not_fetch_feed() {
        // 队首/无当前目标按 Prev：忽略，不拉取推荐流。
        assert_eq!(next_prev_action(false, -1), NextPrevAction::Ignore);
        assert_eq!(next_prev_action(false, 0), NextPrevAction::Ignore);
        // 队尾按 Next 仍触发补页拉取。
        assert_eq!(next_prev_action(false, 1), NextPrevAction::FetchFeed);
        // 有可播目标：直接切换。
        assert_eq!(next_prev_action(true, 1), NextPrevAction::Switch);
        assert_eq!(next_prev_action(true, -1), NextPrevAction::Switch);
    }

    #[test]
    fn progress_persistence_only_while_playing_and_position_changed() {
        let interval = PROGRESS_SAVE_INTERVAL;
        // 正常播放且位置变化且到期：持久化。
        assert!(progress_should_persist(
            true, false, interval, interval, 5_000, 2_000
        ));
        // 暂停：即便到期且位置不同也不写库。
        assert!(!progress_should_persist(
            false, false, interval, interval, 5_000, 2_000
        ));
        // 已结束：不写库。
        assert!(!progress_should_persist(
            true, true, interval, interval, 5_000, 2_000
        ));
        // 未到保存间隔：不写库。
        assert!(!progress_should_persist(
            true,
            false,
            Duration::from_secs(1),
            interval,
            5_000,
            2_000
        ));
        // 位置未变化（暂停中/重复 Progress）：不写库。
        assert!(!progress_should_persist(
            true, false, interval, interval, 2_000, 2_000
        ));
    }

    #[test]
    fn open_generation_discards_stale_and_cancels_on_next() {
        let mut gen = OpenGeneration::default();
        let first = gen.start();
        // 打开中收到 Next：再次 start 生成新代次，旧目标结果失效。
        let second = gen.start();
        assert_ne!(first, second);
        assert!(
            !gen.take_if_current(first),
            "stale open result must be discarded"
        );
        // 最新代次结果被接受，且重复到达不再接受。
        assert!(gen.take_if_current(second));
        assert!(!gen.take_if_current(second));
        // cancel（Shutdown/清理）：在途结果全部过期。
        let third = gen.start();
        gen.cancel();
        assert!(!gen.take_if_current(third));
    }

    #[test]
    fn quality_change_during_pending_open_cancels_and_restarts_with_new_quality() {
        let mut target = item("v1", false, false);
        target.play_url = "https://v.example/v1-h264".to_string();
        target.qualities = vec![
            Quality {
                name: "720P".to_string(),
                codec: VideoCodec::H264,
                url: "https://v.example/v1-720".to_string(),
                backup_urls: Vec::new(),
                size: 100,
                width: 1280,
                height: 720,
            },
            Quality {
                name: "1080P".to_string(),
                codec: VideoCodec::H264,
                url: "https://v.example/v1-1080".to_string(),
                backup_urls: Vec::new(),
                size: 200,
                width: 1920,
                height: 1080,
            },
        ];

        // 在途打开按旧偏好选到 720P。
        let old_quality = target
            .select("720P", false)
            .map(|(_, _, name)| name)
            .expect("720P must be selectable");
        assert_eq!(old_quality, "720P");

        // 打开中切换到 1080P：必须重启，而不是静默丢弃变更。
        let new_quality = target.select("1080P", false).map(|(_, _, name)| name);
        assert_eq!(
            pending_quality_decision(&old_quality, new_quality.as_deref()),
            PendingQualityDecision::Restart
        );
        // 偏好变化但回落到同一档：保留在途打开，不无谓重启。
        assert_eq!(
            pending_quality_decision("720P", Some("720P")),
            PendingQualityDecision::Keep
        );
        // 无可用档位：仍需重启以走失败/重试路径。
        assert_eq!(
            pending_quality_decision("720P", None),
            PendingQualityDecision::Restart
        );

        let mut gen = OpenGeneration::default();
        let old_gen = gen.start();
        let switch_at = Instant::now();
        let pending = PendingOpen {
            gen: old_gen,
            item: target.clone(),
            idx: Some(3),
            start_ms: 12_345,
            retried: true,
            switch_cmd_at: Some(switch_at),
            selected_quality: old_quality,
        };

        // 重启沿用目标索引/起播位置/重试标记/切换计时，并按新清晰度重新选档。
        let (restarted_item, idx, start_ms, retried, switch_cmd_at) =
            pending_restart_target(&pending);
        assert_eq!(restarted_item.id, "v1");
        assert_eq!(idx, Some(3));
        assert_eq!(start_ms, 12_345);
        assert!(retried);
        assert_eq!(switch_cmd_at, Some(switch_at));
        assert_eq!(
            restarted_item
                .select("1080P", false)
                .map(|(_, _, name)| name)
                .as_deref(),
            Some("1080P")
        );

        // 取消旧代次后重新 start：旧结果过期丢弃，新代次成为唯一有效打开。
        gen.cancel();
        let new_gen = gen.start();
        assert!(
            !gen.take_if_current(old_gen),
            "cancelled pending open must be discarded"
        );
        assert!(gen.take_if_current(new_gen));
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
    fn registry_close_always_drains_even_without_cached_page() {
        let mut reg = PageRegistry::new();
        assert!(!reg.is_draining("s1"));
        // 无缓存页面也进入 draining，防止 close 返回后后台线程新建宿主。
        let page = reg.begin_close("s1", 1);
        assert!(page.is_none());
        assert!(reg.is_draining("s1"));
        assert!(reg.creation_blocked("s1"));
        assert!(!reg.is_draining("s2"));
        // 关闭完成才清除 draining。
        assert!(reg.finish_close("s1", 1));
        assert!(!reg.is_draining("s1"));
        assert!(!reg.creation_blocked("s1"));
        // 过期 token 不得清除新的 draining 标记。
        reg.begin_close("s1", 2);
        assert!(!reg.finish_close("s1", 1));
        assert!(reg.is_draining("s1"));
        assert!(reg.finish_close("s1", 2));
        assert!(!reg.is_draining("s1"));
    }

    #[test]
    fn registry_drain_waits_for_inflight_opening_and_aborted_creation_clears() {
        let mut reg = PageRegistry::new();
        // 在途创建开始后，生命周期 close 标记 draining。
        reg.begin_opening("s1");
        reg.begin_close("s1", 10);
        assert!(reg.is_draining("s1"));
        assert!(reg.creation_blocked("s1"));
        // 关闭任务先完成：draining 仍保持（在途创建尚未退出）。
        assert!(!reg.finish_close("s1", 10));
        assert!(reg.is_draining("s1"));
        // 创建者看到 draining 后关闭新宿主并结束 opening：此时才真正清空。
        assert!(reg.finish_opening("s1"));
        assert!(!reg.is_draining("s1"));
        assert!(!reg.creation_blocked("s1"));
        // 反向顺序：创建者先结束 opening，关闭任务后完成才清除。
        reg.begin_opening("s1");
        reg.begin_close("s1", 11);
        assert!(!reg.finish_opening("s1"));
        assert!(reg.is_draining("s1"));
        assert!(reg.finish_close("s1", 11));
        assert!(!reg.is_draining("s1"));
    }

    #[test]
    fn registry_multiple_close_tokens_all_must_finish() {
        let mut reg = PageRegistry::new();
        reg.begin_close("s1", 1);
        // 重复关闭（例如切换期间又触发 OpenLogin）不得用新 token 覆盖旧 token。
        reg.begin_close("s1", 2);
        assert!(!reg.finish_close("s1", 1));
        assert!(reg.is_draining("s1"));
        assert!(reg.finish_close("s1", 2));
        assert!(!reg.is_draining("s1"));
    }

    #[test]
    fn registry_cleanup_ready_waits_for_other_close_tokens_and_openings() {
        let mut reg = PageRegistry::new();
        reg.begin_close("s1", 1);
        assert!(reg.cleanup_ready("s1", 1));
        reg.begin_close("s1", 2);
        // 另一个关闭 token 未完成时不安全删除目录。
        assert!(!reg.cleanup_ready("s1", 1));
        assert!(!reg.cleanup_ready("s1", 2));
        assert!(!reg.finish_close("s1", 2));
        assert!(reg.cleanup_ready("s1", 1));
        // 在途创建未退出时仍不安全。
        reg.begin_opening("s1");
        assert!(!reg.cleanup_ready("s1", 1));
        reg.finish_opening("s1");
        assert!(reg.cleanup_ready("s1", 1));
        // 未登记 draining（已排空）也视为安全（幂等）。
        let mut reg2 = PageRegistry::new();
        assert!(reg2.cleanup_ready("other", 9));
        reg2.begin_close("other", 9);
        assert!(reg2.finish_close("other", 9));
        assert!(reg2.cleanup_ready("other", 9));
    }

    #[test]
    fn registry_login_reservation_blocks_creation_but_not_drain_wait() {
        let mut reg = PageRegistry::new();
        reg.reserve("s1");
        assert!(reg.creation_blocked("s1"));
        // 登录保留自身不表现为 draining（登录线程 wait_for_drain 不会被自己的保留阻塞）。
        assert!(!reg.is_draining("s1"));
        reg.release("s1");
        assert!(!reg.creation_blocked("s1"));
        // 关闭 + 登录保留同时存在：关闭清除后仍因保留拒绝创建。
        reg.reserve("s1");
        reg.begin_close("s1", 3);
        assert!(reg.finish_close("s1", 3));
        assert!(!reg.is_draining("s1"));
        assert!(reg.creation_blocked("s1"));
        reg.release("s1");
        assert!(!reg.creation_blocked("s1"));
    }

    #[test]
    fn read_verify_start_guard_rejects_login_busy_before_opening_window() {
        assert_eq!(read_verify_start_guard(false, false, false, true), Ok(()));
        assert_eq!(
            read_verify_start_guard(true, false, false, true),
            Err(MSG_VERIFY_BUSY)
        );
        // 登录/导入进行中：拒绝读取验证（不打开窗口/不占用验证槽）。
        assert_eq!(
            read_verify_start_guard(false, true, false, true),
            Err(MSG_WRITE_LOGIN_BUSY)
        );
        assert_eq!(
            read_verify_start_guard(false, false, true, true),
            Err(MSG_PAGE_DRAINING)
        );
        assert_eq!(
            read_verify_start_guard(false, false, false, false),
            Err(MSG_READ_CANCELLED)
        );
    }

    #[test]
    fn pending_read_verify_matches_token_and_expires() {
        let now = Instant::now();
        let pending = PendingVerification::Read {
            session: "s1".into(),
            generation: 3,
            token: 42,
            cancel: Arc::new(AtomicBool::new(false)),
            expires_at: now + Duration::from_secs(10),
        };
        assert!(pending.matches_read("s1", 3, 42));
        // 过期 token/会话/代次不得匹配（过期 Abort 不能清掉新的验证）。
        assert!(!pending.matches_read("s1", 3, 41));
        assert!(!pending.matches_read("s1", 2, 42));
        assert!(!pending.matches_read("s2", 3, 42));
        assert!(!pending.read_expired(now + Duration::from_secs(9)));
        assert!(pending.read_expired(now + Duration::from_secs(10)));
        let write_pending = PendingVerification::Write {
            session: "s1".into(),
            generation: 3,
            ctx: WriteContext::Danmaku {
                video_id: "v".into(),
                text: "t".into(),
                at_ms: 0,
                uid: "u".into(),
            },
            request: VerificationRequest {
                kind: VerifyKind::Captcha,
                scene: String::new(),
                decision: String::new(),
                url: None,
                probe_path_query: WRITE_CAPTCHA_PROBE_PATH_QUERY.to_string(),
                pending: PendingWrite {
                    request: WriteRequest::form(
                        "/x",
                        String::new(),
                        String::new(),
                        mydouyin_api::web::WriteKind::Like,
                        1,
                    ),
                    resend_js: String::new(),
                },
            },
            cancel: Arc::new(AtomicBool::new(false)),
        };
        assert!(!write_pending.matches_read("s1", 3, 42));
        assert!(!write_pending.read_expired(now + Duration::from_secs(1000)));
    }

    #[test]
    fn read_window_extends_only_after_verified_successful_retry() {
        // 验证窗口关闭后：重试失败/被取消不开启窗口；仅重试成功才延长。
        assert!(!read_done_extends_window(false, true));
        assert!(!read_done_extends_window(true, false));
        assert!(!read_done_extends_window(false, false));
        assert!(read_done_extends_window(true, true));
        assert_eq!(MSG_VERIFY_PASSED_RETRYING, "验证已通过，正在重试");
    }

    #[test]
    fn danmaku_verify_backfill_waits_for_verified_success_not_window_close() {
        // 验证窗口关闭（ok=true）后不立即回填，避免未通过验证时再次弹窗循环。
        assert_eq!(read_verify_danmaku_backfill(true), DanmakuBackfill::None);
        // 验证超时/失败：仅补拉未标记窗口（不重置已请求记录）。
        assert_eq!(
            read_verify_danmaku_backfill(false),
            DanmakuBackfill::UnmarkedWindows
        );
        // 只有验证后的重试读取成功才回填未标记窗口。
        assert_eq!(
            read_done_danmaku_backfill(true, true),
            DanmakuBackfill::UnmarkedWindows
        );
        assert_eq!(
            read_done_danmaku_backfill(true, false),
            DanmakuBackfill::None
        );
        assert_eq!(
            read_done_danmaku_backfill(false, true),
            DanmakuBackfill::None
        );
    }

    #[test]
    fn read_results_queue_is_bounded_dropping_oldest() {
        let mut q: VecDeque<(ReadPurpose, Result<Vec<u8>, String>)> = VecDeque::new();
        push_read_result_bounded(&mut q, (ReadPurpose::Emojis, Ok(vec![0])), 3);
        push_read_result_bounded(&mut q, (ReadPurpose::Emojis, Ok(vec![1])), 3);
        push_read_result_bounded(&mut q, (ReadPurpose::Emojis, Ok(vec![2])), 3);
        assert_eq!(q.len(), 3);
        push_read_result_bounded(&mut q, (ReadPurpose::Emojis, Ok(vec![3])), 3);
        assert_eq!(q.len(), 3);
        let values: Vec<u8> = q.iter().map(|(_, r)| r.as_ref().unwrap()[0]).collect();
        assert_eq!(values, vec![1, 2, 3], "oldest result dropped on overflow");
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

    fn snap(
        aweme_id: &str,
        liked: bool,
        saved: bool,
        follow_status: i64,
        like_count: i64,
    ) -> InteractionSnapshot {
        InteractionSnapshot {
            aweme_id: aweme_id.to_string(),
            liked,
            saved,
            follow_status,
            like_count,
        }
    }

    fn follow_reply(status: i64) -> WriteReply {
        WriteReply {
            http: 200,
            code: Some(0),
            text: format!("{{\"status_code\":0,\"follow_status\":{status}}}"),
            ..Default::default()
        }
    }

    #[test]
    fn optimistic_interaction_toggles_like_collect_follow() {
        // 点赞：false→true 计数 +1；再点 true→false 计数 -1。
        let before = snap("v1", false, false, 0, 10);
        let (next, desired) = optimistic_interaction(&before, InteractionToggle::Like);
        assert!(desired);
        assert_eq!(next, snap("v1", true, false, 0, 11));
        let (back, desired) = optimistic_interaction(&next, InteractionToggle::Like);
        assert!(!desired);
        assert_eq!(back, before);

        // 计数为 0 时取消点赞不低于 0。
        let zero = snap("v1", true, false, 0, 0);
        let (next, desired) = optimistic_interaction(&zero, InteractionToggle::Like);
        assert!(!desired);
        assert_eq!(next.like_count, 0);

        // 收藏：saved 取反，其它字段不变。
        let (next, desired) = optimistic_interaction(&before, InteractionToggle::Collect);
        assert!(desired);
        assert_eq!(next, snap("v1", false, true, 0, 10));
        let (back, desired) = optimistic_interaction(&next, InteractionToggle::Collect);
        assert!(!desired);
        assert_eq!(back, before);

        // 关注：0→关注(1)，1→取消(0)，2（互关）→取消(0)。
        let (next, desired) = optimistic_interaction(&before, InteractionToggle::Follow);
        assert!(desired);
        assert_eq!(next.follow_status, 1);
        let followed = next;
        let (next, desired) = optimistic_interaction(&followed, InteractionToggle::Follow);
        assert!(!desired);
        assert_eq!(next.follow_status, 0);
        let mutual = snap("v1", false, false, 2, 10);
        let (next, desired) = optimistic_interaction(&mutual, InteractionToggle::Follow);
        assert!(!desired);
        assert_eq!(next.follow_status, 0);
    }

    #[test]
    fn apply_interaction_success_like_and_collect() {
        let before = snap("v1", false, false, 0, 10);
        let reply = WriteReply::default();

        // 点赞成功：保持 liked=desired，计数按 before 调整（即使当前被回滚也不重复加）。
        let mut current = snap("v1", true, false, 0, 11);
        let ctx = WriteContext::Like {
            aweme_id: "v1".into(),
            desired: true,
            before: before.clone(),
        };
        assert_eq!(
            apply_interaction_success(&mut current, &ctx, &reply),
            Ok(())
        );
        assert_eq!(current, snap("v1", true, false, 0, 11));
        // 取消点赞成功。
        let mut current = snap("v1", false, false, 0, 10);
        let ctx = WriteContext::Like {
            aweme_id: "v1".into(),
            desired: false,
            before: snap("v1", true, false, 0, 11),
        };
        assert_eq!(
            apply_interaction_success(&mut current, &ctx, &reply),
            Ok(())
        );
        assert_eq!(current, snap("v1", false, false, 0, 10));

        // 收藏成功。
        let mut current = snap("v1", false, true, 0, 10);
        let ctx = WriteContext::Collect {
            aweme_id: "v1".into(),
            aweme_type: 68,
            desired: true,
            before: before.clone(),
        };
        assert_eq!(
            apply_interaction_success(&mut current, &ctx, &reply),
            Ok(())
        );
        assert!(current.saved);

        // 非当前视频的写成功不覆盖当前快照。
        let mut current = snap("v2", false, false, 0, 5);
        let ctx = WriteContext::Like {
            aweme_id: "v1".into(),
            desired: true,
            before: before.clone(),
        };
        assert_eq!(
            apply_interaction_success(&mut current, &ctx, &reply),
            Ok(())
        );
        assert_eq!(current, snap("v2", false, false, 0, 5));
    }

    #[test]
    fn apply_interaction_success_follow_validates_reply_and_rolls_back_on_mismatch() {
        let before = snap("v1", false, false, 0, 10);
        let ctx = WriteContext::Follow {
            aweme_id: "v1".into(),
            author_uid: "u1".into(),
            desired: true,
            before: before.clone(),
        };

        // 期望关注：回复 follow_status=2（互关）合法。
        let mut current = snap("v1", false, false, 1, 10);
        assert_eq!(
            apply_interaction_success(&mut current, &ctx, &follow_reply(2)),
            Ok(())
        );
        assert_eq!(current.follow_status, 2);

        // 期望关注但回复 follow_status=0：校验失败 → 仅回滚 follow_status，
        // 其它字段（如并发收藏成功）保持不变。
        let mut current = snap("v1", false, true, 1, 10);
        let err = apply_interaction_success(&mut current, &ctx, &follow_reply(0)).unwrap_err();
        assert_eq!(err, "抖音未更新关注状态");
        // 校验失败本身不改状态。
        assert_eq!(current, snap("v1", false, true, 1, 10));
        assert!(rollback_interaction(&mut current, &ctx));
        assert_eq!(current, snap("v1", false, true, 0, 10));

        // 非法/缺失 follow_status 均校验失败。
        let mut current = snap("v1", false, false, 1, 10);
        assert!(apply_interaction_success(&mut current, &ctx, &follow_reply(9)).is_err());
        let empty_reply = WriteReply {
            http: 200,
            code: Some(0),
            text: "{\"status_code\":0}".into(),
            ..Default::default()
        };
        assert!(apply_interaction_success(&mut current, &ctx, &empty_reply).is_err());
        let bad_json = WriteReply {
            http: 200,
            code: Some(0),
            text: "not json".into(),
            ..Default::default()
        };
        assert!(apply_interaction_success(&mut current, &ctx, &bad_json).is_err());

        // 期望取消关注：回复 0 成功，回复 1 失败。
        let unfollow = WriteContext::Follow {
            aweme_id: "v1".into(),
            author_uid: "u1".into(),
            desired: false,
            before: snap("v1", false, false, 1, 10),
        };
        let mut current = snap("v1", false, false, 0, 10);
        assert_eq!(
            apply_interaction_success(&mut current, &unfollow, &follow_reply(0)),
            Ok(())
        );
        assert_eq!(current.follow_status, 0);
        let mut current = snap("v1", false, false, 0, 10);
        assert!(apply_interaction_success(&mut current, &unfollow, &follow_reply(1)).is_err());
    }

    #[test]
    fn rollback_restores_owned_fields_and_ignores_other_video() {
        let before = snap("v1", false, false, 0, 10);
        let like_ctx = WriteContext::Like {
            aweme_id: "v1".into(),
            desired: true,
            before: before.clone(),
        };

        // 字段级回滚：仅恢复 liked/like_count，不覆盖并发收藏/关注字段。
        let mut current = snap("v1", true, true, 2, 11);
        assert!(rollback_interaction(&mut current, &like_ctx));
        assert_eq!(current, snap("v1", false, true, 2, 10));

        // 已切换视频：不回滚当前快照。
        let mut other = snap("v2", true, false, 1, 3);
        assert!(!rollback_interaction(&mut other, &like_ctx));
        assert_eq!(other, snap("v2", true, false, 1, 3));

        // 当前字段已被兄弟操作改写（不再等于乐观期望）：不回滚。
        let mut stale = snap("v1", false, false, 0, 10);
        assert!(!rollback_interaction(&mut stale, &like_ctx));
        assert_eq!(stale, snap("v1", false, false, 0, 10));

        // Unconfirmed 视为失败（不改状态、不乐观成功），由回滚路径恢复 before。
        let unconfirmed =
            WriteFailure::Unconfirmed(crate::write::MSG_WRITE_UNCONFIRMED.to_string());
        let msg = crate::verify::write_failure_message(&unconfirmed);
        assert_eq!(msg, crate::write::MSG_WRITE_UNCONFIRMED);
        let mut current = snap("v1", true, false, 0, 11);
        assert!(rollback_interaction(&mut current, &like_ctx));
        assert_eq!(current, snap("v1", false, false, 0, 10));
    }

    #[test]
    fn collect_success_then_like_rollback_keeps_saved() {
        let initial = snap("v1", false, false, 0, 10);
        let reply = WriteReply::default();

        // 1. 先收藏：乐观 saved=true 后写成功。
        let collect_ctx = WriteContext::Collect {
            aweme_id: "v1".into(),
            aweme_type: 0,
            desired: true,
            before: initial.clone(),
        };
        let (mut current, _) = optimistic_interaction(&initial, InteractionToggle::Collect);
        assert_eq!(
            apply_interaction_success(&mut current, &collect_ctx, &reply),
            Ok(())
        );
        assert_eq!(current, snap("v1", false, true, 0, 10));

        // 2. 再点赞：乐观 liked=true/count=11 后写失败回滚。
        let like_ctx = WriteContext::Like {
            aweme_id: "v1".into(),
            desired: true,
            before: current.clone(),
        };
        let (next, _) = optimistic_interaction(&current, InteractionToggle::Like);
        current = next;
        assert_eq!(current, snap("v1", true, true, 0, 11));
        assert!(rollback_interaction(&mut current, &like_ctx));

        // 点赞回滚只恢复 liked/like_count；已成功收藏的 saved 保持 true。
        assert_eq!(current, snap("v1", false, true, 0, 10));
    }

    #[test]
    fn like_success_then_collect_rollback_keeps_like() {
        let initial = snap("v1", false, false, 0, 10);
        let reply = WriteReply::default();

        // 1. 先点赞：乐观 liked=true/count=11 后写成功。
        let like_ctx = WriteContext::Like {
            aweme_id: "v1".into(),
            desired: true,
            before: initial.clone(),
        };
        let (mut current, _) = optimistic_interaction(&initial, InteractionToggle::Like);
        assert_eq!(
            apply_interaction_success(&mut current, &like_ctx, &reply),
            Ok(())
        );
        assert_eq!(current, snap("v1", true, false, 0, 11));

        // 2. 再收藏：乐观 saved=true 后写失败回滚。
        let collect_ctx = WriteContext::Collect {
            aweme_id: "v1".into(),
            aweme_type: 0,
            desired: true,
            before: current.clone(),
        };
        let (next, _) = optimistic_interaction(&current, InteractionToggle::Collect);
        current = next;
        assert_eq!(current, snap("v1", true, true, 0, 11));
        assert!(rollback_interaction(&mut current, &collect_ctx));

        // 收藏回滚只恢复 saved；已成功点赞的 liked/like_count 保持不变。
        assert_eq!(current, snap("v1", true, false, 0, 11));
    }

    #[test]
    fn stale_success_is_skipped_when_current_field_changed() {
        let before = snap("v1", false, false, 0, 10);
        let reply = WriteReply::default();

        // Like：期望点赞，但当前已被后续操作改回未点赞（计数回落）→ 跳过不覆盖。
        let like_ctx = WriteContext::Like {
            aweme_id: "v1".into(),
            desired: true,
            before: before.clone(),
        };
        let mut current = snap("v1", false, false, 0, 10);
        assert_eq!(
            apply_interaction_success(&mut current, &like_ctx, &reply),
            Ok(())
        );
        assert_eq!(current, snap("v1", false, false, 0, 10));

        // Like：liked 等于 desired 但计数已被改变 → 同样跳过。
        let mut current = snap("v1", true, true, 0, 99);
        assert_eq!(
            apply_interaction_success(&mut current, &like_ctx, &reply),
            Ok(())
        );
        assert_eq!(current, snap("v1", true, true, 0, 99));

        // Collect：期望收藏但当前仍为未收藏 → 跳过。
        let collect_ctx = WriteContext::Collect {
            aweme_id: "v1".into(),
            aweme_type: 0,
            desired: true,
            before: before.clone(),
        };
        let mut current = snap("v1", false, false, 0, 10);
        assert_eq!(
            apply_interaction_success(&mut current, &collect_ctx, &reply),
            Ok(())
        );
        assert_eq!(current, snap("v1", false, false, 0, 10));

        // Follow：期望关注但当前已被后续操作改成未关注 → 跳过（回复合法也不覆盖）。
        let follow_ctx = WriteContext::Follow {
            aweme_id: "v1".into(),
            author_uid: "u1".into(),
            desired: true,
            before: before.clone(),
        };
        let mut current = snap("v1", false, false, 0, 10);
        assert_eq!(
            apply_interaction_success(&mut current, &follow_ctx, &follow_reply(2)),
            Ok(())
        );
        assert_eq!(current, snap("v1", false, false, 0, 10));
    }

    #[test]
    fn interaction_need_login_message_is_chinese_and_mentions_account_menu() {
        assert!(MSG_INTERACTION_NEED_LOGIN.contains("请先登录"));
        assert!(MSG_INTERACTION_NEED_LOGIN.contains("账号菜单"));
        assert!(!MSG_INTERACTION_NEED_LOGIN.contains("http"));
        assert!(!MSG_INTERACTION_NEED_LOGIN
            .to_ascii_lowercase()
            .contains("cookie="));
    }

    #[test]
    fn interaction_for_item_resets_on_switch_and_preserves_same_video() {
        let mut first = item("v1", false, false);
        first.likes = 7;
        first.liked = true;
        first.saved = false;
        first.follow_status = 2;

        let init = interaction_for_item(None, &first);
        assert_eq!(init, snap("v1", true, false, 2, 7));

        // 同一视频（清晰度切换/详情重试）：保留当前会话状态，不被 FeedItem 旧值覆盖。
        let session = snap("v1", false, true, 0, 6);
        assert_eq!(interaction_for_item(Some(&session), &first), session);

        // 切换视频：按新条目重新初始化。
        let mut second = item("v2", false, false);
        second.likes = 3;
        assert_eq!(
            interaction_for_item(Some(&session), &second),
            snap("v2", false, false, 0, 3)
        );
    }

    fn png_header(w: u32, h: u32) -> Vec<u8> {
        let mut v = vec![
            0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 13, b'I', b'H', b'D', b'R',
        ];
        v.extend_from_slice(&w.to_be_bytes());
        v.extend_from_slice(&h.to_be_bytes());
        v
    }

    fn draft(text: &str, image: Option<ImageAttachment>) -> CommentDraft {
        CommentDraft {
            video_id: "v1".into(),
            text: text.into(),
            reply_id: None,
            reply_to_reply_id: None,
            mentions: Vec::new(),
            image,
        }
    }

    #[test]
    fn validate_comment_draft_checks_video_text_and_image() {
        // 空视频 ID。
        let mut d = draft("hi", None);
        d.video_id = "  ".into();
        assert_eq!(
            validate_comment_draft(&d).unwrap_err(),
            MSG_COMMENT_PUBLISH_NO_VIDEO
        );
        // 文本与图片均为空。
        let err = validate_comment_draft(&draft("   ", None)).unwrap_err();
        assert_eq!(err, MSG_COMMENT_PUBLISH_EMPTY);
        assert_eq!(MSG_COMMENT_PUBLISH_EMPTY, "请输入评论内容或添加图片");

        // 正文去首尾空白，回复/提及字段保留。
        let mut d = draft("  你好 @小明  ", None);
        d.reply_id = Some("c1".into());
        d.reply_to_reply_id = Some("c2".into());
        d.mentions = vec![PublishMention {
            user_id: "2".into(),
            sec_uid: "sec-m".into(),
            nickname: "小明".into(),
        }];
        let out = validate_comment_draft(&d).unwrap();
        assert_eq!(out.text, "你好 @小明");
        assert_eq!(out.reply_id.as_deref(), Some("c1"));
        assert_eq!(out.reply_to_reply_id.as_deref(), Some("c2"));
        assert_eq!(out.mentions.len(), 1);

        // 仅图片（合法 PNG 头）允许空正文。
        let img = ImageAttachment {
            data: png_header(2, 3),
            file_name: "a.png".into(),
            pasted: true,
        };
        let out = validate_comment_draft(&draft("   ", Some(img.clone()))).unwrap();
        assert_eq!(out.text, "");
        assert_eq!(out.image, Some(img));

        // 空图片内容。
        let empty = ImageAttachment {
            data: Vec::new(),
            file_name: "a.png".into(),
            pasted: false,
        };
        assert_eq!(
            validate_comment_draft(&draft("hi", Some(empty))).unwrap_err(),
            MSG_IMAGE_EMPTY
        );
        // 超过 10MB。
        let big = ImageAttachment {
            data: vec![0u8; MAX_COMMENT_IMAGE_BYTES + 1],
            file_name: "big.png".into(),
            pasted: false,
        };
        assert_eq!(
            validate_comment_draft(&draft("hi", Some(big))).unwrap_err(),
            MSG_IMAGE_TOO_LARGE
        );
        assert_eq!(MSG_IMAGE_TOO_LARGE, "图片超过 10MB，抖音不支持上传");
        // 格式不支持。
        let bad = ImageAttachment {
            data: b"not an image".to_vec(),
            file_name: "a.txt".into(),
            pasted: false,
        };
        assert_eq!(
            validate_comment_draft(&draft("hi", Some(bad))).unwrap_err(),
            "不支持的图片格式或图片已损坏"
        );
    }

    #[test]
    fn published_comment_parsing_falls_back_and_maps_errors() {
        let ok = published_comment_from_reply(
            r#"{"status_code":0,"comment":{"cid":"c1","text":"返回文本"}}"#,
            "草稿",
        )
        .unwrap();
        assert_eq!(
            ok,
            PublishedComment {
                id: "c1".into(),
                text: "返回文本".into()
            }
        );

        // 缺 comment 或 text 为空：使用草稿文本兜底。
        let fallback = published_comment_from_reply(r#"{"status_code":0}"#, "草稿文本").unwrap();
        assert_eq!(fallback.id, "");
        assert_eq!(fallback.text, "草稿文本");
        let empty_text = published_comment_from_reply(
            r#"{"status_code":0,"comment":{"cid":"c2","text":""}}"#,
            "草稿",
        )
        .unwrap();
        assert_eq!(empty_text.text, "草稿");

        // code 8 → 需登录提示；业务错误保留 status_msg；非 JSON → 未确认提示。
        assert_eq!(
            published_comment_from_reply(r#"{"status_code":8}"#, "x").unwrap_err(),
            "抖音说没登录，请重新扫码登录"
        );
        assert_eq!(
            published_comment_from_reply(r#"{"status_code":5,"status_msg":"评论太频繁"}"#, "x")
                .unwrap_err(),
            "评论太频繁"
        );
        assert_eq!(
            published_comment_from_reply("<html>", "x").unwrap_err(),
            MSG_COMMENT_UNCONFIRMED
        );
    }

    #[test]
    fn publish_failure_messages_and_reload_policy() {
        // Refused 带服务端消息优先展示；无消息回退 HTTP 文案。
        assert_eq!(
            publish_failure_message(&WriteFailure::Refused {
                http: 200,
                text: "评论太频繁".into()
            }),
            "评论太频繁"
        );
        assert_eq!(
            publish_failure_message(&WriteFailure::Refused {
                http: 500,
                text: "".into()
            }),
            "抖音拒绝了评论（HTTP 500）"
        );
        // Web 失败原样透出（图片上传/获取凭证错误）。
        assert_eq!(
            publish_failure_message(&WriteFailure::Web("图片上传失败（申请）".into())),
            "图片上传失败（申请）"
        );
        assert_eq!(
            publish_failure_message(&WriteFailure::NeedLogin),
            "抖音说没登录，请重新扫码登录"
        );
        assert_eq!(
            publish_failure_message(&WriteFailure::Unconfirmed(
                MSG_COMMENT_UNCONFIRMED.to_string()
            )),
            MSG_COMMENT_UNCONFIRMED
        );
        assert_eq!(
            publish_failure_message(&WriteFailure::NotSigned),
            write_failure_message(&WriteFailure::NotSigned)
        );
        // 服务端业务消息过长时截断到 200 字。
        assert_eq!(
            publish_failure_message(&WriteFailure::Refused {
                http: 200,
                text: "错".repeat(300)
            })
            .chars()
            .count(),
            200
        );
        // 续接重发模糊失败（重试耗尽/未确认）与首次发布一致：提示先刷新确认，不提示“稍后重试”。
        assert_eq!(
            publish_failure_message(&WriteFailure::RetriesExhausted(
                "抖音没接受（HTTP 502）：<html>bad gateway</html>".into()
            )),
            MSG_COMMENT_UNCONFIRMED
        );
        assert_eq!(
            publish_failure_message(&WriteFailure::Unconfirmed(
                crate::write::MSG_WRITE_UNCONFIRMED.to_string()
            )),
            MSG_COMMENT_UNCONFIRMED
        );
        // 非发布写操作的歧义失败仍用通用文案。
        assert_eq!(
            write_failure_message(&WriteFailure::RetriesExhausted(
                "抖音没接受（HTTP 502）：x".into()
            )),
            "操作失败，请稍后重试"
        );

        assert!(MSG_COMMENT_PUBLISH_NEED_LOGIN.contains("请先登录"));
        assert!(MSG_COMMENT_PUBLISH_BUSY.contains("正在发布评论"));

        // 仅在评论面板打开且展示同一视频时重载第一页。
        assert!(should_apply_published_to_comments(true, "v1", "v1"));
        assert!(!should_apply_published_to_comments(false, "v1", "v1"));
        assert!(!should_apply_published_to_comments(true, "v1", "v2"));
    }

    fn dm(at_ms: i64, text: &str) -> Danmaku {
        Danmaku {
            at_ms,
            text: text.to_string(),
        }
    }

    #[test]
    fn danmaku_window_plan_prefetches_current_and_next_and_respects_switches() {
        assert_eq!(danmaku_window_start(-5), 0);
        assert_eq!(danmaku_window_start(0), 0);
        assert_eq!(danmaku_window_start(31_999), 0);
        assert_eq!(danmaku_window_start(32_000), 32_000);
        assert_eq!(danmaku_window_start(70_000), 64_000);

        let none = HashSet::new();
        // 起点在当前窗口：预取当前 + 下一窗口。
        assert_eq!(
            danmaku_fetch_plan(true, "v1", 1_000, 64_000, &none),
            vec![(0, 32_000), (32_000, 64_000)]
        );
        // 跨入下一窗口：请求下一 + 再下一。
        assert_eq!(
            danmaku_fetch_plan(true, "v1", 32_000, 96_000, &none),
            vec![(32_000, 64_000), (64_000, 96_000)]
        );
        // 窗口边界前 1ms 仍属当前窗口。
        assert_eq!(
            danmaku_fetch_plan(true, "v1", 31_999, 0, &none),
            vec![(0, 32_000), (32_000, 64_000)]
        );

        // 已请求窗口跳过（不重复拉取）。
        let mut requested = HashSet::new();
        requested.insert(0i64);
        assert_eq!(
            danmaku_fetch_plan(true, "v1", 1_000, 0, &requested),
            vec![(32_000, 64_000)]
        );
        requested.insert(32_000);
        assert!(danmaku_fetch_plan(true, "v1", 1_000, 0, &requested).is_empty());

        // 已知时长：跳过起点 >= 时长的窗口。
        assert_eq!(
            danmaku_fetch_plan(true, "v1", 0, 30_000, &none),
            vec![(0, 32_000)]
        );
        assert_eq!(
            danmaku_fetch_plan(true, "v1", 32_000, 40_000, &none),
            vec![(32_000, 64_000)]
        );
        // 进度略超时长仍在最后一个有效窗口内；远超时长不再拉取。
        assert_eq!(
            danmaku_fetch_plan(true, "v1", 40_000, 40_000, &none),
            vec![(32_000, 64_000)]
        );
        assert!(danmaku_fetch_plan(true, "v1", 70_000, 40_000, &none).is_empty());

        // 设置开关/无视频：停止拉取。
        assert!(danmaku_fetch_plan(false, "v1", 0, 64_000, &none).is_empty());
        assert!(danmaku_fetch_plan(true, "", 0, 64_000, &none).is_empty());
        assert!(danmaku_fetch_plan(true, "   ", 0, 64_000, &none).is_empty());
        // 重新开启（清空 requested 后）会重新拉取当前窗口。
        let cleared = HashSet::new();
        assert_eq!(danmaku_fetch_plan(true, "v1", 0, 64_000, &cleared).len(), 2);
    }

    #[test]
    fn danmaku_fetch_eligibility_and_requested_set_backfill() {
        // 资格：仅已登录 + 无待验证 + 非登录中 + 未 draining 才可规划并标记窗口。
        assert!(danmaku_fetch_eligible(true, false, false, false));
        for (login, verify, busy, draining) in [
            (false, false, false, false),
            (true, true, false, false),
            (true, false, true, false),
            (true, false, false, true),
        ] {
            assert!(
                !danmaku_fetch_eligible(login, verify, busy, draining),
                "login={login} verify={verify} busy={busy} draining={draining}"
            );
        }

        // 未受理（被拒/未派发）不标记窗口：之后仍可重新规划。
        let mut requested = HashSet::new();
        assert!(!record_danmaku_requested(false, &mut requested, 0));
        assert!(requested.is_empty());
        assert_eq!(
            danmaku_fetch_plan(true, "v1", 1_000, 64_000, &requested),
            vec![(0, 32_000), (32_000, 64_000)]
        );
        // 受理后记录，避免重复规划；重复记录返回 false。
        assert!(record_danmaku_requested(true, &mut requested, 0));
        assert!(!record_danmaku_requested(true, &mut requested, 0));
        assert_eq!(
            danmaku_fetch_plan(true, "v1", 1_000, 64_000, &requested),
            vec![(32_000, 64_000)]
        );

        // 登录完成/验证结束后只清理当前视频的请求记录（其它视频保留），
        // 使错过的窗口可重新进入规划。
        let mut map: HashMap<String, HashSet<i64>> = HashMap::new();
        map.insert("v1".into(), requested);
        map.insert("v2".into(), HashSet::from([0i64]));
        assert!(reset_danmaku_requested(&mut map, "v1"));
        assert!(!reset_danmaku_requested(&mut map, "v1"));
        assert!(!reset_danmaku_requested(&mut map, ""));
        assert!(map.contains_key("v2"));
        let current = map.get("v1").cloned().unwrap_or_default();
        assert_eq!(
            danmaku_fetch_plan(true, "v1", 1_000, 64_000, &current),
            vec![(0, 32_000), (32_000, 64_000)]
        );
    }

    #[test]
    fn merge_danmaku_dedupes_sorts_and_caps_per_video() {
        let mut cache = Vec::new();
        let merged = merge_danmaku(
            &mut cache,
            vec![
                dm(3_000, "c"),
                dm(1_000, "a"),
                dm(1_000, "a"),
                dm(2_000, "b"),
            ],
            10,
        );
        // 去重（同 at_ms+text）+ 按 at_ms 稳定升序；空文本跳过。
        assert_eq!(merged, vec![dm(1_000, "a"), dm(2_000, "b"), dm(3_000, "c")]);
        assert_eq!(cache, merged);

        // 下一窗口追加不重复项；同时间不同文本都保留，相同文本重复不追加。
        let merged = merge_danmaku(
            &mut cache,
            vec![
                dm(1_000, "a"),
                dm(1_000, "a2"),
                dm(32_000, "d"),
                dm(5_000, "  "),
            ],
            10,
        );
        assert_eq!(
            merged,
            vec![
                dm(1_000, "a"),
                dm(1_000, "a2"),
                dm(2_000, "b"),
                dm(3_000, "c"),
                dm(32_000, "d"),
            ]
        );

        // 限制条数：超过 limit 时丢弃最早的条目（保留最近 limit 条）。
        let mut limited = Vec::new();
        let merged = merge_danmaku(
            &mut limited,
            vec![dm(1, "1"), dm(2, "2"), dm(3, "3"), dm(4, "4")],
            2,
        );
        assert_eq!(merged, vec![dm(3, "3"), dm(4, "4")]);

        // 写成功并入缓存（重复成功不产生重复条目）；空缓存新建该视频条目。
        let mut map: HashMap<String, Vec<Danmaku>> = HashMap::new();
        map.insert("v1".into(), vec![dm(100, "旧")]);
        let list = merge_danmaku_success(&mut map, "v1", 200, "新", DANMAKU_CACHE_LIMIT);
        assert_eq!(list, vec![dm(100, "旧"), dm(200, "新")]);
        let again = merge_danmaku_success(&mut map, "v1", 200, "新", DANMAKU_CACHE_LIMIT);
        assert_eq!(again, list);
        let other = merge_danmaku_success(&mut map, "v2", 50, "另一视频", DANMAKU_CACHE_LIMIT);
        assert_eq!(other, vec![dm(50, "另一视频")]);
        assert_eq!(map.len(), 2);
    }

    #[test]
    fn danmaku_text_validation_and_at_clamp() {
        assert_eq!(validate_danmaku_text("  你好  ").unwrap(), "你好");
        assert_eq!(
            validate_danmaku_text(""),
            Err(MSG_DANMAKU_EMPTY.to_string())
        );
        assert_eq!(
            validate_danmaku_text("  \t\n "),
            Err(MSG_DANMAKU_EMPTY.to_string())
        );
        // 按字符计：100 个汉字通过，101 个拒绝；emoji 按 1 个字符计。
        let ok100 = "弹".repeat(100);
        assert_eq!(validate_danmaku_text(&ok100).unwrap(), ok100);
        let long = "弹".repeat(101);
        assert_eq!(
            validate_danmaku_text(&long),
            Err(MSG_DANMAKU_TOO_LONG.to_string())
        );
        let emoji100 = "😀".repeat(100);
        assert!(validate_danmaku_text(&emoji100).is_ok());
        assert!(validate_danmaku_text(&"😀".repeat(101)).is_err());
        // trim 后计数：前后空白不计入长度。
        let padded = format!("  {ok100}  ");
        assert!(validate_danmaku_text(&padded).is_ok());

        assert_eq!(clamp_danmaku_at_ms(-10, 60_000), 0);
        assert_eq!(clamp_danmaku_at_ms(5_000, 60_000), 5_000);
        assert_eq!(clamp_danmaku_at_ms(99_000, 60_000), 60_000);
        // 时长未知：仅保证非负。
        assert_eq!(clamp_danmaku_at_ms(99_000, 0), 99_000);
        assert_eq!(clamp_danmaku_at_ms(-1, 0), 0);
    }

    #[test]
    fn plan_danmaku_send_validates_login_text_video_uid_and_builds_context() {
        use mydouyin_api::web::WriteKind;

        // 未登录：固定中文提示（优先于文本校验）。
        assert_eq!(
            plan_danmaku_send(false, Some("v1"), "u1", "", 0, 60_000).unwrap_err(),
            MSG_DANMAKU_NEED_LOGIN.to_string()
        );
        assert_eq!(MSG_DANMAKU_NEED_LOGIN, "请先登录后发送弹幕");
        assert_eq!(
            plan_danmaku_send(false, Some("v1"), "u1", "hi", 0, 60_000).unwrap_err(),
            "请先登录后发送弹幕".to_string()
        );

        // 已登录：文本空/超长。
        assert_eq!(
            plan_danmaku_send(true, Some("v1"), "u1", "  ", 0, 60_000).unwrap_err(),
            MSG_DANMAKU_EMPTY.to_string()
        );
        assert_eq!(
            plan_danmaku_send(true, Some("v1"), "u1", &"字".repeat(101), 0, 60_000).unwrap_err(),
            MSG_DANMAKU_TOO_LONG.to_string()
        );
        // 缺少视频 ID / 账号 UID。
        assert_eq!(
            plan_danmaku_send(true, None, "u1", "hi", 0, 60_000).unwrap_err(),
            MSG_DANMAKU_NO_VIDEO.to_string()
        );
        assert_eq!(
            plan_danmaku_send(true, Some("  "), "u1", "hi", 0, 60_000).unwrap_err(),
            MSG_DANMAKU_NO_VIDEO.to_string()
        );
        assert_eq!(
            plan_danmaku_send(true, Some("v1"), "   ", "hi", 0, 60_000).unwrap_err(),
            MSG_DANMAKU_NO_UID.to_string()
        );

        // 成功：trim 文本、钳制 at_ms、构造 WriteContext::Danmaku 与写请求。
        let (ctx, request) =
            plan_danmaku_send(true, Some(" v1 "), " 42 ", " 前方高能😀 ", 99_000, 60_000).unwrap();
        assert_eq!(
            ctx,
            WriteContext::Danmaku {
                video_id: "v1".into(),
                text: "前方高能😀".into(),
                at_ms: 60_000,
                uid: "42".into(),
            }
        );
        assert_eq!(
            request.endpoint,
            "https://www-hj.douyin.com/aweme/v1/web/danmaku/post_v2/"
        );
        assert_eq!(request.kind, WriteKind::Danmaku);
        assert_eq!(request.tries, 3);
        assert_eq!(request.body, "");
        assert!(request
            .query
            .contains("item_id=v1&offset_time=60000&text=%E5%89%8D%E6%96%B9%E9%AB%98%E8%83%BD%F0%9F%98%80&user_id=42&enter_from=video_detail&previous_page=video_detail"));

        // 负数时间钳制到 0；时长未知保留正时间。
        let (ctx, request) = plan_danmaku_send(true, Some("v1"), "42", "hi", -5, 60_000).unwrap();
        assert!(matches!(ctx, WriteContext::Danmaku { at_ms: 0, .. }));
        assert!(request.query.contains("offset_time=0&"));
        let (ctx, request) = plan_danmaku_send(true, Some("v1"), "42", "hi", 1234, 0).unwrap();
        assert!(matches!(ctx, WriteContext::Danmaku { at_ms: 1234, .. }));
        assert!(request.query.contains("offset_time=1234&"));
    }

    #[test]
    fn danmaku_write_context_is_ignored_by_interaction_apply_and_rollback() {
        // 弹幕成功/失败不触碰互动快照：apply_interaction_success 返回 Ok 且不改字段，
        // rollback_interaction 返回 false；失败路径不会污染互动状态。
        let mut snapshot = InteractionSnapshot {
            aweme_id: "v1".into(),
            liked: true,
            like_count: 7,
            saved: false,
            follow_status: 1,
        };
        let before = snapshot.clone();
        let ctx = WriteContext::Danmaku {
            video_id: "v1".into(),
            text: "hi".into(),
            at_ms: 100,
            uid: "42".into(),
        };
        let reply = WriteReply {
            http: 200,
            code: Some(0),
            text: "{\"status_code\":0}".into(),
            ..Default::default()
        };
        assert_eq!(
            apply_interaction_success(&mut snapshot, &ctx, &reply),
            Ok(())
        );
        assert_eq!(snapshot, before);
        assert!(!rollback_interaction(&mut snapshot, &ctx));
        assert_eq!(snapshot, before);

        // 弹幕验证续接策略同通用写：Passport / Captcha 均自动续接重发一次。
        use crate::verify::{should_auto_resend, VerifyKind};
        use mydouyin_api::web::WriteKind;
        assert!(should_auto_resend(VerifyKind::Passport, WriteKind::Danmaku));
        assert!(should_auto_resend(VerifyKind::Captcha, WriteKind::Danmaku));
    }
}
