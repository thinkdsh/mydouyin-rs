//! 主界面壳：视频上屏、叠加控制条、快捷键、侧栏与自动截图。
//!
//! UI 不直接访问网络：所有播放/设置/历史操作都通过 [`CoreHandle`] 发送
//! [`UiCommand`]，并在每帧从核心事件通道排空 [`CoreEvent`] 更新界面状态。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui;
use mydouyin_core::history::HistoryEntry;
use mydouyin_core::runtime::{AccountView, CoreEvent, CoreHandle, InteractionSnapshot, UiCommand};
use mydouyin_core::settings::Settings;
use mydouyin_media::mf::VideoFrame;

use crate::accounts_ui::{
    account_display_name, account_initial, account_label, import_can_submit,
    import_submitted_successfully, is_current_account, login_banner_text, MSG_BUSY_HINT,
    MSG_IMPORT_PLACEHOLDER,
};
use crate::comments::CommentsPanel;
use crate::danmaku::{
    draw_danmaku, show_composer, DanmakuOverlay, DANMAKU_LANES, DANMAKU_LIFETIME_MS,
    DANMAKU_OPACITY,
};
use crate::layout::{compute_video_layout, ScaleMode};
use crate::settings_panel::{format_time, rate_label, truncate_chars, RATE_OPTIONS, SMART_QUALITY};
use crate::shortcuts::{self, ShortcutAction};

/// A/D 快退/快进步长（毫秒）。
const SEEK_STEP_MS: i64 = 5_000;
/// 播放中无输入时叠加控制层的自动隐藏时间。
const OVERLAY_IDLE: Duration = Duration::from_secs(3);
/// 截图模式：至少展示过这么多帧即可触发。
const SHOT_MIN_FRAMES: u64 = 10;
/// 截图模式：最长等待时间（网络过慢/无帧时兜底截图后退出）。
const SHOT_TIMEOUT: Duration = Duration::from_secs(8);
const MINI_SIZE: [f32; 2] = [360.0, 202.0];
const NORMAL_SIZE: [f32; 2] = [1280.0, 800.0];
/// 指针位于窗口底部该高度内时保持控制条可见。
const BOTTOM_HOVER_PX: f32 = 96.0;
/// 退出时留给 core 线程持久化进度/设置的宽限时间。
const SHUTDOWN_GRACE: Duration = Duration::from_millis(250);
/// 验证模态标题（不包含具体场景/URL）。
pub const VERIFY_MODAL_TITLE: &str = "抖音要求验证，请在弹出的窗口完成验证";

/// 当前播放视频的展示元信息（来自 `CoreEvent::VideoStarted`）。
#[derive(Debug, Clone)]
struct CurrentMeta {
    /// 当前播放视频 ID（用于匹配 `CoreEvent::Danmaku` 快照归属）。
    id: String,
    desc: String,
    author: String,
    /// 作者数字 UID（空表示缺失：禁用关注按钮）。
    author_uid: String,
    qualities: Vec<String>,
    quality: String,
    resumed_from_ms: i64,
}

pub struct MydouyinApp {
    handle: CoreHandle,
    tex: Option<egui::TextureHandle>,
    video_size: [usize; 2],
    meta: Option<CurrentMeta>,
    progress_ms: i64,
    duration_ms: i64,
    playing: bool,
    ended: bool,
    rate: f32,
    volume: f32,
    muted: bool,
    loop_one: bool,
    settings: Settings,
    history: Vec<HistoryEntry>,
    show_settings: bool,
    show_history: bool,
    show_account_panel: bool,
    show_import_dialog: bool,
    accounts: Vec<AccountView>,
    current_account: Option<AccountView>,
    login_busy: bool,
    login_message: Option<String>,
    import_text: String,
    /// 验证提示：进行中显示不可关闭模态；结束后显示可关闭横幅。
    verify_active: bool,
    verify_hint: Option<String>,
    verify_scene: Option<String>,
    verify_message: Option<String>,
    fullscreen: bool,
    mini_mode: bool,
    clear_screen: bool,
    scale_mode: ScaleMode,
    error_banner: Option<String>,
    /// 当前视频互动状态（来自 `CoreEvent::Interaction`，含乐观更新与回滚）。
    interaction: Option<InteractionSnapshot>,
    /// 评论抽屉视图状态（X 快捷键/评论按钮切换，面板渲染与图片/表情缓存）。
    comments: CommentsPanel,
    /// 弹幕叠加层状态（当前视频可见集合 + 发送输入框）。
    danmaku: DanmakuOverlay,
    shot: Option<PathBuf>,
    shot_requested: bool,
    frames_shown: u64,
    // --- 内部交互状态 ---
    seeking: bool,
    controls_visible: bool,
    last_activity: Instant,
    started_at: Instant,
    shot_done: Arc<AtomicBool>,
    close_sent: bool,
    shutdown_sent: bool,
}

impl MydouyinApp {
    pub fn new(handle: CoreHandle, shot: Option<PathBuf>) -> Self {
        let settings = Settings::default();
        let now = Instant::now();
        Self {
            handle,
            tex: None,
            video_size: [0, 0],
            meta: None,
            progress_ms: 0,
            duration_ms: 0,
            playing: false,
            ended: false,
            rate: settings.default_rate,
            volume: settings.volume,
            muted: settings.muted,
            loop_one: settings.loop_one,
            settings,
            history: Vec::new(),
            show_settings: false,
            show_history: false,
            show_account_panel: false,
            show_import_dialog: false,
            accounts: Vec::new(),
            current_account: None,
            login_busy: false,
            login_message: None,
            import_text: String::new(),
            verify_active: false,
            verify_hint: None,
            verify_scene: None,
            verify_message: None,
            fullscreen: false,
            mini_mode: false,
            clear_screen: false,
            scale_mode: ScaleMode::Fit,
            error_banner: None,
            interaction: None,
            comments: CommentsPanel::new(),
            danmaku: DanmakuOverlay::new(),
            shot,
            shot_requested: false,
            frames_shown: 0,
            seeking: false,
            controls_visible: true,
            last_activity: now,
            started_at: now,
            shot_done: Arc::new(AtomicBool::new(false)),
            close_sent: false,
            shutdown_sent: false,
        }
    }

