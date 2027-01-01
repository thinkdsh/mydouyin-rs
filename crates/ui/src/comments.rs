//! 评论抽屉 UI：图片解码缓存、表情内联拆分渲染、评论/回复列表与状态占位。
//!
//! UI 不直接访问网络：所有加载/点赞/图片下载均通过 `CoreHandle` 发送 `UiCommand`，
//! 并在 `app` 事件循环中消费 `CoreEvent::{Comments, Replies, Emojis, CommentLikeUpdated, Image}`。

use std::collections::{HashMap, VecDeque};
use std::io::Cursor;

use eframe::egui;
use mydouyin_core::runtime::{
    probe_image, Comment, CommentDraft, CoreEvent, CoreHandle, Emoji, ImageAttachment, ImageMeta,
    PublishMention, UiCommand, MAX_COMMENT_IMAGE_BYTES, MSG_IMAGE_EMPTY, MSG_IMAGE_TOO_LARGE,
};

/// UI 图片纹理缓存条目上限（内存有界）。
pub const MAX_TEXTURES: usize = 256;
/// 单张解码图片最大像素数（防御超大图占用内存）。
pub const MAX_DECODED_PIXELS: u64 = 8_000_000;
/// 剪贴板截图最大像素数（防止超大画布编码占用内存）。
pub const MAX_CLIPBOARD_PIXELS: u64 = 32_000_000;
/// 错误提示颜色（浅/深色主题均可见）。
const ERROR_COLOR: egui::Color32 = egui::Color32::from_rgb(220, 90, 90);
/// 当前没有视频时的发布提示。
pub const MSG_PUBLISH_NO_VIDEO: &str = "当前没有视频，无法发表评论";
/// 评论正文与附件均为空提示。
pub const MSG_PUBLISH_EMPTY: &str = "请输入评论内容或添加图片";
/// 正在发布评论提示。
pub const MSG_PUBLISH_BUSY: &str = "正在发布评论…";
/// 读取本地图片失败提示。
pub const MSG_IMAGE_READ_FAILED: &str = "读取图片失败";
/// 剪贴板内容不是有效图片。
pub const MSG_CLIPBOARD_INVALID: &str = "剪贴板图片无效";
/// 剪贴板截图过大。
pub const MSG_CLIPBOARD_TOO_LARGE: &str = "截图过大，无法附加";

/// 正文按 `[表情名]` 拆分后的 token。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EmojiToken {
    Text(String),
    Emoji { name: String, url: String },
}

/// 纯函数：按表情 map 拆分正文；只替换命中 map 的 `[name]`，未知 `[xxx]` 与未闭合
/// `[` 保持为普通文本，不丢失任何字符。
pub fn split_emoji_tokens(text: &str, emojis: &HashMap<String, String>) -> Vec<EmojiToken> {
    let mut out = Vec::new();
    let mut last = 0usize;
    let mut i = 0usize;
    while let Some(open_rel) = text[i..].find('[') {
        let open = i + open_rel;
        let Some(close_rel) = text[open + 1..].find(']') else {
            break;
        };
        let close = open + 1 + close_rel;
        let name = &text[open + 1..close];
        if !name.is_empty() && !name.contains('[') {
            if let Some(url) = emojis.get(name) {
                if open > last {
                    out.push(EmojiToken::Text(text[last..open].to_string()));
                }
                out.push(EmojiToken::Emoji {
                    name: name.to_string(),
                    url: url.clone(),
                });
                last = close + 1;
                i = close + 1;
                continue;
            }
        }
        i = open + 1;
    }
    if last < text.len() {
        out.push(EmojiToken::Text(text[last..].to_string()));
    }
    out
}

/// 解码图片字节为 egui `ColorImage`（空/非法/超大返回 None，由调用方显示占位）。
pub fn decode_image(bytes: &[u8]) -> Option<egui::ColorImage> {
    if bytes.is_empty() {
        return None;
    }
    // 先只读图片头尺寸，超大图在完整解码前即拒绝（不占用解码内存）。
    let reader = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    let (w, h) = reader.into_dimensions().ok()?;
    if w == 0 || h == 0 || (w as u64).saturating_mul(h as u64) > MAX_DECODED_PIXELS {
        return None;
    }
    let img = image::load_from_memory(bytes).ok()?;
    let rgba = img.to_rgba8();
    let (rw, rh) = rgba.dimensions();
    if rw == 0 || rh == 0 || (rw as u64).saturating_mul(rh as u64) > MAX_DECODED_PIXELS {
        return None;
    }
    Some(egui::ColorImage::from_rgba_unmultiplied(
        [rw as usize, rh as usize],
        rgba.as_raw(),
    ))
}

/// 当前回复目标：顶层评论（`reply_to_reply_id=None`）或楼中楼回复。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplyTarget {
    /// 顶层评论 ID（作为 `reply_id` 提交）。
    pub comment_id: String,
    /// 回复某条楼中楼回复时的目标回复 ID（作为 `reply_to_reply_id`）。
    pub reply_to_reply_id: Option<String>,
    pub nickname: String,
    pub sec_uid: String,
}

/// 草稿图片附件（含校验后的元数据与预览纹理）。
pub struct DraftAttachment {
    pub data: Vec<u8>,
    pub file_name: String,
    pub pasted: bool,
    pub meta: ImageMeta,
    pub preview: Option<egui::TextureHandle>,
}

/// 评论 composer 纯状态（草稿/回复目标/提及/附件/发布状态/表情面板）。
pub struct Composer {
    pub text: String,
    pub reply_target: Option<ReplyTarget>,
    pub mentions: Vec<PublishMention>,
    pub image: Option<DraftAttachment>,
    pub busy: bool,
    pub message: Option<String>,
    pub error: Option<String>,
    pub emoji_picker_open: bool,
    pub text_focused: bool,
}

impl Default for Composer {
    fn default() -> Self {
        Self::new()
    }
}

impl Composer {
    pub fn new() -> Self {
        Self {
            text: String::new(),
            reply_target: None,
            mentions: Vec::new(),
            image: None,
            busy: false,
            message: None,
            error: None,
            emoji_picker_open: false,
            text_focused: false,
        }
    }

    /// 清空草稿字段（保留 busy/message 以反映进行中的发布；视频切换/发布成功时调用）。
    pub fn reset_draft(&mut self) {
        self.text.clear();
        self.reply_target = None;
        self.mentions.clear();
        self.image = None;
        self.error = None;
        self.emoji_picker_open = false;
    }

    /// 发布成功且视频匹配：清空草稿、附件、回复目标与发布状态。
    pub fn clear_after_publish(&mut self) {
        self.reset_draft();
        self.busy = false;
        self.message = None;
    }

    /// 组装发送给 core 的评论草稿：
    /// - 正文去首尾空白；正文与图片均为空报错；
    /// - mentions 只保留正文中实际出现的 `@昵称`；
    /// - 图片再次做 ≤10MB 与格式预检；
    /// - 回复目标映射为 `reply_id` / `reply_to_reply_id`。
    pub fn build_draft(&self, video_id: &str) -> Result<CommentDraft, String> {
        let video_id = video_id.trim();
        if video_id.is_empty() {
            return Err(MSG_PUBLISH_NO_VIDEO.to_string());
        }
        let text = self.text.trim().to_string();
        if text.is_empty() && self.image.is_none() {
            return Err(MSG_PUBLISH_EMPTY.to_string());
        }
        let image = match &self.image {
            Some(img) => {
                validate_attachment(&img.data)?;
                Some(ImageAttachment {
                    data: img.data.clone(),
                    file_name: img.file_name.clone(),
                    pasted: img.pasted,
                })
            }
            None => None,
        };
        let mentions = filter_mentions_for_text(&text, &self.mentions);
        let (reply_id, reply_to_reply_id) = match &self.reply_target {
            Some(t) if !t.comment_id.trim().is_empty() => (
                Some(t.comment_id.trim().to_string()),
                t.reply_to_reply_id.clone().filter(|s| !s.trim().is_empty()),
            ),
            _ => (None, None),
        };
        Ok(CommentDraft {
            video_id: video_id.to_string(),
            text,
            reply_id,
            reply_to_reply_id,
            mentions,
            image,
        })
    }
}

/// composer 交互动作（由评论行“回复”/昵称“@提及”按钮触发）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ComposerAction {
    Reply {
        comment_id: String,
        reply_to_reply_id: Option<String>,
        nickname: String,
        sec_uid: String,
    },
    Mention {
        nickname: String,
        sec_uid: String,
    },
}

/// 附件预检（UI 侧纯函数，复用 `api::upload::probe_image`）：空内容 / >10MB / 格式探测失败
/// 返回中文错误；成功返回宽高格式。
pub fn validate_attachment(bytes: &[u8]) -> Result<ImageMeta, String> {
    if bytes.is_empty() {
        return Err(MSG_IMAGE_EMPTY.to_string());
    }
    if bytes.len() > MAX_COMMENT_IMAGE_BYTES {
        return Err(MSG_IMAGE_TOO_LARGE.to_string());
    }
    probe_image(bytes)
}

