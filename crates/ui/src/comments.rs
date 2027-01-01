//! 评论抽屉 UI：图片解码缓存、表情内联拆分渲染、评论/回复列表与状态占位。
//!
//! UI 不直接访问网络：所有加载/点赞/图片下载均通过 `CoreHandle` 发送 `UiCommand`，
//! 并在 `app` 事件循环中消费 `CoreEvent::{Comments, Replies, Emojis, CommentLikeUpdated, Image}`。

use std::collections::{HashMap, VecDeque};

use eframe::egui;
use mydouyin_core::runtime::{Comment, CoreEvent, CoreHandle, Emoji, UiCommand};

/// UI 图片纹理缓存条目上限（内存有界）。
pub const MAX_TEXTURES: usize = 256;
/// 单张解码图片最大像素数（防御超大图占用内存）。
pub const MAX_DECODED_PIXELS: u64 = 8_000_000;
/// 错误提示颜色（浅/深色主题均可见）。
const ERROR_COLOR: egui::Color32 = egui::Color32::from_rgb(220, 90, 90);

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
    let img = image::load_from_memory(bytes).ok()?;
    let rgba = img.to_rgba8();
    let (w, h) = rgba.dimensions();
    if w == 0 || h == 0 || (w as u64).saturating_mul(h as u64) > MAX_DECODED_PIXELS {
        return None;
    }
    Some(egui::ColorImage::from_rgba_unmultiplied(
        [w as usize, h as usize],
        rgba.as_raw(),
    ))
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
    texture_order: VecDeque<String>,
    texture_seq: u64,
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
            texture_order: VecDeque::new(),
            texture_seq: 0,
        }
    }

    /// 打开面板时清空本地旧内容（等待核心 `Comments{reset:true}` 事件）。
    pub fn begin_open(&mut self) {
        self.open = true;
        self.comments.clear();
        self.replies.clear();
        self.has_more = false;
        self.error = None;
        self.loading = true;
    }

    pub fn close(&mut self) {
        self.open = false;
        self.loading = false;
    }

    /// 写入/替换某个 URL 的纹理槽位：容量超过上限时按最早插入淘汰。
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
            self.textures.remove(&oldest);
        }
        self.textures.insert(url.clone(), tex);
        self.texture_order.push_back(url);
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
        self.video_id = video_id;
        self.comments = items;
        self.has_more = has_more;
        self.loading = loading;
        self.error = error;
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
                self.insert_texture_slot(url, Some(tex));
            }
            None => self.insert_texture_slot(url, None),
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

    /// 渲染整个评论抽屉内容（右侧面板内）。
    pub fn show(&mut self, ui: &mut egui::Ui, handle: &CoreHandle) {
        let mut cmds: Vec<UiCommand> = Vec::new();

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

        // 收集本轮需要的图片 URL：首次出现插入占位并请求核心下载（每 URL 一次）。
        let needed = self.collect_urls();
        for url in needed {
            let url = url.trim().to_string();
            if url.is_empty() || self.textures.contains_key(&url) {
                continue;
            }
            self.insert_texture_slot(url.clone(), None);
            handle.send(UiCommand::FetchImage { url });
        }

        if self.loading && self.comments.is_empty() {
            ui.label("评论加载中…");
        }
        if let Some(err) = &self.error {
            ui.colored_label(ERROR_COLOR, err);
        }
        if self.comments.is_empty() && !self.loading && self.error.is_none() {
            ui.label("暂无评论");
        }

        let comments = &self.comments;
        let replies = &self.replies;
        let textures = &self.textures;
        let emoji_map = &self.emoji_map;
        let has_more = self.has_more;
        let loading = self.loading;

        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                for c in comments {
                    render_comment_row(ui, c, textures, emoji_map, replies, false, &mut cmds);
                }
                if has_more && !loading && ui.button("加载更多评论").clicked() {
                    cmds.push(UiCommand::LoadMoreComments);
                }
                if loading && !comments.is_empty() {
                    ui.small("加载中…");
                }
            });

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
    cmds: &mut Vec<UiCommand>,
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
                ui.strong(if c.author.trim().is_empty() {
                    "匿名"
                } else {
                    c.author.as_str()
                });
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
                    render_comment_row(ui, r, textures, emoji_map, replies, true, cmds);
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
}