    /// 排空核心事件并更新本地状态；返回最近一帧用于纹理上传。
    fn drain_events(&mut self, ctx: &egui::Context) -> Option<Arc<VideoFrame>> {
        let mut latest = None;
        while let Some(evt) = self.handle.try_recv() {
            // 后续读取结束/报错会更新读取内容与错误条，清掉此前残留的验证结果提示条。
            if !self.verify_active
                && matches!(
                    &evt,
                    CoreEvent::Error(_)
                        | CoreEvent::ReadData { result: Err(_), .. }
                        | CoreEvent::Comments { loading: false, .. }
                        | CoreEvent::Replies { .. }
                )
            {
                self.verify_message = None;
            }
            match evt {
                CoreEvent::Frame(f) => latest = Some(f),
                CoreEvent::VideoStarted {
                    id,
                    desc,
                    author,
                    author_uid,
                    width,
                    height,
                    duration_ms,
                    quality,
                    qualities,
                    resumed_from_ms,
                    ..
                } => {
                    let _ = (width, height);
                    // 切换视频：清空旧视频弹幕可见集合（新视频弹幕随后由 Danmaku 事件填充）。
                    self.danmaku.reset_for_video(&id);
                    self.meta = Some(CurrentMeta {
                        id,
                        desc,
                        author,
                        author_uid,
                        qualities,
                        quality,
                        resumed_from_ms,
                    });
                    if duration_ms > 0 {
                        self.duration_ms = duration_ms;
                    }
                    self.progress_ms = resumed_from_ms.max(0);
                    self.ended = false;
                    self.seeking = false;
                    self.error_banner = None;
                    self.last_activity = Instant::now();
                    self.controls_visible = true;
                }
                CoreEvent::Progress {
                    position_ms,
                    duration_ms,
                } => {
                    if !self.seeking {
                        self.progress_ms = position_ms;
                    }
                    if duration_ms > 0 {
                        self.duration_ms = duration_ms;
                    }
                }
                CoreEvent::PlaybackState {
                    playing,
                    ended,
                    rate,
                    volume,
                    muted,
                    loop_one,
                } => {
                    self.playing = playing;
                    self.ended = ended;
                    self.rate = rate;
                    self.volume = volume;
                    self.muted = muted;
                    self.loop_one = loop_one;
                }
                CoreEvent::Settings(s) => {
                    self.rate = s.default_rate;
                    self.volume = s.volume;
                    self.muted = s.muted;
                    self.loop_one = s.loop_one;
                    self.settings = s;
                }
                CoreEvent::History(h) => self.history = h,
                CoreEvent::Accounts { current, list } => {
                    self.current_account = current;
                    self.accounts = list;
                }
                CoreEvent::LoginState { busy, message } => {
                    if import_submitted_successfully(busy, message.as_deref()) {
                        self.show_import_dialog = false;
                        self.import_text.clear();
                    }
                    self.login_busy = busy;
                    self.login_message = message;
                }
                CoreEvent::VerifyRequired {
                    kind: _,
                    scene,
                    hint,
                } => {
                    self.verify_active = true;
                    self.verify_scene = Some(scene);
                    self.verify_hint = Some(hint.clone());
                    self.verify_message = Some(hint);
                }
                CoreEvent::VerifyState { active, message } => {
                    self.verify_active = active;
                    self.verify_message = message;
                    if !active {
                        self.verify_hint = None;
                        self.verify_scene = None;
                    }
                }
                // 评论/回复/表情/评论赞/发布状态/图片事件交给评论面板状态处理。
                CoreEvent::Comments { .. }
                | CoreEvent::Replies { .. }
                | CoreEvent::Emojis { .. }
                | CoreEvent::CommentLikeUpdated { .. }
                | CoreEvent::CommentPublishState { .. }
                | CoreEvent::CommentPublished { .. }
                | CoreEvent::Image { .. } => {
                    self.comments.handle_event(evt, ctx);
                }
                // 后台读取原始结果透传事件（评论读取已在 core 解析并转成 Comments/Replies/Emojis）。
                CoreEvent::ReadData { .. } => {}
                CoreEvent::Danmaku { video_id, items } => {
                    let current = self.meta.as_ref().map(|m| m.id.as_str());
                    self.danmaku.apply_snapshot(&video_id, items, current);
                }
                CoreEvent::Interaction(snapshot) => self.interaction = Some(snapshot),
                CoreEvent::Error(msg) => self.error_banner = Some(msg),
            }
        }
        latest
    }

    fn upload_frame(&mut self, ctx: &egui::Context, frame: &Arc<VideoFrame>) {
        let w = frame.width as usize;
        let h = frame.height as usize;
        if w == 0 || h == 0 || frame.rgba.len() < w * h * 4 {
            return;
        }
        let image = egui::ColorImage::from_rgba_unmultiplied([w, h], &frame.rgba);
        let same_size = self.video_size == [w, h];
        match &mut self.tex {
            Some(tex) if same_size => {
                // 原地更新已有纹理（全幅子区域更新），避免每帧重建 wgpu 纹理与绑定组。
                tex.set_partial([0, 0], image, egui::TextureOptions::LINEAR);
            }
            Some(tex) => tex.set(image, egui::TextureOptions::LINEAR),
            None => {
                self.tex =
                    Some(ctx.load_texture("video_frame", image, egui::TextureOptions::LINEAR));
            }
        }
        self.video_size = [w, h];
        self.frames_shown += 1;
    }