/// 只保留正文中实际出现的 `@昵称` 提及（按原顺序、去重）；长昵称优先/重叠处理由
/// `api::comment::encode_text_extra` 负责。
pub fn filter_mentions_for_text(text: &str, mentions: &[PublishMention]) -> Vec<PublishMention> {
    let mut out: Vec<PublishMention> = Vec::new();
    for m in mentions {
        let nickname = m.nickname.trim();
        if nickname.is_empty() {
            continue;
        }
        let token = format!("@{nickname}");
        if !text_has_mention_token(text, &token) {
            continue;
        }
        if out
            .iter()
            .any(|x| x.nickname == m.nickname && x.sec_uid == m.sec_uid && x.user_id == m.user_id)
        {
            continue;
        }
        out.push(m.clone());
    }
    out
}

/// 文本中是否出现 `@昵称` token（与后端一致：只要求子串出现，不要求空白/结尾边界；
/// 重叠与最长昵称优先由 `api::comment::encode_text_extra` 统一处理，如 `@小明，你好`
/// 仍算命中 `@小明`）。
pub fn text_has_mention_token(text: &str, token: &str) -> bool {
    !token.is_empty() && text.contains(token)
}

/// 插入新提及时的去重判定：`token` 后必须是文本结尾或空白（避免已有 `@小明` 时误判
/// 已插入 `@小`；仅影响 append/prepend，不影响过滤保留语义）。
fn has_standalone_mention(text: &str, token: &str) -> bool {
    if token.is_empty() {
        return false;
    }
    let mut from = 0usize;
    while let Some(rel) = text[from..].find(token) {
        let start = from + rel;
        let end = start + token.len();
        let boundary_after = text.is_char_boundary(end)
            && (end == text.len()
                || text[end..]
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_whitespace()));
        if boundary_after {
            return true;
        }
        from = start + token.len();
        if from >= text.len() {
            break;
        }
    }
    false
}

/// 记录提及（按昵称+sec_uid 去重；user_id 由 core 层解析/省略，UI 评论数据无数字 uid）。
pub fn register_mention(mentions: &mut Vec<PublishMention>, nickname: &str, sec_uid: &str) -> bool {
    let nickname = nickname.trim();
    if nickname.is_empty() {
        return false;
    }
    if mentions
        .iter()
        .any(|m| m.nickname == nickname && m.sec_uid == sec_uid)
    {
        return false;
    }
    mentions.push(PublishMention {
        user_id: String::new(),
        sec_uid: sec_uid.to_string(),
        nickname: nickname.to_string(),
    });
    true
}

/// 在草稿文本末尾追加 `@nickname `（已存在完整 token 时不重复）。
pub fn append_mention(text: &mut String, nickname: &str) {
    let nickname = nickname.trim();
    if nickname.is_empty() {
        return;
    }
    let token = format!("@{nickname}");
    if has_standalone_mention(text, &token) {
        return;
    }
    if !text.is_empty() && !text.ends_with(char::is_whitespace) {
        text.push(' ');
    }
    text.push_str(&token);
    text.push(' ');
}

/// 在草稿文本开头插入 `@nickname `（回复目标自动 @ 用；已存在完整 token 时不重复）。
pub fn prepend_mention(text: &mut String, nickname: &str) {
    let nickname = nickname.trim();
    if nickname.is_empty() {
        return;
    }
    let token = format!("@{nickname}");
    if has_standalone_mention(text, &token) {
        return;
    }
    let rest = text.trim_start_matches(char::is_whitespace).to_string();
    text.clear();
    text.push_str(&token);
    text.push(' ');
    text.push_str(&rest);
}

/// 应用 composer 交互动作（回复目标 + 自动 @ 昵称 / 仅 @ 提及）。
///
/// 点击评论“回复”：设置回复目标并在文本框开头插入 `@nickname `；点击昵称：在末尾追加
/// `@nickname ` 提及（不改变回复目标）。
pub fn apply_composer_action(composer: &mut Composer, action: ComposerAction) {
    match action {
        ComposerAction::Reply {
            comment_id,
            reply_to_reply_id,
            nickname,
            sec_uid,
        } => {
            composer.reply_target = Some(ReplyTarget {
                comment_id,
                reply_to_reply_id,
                nickname: nickname.clone(),
                sec_uid: sec_uid.clone(),
            });
            if !nickname.trim().is_empty() {
                register_mention(&mut composer.mentions, &nickname, &sec_uid);
                prepend_mention(&mut composer.text, &nickname);
            }
        }
        ComposerAction::Mention { nickname, sec_uid } => {
            if !nickname.trim().is_empty() {
                register_mention(&mut composer.mentions, &nickname, &sec_uid);
                append_mention(&mut composer.text, &nickname);
            }
        }
    }
}

/// 把 RGBA 像素编码为 PNG（剪贴板截图附件用；image crate 编码，纯函数可离线单测）。
pub fn encode_rgba_png(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>, String> {
    if width == 0 || height == 0 {
        return Err(MSG_CLIPBOARD_INVALID.to_string());
    }
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|p| p.checked_mul(4))
        .ok_or_else(|| MSG_CLIPBOARD_INVALID.to_string())?;
    if rgba.len() != expected {
        return Err(MSG_CLIPBOARD_INVALID.to_string());
    }
    if (width as u64).saturating_mul(height as u64) > MAX_CLIPBOARD_PIXELS {
        return Err(MSG_CLIPBOARD_TOO_LARGE.to_string());
    }
    let img = image::RgbaImage::from_raw(width, height, rgba.to_vec())
        .ok_or_else(|| MSG_CLIPBOARD_INVALID.to_string())?;
    let mut cursor = Cursor::new(Vec::new());
    image::DynamicImage::ImageRgba8(img)
        .write_to(&mut cursor, image::ImageFormat::Png)
        .map_err(|e| format!("截图编码失败：{e}"))?;
    Ok(cursor.into_inner())
}

/// egui `ColorImage`（预乘 alpha）→ 直通 RGBA 像素与尺寸（用于剪贴板图片转 PNG）。
pub fn color_image_to_rgba(img: &egui::ColorImage) -> (u32, u32, Vec<u8>) {
    let [w, h] = img.resolution();
    let mut rgba = Vec::with_capacity(w.saturating_mul(h).saturating_mul(4));
    for p in img.pixels() {
        rgba.extend_from_slice(&p.to_srgba_unmultiplied());
    }
    (w as u32, h as u32, rgba)
}

/// 读取系统剪贴板图片（arboard RGBA）用于粘贴截图。
struct ClipboardImage {
    width: u32,
    height: u32,
    rgba: Vec<u8>,
}

fn clipboard_image() -> Result<ClipboardImage, String> {
    let mut clip = arboard::Clipboard::new().map_err(|e| format!("读取剪贴板失败：{e}"))?;
    let img = clip
        .get_image()
        .map_err(|e| format!("读取剪贴板失败：{e}"))?;
    let width = u32::try_from(img.width).map_err(|_| MSG_CLIPBOARD_INVALID.to_string())?;
    let height = u32::try_from(img.height).map_err(|_| MSG_CLIPBOARD_INVALID.to_string())?;
    Ok(ClipboardImage {
        width,
        height,
        rgba: img.bytes.into_owned(),
    })
}

/// 单个图片 URL 的请求/显示状态（独立于纹理缓存淘汰，淘汰纹理不删除状态）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageState {
    /// 已发送 `FetchImage`，等待核心回包。
    Requested,
    /// 纹理已就绪。
    Loaded,
    /// 核心返回空字节或解码失败：显示占位，不自动重试。
    Failed,
    /// 纹理因容量上限被淘汰：不再自动请求，仅显示占位（显式刷新可重试）。
    Evicted,
}

/// 空列表占位文案：无当前视频时提示等待视频开始，否则“暂无评论”。
pub fn empty_comments_label(video_id: &str) -> &'static str {
    if video_id.trim().is_empty() {
        "当前没有视频，视频开始后自动加载评论"
    } else {
        "暂无评论"
    }
}

/// 某条评论的楼中楼回复视图状态。
#[derive(Debug, Clone, Default)]
pub struct RepliesView {
    pub items: Vec<Comment>,
    pub has_more: bool,
    pub loading: bool,
    pub error: Option<String>,
}

/// 评论抽屉视图状态。
pub struct CommentsPanel {
    pub open: bool,
    pub video_id: String,
    pub comments: Vec<Comment>,
    pub loading: bool,
    pub has_more: bool,
    pub error: Option<String>,
    pub replies: HashMap<String, RepliesView>,
    pub emojis: Vec<Emoji>,
    pub emoji_map: HashMap<String, String>,
    /// URL → 纹理（`None` 表示占位：未返回/解码失败/失败字节）。
    pub textures: HashMap<String, Option<egui::TextureHandle>>,
    /// URL → 请求/显示状态；纹理淘汰只移除 `textures`，不删除本表，避免每帧重复请求。
    image_states: HashMap<String, ImageState>,
    texture_order: VecDeque<String>,
    texture_seq: u64,
    /// 评论发布 composer（文本/回复目标/提及/图片/状态）。
    pub composer: Composer,
}

impl Default for CommentsPanel {
    fn default() -> Self {
        Self::new()
    }
}

impl CommentsPanel {
    pub fn new() -> Self {
        Self {
            open: false,
            video_id: String::new(),
            comments: Vec::new(),
            loading: false,
            has_more: false,
            error: None,
            replies: HashMap::new(),
            emojis: Vec::new(),
            emoji_map: HashMap::new(),
            textures: HashMap::new(),
            image_states: HashMap::new(),
            texture_order: VecDeque::new(),
            texture_seq: 0,
            composer: Composer::new(),
        }
    }

    /// 打开面板时清空本地旧内容（等待核心 `Comments{reset:true}` 事件）。
    ///
    /// 面板已打开时再次进入（“刷新”按钮）视为显式重试：清除失败/被淘汰的图片状态，
    /// 下一帧对当前可见 URL 各重新请求一次。
    pub fn begin_open(&mut self) {
        self.begin_open_for_video(None);
    }

    /// 打开面板并同步当前视频：切换视频后清掉旧 `video_id` 与草稿，避免首帧显示/发送
    /// 旧视频的残留内容。
    pub fn begin_open_for_video(&mut self, video_id: Option<&str>) {
        let was_open = self.open;
        if let Some(vid) = video_id.map(str::trim).filter(|v| !v.is_empty()) {
            if !self.video_id.is_empty() && self.video_id != vid {
                self.video_id = vid.to_string();
                self.composer.reset_draft();
            }
        }
        self.open = true;
        self.comments.clear();
        self.replies.clear();
        self.has_more = false;
        self.error = None;
        self.loading = true;
        if was_open {
            self.retry_failed_images();
        }
    }

    pub fn close(&mut self) {
        self.open = false;
        self.loading = false;
    }

    /// 写入/替换某个 URL 的纹理槽位：容量超过上限时按最早插入淘汰。
    ///
    /// 淘汰仅移除纹理（释放显存）并把状态标记为 `Evicted`，请求记录保留，因此
    /// `ensure_requests` 不会在后续帧重复请求同一 URL。
    fn insert_texture_slot(&mut self, url: String, tex: Option<egui::TextureHandle>) {
        if let Some(existing) = self.textures.get_mut(&url) {
            if tex.is_some() {
                *existing = tex;
            }
            return;
        }
        while self.textures.len() >= MAX_TEXTURES {
            let Some(oldest) = self.texture_order.pop_front() else {
                break;
            };
            if self.textures.remove(&oldest).is_some() {
                if let Some(state) = self.image_states.get_mut(&oldest) {
                    *state = ImageState::Evicted;
                }
            }
        }
        self.textures.insert(url.clone(), tex);
        self.texture_order.push_back(url);
    }

    /// 纯状态转移：对从未见过的非空 URL 插入占位并标记 `Requested`，返回本次需
    /// 发送 `FetchImage` 的 URL 列表（每 URL 仅一次）。
    ///
    /// 已请求/已加载/失败/被淘汰的 URL 均保存在 `image_states` 中（淘汰不删除），
    /// 重复调用（每帧）不会产生重复请求，也不会因纹理淘汰而重插占位造成缓存抖动。
    pub fn ensure_requests(&mut self, urls: &[String]) -> Vec<String> {
        let mut out = Vec::new();
        for raw in urls {
            let url = raw.trim();
            if url.is_empty() || self.image_states.contains_key(url) {
                continue;
            }
            self.image_states
                .insert(url.to_string(), ImageState::Requested);
            self.insert_texture_slot(url.to_string(), None);
            out.push(url.to_string());
        }
        out
    }

    /// 显式刷新/重试：清除失败/被淘汰状态，下一帧对可见 URL 重新各请求一次
    /// （不重试已就绪或仍在进行的请求）。
    pub fn retry_failed_images(&mut self) {
        self.image_states
            .retain(|_, st| !matches!(st, ImageState::Failed | ImageState::Evicted));
    }

    pub fn image_state(&self, url: &str) -> Option<ImageState> {
        self.image_states.get(url).copied()
    }

    pub fn on_comments_event(
        &mut self,
        video_id: String,
        reset: bool,
        items: Vec<Comment>,
        has_more: bool,
        loading: bool,
        error: Option<String>,
    ) {
        if self.video_id != video_id || reset {
            self.replies.clear();
        }
        // 切换到其它视频：丢弃属于旧视频的草稿（文本/回复目标/提及/附件），避免误发到新视频。
        if !self.video_id.is_empty() && self.video_id != video_id {
            self.composer.reset_draft();
        }
        self.video_id = video_id;
        self.comments = items;
        self.has_more = has_more;
        self.loading = loading;
        self.error = error;
    }

    /// 处理发布状态事件（core 广播 busy/message）。
    pub fn on_comment_publish_state(&mut self, busy: bool, message: Option<String>) {
        self.composer.busy = busy;
        self.composer.message = message;
        if busy {
            self.composer.error = None;
        }
    }

    /// 处理发布成功事件：仅在视频匹配当前面板时清空草稿/附件/回复目标；返回是否清空。
    pub fn on_comment_published(&mut self, video_id: &str) -> bool {
        if self.video_id == video_id {
            self.composer.clear_after_publish();
            true
        } else {
            false
        }
    }

    pub fn on_replies_event(
        &mut self,
        comment_id: String,
        items: Vec<Comment>,
        has_more: bool,
        error: Option<String>,
    ) {
        let entry = self.replies.entry(comment_id).or_default();
        entry.items = items;
        entry.has_more = has_more;
        entry.loading = false;
        entry.error = error;
    }

    pub fn on_emojis_event(&mut self, items: Vec<Emoji>) {
        self.emoji_map = items
            .iter()
            .map(|e| (e.name.clone(), e.url.clone()))
            .collect();
        self.emojis = items;
    }

    pub fn on_comment_like_updated(&mut self, comment_id: &str, liked: bool, likes: i64) {
        for c in &mut self.comments {
            if c.id == comment_id {
                c.liked = liked;
                c.likes = likes;
            }
        }
        for rv in self.replies.values_mut() {
            for c in &mut rv.items {
                if c.id == comment_id {
                    c.liked = liked;
                    c.likes = likes;
                }
            }
        }
    }

    /// 解码图片字节并缓存纹理；空字节或解码失败缓存占位 None。
    pub fn on_image(&mut self, ctx: &egui::Context, url: String, bytes: Vec<u8>) {
        match decode_image(&bytes) {
            Some(color) => {
                let name = format!("comment_img_{}", self.texture_seq);
                self.texture_seq = self.texture_seq.wrapping_add(1);
                let tex = ctx.load_texture(name, color, egui::TextureOptions::LINEAR);
                self.insert_texture_slot(url.clone(), Some(tex));
                self.image_states.insert(url, ImageState::Loaded);
            }
            None => {
                self.insert_texture_slot(url.clone(), None);
                self.image_states.insert(url, ImageState::Failed);
            }
        }
    }

    /// 消费评论相关核心事件；返回是否为本面板事件。
    pub fn handle_event(&mut self, evt: CoreEvent, ctx: &egui::Context) -> bool {
        match evt {
            CoreEvent::Comments {
                video_id,
                reset,
                items,
                has_more,
                loading,
                error,
            } => {
                self.on_comments_event(video_id, reset, items, has_more, loading, error);
                true
            }
            CoreEvent::Replies {
                comment_id,
                items,
                has_more,
                error,
            } => {
                self.on_replies_event(comment_id, items, has_more, error);
                true
            }
            CoreEvent::Emojis { items } => {
                self.on_emojis_event(items);
                true
            }
            CoreEvent::CommentLikeUpdated {
                comment_id,
                liked,
                likes,
            } => {
                self.on_comment_like_updated(&comment_id, liked, likes);
                true
            }
            CoreEvent::CommentPublishState { busy, message } => {
                self.on_comment_publish_state(busy, message);
                true
            }
            CoreEvent::CommentPublished { video_id, .. } => {
                self.on_comment_published(&video_id);
                true
            }
            CoreEvent::Image { url, bytes } => {
                self.on_image(ctx, url, bytes);
                true
            }
            _ => false,
        }
    }

    fn collect_urls(&self) -> Vec<String> {
        let mut out = Vec::new();
        for c in &self.comments {
            push_comment_urls(c, &self.emoji_map, &mut out);
            if let Some(rv) = self.replies.get(&c.id) {
                for r in &rv.items {
                    push_comment_urls(r, &self.emoji_map, &mut out);
                }
            }
        }
        out
    }

    /// 附加已校验的图片字节并生成预览纹理（失败写入 `composer.error`）。
    fn attach_image_bytes(
        &mut self,
        ctx: &egui::Context,
        data: Vec<u8>,
        file_name: String,
        pasted: bool,
    ) {
        match validate_attachment(&data) {
            Ok(meta) => {
                let preview = decode_image(&data).map(|color| {
                    self.texture_seq = self.texture_seq.wrapping_add(1);
                    ctx.load_texture(
                        format!("comment_draft_{}", self.texture_seq),
                        color,
                        egui::TextureOptions::LINEAR,
                    )
                });
                self.composer.image = Some(DraftAttachment {
                    data,
                    file_name,
                    pasted,
                    meta,
                    preview,
                });
                self.composer.error = None;
            }
            Err(msg) => {
                self.composer.error = Some(msg);
            }
        }
    }