    fn set_fullscreen(&mut self, ctx: &egui::Context, next: bool) {
        self.fullscreen = next;
        ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(next));
    }

    fn set_mini(&mut self, ctx: &egui::Context, mini: bool) {
        self.mini_mode = mini;
        let size = if mini { MINI_SIZE } else { NORMAL_SIZE };
        ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::vec2(
            size[0], size[1],
        )));
        ctx.send_viewport_cmd(egui::ViewportCommand::WindowLevel(if mini {
            egui::WindowLevel::AlwaysOnTop
        } else {
            egui::WindowLevel::Normal
        }));
    }

    fn apply_action(&mut self, ctx: &egui::Context, action: ShortcutAction) {
        match action {
            ShortcutAction::TogglePlay => self.handle.send(UiCommand::PlayPause),
            ShortcutAction::PrevVideo => self.handle.send(UiCommand::Prev),
            ShortcutAction::NextVideo => self.handle.send(UiCommand::Next),
            ShortcutAction::SeekBack => self.handle.send(UiCommand::SeekBy(-SEEK_STEP_MS)),
            ShortcutAction::SeekForward => self.handle.send(UiCommand::SeekBy(SEEK_STEP_MS)),
            ShortcutAction::ToggleMute => {
                self.muted = !self.muted;
                self.handle.send(UiCommand::SetMuted(self.muted));
            }
            ShortcutAction::ToggleFullscreen => {
                let next = !self.fullscreen;
                self.set_fullscreen(ctx, next);
            }
            ShortcutAction::ToggleLike => self.handle.send(UiCommand::ToggleLike),
            ShortcutAction::ToggleCollect => self.handle.send(UiCommand::ToggleCollect),
            ShortcutAction::ToggleComments => self.toggle_comments(),
            ShortcutAction::Escape => {
                // 验证进行中不可关闭模态，也不响应 Escape 关闭其他面板。
                if self.verify_active {
                    return;
                }
                // 弹幕输入框优先于全屏：关闭输入框不连带退出全屏（避免一次 Esc 关两件事）。
                if self.danmaku.composer_open {
                    self.danmaku.close_composer();
                } else if self.fullscreen {
                    self.set_fullscreen(ctx, false);
                } else if self.show_import_dialog {
                    self.show_import_dialog = false;
                } else if self.show_settings || self.show_history || self.show_account_panel {
                    self.show_settings = false;
                    self.show_history = false;
                    self.show_account_panel = false;
                } else if self.comments.open {
                    self.comments.close();
                    self.handle.send(UiCommand::CloseComments);
                } else if self.clear_screen {
                    self.clear_screen = false;
                }
            }
        }
    }

    /// 切换评论抽屉（X 快捷键 / 评论按钮）；验证进行中不切换。
    fn toggle_comments(&mut self) {
        if self.verify_active {
            return;
        }
        let (next, cmd) = comments_toggle(self.comments.open);
        if next {
            let video_id = self.meta.as_ref().map(|m| m.id.clone());
            self.comments.begin_open_for_video(video_id.as_deref());
        } else {
            self.comments.close();
        }
        self.handle.send(cmd);
    }

    /// 处理本帧键盘事件（文本输入/控件聚焦时不拦截）并刷新叠加层活跃时间。
    fn handle_keyboard(&mut self, ctx: &egui::Context) {
        let wants_typing = ctx.egui_wants_keyboard_input();
        let mut action: Option<ShortcutAction> = None;
        let had_input =
            ctx.input(|i| !i.events.is_empty() || i.pointer.delta() != egui::Vec2::ZERO);
        ctx.input(|i| {
            for ev in &i.events {
                if let egui::Event::Key {
                    key,
                    pressed: true,
                    modifiers,
                    ..
                } = ev
                {
                    if let Some(a) = shortcuts::action_for(*key, *modifiers, wants_typing) {
                        action = Some(a);
                    }
                }
            }
        });
        if had_input {
            self.last_activity = Instant::now();
            self.controls_visible = true;
        }
        if let Some(a) = action {
            self.apply_action(ctx, a);
        }
    }

    /// 计算叠加控制层是否应当显示。
    fn update_overlay_visibility(&mut self, ctx: &egui::Context) -> bool {
        let now = Instant::now();
        let hovering_bottom = ctx.pointer_hover_pos().is_some_and(|p| {
            let screen = ctx.content_rect();
            p.y >= screen.max.y - BOTTOM_HOVER_PX
        });
        // 设置/历史/账号/导入/登录提示/验证/错误横幅/评论/弹幕输入任一打开时，
        // 控制条必须常显，不能被空闲定时器隐藏。
        let panel_or_modal_open = self.show_settings
            || self.show_history
            || self.show_account_panel
            || self.show_import_dialog
            || self.login_busy
            || self.login_message.is_some()
            || self.verify_active
            || self.verify_message.is_some()
            || self.error_banner.is_some()
            || self.comments.open
            || self.danmaku.composer_open;
        if hovering_bottom || !self.playing || self.ended || panel_or_modal_open {
            self.controls_visible = true;
            if hovering_bottom || !self.playing || self.ended {
                self.last_activity = now;
            }
        }
        if overlay_should_hide(
            self.playing,
            self.ended,
            hovering_bottom,
            panel_or_modal_open,
            now.duration_since(self.last_activity),
            OVERLAY_IDLE,
        ) {
            self.controls_visible = false;
        }
        // 截图模式强制显示控制条，确保截图包含视频与控件。
        !self.clear_screen && (self.controls_visible || self.shot.is_some() || !self.playing)
    }

    fn show_central(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        egui::CentralPanel::default()
            .frame(egui::Frame::NONE.fill(egui::Color32::BLACK))
            .show(ui, |ui| {
                let avail = ui.available_size();
                let (rect, response) = ui.allocate_exact_size(avail, egui::Sense::click());
                let mut video_rect: Option<egui::Rect> = None;
                if let Some(tex) = &self.tex {
                    let l = compute_video_layout(
                        rect.width(),
                        rect.height(),
                        self.video_size[0] as f32,
                        self.video_size[1] as f32,
                        self.scale_mode,
                    );
                    if l.w > 0.0 && l.h > 0.0 {
                        let target = egui::Rect::from_min_size(
                            rect.min + egui::vec2(l.x, l.y),
                            egui::vec2(l.w, l.h),
                        );
                        let uv = egui::Rect::from_min_max(
                            egui::pos2(l.u0, l.v0),
                            egui::pos2(l.u1, l.v1),
                        );
                        ui.painter()
                            .image(tex.id(), target, uv, egui::Color32::WHITE);
                        video_rect = Some(target);
                    }
                } else {
                    ui.painter().text(
                        rect.center(),
                        egui::Align2::CENTER_CENTER,
                        "加载中…",
                        egui::FontId::proportional(24.0),
                        egui::Color32::from_gray(200),
                    );
                }
                // 弹幕叠加层：仅在开启且已有视频画面时绘制；只用 painter，不拦截鼠标。
                if self.settings.danmaku_enabled {
                    if let Some(vrect) = video_rect {
                        draw_danmaku(
                            ui.painter(),
                            vrect,
                            &self.danmaku.items,
                            self.progress_ms,
                            DANMAKU_LIFETIME_MS,
                            DANMAKU_LANES,
                            DANMAKU_OPACITY,
                        );
                    }
                }
                if response.clicked() {
                    if self.clear_screen {
                        // 清屏状态下点击画面恢复叠加层，避免无法再次操作。
                        self.clear_screen = false;
                    } else {
                        self.handle.send(UiCommand::PlayPause);
                    }
                }
                let _ = ctx;
            });
    }

    fn show_top_overlay(&self, ctx: &egui::Context) {
        let Some(meta) = &self.meta else {
            return;
        };
        egui::Area::new(egui::Id::unique("top_overlay"))
            .anchor(egui::Align2::LEFT_TOP, egui::vec2(12.0, 10.0))
            .order(egui::Order::Foreground)
            .interactable(false)
            .show(ctx, |ui| {
                egui::Frame::NONE
                    .fill(egui::Color32::from_black_alpha(140))
                    .inner_margin(egui::Margin::same(8))
                    .show(ui, |ui| {
                        ui.label(
                            egui::RichText::new(format!("@{}", meta.author))
                                .color(egui::Color32::WHITE)
                                .strong(),
                        );
                        if !meta.desc.trim().is_empty() {
                            ui.label(
                                egui::RichText::new(truncate_chars(&meta.desc, 80))
                                    .color(egui::Color32::from_gray(220)),
                            );
                        }
                        if meta.resumed_from_ms > 0 {
                            ui.small(format!(
                                "已从 {} 续播 · 清晰度 {}",
                                format_time(meta.resumed_from_ms),
                                meta.quality
                            ));
                        } else if !meta.quality.is_empty() {
                            ui.small(format!("清晰度 {}", meta.quality));
                        }
                    });
            });
    }

    fn show_bottom_controls(&mut self, ctx: &egui::Context, bar_w: f32) {
        let mut cmds: Vec<UiCommand> = Vec::new();
        let mut toggle_fullscreen = false;
        let mut toggle_mini = false;
        let mut toggle_settings = false;
        let mut toggle_history = false;
        let mut toggle_clear = false;
        let mut toggle_comments = false;
        let mut toggle_danmaku_input = false;

        egui::Area::new(egui::Id::unique("bottom_controls"))
            .anchor(egui::Align2::CENTER_BOTTOM, egui::vec2(0.0, -8.0))
            .order(egui::Order::Foreground)
            .show(ctx, |ui| {
                egui::Frame::NONE
                    .fill(egui::Color32::from_black_alpha(170))
                    .inner_margin(egui::Margin::same(8))
                    .show(ui, |ui| {
                        ui.set_width(bar_w);

                        // 进度条（拖动期间暂停由 Progress 事件覆盖进度；释放或点击时提交 Seek）。
                        let dur = self.duration_ms.max(0);
                        let mut pos = self.progress_ms.clamp(0, dur.max(0)) as f64;
                        // egui Slider 宽度取自 spacing.slider_width（默认 100px），
                        // `add_sized` 不会拉宽它；这里显式设为控制条宽度。
                        let seek_w = (bar_w - 32.0).max(100.0);
                        let resp = ui
                            .scope(|ui| {
                                ui.spacing_mut().slider_width = seek_w;
                                ui.add(
                                    egui::Slider::new(&mut pos, 0.0..=(dur as f64).max(1.0))
                                        .show_value(false),
                                )
                            })
                            .inner;
                        if resp.dragged() {
                            self.seeking = true;
                        }
                        if resp.changed() {
                            self.progress_ms = pos.round() as i64;
                        }
                        let committed = resp.drag_stopped() || (resp.changed() && !resp.dragged());
                        if committed {
                            self.seeking = false;
                            if dur > 0 {
                                cmds.push(UiCommand::Seek(pos.round() as i64));
                            }
                        }

                        ui.horizontal_wrapped(|ui| {
                            ui.label(format!(
                                "{} / {}",
                                format_time(self.progress_ms),
                                format_time(self.duration_ms)
                            ));
                            if ui.button("上一条").clicked() {
                                cmds.push(UiCommand::Prev);
                            }
                            let play_label = if self.ended {
                                "重播"
                            } else if self.playing {
                                "暂停"
                            } else {
                                "播放"
                            };
                            if ui.button(play_label).clicked() {
                                cmds.push(UiCommand::PlayPause);
                            }
                            if ui.button("下一条").clicked() {
                                cmds.push(UiCommand::Next);
                            }

                            // 互动：点赞（赞 + 计数，已赞高亮）、收藏、关注（无作者 UID 禁用）。
                            if let Some(inter) = self.interaction.clone() {
                                let like_text = like_label(inter.like_count);
                                if ui.selectable_label(inter.liked, like_text).clicked() {
                                    cmds.push(UiCommand::ToggleLike);
                                }
                                if ui.selectable_label(inter.saved, "收藏").clicked() {
                                    cmds.push(UiCommand::ToggleCollect);
                                }
                                let can_follow = self
                                    .meta
                                    .as_ref()
                                    .is_some_and(|m| !m.author_uid.trim().is_empty());
                                if ui
                                    .add_enabled(
                                        can_follow,
                                        egui::Button::new(follow_label(inter.follow_status)),
                                    )
                                    .clicked()
                                {
                                    cmds.push(UiCommand::ToggleFollow);
                                }
                            }

                            if self.mini_mode {
                                if ui.button("还原").clicked() {
                                    toggle_mini = true;
                                }
                                return;
                            }

                            // 清晰度："智能" + 当前视频可用清晰度（去重）。
                            let mut options: Vec<String> = vec![SMART_QUALITY.to_string()];
                            if let Some(meta) = &self.meta {
                                for name in &meta.qualities {
                                    if !name.is_empty() && !options.contains(name) {
                                        options.push(name.clone());
                                    }
                                }
                            }
                            let mut quality = self.settings.quality.clone();
                            egui::ComboBox::from_id_salt("quality_combo")
                                .selected_text(quality.clone())
                                .width(78.0)
                                .show_ui(ui, |ui| {
                                    for opt in &options {
                                        ui.selectable_value(&mut quality, opt.clone(), opt);
                                    }
                                });
                            if quality != self.settings.quality {
                                self.settings.quality = quality.clone();
                                cmds.push(UiCommand::SetQuality(quality));
                            }

                            // 倍速。
                            let mut rate = self.rate;
                            egui::ComboBox::from_id_salt("rate_combo")
                                .selected_text(rate_label(rate))
                                .width(68.0)
                                .show_ui(ui, |ui| {
                                    for opt in RATE_OPTIONS {
                                        ui.selectable_value(&mut rate, opt, rate_label(opt));
                                    }
                                });
                            if (rate - self.rate).abs() > f32::EPSILON {
                                self.rate = rate;
                                self.settings.default_rate = rate;
                                cmds.push(UiCommand::SetRate(rate));
                            }

                            // 静音 + 音量。
                            let mute_label = if self.muted { "取消静音" } else { "静音" };
                            if ui.button(mute_label).clicked() {
                                self.muted = !self.muted;
                                cmds.push(UiCommand::SetMuted(self.muted));
                            }
                            let mut volume = self.volume;
                            let vresp = ui
                                .scope(|ui| {
                                    ui.spacing_mut().slider_width = 80.0;
                                    ui.add(
                                        egui::Slider::new(&mut volume, 0.0..=1.0).show_value(false),
                                    )
                                })
                                .inner;
                            if vresp.changed() {
                                // 拖动期间仅本地显示音量，不逐帧提交 SetVolume。
                                self.volume = volume;
                            }
                            if slider_should_commit(
                                vresp.drag_stopped(),
                                vresp.changed(),
                                vresp.dragged(),
                            ) {
                                cmds.push(UiCommand::SetVolume(self.volume));
                            }

                            // 循环单集。
                            let loop_label = if self.loop_one {
                                "循环:开"
                            } else {
                                "循环:关"
                            };
                            if ui.selectable_label(self.loop_one, loop_label).clicked() {
                                self.loop_one = !self.loop_one;
                                cmds.push(UiCommand::ToggleLoop);
                            }

                            // 缩放模式（本地状态循环 Fit→Fill→Stretch）。
                            if ui
                                .button(format!("缩放:{}", self.scale_mode.label()))
                                .clicked()
                            {
                                self.scale_mode = self.scale_mode.cycle();
                            }

                            if ui.selectable_label(self.clear_screen, "清屏").clicked() {
                                toggle_clear = true;
                            }
                            if ui.button("小窗").clicked() {
                                toggle_mini = true;
                            }
                            if ui.button("全屏").clicked() {
                                toggle_fullscreen = true;
                            }
                            if ui.selectable_label(self.show_settings, "设置").clicked() {
                                toggle_settings = true;
                            }
                            if ui.selectable_label(self.show_history, "历史").clicked() {
                                toggle_history = true;
                            }
                            if ui.selectable_label(self.comments.open, "评论").clicked() {
                                toggle_comments = true;
                            }
                            // 弹幕开关 + 发送入口（控制条；小窗模式按现有布局不显示）。
                            let danmaku_label = if self.settings.danmaku_enabled {
                                "弹幕:开"
                            } else {
                                "弹幕:关"
                            };
                            if ui
                                .selectable_label(self.settings.danmaku_enabled, danmaku_label)
                                .clicked()
                            {
                                cmds.push(UiCommand::SetDanmakuEnabled(
                                    !self.settings.danmaku_enabled,
                                ));
                            }
                            if ui
                                .selectable_label(self.danmaku.composer_open, "发弹幕")
                                .clicked()
                            {
                                toggle_danmaku_input = true;
                            }
                        });
                    });
            });

        for cmd in cmds {
            self.handle.send(cmd);
        }
        if toggle_mini {
            let next = !self.mini_mode;
            self.set_mini(ctx, next);
        }
        if toggle_fullscreen {
            let next = !self.fullscreen;
            self.set_fullscreen(ctx, next);
        }
        if toggle_settings {
            self.show_settings = !self.show_settings;
            if self.show_settings {
                self.show_history = false;
                self.show_account_panel = false;
            }
        }
        if toggle_history {
            self.show_history = !self.show_history;
            if self.show_history {
                self.show_settings = false;
                self.show_account_panel = false;
            }
        }
        if toggle_clear {
            self.clear_screen = !self.clear_screen;
        }
        if toggle_comments {
            self.toggle_comments();
        }
        if toggle_danmaku_input {
            self.danmaku.toggle_composer();
        }
    }

    fn show_account_button(&mut self, ctx: &egui::Context) {
        let (label, initial) = match &self.current_account {
            Some(cur) => (
                truncate_chars(&account_display_name(cur), 12),
                Some(account_initial(cur)),
            ),
            None => ("未登录".to_string(), None),
        };
        let mut clicked = false;
        egui::Area::new(egui::Id::unique("account_button"))
            .anchor(egui::Align2::RIGHT_TOP, egui::vec2(-12.0, 10.0))
            .order(egui::Order::Foreground)
            .show(ctx, |ui| {
                egui::Frame::NONE
                    .fill(egui::Color32::from_black_alpha(150))
                    .inner_margin(egui::Margin::same(6))
                    .show(ui, |ui| {
                        let text = match &initial {
                            Some(i) => format!("{i} {label}"),
                            None => label.clone(),
                        };
                        if ui.button(text).clicked() {
                            clicked = true;
                        }
                    });
            });
        if clicked {
            self.show_account_panel = !self.show_account_panel;
            if self.show_account_panel {
                self.show_settings = false;
                self.show_history = false;
            }
        }
    }

    fn show_account_panel_contents(&mut self, ui: &mut egui::Ui) {
        let mut cmds: Vec<UiCommand> = Vec::new();
        let mut open_import = false;
        let busy = self.login_busy;
        let current = self.current_account.clone();
        let accounts = self.accounts.clone();
        let login_text = login_banner_text(busy, self.login_message.as_deref());

        ui.heading("账号");
        ui.separator();
        match &current {
            Some(cur) => {
                ui.label(format!("当前账号：{}", account_label(cur)));
                if ui
                    .add_enabled(!busy, egui::Button::new("扫码登录（当前账号）"))
                    .clicked()
                {
                    cmds.push(UiCommand::OpenLogin { add_account: false });
                }
            }
            None => {
                ui.label("未登录");
                if ui
                    .add_enabled(!busy, egui::Button::new("扫码登录"))
                    .clicked()
                {
                    cmds.push(UiCommand::OpenLogin { add_account: false });
                }
            }
        }
        ui.horizontal(|ui| {
            if ui
                .add_enabled(!busy, egui::Button::new("添加账号（扫码）"))
                .clicked()
            {
                cmds.push(UiCommand::OpenLogin { add_account: true });
            }
            if ui
                .add_enabled(!busy, egui::Button::new("导入 Cookie"))
                .clicked()
            {
                open_import = true;
            }
        });
        if busy {
            ui.small(MSG_BUSY_HINT);
        }
        if let Some(text) = login_text {
            ui.small(text);
        }
        ui.separator();
        ui.label("账号列表");
        if accounts.is_empty() {
            ui.small("暂无已保存账号");
        }
        egui::ScrollArea::vertical()
            .max_height(320.0)
            .show(ui, |ui| {
                for acc in &accounts {
                    let is_current = is_current_account(acc, current.as_ref());
                    ui.horizontal(|ui| {
                        let label = truncate_chars(&account_label(acc), 24);
                        if is_current {
                            ui.strong(format!("{label}（当前）"));
                        } else {
                            ui.label(label);
                        }
                        if !is_current && ui.add_enabled(!busy, egui::Button::new("切换")).clicked()
                        {
                            cmds.push(UiCommand::SwitchAccount {
                                session: acc.session.clone(),
                            });
                        }
                        if ui.add_enabled(!busy, egui::Button::new("删除")).clicked() {
                            cmds.push(UiCommand::RemoveAccount {
                                session: acc.session.clone(),
                            });
                        }
                    });
                }
            });
        ui.separator();
        if ui
            .add_enabled(
                !busy && current.is_some(),
                egui::Button::new("退出当前登录"),
            )
            .clicked()
        {
            cmds.push(UiCommand::Logout);
        }
        if open_import {
            self.show_import_dialog = true;
            self.login_message = None;
        }
        for cmd in cmds {
            self.handle.send(cmd);
        }
    }

    fn show_import_dialog_window(&mut self, ctx: &egui::Context) {
        if !self.show_import_dialog {
            return;
        }
        let mut open = true;
        let mut submit_raw: Option<String> = None;
        let mut close_requested = false;
        egui::Window::new("导入 Cookie")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .default_width(460.0)
            .show(ctx, |ui| {
                ui.label("在浏览器登录 douyin.com 后，粘贴 Cookie 请求头、Copy as cURL 或 Cookie-Editor 导出的 JSON。");
                ui.add(
                    egui::TextEdit::multiline(&mut self.import_text)
                        .hint_text(MSG_IMPORT_PLACEHOLDER)
                        .desired_rows(7)
                        .desired_width(f32::INFINITY),
                );
                ui.small("校验通过前不会覆盖当前账号；Cookie 仅以 DPAPI 加密保存。");
                if let Some(msg) = login_banner_text(self.login_busy, self.login_message.as_deref())
                {
                    ui.label(egui::RichText::new(msg).color(egui::Color32::from_rgb(255, 210, 120)));
                }
                ui.horizontal(|ui| {
                    let can_submit = import_can_submit(self.login_busy, &self.import_text);
                    let button = if self.login_busy { "验证中…" } else { "导入" };
                    if ui
                        .add_enabled(can_submit, egui::Button::new(button))
                        .clicked()
                    {
                        submit_raw = Some(self.import_text.clone());
                    }
                    if ui.button("取消").clicked() {
                        close_requested = true;
                    }
                });
            });
        if !open || close_requested {
            self.show_import_dialog = false;
        }
        if let Some(raw) = submit_raw {
            self.handle.send(UiCommand::SubmitCookieImport { raw });
        }
    }

    fn show_login_banner(&mut self, ctx: &egui::Context) {
        let Some(text) = login_banner_text(self.login_busy, self.login_message.as_deref()) else {
            return;
        };
        let busy = self.login_busy;
        let mut close = false;
        egui::Area::new(egui::Id::unique("login_banner"))
            .anchor(egui::Align2::RIGHT_TOP, egui::vec2(-12.0, 52.0))
            .order(egui::Order::Foreground)
            .show(ctx, |ui| {
                egui::Frame::NONE
                    .fill(egui::Color32::from_rgb(32, 44, 68))
                    .inner_margin(egui::Margin::same(8))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(egui::RichText::new(&text).color(egui::Color32::WHITE));
                            if !busy && ui.button("关闭").clicked() {
                                close = true;
                            }
                        });
                    });
            });
        if close {
            self.login_message = None;
        }
    }

    fn show_verify_modal(&self, ctx: &egui::Context) {
        if !self.verify_active {
            return;
        }
        let lines = verify_modal_lines(self.verify_hint.as_deref(), self.verify_scene.as_deref());
        egui::Modal::new(egui::Id::unique("verify_modal")).show(ctx, |ui| {
            ui.set_max_width(420.0);
            ui.heading(VERIFY_MODAL_TITLE);
            for line in &lines {
                ui.label(line);
            }
            ui.small("请在弹出的验证窗口中完成验证，完成后本提示会自动关闭。");
        });
    }

    fn show_verify_banner(&mut self, ctx: &egui::Context) {
        if self.verify_active {
            return;
        }
        let Some(msg) = self.verify_message.clone() else {
            return;
        };
        let mut close = false;
        egui::Area::new(egui::Id::unique("verify_banner"))
            .anchor(egui::Align2::CENTER_TOP, egui::vec2(0.0, 52.0))
            .order(egui::Order::Foreground)
            .show(ctx, |ui| {
                egui::Frame::NONE
                    .fill(egui::Color32::from_rgb(70, 60, 24))
                    .inner_margin(egui::Margin::same(8))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(egui::RichText::new(&msg).color(egui::Color32::WHITE));
                            if ui.button("关闭").clicked() {
                                close = true;
                            }
                        });
                    });
            });
        if close {
            self.verify_message = None;
        }
    }

    fn show_error_banner(&mut self, ctx: &egui::Context) {
        let Some(msg) = self.error_banner.clone() else {
            return;
        };
        let mut retry = false;
        let mut close = false;
        egui::Area::new(egui::Id::unique("error_banner"))
            .anchor(egui::Align2::CENTER_TOP, egui::vec2(0.0, 10.0))
            .order(egui::Order::Foreground)
            .show(ctx, |ui| {
                egui::Frame::NONE
                    .fill(egui::Color32::from_rgb(120, 24, 24))
                    .inner_margin(egui::Margin::same(8))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(egui::RichText::new(&msg).color(egui::Color32::WHITE));
                            if ui.button("重试").clicked() {
                                retry = true;
                            }
                            if ui.button("关闭").clicked() {
                                close = true;
                            }
                        });
                    });
            });
        if retry {
            self.error_banner = None;
            self.handle.send(UiCommand::ReloadFeed);
        }
        if close {
            self.error_banner = None;
        }
    }

    fn handle_screenshot(&mut self, ctx: &egui::Context) {
        let Some(path) = self.shot.clone() else {
            return;
        };
        if !self.shot_requested {
            let ready =
                self.frames_shown >= SHOT_MIN_FRAMES || self.started_at.elapsed() >= SHOT_TIMEOUT;
            if ready {
                self.shot_requested = true;
                let done = self.shot_done.clone();
                let frames_shown = self.frames_shown;
                ctx.request_screenshot(move |img| {
                    match save_png(&path, &img) {
                        Ok(()) => {
                            let size = img.resolution();
                            let (mean, frac) = image_stats(&img);
                            println!(
                                "screenshot saved: {} ({}x{}, mean_luma={:.1}, non_black_frac={:.3}, frames_shown={})",
                                path.display(),
                                size[0],
                                size[1],
                                mean,
                                frac,
                                frames_shown
                            );
                        }
                        Err(e) => eprintln!("screenshot save failed: {e}"),
                    }
                    done.store(true, Ordering::SeqCst);
                });
            }
        }
        if self.shot_requested && self.shot_done.load(Ordering::SeqCst) && !self.close_sent {
            self.close_sent = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }
}