    /// 读取本地图片文件（选择/拖拽）：读取前先按文件大小预检 ≤10MB，再校验格式。
    fn attach_from_path(&mut self, ctx: &egui::Context, path: &std::path::Path, pasted: bool) {
        let file_name = path
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "image".to_string());
        match std::fs::metadata(path) {
            Ok(m) if m.len() > MAX_COMMENT_IMAGE_BYTES as u64 => {
                self.composer.error = Some(MSG_IMAGE_TOO_LARGE.to_string());
                return;
            }
            Ok(_) => {}
            Err(_) => {
                self.composer.error = Some(MSG_IMAGE_READ_FAILED.to_string());
                return;
            }
        }
        match std::fs::read(path) {
            Ok(data) => self.attach_image_bytes(ctx, data, file_name, pasted),
            Err(_) => self.composer.error = Some(MSG_IMAGE_READ_FAILED.to_string()),
        }
    }

    /// 处理拖拽图片（`raw.dropped_files` 首个文件）。
    fn handle_dropped_files(&mut self, ctx: &egui::Context) {
        if self.composer.busy {
            return;
        }
        let dropped = ctx.input(|i| i.raw.dropped_files.clone());
        let Some(first) = dropped.first() else {
            return;
        };
        let path = first.path().to_path_buf();
        self.attach_from_path(ctx, &path, false);
    }

    /// 处理粘贴截图：
    /// - `Event::PasteImage`（egui-winit 0.38 在剪贴板仅图片时给出 ColorImage）→ 编码 PNG 附加；
    /// - 文本框聚焦时的 `Event::Paste(text)`：用 arboard 检查剪贴板是否同时含图片，有图则附加
    ///   并移除本次文本粘贴事件（图片优先），无图则放行普通文本粘贴。
    fn handle_paste_events(&mut self, ctx: &egui::Context) {
        if self.composer.busy {
            return;
        }
        let events = ctx.input(|i| i.events.clone());
        let mut pasted_color: Option<egui::ColorImage> = None;
        let mut has_paste_text = false;
        for ev in &events {
            match ev {
                egui::Event::PasteImage(img) => {
                    if pasted_color.is_none() {
                        pasted_color = Some((**img).clone());
                    }
                }
                egui::Event::Paste(_) => has_paste_text = true,
                _ => {}
            }
        }
        if let Some(color) = pasted_color {
            let (w, h, rgba) = color_image_to_rgba(&color);
            match encode_rgba_png(w, h, &rgba) {
                Ok(png) => self.attach_image_bytes(ctx, png, "paste.png".to_string(), true),
                Err(msg) => self.composer.error = Some(msg),
            }
            if has_paste_text {
                ctx.input_mut(|i| i.events.retain(|e| !matches!(e, egui::Event::Paste(_))));
            }
            return;
        }
        if has_paste_text && self.composer.text_focused {
            if let Ok(img) = clipboard_image() {
                match encode_rgba_png(img.width, img.height, &img.rgba) {
                    Ok(png) => {
                        self.attach_image_bytes(ctx, png, "paste.png".to_string(), true);
                        ctx.input_mut(|i| i.events.retain(|e| !matches!(e, egui::Event::Paste(_))));
                    }
                    Err(msg) => self.composer.error = Some(msg),
                }
            }
        }
    }

    /// 渲染整个评论抽屉内容（右侧面板内）。
    pub fn show(&mut self, ui: &mut egui::Ui, handle: &CoreHandle) {
        let ctx = ui.ctx().clone();
        let mut cmds: Vec<UiCommand> = Vec::new();
        let mut composer_actions: Vec<ComposerAction> = Vec::new();

        ui.horizontal(|ui| {
            ui.heading("评论");
            if ui.button("刷新").clicked() {
                cmds.push(UiCommand::OpenComments);
            }
            if ui.button("关闭").clicked() {
                cmds.push(UiCommand::CloseComments);
            }
        });
        ui.separator();

        // 收集本轮需要的图片 URL：仅对从未请求过的 URL 发送一次 FetchImage；
        // 被淘汰/失败的 URL 保留状态、只显示占位，不在每帧重复请求与解码。
        let mut needed = self.collect_urls();
        if self.composer.emoji_picker_open {
            needed.extend(self.emojis.iter().map(|e| e.url.clone()));
        }
        for url in self.ensure_requests(&needed) {
            handle.send(UiCommand::FetchImage { url });
        }

        // 拖拽/粘贴附件（先于文本框渲染，便于图片粘贴时抑制文本插入）。
        self.handle_dropped_files(&ctx);
        self.handle_paste_events(&ctx);

        if self.loading && self.comments.is_empty() {
            ui.label("评论加载中…");
        }
        if let Some(err) = &self.error {
            ui.colored_label(ERROR_COLOR, err);
        }
        if self.comments.is_empty() && !self.loading && self.error.is_none() {
            ui.label(empty_comments_label(&self.video_id));
        }

        // 为底部 composer 预留高度，避免滚动区占满导致 composer 被挤出面板。
        let mut reserve = 150.0f32;
        if self.composer.reply_target.is_some() {
            reserve += 24.0;
        }
        if self.composer.image.is_some() {
            reserve += 76.0;
        }
        if self.composer.error.is_some() {
            reserve += 22.0;
        }
        if self.composer.message.is_some() {
            reserve += 20.0;
        }
        if self.composer.emoji_picker_open {
            reserve += 132.0;
        }
        let scroll_height = (ui.available_height() - reserve).max(80.0);

        {
            let comments = &self.comments;
            let replies = &self.replies;
            let textures = &self.textures;
            let emoji_map = &self.emoji_map;
            let has_more = self.has_more;
            let loading = self.loading;

            egui::ScrollArea::vertical()
                .max_height(scroll_height)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    for c in comments {
                        render_comment_row(
                            ui,
                            c,
                            textures,
                            emoji_map,
                            replies,
                            false,
                            None,
                            &mut cmds,
                            &mut composer_actions,
                        );
                    }
                    if has_more && !loading && ui.button("加载更多评论").clicked() {
                        cmds.push(UiCommand::LoadMoreComments);
                    }
                    if loading && !comments.is_empty() {
                        ui.small("加载中…");
                    }
                });
        }

        for action in composer_actions {
            apply_composer_action(&mut self.composer, action);
        }

        // --- composer（文本/表情/@/图片/发送） -----------------------------
        ui.separator();
        let mut clear_reply_target = false;
        if let Some(t) = &self.composer.reply_target {
            ui.horizontal(|ui| {
                ui.small(format!("回复 @{}", t.nickname.trim()));
                if ui.small_button("取消回复").clicked() {
                    clear_reply_target = true;
                }
            });
        }
        if clear_reply_target {
            self.composer.reply_target = None;
        }

        let mut remove_image = false;
        if let Some(img) = &self.composer.image {
            ui.horizontal(|ui| {
                if let Some(tex) = &img.preview {
                    let sized = egui::load::SizedTexture::new(tex.id(), egui::vec2(64.0, 64.0));
                    ui.add(egui::Image::from_texture(sized));
                }
                ui.vertical(|ui| {
                    ui.small(&img.file_name);
                    ui.small(format!(
                        "{}×{} · {} · {} KB",
                        img.meta.width,
                        img.meta.height,
                        img.meta.format,
                        img.data.len().div_ceil(1024)
                    ));
                    if ui
                        .add_enabled(!self.composer.busy, egui::Button::new("移除图片"))
                        .clicked()
                    {
                        remove_image = true;
                    }
                });
            });
        }
        if remove_image {
            self.composer.image = None;
        }
        if let Some(err) = &self.composer.error {
            ui.colored_label(ERROR_COLOR, err);
        }
        if let Some(msg) = &self.composer.message {
            ui.small(msg);
        }

        let busy = self.composer.busy;
        let edit = ui.add_enabled(
            !busy,
            egui::TextEdit::multiline(&mut self.composer.text)
                .desired_rows(3)
                .desired_width(f32::INFINITY)
                .hint_text("写评论…"),
        );
        self.composer.text_focused = edit.has_focus();

        let mut pick_image = false;
        let mut send_clicked = false;
        ui.horizontal_wrapped(|ui| {
            if ui.add_enabled(!busy, egui::Button::new("表情")).clicked() {
                self.composer.emoji_picker_open = !self.composer.emoji_picker_open;
            }
            if ui
                .add_enabled(!busy, egui::Button::new("选择图片"))
                .clicked()
            {
                pick_image = true;
            }
            let send_label = if busy { "发送中…" } else { "发送" };
            if ui
                .add_enabled(!busy, egui::Button::new(send_label))
                .clicked()
            {
                send_clicked = true;
            }
            if !busy && self.composer.image.is_none() {
                ui.small("可拖拽/粘贴图片");
            }
        });

        if pick_image {
            if let Some(path) = rfd::FileDialog::new()
                .add_filter("图片", &["png", "jpg", "jpeg", "webp", "gif"])
                .pick_file()
            {
                self.attach_from_path(&ctx, &path, false);
            }
        }

        if self.composer.emoji_picker_open {
            let emojis = &self.emojis;
            let textures = &self.textures;
            let mut picked: Option<String> = None;
            egui::ScrollArea::vertical()
                .max_height(120.0)
                .show(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        if emojis.is_empty() {
                            ui.small("表情加载中…");
                        }
                        for e in emojis {
                            let clicked = if let Some(Some(tex)) = textures.get(&e.url) {
                                let sized =
                                    egui::load::SizedTexture::new(tex.id(), egui::vec2(22.0, 22.0));
                                ui.add_enabled(
                                    !busy,
                                    egui::Button::image(egui::Image::from_texture(sized)),
                                )
                                .on_hover_text(&e.name)
                                .clicked()
                            } else {
                                ui.add_enabled(!busy, egui::Button::new(format!("[{}]", e.name)))
                                    .clicked()
                            };
                            if clicked {
                                picked = Some(e.name.clone());
                            }
                        }
                    });
                });
            if let Some(name) = picked {
                self.composer.text.push_str(&format!("[{name}]"));
            }
        }

        if send_clicked {
            match self.composer.build_draft(&self.video_id) {
                Ok(draft) => {
                    // 本地立即置 busy 禁用发送；草稿保留至 CommentPublished 或失败提示后允许重试。
                    self.composer.busy = true;
                    self.composer.message = Some(MSG_PUBLISH_BUSY.to_string());
                    self.composer.error = None;
                    cmds.push(UiCommand::PublishComment { draft });
                }
                Err(msg) => {
                    self.composer.error = Some(msg);
                }
            }
        }

        // 本地 loading 状态与面板开关处理（避免在 UI 闭包内可变借用 self）。
        for cmd in &cmds {
            match cmd {
                UiCommand::LoadReplies { comment_id } => {
                    self.replies.insert(
                        comment_id.clone(),
                        RepliesView {
                            loading: true,
                            ..Default::default()
                        },
                    );
                }
                UiCommand::LoadMoreReplies { comment_id } => {
                    self.replies.entry(comment_id.clone()).or_default().loading = true;
                }
                _ => {}
            }
        }
        for cmd in cmds {
            if matches!(cmd, UiCommand::OpenComments) {
                self.begin_open();
            } else if matches!(cmd, UiCommand::CloseComments) {
                self.close();
            }
            handle.send(cmd);
        }
    }
}