impl Drop for MydouyinApp {
    fn drop(&mut self) {
        // 窗口关闭/退出时通知 core 持久化进度与设置，并短暂等待其落盘。
        self.handle.send(UiCommand::Shutdown);
        std::thread::sleep(SHUTDOWN_GRACE);
    }
}

impl eframe::App for MydouyinApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();

        // 1. 排空核心事件并上传最新帧。
        if let Some(frame) = self.drain_events(&ctx) {
            self.upload_frame(&ctx, &frame);
        }

        // 2. 窗口关闭请求：尽早通知 core 退出并落盘。
        if ctx.input(|i| i.viewport().close_requested()) && !self.shutdown_sent {
            self.shutdown_sent = true;
            self.handle.send(UiCommand::Shutdown);
        }

        // 3. 快捷键与叠加层活跃状态。
        self.handle_keyboard(&ctx);
        let show_controls = self.update_overlay_visibility(&ctx);

        // 4. 侧栏（小窗模式隐藏）。
        if !self.mini_mode && self.show_settings {
            egui::Panel::right("settings_side")
                .resizable(false)
                .default_size(300.0)
                .show(ui, |ui| {
                    crate::settings_panel::show_settings(ui, &mut self.settings, &self.handle);
                });
        }
        if !self.mini_mode && self.show_history {
            egui::Panel::right("history_side")
                .resizable(false)
                .default_size(300.0)
                .show(ui, |ui| {
                    crate::settings_panel::show_history(ui, &self.history, &self.handle);
                });
        }
        if !self.mini_mode && self.show_account_panel {
            egui::Panel::right("account_side")
                .resizable(false)
                .default_size(300.0)
                .show(ui, |ui| {
                    self.show_account_panel_contents(ui);
                });
        }
        if !self.mini_mode && self.comments.open {
            egui::Panel::right("comments_side")
                .resizable(false)
                .default_size(360.0)
                .show(ui, |ui| {
                    self.comments.show(ui, &self.handle);
                });
        }

        // 5. 中央视频区域。
        self.show_central(ui, &ctx);

        // 6. 叠加层。
        let screen_w = ctx.content_rect().width();
        let bar_w = if self.mini_mode {
            (screen_w - 24.0).clamp(200.0, 360.0)
        } else {
            (screen_w - 40.0).clamp(240.0, 1180.0)
        };
        if show_controls {
            if !self.mini_mode {
                self.show_top_overlay(&ctx);
                self.show_account_button(&ctx);
            }
            self.show_bottom_controls(&ctx, bar_w);
        }
        if let Some((text, at_ms)) = show_composer(&ctx, &mut self.danmaku, self.progress_ms) {
            self.handle.send(UiCommand::SendDanmaku { text, at_ms });
        }
        self.show_login_banner(&ctx);
        self.show_verify_banner(&ctx);
        self.show_error_banner(&ctx);
        self.show_import_dialog_window(&ctx);
        self.show_verify_modal(&ctx);

        // 7. 自动截图模式。
        self.handle_screenshot(&ctx);

        ctx.request_repaint_after(Duration::from_millis(16));
    }
}