fn push_comment_urls(c: &Comment, emoji_map: &HashMap<String, String>, out: &mut Vec<String>) {
    if !c.avatar.trim().is_empty() {
        out.push(c.avatar.clone());
    }
    for p in &c.pics {
        if !p.thumb.trim().is_empty() {
            out.push(p.thumb.clone());
        }
    }
    for tok in split_emoji_tokens(&c.text, emoji_map) {
        if let EmojiToken::Emoji { url, .. } = tok {
            out.push(url);
        }
    }
}

fn image_or_placeholder(
    ui: &mut egui::Ui,
    url: &str,
    size: egui::Vec2,
    textures: &HashMap<String, Option<egui::TextureHandle>>,
) {
    if let Some(Some(tex)) = textures.get(url) {
        let sized = egui::load::SizedTexture::new(tex.id(), size);
        ui.add(egui::Image::from_texture(sized));
    } else {
        let (rect, _) = ui.allocate_exact_size(size, egui::Sense::hover());
        ui.painter()
            .rect_filled(rect, 2.0, egui::Color32::from_gray(90));
        ui.painter().text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            "图",
            egui::FontId::proportional((size.x * 0.4).clamp(9.0, 14.0)),
            egui::Color32::from_gray(200),
        );
    }
}

fn render_text_with_emojis(
    ui: &mut egui::Ui,
    text: &str,
    emoji_map: &HashMap<String, String>,
    textures: &HashMap<String, Option<egui::TextureHandle>>,
) {
    let tokens = split_emoji_tokens(text, emoji_map);
    ui.horizontal_wrapped(|ui| {
        for tok in tokens {
            match tok {
                EmojiToken::Text(t) => {
                    if !t.is_empty() {
                        ui.label(t);
                    }
                }
                EmojiToken::Emoji { name, url } => {
                    if let Some(Some(tex)) = textures.get(&url) {
                        let sized = egui::load::SizedTexture::new(tex.id(), egui::vec2(18.0, 18.0));
                        ui.add(egui::Image::from_texture(sized));
                    } else {
                        ui.label(format!("[{name}]"));
                    }
                }
            }
        }
    });
}