/// 关注状态 → 按钮文案（0 未关注、1 已关注、2 互关）。
fn follow_label(follow_status: i64) -> &'static str {
    match follow_status {
        1 => "已关注",
        2 => "互关",
        _ => "关注",
    }
}

/// 点赞按钮文案：文字“赞”+ 计数（高亮由 `selectable_label(liked, ..)` 负责）。
fn like_label(like_count: i64) -> String {
    format!("赞 {}", like_count.max(0))
}

/// X 评论开关：返回 `(下一状态, 应发送的 UiCommand)`（Task 6 渲染实际评论面板）。
fn comments_toggle(open: bool) -> (bool, UiCommand) {
    let next = !open;
    let cmd = if next {
        UiCommand::OpenComments
    } else {
        UiCommand::CloseComments
    };
    (next, cmd)
}

/// 音量滑块是否应提交 `SetVolume`：拖动释放（`drag_stopped`）或非拖动的直接点击变更
/// （`changed && !dragged`）；拖动过程中的逐帧 `changed` 只更新本地显示。
fn slider_should_commit(drag_stopped: bool, changed: bool, dragged: bool) -> bool {
    drag_stopped || (changed && !dragged)
}

/// 叠加控制条是否应被空闲定时器隐藏：仅当播放中、未结束、未悬停底部、无任何面板/模态
/// 打开且空闲时长超过阈值时才隐藏。
fn overlay_should_hide(
    playing: bool,
    ended: bool,
    hovering_bottom: bool,
    panel_or_modal_open: bool,
    idle_elapsed: Duration,
    overlay_idle: Duration,
) -> bool {
    playing && !ended && !hovering_bottom && !panel_or_modal_open && idle_elapsed > overlay_idle
}

/// 验证模态正文（hint + 可选场景）；纯映射便于单测。
fn verify_modal_lines(hint: Option<&str>, scene: Option<&str>) -> Vec<String> {
    let mut lines = Vec::new();
    if let Some(h) = hint.map(str::trim).filter(|s| !s.is_empty()) {
        lines.push(h.to_string());
    }
    if let Some(s) = scene.map(str::trim).filter(|s| !s.is_empty()) {
        lines.push(format!("验证场景：{s}"));
    }
    lines
}

fn image_stats(img: &egui::ColorImage) -> (f32, f32) {
    let pixels = img.pixels();
    let total = pixels.len();
    let mut sum = 0.0f32;
    let mut non_black = 0usize;
    for p in pixels {
        let luma = 0.299 * p.r() as f32 + 0.587 * p.g() as f32 + 0.114 * p.b() as f32;
        sum += luma;
        if luma > 16.0 {
            non_black += 1;
        }
    }
    (
        sum / total.max(1) as f32,
        non_black as f32 / total.max(1) as f32,
    )
}

fn save_png(path: &Path, img: &egui::ColorImage) -> Result<(), Box<dyn std::error::Error>> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let file = std::fs::File::create(path)?;
    let w = std::io::BufWriter::new(file);
    let size = img.resolution();
    let mut enc = png::Encoder::new(w, size[0] as u32, size[1] as u32);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    let mut writer = enc.write_header()?;
    let mut raw = Vec::with_capacity(img.pixels().len() * 4);
    for p in img.pixels() {
        raw.extend_from_slice(&p.to_array());
    }
    writer.write_image_data(&raw)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interaction_labels_and_comments_toggle() {
        assert_eq!(follow_label(0), "关注");
        assert_eq!(follow_label(1), "已关注");
        assert_eq!(follow_label(2), "互关");
        assert_eq!(follow_label(-1), "关注");
        assert_eq!(like_label(0), "赞 0");
        assert_eq!(like_label(1234), "赞 1234");
        assert_eq!(like_label(-5), "赞 0");

        let (open, cmd) = comments_toggle(false);
        assert!(open);
        assert!(matches!(cmd, UiCommand::OpenComments));
        let (closed, cmd) = comments_toggle(true);
        assert!(!closed);
        assert!(matches!(cmd, UiCommand::CloseComments));
    }

    #[test]
    fn verify_modal_lines_include_hint_and_scene() {
        assert!(VERIFY_MODAL_TITLE.contains("抖音要求验证"));
        assert_eq!(
            verify_modal_lines(Some("请完成验证"), Some("/aweme/v1/web/commit/item/digg/")),
            vec![
                "请完成验证".to_string(),
                "验证场景：/aweme/v1/web/commit/item/digg/".to_string(),
            ]
        );
        assert_eq!(verify_modal_lines(None, Some("  ")), Vec::<String>::new());
        assert_eq!(
            verify_modal_lines(Some(" hint "), None),
            vec!["hint".to_string()]
        );
    }

    #[test]
    fn volume_slider_only_commits_on_drag_stop_or_direct_change() {
        // 拖动中逐帧 changed 不提交。
        assert!(!slider_should_commit(false, true, true));
        assert!(!slider_should_commit(false, false, true));
        // 拖动释放提交。
        assert!(slider_should_commit(true, false, false));
        assert!(slider_should_commit(true, true, false));
        // 直接点击滑块（无拖动）提交。
        assert!(slider_should_commit(false, true, false));
        // 无交互不提交。
        assert!(!slider_should_commit(false, false, false));
    }

    #[test]
    fn overlay_idle_hide_is_blocked_by_panels_and_modals() {
        let idle = Duration::from_secs(10);
        let limit = Duration::from_secs(3);
        // 正常播放空闲超时隐藏。
        assert!(overlay_should_hide(true, false, false, false, idle, limit));
        // 未超时不隐藏。
        assert!(!overlay_should_hide(
            true,
            false,
            false,
            false,
            Duration::from_millis(500),
            limit
        ));
        // 设置/历史/错误/验证/账号等面板打开时不隐藏（即便空闲超时）。
        assert!(!overlay_should_hide(true, false, false, true, idle, limit));
        // 暂停/结束/悬停底部不隐藏。
        assert!(!overlay_should_hide(
            false, false, false, false, idle, limit
        ));
        assert!(!overlay_should_hide(true, true, false, false, idle, limit));
        assert!(!overlay_should_hide(true, false, true, false, idle, limit));
    }

    #[test]
    fn image_stats_detects_black_and_colored_images() {
        let black = egui::ColorImage::from_rgba_unmultiplied(
            [2, 2],
            &[0, 0, 0, 255, 0, 0, 0, 255, 0, 0, 0, 255, 0, 0, 0, 255],
        );
        let (mean, frac) = image_stats(&black);
        assert_eq!(mean, 0.0);
        assert_eq!(frac, 0.0);

        let white = egui::ColorImage::from_rgba_unmultiplied(
            [2, 2],
            &[
                255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255,
            ],
        );
        let (mean, frac) = image_stats(&white);
        assert!((mean - 255.0).abs() < 0.01);
        assert_eq!(frac, 1.0);
    }
}