#[allow(clippy::too_many_arguments)]
fn render_comment_row(
    ui: &mut egui::Ui,
    c: &Comment,
    textures: &HashMap<String, Option<egui::TextureHandle>>,
    emoji_map: &HashMap<String, String>,
    replies: &HashMap<String, RepliesView>,
    is_reply: bool,
    parent_id: Option<&str>,
    cmds: &mut Vec<UiCommand>,
    composer_actions: &mut Vec<ComposerAction>,
) {
    let avatar_size = if is_reply {
        egui::vec2(24.0, 24.0)
    } else {
        egui::vec2(32.0, 32.0)
    };
    ui.horizontal_top(|ui| {
        image_or_placeholder(ui, &c.avatar, avatar_size, textures);
        let avail = ui.available_width();
        ui.vertical(|ui| {
            ui.set_max_width(avail.max(80.0));
            ui.horizontal_wrapped(|ui| {
                let name = c.author.trim();
                if name.is_empty() {
                    ui.strong("匿名");
                } else if ui.link(name).on_hover_text("点击 @ 提及").clicked() {
                    composer_actions.push(ComposerAction::Mention {
                        nickname: c.author.clone(),
                        sec_uid: c.author_sec_uid.clone(),
                    });
                }
                if !c.reply_to.trim().is_empty() {
                    ui.label(format!("回复 {}", c.reply_to.trim()));
                }
            });
            if !c.text.trim().is_empty() {
                render_text_with_emojis(ui, &c.text, emoji_map, textures);
            }
            if !c.pics.is_empty() {
                ui.horizontal_wrapped(|ui| {
                    for p in &c.pics {
                        image_or_placeholder(ui, &p.thumb, egui::vec2(72.0, 72.0), textures);
                    }
                });
            }
            ui.horizontal_wrapped(|ui| {
                let like_text = format!("赞 {}", c.likes.max(0));
                if ui.selectable_label(c.liked, like_text).clicked() {
                    cmds.push(UiCommand::ToggleCommentLike {
                        comment_id: c.id.clone(),
                        reply: is_reply,
                    });
                }
                if ui.button("回复").clicked() {
                    let (comment_id, reply_to_reply_id) = if is_reply {
                        (parent_id.unwrap_or("").to_string(), Some(c.id.clone()))
                    } else {
                        (c.id.clone(), None)
                    };
                    if !comment_id.is_empty() {
                        composer_actions.push(ComposerAction::Reply {
                            comment_id,
                            reply_to_reply_id,
                            nickname: c.author.clone(),
                            sec_uid: c.author_sec_uid.clone(),
                        });
                    }
                }
                if !is_reply {
                    let reply_label = if c.replies > 0 {
                        format!("展开 {} 条回复", c.replies)
                    } else {
                        "展开回复".to_string()
                    };
                    if ui.button(reply_label).clicked() {
                        cmds.push(UiCommand::LoadReplies {
                            comment_id: c.id.clone(),
                        });
                    }
                }
            });
        });
    });

    if !is_reply {
        if let Some(rv) = replies.get(&c.id) {
            ui.indent(("comment_replies", c.id.as_str()), |ui| {
                if rv.loading && rv.items.is_empty() {
                    ui.small("回复加载中…");
                }
                if let Some(err) = &rv.error {
                    ui.colored_label(ERROR_COLOR, err);
                }
                for r in &rv.items {
                    render_comment_row(
                        ui,
                        r,
                        textures,
                        emoji_map,
                        replies,
                        true,
                        Some(c.id.as_str()),
                        cmds,
                        composer_actions,
                    );
                }
                if rv.has_more && !rv.loading && ui.button("加载更早回复").clicked() {
                    cmds.push(UiCommand::LoadMoreReplies {
                        comment_id: c.id.clone(),
                    });
                }
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn emoji_map() -> HashMap<String, String> {
        let mut map = HashMap::new();
        map.insert(
            "微笑".to_string(),
            "https://p.example/smile.png".to_string(),
        );
        map.insert("哭".to_string(), "https://p.example/cry.png".to_string());
        map
    }

    #[test]
    fn split_tokens_plain_text_and_empty() {
        let map = emoji_map();
        assert_eq!(
            split_emoji_tokens("普通文本没有表情", &map),
            vec![EmojiToken::Text("普通文本没有表情".into())]
        );
        assert!(split_emoji_tokens("", &map).is_empty());
    }

    #[test]
    fn split_tokens_emoji_and_mixed() {
        let map = emoji_map();
        assert_eq!(
            split_emoji_tokens("[微笑]", &map),
            vec![EmojiToken::Emoji {
                name: "微笑".into(),
                url: "https://p.example/smile.png".into(),
            }]
        );
        assert_eq!(
            split_emoji_tokens("你好[微笑]世界[哭]!", &map),
            vec![
                EmojiToken::Text("你好".into()),
                EmojiToken::Emoji {
                    name: "微笑".into(),
                    url: "https://p.example/smile.png".into(),
                },
                EmojiToken::Text("世界".into()),
                EmojiToken::Emoji {
                    name: "哭".into(),
                    url: "https://p.example/cry.png".into(),
                },
                EmojiToken::Text("!".into()),
            ]
        );
        // 连续表情之间没有空文本 token。
        assert_eq!(
            split_emoji_tokens("[微笑][哭]", &map),
            vec![
                EmojiToken::Emoji {
                    name: "微笑".into(),
                    url: "https://p.example/smile.png".into(),
                },
                EmojiToken::Emoji {
                    name: "哭".into(),
                    url: "https://p.example/cry.png".into(),
                },
            ]
        );
    }

    #[test]
    fn split_tokens_unknown_and_unclosed_brackets_stay_text() {
        let map = emoji_map();
        // 未知表情保持原文（包含前后的已知/未知混合）。
        assert_eq!(
            split_emoji_tokens("a[未知]b[微笑]c", &map),
            vec![
                EmojiToken::Text("a[未知]b".into()),
                EmojiToken::Emoji {
                    name: "微笑".into(),
                    url: "https://p.example/smile.png".into(),
                },
                EmojiToken::Text("c".into()),
            ]
        );
        // 空 name、未闭合 '['、嵌套 '[' 均保持文本不丢失。
        assert_eq!(
            split_emoji_tokens("[]x[", &map),
            vec![EmojiToken::Text("[]x[".into())]
        );
        assert_eq!(
            split_emoji_tokens("[a[微笑]", &map),
            vec![
                EmojiToken::Text("[a".into()),
                EmojiToken::Emoji {
                    name: "微笑".into(),
                    url: "https://p.example/smile.png".into(),
                },
            ]
        );
    }

    #[test]
    fn decode_image_rejects_empty_and_garbage() {
        assert!(decode_image(&[]).is_none());
        assert!(decode_image(b"not an image").is_none());
    }

    #[test]
    fn decode_image_decodes_png_bytes() {
        // 用 png 编码器生成一个 1x1 红色 PNG（合法 CRC/IDAT），不需要网络或文件。
        let mut bytes = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut bytes, 1, 1);
            enc.set_color(png::ColorType::Rgba);
            enc.set_depth(png::BitDepth::Eight);
            let mut writer = enc.write_header().unwrap();
            writer.write_image_data(&[255, 0, 0, 255]).unwrap();
        }
        let img = decode_image(&bytes).expect("decode 1x1 png");
        assert_eq!(img.resolution(), [1, 1]);
        assert_eq!(img.pixels()[0].r(), 255);
    }

    #[test]
    fn texture_cache_is_bounded_and_evicts_oldest() {
        let mut panel = CommentsPanel::new();
        for i in 0..(MAX_TEXTURES + 5) {
            panel.insert_texture_slot(format!("u{i}"), None);
        }
        assert_eq!(panel.textures.len(), MAX_TEXTURES);
        assert!(!panel.textures.contains_key("u0"));
        assert!(!panel.textures.contains_key("u4"));
        assert!(panel.textures.contains_key("u5"));
        assert!(panel
            .textures
            .contains_key(&format!("u{}", MAX_TEXTURES + 4)));
        // 已存在键不重复占位/不重复入队。
        panel.insert_texture_slot("u5".into(), None);
        assert_eq!(panel.textures.len(), MAX_TEXTURES);
    }

    fn comment(id: &str, liked: bool, likes: i64) -> Comment {
        Comment {
            id: id.into(),
            text: "t".into(),
            author: "a".into(),
            author_sec_uid: String::new(),
            avatar: String::new(),
            reply_to: String::new(),
            reply_to_sec_uid: String::new(),
            reply_to_reply_id: String::new(),
            likes,
            replies: 0,
            created_at: 0,
            liked,
            pics: Vec::new(),
        }
    }

    fn png_1x1() -> Vec<u8> {
        let mut bytes = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut bytes, 1, 1);
            enc.set_color(png::ColorType::Rgba);
            enc.set_depth(png::BitDepth::Eight);
            let mut writer = enc.write_header().unwrap();
            writer.write_image_data(&[255, 0, 0, 255]).unwrap();
        }
        bytes
    }

    #[test]
    fn ensure_requests_dedupes_new_urls_and_only_requests_once() {
        let mut panel = CommentsPanel::new();
        let batch = vec![
            "u1".to_string(),
            "u1".to_string(),
            " u2 ".to_string(),
            "".to_string(),
            "   ".to_string(),
        ];
        assert_eq!(panel.ensure_requests(&batch), vec!["u1", "u2"]);
        assert_eq!(panel.image_state("u1"), Some(ImageState::Requested));
        assert!(panel.textures.contains_key("u1"));
        assert!(panel.textures.contains_key("u2"));
        // 重复帧调用不产生重复请求，也不重复插入占位。
        assert!(panel.ensure_requests(&batch).is_empty());
        assert!(panel.ensure_requests(&batch).is_empty());
        assert_eq!(panel.textures.len(), 2);
        // 新 URL 仅首次出现时请求一次。
        assert_eq!(
            panel.ensure_requests(&["u2".into(), "u3".into()]),
            vec!["u3"]
        );
        assert!(panel.ensure_requests(&["u3".into()]).is_empty());
    }

    #[test]
    fn evicted_texture_is_not_re_requested_on_later_frames() {
        let mut panel = CommentsPanel::new();
        assert_eq!(
            panel.ensure_requests(&["u1".into(), "u2".into()]),
            vec!["u1", "u2"]
        );
        let extra: Vec<String> = (0..MAX_TEXTURES + 5).map(|i| format!("x{i}")).collect();
        assert_eq!(panel.ensure_requests(&extra).len(), MAX_TEXTURES + 5);
        assert_eq!(panel.textures.len(), MAX_TEXTURES);
        // 最早插入的 u1/u2 被淘汰：纹理移除、状态标记 Evicted。
        assert!(!panel.textures.contains_key("u1"));
        assert_eq!(panel.image_state("u1"), Some(ImageState::Evicted));
        assert_eq!(panel.image_state("u2"), Some(ImageState::Evicted));

        // 后续帧再次收集全部旧 URL：不重发 FetchImage、不重插占位（缓存不抖动）。
        let mut all = vec!["u1".to_string(), "u2".to_string()];
        all.extend(extra.iter().cloned());
        for _ in 0..5 {
            assert!(panel.ensure_requests(&all).is_empty());
            assert_eq!(panel.textures.len(), MAX_TEXTURES);
            assert!(!panel.textures.contains_key("u1"));
            assert_eq!(panel.image_state("u1"), Some(ImageState::Evicted));
        }
        // 新的 URL 仍只请求一次。
        assert_eq!(panel.ensure_requests(&["fresh".into()]), vec!["fresh"]);
        assert!(panel.ensure_requests(&["fresh".into()]).is_empty());
    }

    #[test]
    fn explicit_retry_clears_failed_and_evicted_states_only() {
        let mut panel = CommentsPanel::new();
        panel.ensure_requests(&["evicted".into(), "failed".into(), "ok".into()]);
        panel
            .image_states
            .insert("evicted".into(), ImageState::Evicted);
        panel
            .image_states
            .insert("failed".into(), ImageState::Failed);
        panel.image_states.insert("ok".into(), ImageState::Loaded);

        panel.retry_failed_images();

        assert_eq!(panel.image_state("evicted"), None);
        assert_eq!(panel.image_state("failed"), None);
        assert_eq!(panel.image_state("ok"), Some(ImageState::Loaded));
        // 仅被清除的 URL 在下一帧重新各请求一次。
        assert_eq!(
            panel.ensure_requests(&["evicted".into(), "failed".into(), "ok".into()]),
            vec!["evicted", "failed"]
        );
    }

    #[test]
    fn on_image_marks_loaded_or_failed_and_blocks_auto_retry() {
        let ctx = egui::Context::default();
        let mut panel = CommentsPanel::new();
        panel.ensure_requests(&["good".into(), "bad".into()]);
        panel.on_image(&ctx, "good".into(), png_1x1());
        panel.on_image(&ctx, "bad".into(), Vec::new());

        assert_eq!(panel.image_state("good"), Some(ImageState::Loaded));
        assert!(matches!(panel.textures.get("good"), Some(Some(_))));
        assert_eq!(panel.image_state("bad"), Some(ImageState::Failed));
        assert!(matches!(panel.textures.get("bad"), Some(None)));
        // 已加载/已失败均不再自动请求。
        assert!(panel
            .ensure_requests(&["good".into(), "bad".into()])
            .is_empty());
    }

    #[test]
    fn empty_state_label_distinguishes_missing_video() {
        assert_eq!(empty_comments_label("v1"), "暂无评论");
        assert_eq!(
            empty_comments_label(""),
            "当前没有视频，视频开始后自动加载评论"
        );
        assert_eq!(
            empty_comments_label("  "),
            "当前没有视频，视频开始后自动加载评论"
        );
    }

    #[test]
    fn panel_state_events_update_comments_replies_and_likes() {
        let mut panel = CommentsPanel::new();
        panel.on_comments_event(
            "v1".into(),
            true,
            vec![comment("c1", false, 1)],
            true,
            false,
            None,
        );
        assert_eq!(panel.comments.len(), 1);
        assert!(panel.has_more);
        assert!(!panel.loading);

        panel.on_replies_event("c1".into(), vec![comment("r1", false, 2)], false, None);
        panel.on_comment_like_updated("r1", true, 3);
        let r = &panel.replies["c1"].items[0];
        assert!(r.liked);
        assert_eq!(r.likes, 3);
        panel.on_comment_like_updated("c1", true, 2);
        assert!(panel.comments[0].liked);
        assert_eq!(panel.comments[0].likes, 2);

        // 切换视频/重置：清空回复。
        panel.on_comments_event("v2".into(), true, vec![], false, false, Some("err".into()));
        assert!(panel.replies.is_empty());
        assert_eq!(panel.error.as_deref(), Some("err"));

        panel.on_emojis_event(vec![Emoji {
            name: "微笑".into(),
            url: "https://p.example/smile.png".into(),
        }]);
        assert_eq!(
            panel.emoji_map.get("微笑").map(String::as_str),
            Some("https://p.example/smile.png")
        );
    }
    fn mention(nick: &str, sec: &str) -> PublishMention {
        PublishMention {
            user_id: String::new(),
            sec_uid: sec.into(),
            nickname: nick.into(),
        }
    }

    fn image_attachment(name: &str, pasted: bool) -> DraftAttachment {
        let data = png_1x1();
        let meta = validate_attachment(&data).unwrap();
        DraftAttachment {
            data,
            file_name: name.into(),
            pasted,
            meta,
            preview: None,
        }
    }

    #[test]
    fn validate_attachment_checks_size_and_format() {
        assert_eq!(
            validate_attachment(&png_1x1()),
            Ok(ImageMeta {
                width: 1,
                height: 1,
                format: "png"
            })
        );
        assert_eq!(validate_attachment(&[]).unwrap_err(), MSG_IMAGE_EMPTY);
        assert_eq!(
            validate_attachment(b"not an image").unwrap_err(),
            "不支持的图片格式或图片已损坏"
        );
        let big = vec![0u8; MAX_COMMENT_IMAGE_BYTES + 1];
        assert_eq!(validate_attachment(&big).unwrap_err(), MSG_IMAGE_TOO_LARGE);
        assert_eq!(MAX_COMMENT_IMAGE_BYTES, 10 * 1024 * 1024);
    }

    #[test]
    fn encode_rgba_png_roundtrips_and_rejects_invalid_input() {
        let png = encode_rgba_png(1, 1, &[255, 0, 0, 255]).unwrap();
        assert!(png.starts_with(&[0x89, b'P', b'N', b'G']));
        let img = decode_image(&png).expect("decode pasted png");
        assert_eq!(img.resolution(), [1, 1]);
        assert_eq!(img.pixels()[0].r(), 255);

        assert_eq!(
            encode_rgba_png(0, 1, &[]).unwrap_err(),
            MSG_CLIPBOARD_INVALID
        );
        assert_eq!(
            encode_rgba_png(1, 1, &[1, 2, 3]).unwrap_err(),
            MSG_CLIPBOARD_INVALID
        );

        // egui ColorImage → RGBA 直通字节。
        let color =
            egui::ColorImage::from_rgba_unmultiplied([2, 1], &[255, 0, 0, 255, 0, 255, 0, 128]);
        let (w, h, rgba) = color_image_to_rgba(&color);
        assert_eq!((w, h), (2, 1));
        assert_eq!(rgba.len(), 8);
        assert_eq!(&rgba[0..4], &[255, 0, 0, 255]);
        assert_eq!(&rgba[4..8], &[0, 255, 0, 128]);
    }

    #[test]
    fn mention_filtering_token_boundaries_and_append() {
        // 与后端一致：token 子串出现即命中（不要求空白/结尾边界；`@小明，你好` 命中）。
        assert!(text_has_mention_token("@小明", "@小"));
        assert!(text_has_mention_token("@小明", "@小明"));
        assert!(text_has_mention_token("你好 @小 呀", "@小"));
        assert!(text_has_mention_token("你好@小呀", "@小"));
        assert!(text_has_mention_token("你好@小明", "@小明"));
        assert!(text_has_mention_token("@小明，你好", "@小明"));
        assert!(!text_has_mention_token("没有提及", "@小明"));
        assert!(!text_has_mention_token("x", ""));

        let mentions = vec![
            mention("小", "sec-short"),
            mention("小明", "sec-ming"),
            mention("已删", "sec-del"),
        ];
        // 子串匹配会同时保留 `@小` 与 `@小明`（后端按最长昵称/不重叠解析）。
        let filtered = filter_mentions_for_text("@小明，你好", &mentions);
        assert_eq!(
            filtered
                .iter()
                .map(|m| m.nickname.as_str())
                .collect::<Vec<_>>(),
            vec!["小", "小明"]
        );
        let filtered = filter_mentions_for_text("你好 @小明 和 @小", &mentions);
        assert_eq!(
            filtered
                .iter()
                .map(|m| m.nickname.as_str())
                .collect::<Vec<_>>(),
            vec!["小", "小明"]
        );
        // 孤儿提及被丢弃；重复出现只保留一条。
        let only = filter_mentions_for_text("只有 @小明,@小明", &mentions);
        assert_eq!(
            only.iter().map(|m| m.nickname.as_str()).collect::<Vec<_>>(),
            vec!["小", "小明"]
        );
        assert!(filter_mentions_for_text("没有提及", &mentions).is_empty());

        // 追加 @ 昵称：空文本/无空白/已有完整 token 去重。
        let mut text = String::new();
        append_mention(&mut text, "甲");
        assert_eq!(text, "@甲 ");
        append_mention(&mut text, "甲");
        assert_eq!(text, "@甲 ");
        let mut text = "你好".to_string();
        append_mention(&mut text, "乙");
        assert_eq!(text, "你好 @乙 ");
        let mut text = "@小明 ".to_string();
        append_mention(&mut text, "小");
        assert_eq!(text, "@小明 @小 ");

        // register_mention 按昵称+sec_uid 去重，忽略空昵称。
        let mut list = Vec::new();
        assert!(register_mention(&mut list, "甲", "s1"));
        assert!(!register_mention(&mut list, "甲", "s1"));
        assert!(register_mention(&mut list, "甲", "s2"));
        assert!(!register_mention(&mut list, "  ", "s3"));
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].user_id, "");
        assert_eq!(list[0].sec_uid, "s1");
    }

    #[test]
    fn begin_open_for_video_clears_stale_video_and_draft_on_switch() {
        let mut panel = CommentsPanel::new();
        panel.video_id = "v1".into();
        panel.comments.push(comment("c1", false, 0));
        panel.composer.text = "old draft".into();
        panel.composer.reply_target = Some(ReplyTarget {
            comment_id: "c1".into(),
            reply_to_reply_id: None,
            nickname: "甲".into(),
            sec_uid: "s".into(),
        });
        // 同一视频重开：保留草稿，只清空列表。
        panel.begin_open_for_video(Some("v1"));
        assert_eq!(panel.video_id, "v1");
        assert_eq!(panel.composer.text, "old draft");
        assert!(panel.comments.is_empty());
        // 切到新视频：同步新 video_id 并清掉旧草稿/回复目标。
        panel.begin_open_for_video(Some(" v2 "));
        assert_eq!(panel.video_id, "v2");
        assert!(panel.composer.text.is_empty());
        assert!(panel.composer.reply_target.is_none());
        panel.begin_open_for_video(None);
        assert!(panel.open);
    }

    #[test]
    fn composer_actions_set_reply_target_and_mentions() {
        let mut composer = Composer::new();
        apply_composer_action(
            &mut composer,
            ComposerAction::Reply {
                comment_id: "c1".into(),
                reply_to_reply_id: None,
                nickname: "甲".into(),
                sec_uid: "sec-a".into(),
            },
        );
        assert_eq!(
            composer.reply_target,
            Some(ReplyTarget {
                comment_id: "c1".into(),
                reply_to_reply_id: None,
                nickname: "甲".into(),
                sec_uid: "sec-a".into(),
            })
        );
        assert_eq!(composer.text, "@甲 ");
        assert_eq!(composer.mentions.len(), 1);

        // 回复楼中楼回复：携带 reply_to_reply_id，并自动追加 @。
        apply_composer_action(
            &mut composer,
            ComposerAction::Reply {
                comment_id: "c1".into(),
                reply_to_reply_id: Some("r9".into()),
                nickname: "乙".into(),
                sec_uid: "sec-b".into(),
            },
        );
        assert_eq!(
            composer
                .reply_target
                .as_ref()
                .unwrap()
                .reply_to_reply_id
                .as_deref(),
            Some("r9")
        );
        assert_eq!(composer.text, "@乙 @甲 ");
        assert_eq!(composer.mentions.len(), 2);

        // 仅 @ 提及不改变回复目标（追加在末尾）。
        apply_composer_action(
            &mut composer,
            ComposerAction::Mention {
                nickname: "丙".into(),
                sec_uid: "sec-c".into(),
            },
        );
        assert_eq!(composer.reply_target.as_ref().unwrap().comment_id, "c1");
        assert_eq!(composer.text, "@乙 @甲 @丙 ");
        assert_eq!(composer.mentions.len(), 3);

        // 已有正文时点击回复：@ 插入文本开头。
        let mut composer = Composer::new();
        composer.text = "你好".into();
        apply_composer_action(
            &mut composer,
            ComposerAction::Reply {
                comment_id: "c2".into(),
                reply_to_reply_id: None,
                nickname: "丁".into(),
                sec_uid: "sec-d".into(),
            },
        );
        assert_eq!(composer.text, "@丁 你好");
        assert_eq!(composer.mentions.len(), 1);
        // 再次点击同一回复：不重复插入 @。
        apply_composer_action(
            &mut composer,
            ComposerAction::Reply {
                comment_id: "c2".into(),
                reply_to_reply_id: None,
                nickname: "丁".into(),
                sec_uid: "sec-d".into(),
            },
        );
        assert_eq!(composer.text, "@丁 你好");
        assert_eq!(composer.mentions.len(), 1);
    }

    #[test]
    fn composer_build_draft_validates_and_maps_fields() {
        let mut composer = Composer::new();
        assert_eq!(composer.build_draft("").unwrap_err(), MSG_PUBLISH_NO_VIDEO);
        assert_eq!(composer.build_draft("v1").unwrap_err(), MSG_PUBLISH_EMPTY);

        // 空白正文 + 合法图片：允许发送。
        composer.text = "   ".into();
        composer.image = Some(image_attachment("paste.png", true));
        let draft = composer.build_draft(" v1 ").unwrap();
        assert_eq!(draft.video_id, "v1");
        assert_eq!(draft.text, "");
        let img = draft.image.as_ref().unwrap();
        assert_eq!(img.file_name, "paste.png");
        assert!(img.pasted);
        assert_eq!(draft.reply_id, None);

        // 正文 trim + mentions 仅保留文本中出现的项 + 回复映射。
        composer.text = "  @甲 你好  ".into();
        composer.mentions = vec![mention("甲", "sec-a"), mention("已删", "sec-del")];
        let draft = composer.build_draft("v1").unwrap();
        assert_eq!(draft.text, "@甲 你好");
        assert_eq!(
            draft
                .mentions
                .iter()
                .map(|m| m.nickname.as_str())
                .collect::<Vec<_>>(),
            vec!["甲"]
        );
        assert_eq!(draft.reply_id, None);

        composer.reply_target = Some(ReplyTarget {
            comment_id: "c1".into(),
            reply_to_reply_id: None,
            nickname: "甲".into(),
            sec_uid: "sec-a".into(),
        });
        let draft = composer.build_draft("v1").unwrap();
        assert_eq!(draft.reply_id.as_deref(), Some("c1"));
        assert_eq!(draft.reply_to_reply_id, None);

        composer.reply_target = Some(ReplyTarget {
            comment_id: "c1".into(),
            reply_to_reply_id: Some("r2".into()),
            nickname: "乙".into(),
            sec_uid: "sec-b".into(),
        });
        let draft = composer.build_draft("v1").unwrap();
        assert_eq!(draft.reply_id.as_deref(), Some("c1"));
        assert_eq!(draft.reply_to_reply_id.as_deref(), Some("r2"));

        // 附件过大/损坏：发送前校验报错。
        composer.image = Some(DraftAttachment {
            data: vec![0u8; MAX_COMMENT_IMAGE_BYTES + 1],
            file_name: "big.png".into(),
            pasted: false,
            meta: ImageMeta {
                width: 1,
                height: 1,
                format: "png",
            },
            preview: None,
        });
        assert_eq!(composer.build_draft("v1").unwrap_err(), MSG_IMAGE_TOO_LARGE);
        composer.image = Some(DraftAttachment {
            data: b"bad".to_vec(),
            file_name: "bad.bin".into(),
            pasted: false,
            meta: ImageMeta {
                width: 1,
                height: 1,
                format: "png",
            },
            preview: None,
        });
        assert_eq!(
            composer.build_draft("v1").unwrap_err(),
            "不支持的图片格式或图片已损坏"
        );
    }

    #[test]
    fn panel_publish_state_preserves_draft_and_published_clears_matching_video() {
        let mut panel = CommentsPanel::new();
        panel.on_comments_event("v1".into(), true, vec![], false, false, None);
        panel.composer.text = "@甲 你好".into();
        panel.composer.reply_target = Some(ReplyTarget {
            comment_id: "c1".into(),
            reply_to_reply_id: None,
            nickname: "甲".into(),
            sec_uid: "sec-a".into(),
        });
        panel.composer.mentions = vec![mention("甲", "sec-a")];
        panel.composer.image = Some(image_attachment("a.png", false));

        // 发布中：busy 状态。
        panel.on_comment_publish_state(true, Some(MSG_PUBLISH_BUSY.to_string()));
        assert!(panel.composer.busy);
        assert_eq!(panel.composer.message.as_deref(), Some(MSG_PUBLISH_BUSY));

        // 失败/ManualRetry：busy=false + 消息，草稿/附件/回复目标完整保留。
        panel.on_comment_publish_state(false, Some("验证已通过，请重新点击发送评论".into()));
        assert!(!panel.composer.busy);
        assert_eq!(
            panel.composer.message.as_deref(),
            Some("验证已通过，请重新点击发送评论")
        );
        assert_eq!(panel.composer.text, "@甲 你好");
        assert!(panel.composer.reply_target.is_some());
        assert_eq!(panel.composer.mentions.len(), 1);
        assert!(panel.composer.image.is_some());

        // 其它视频的 CommentPublished 不清空草稿。
        assert!(!panel.on_comment_published("v2"));
        assert_eq!(panel.composer.text, "@甲 你好");
        assert!(panel.composer.image.is_some());

        // 匹配视频：清空草稿/附件/回复目标/状态。
        panel.on_comment_publish_state(true, Some(MSG_PUBLISH_BUSY.to_string()));
        assert!(panel.on_comment_published("v1"));
        assert_eq!(panel.composer.text, "");
        assert!(panel.composer.reply_target.is_none());
        assert!(panel.composer.mentions.is_empty());
        assert!(panel.composer.image.is_none());
        assert!(!panel.composer.busy);
        assert!(panel.composer.message.is_none());
    }

    #[test]
    fn panel_video_switch_and_attach_helpers() {
        let mut panel = CommentsPanel::new();
        panel.composer.text = "草稿".into();
        // 首次设置视频：不清空草稿。
        panel.on_comments_event("v1".into(), true, vec![], false, false, None);
        assert_eq!(panel.composer.text, "草稿");
        // 切换到其它视频：丢弃旧视频草稿。
        panel.on_comments_event("v2".into(), true, vec![], false, false, None);
        assert_eq!(panel.composer.text, "");

        // 附加图片字节：成功写入 meta/预览并清除错误。
        let ctx = egui::Context::default();
        panel.composer.error = Some("旧错误".into());
        panel.attach_image_bytes(&ctx, png_1x1(), "a.png".into(), false);
        let img = panel.composer.image.as_ref().expect("attached");
        assert_eq!(img.file_name, "a.png");
        assert!(!img.pasted);
        assert_eq!(img.meta.format, "png");
        assert!(img.preview.is_some());
        assert!(panel.composer.error.is_none());

        // 损坏图片：保留旧附件并显示中文错误。
        panel.attach_image_bytes(&ctx, b"bad".to_vec(), "b.bin".into(), true);
        assert_eq!(
            panel.composer.error.as_deref(),
            Some("不支持的图片格式或图片已损坏")
        );
        assert_eq!(panel.composer.image.as_ref().unwrap().file_name, "a.png");

        // handle_event 消费发布事件。
        panel.composer.text = "x".into();
        assert!(panel.handle_event(
            CoreEvent::CommentPublishState {
                busy: true,
                message: Some(MSG_PUBLISH_BUSY.into())
            },
            &ctx
        ));
        assert!(panel.composer.busy);
        assert!(panel.handle_event(
            CoreEvent::CommentPublished {
                video_id: "v2".into(),
                comment: mydouyin_core::runtime::PublishedComment {
                    id: "c1".into(),
                    text: "x".into(),
                },
            },
            &ctx
        ));
        assert_eq!(panel.composer.text, "");
        assert!(!panel.composer.busy);
    }
}
