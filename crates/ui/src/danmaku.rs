//! 弹幕叠加层：纯布局函数、视频画面顶部绘制与发送输入框。
//!
//! UI 不直接访问网络：开关经 `UiCommand::SetDanmakuEnabled`，发送经
//! `UiCommand::SendDanmaku`，弹幕内容来自 `CoreEvent::Danmaku` 快照。
//! 绘制只用 `painter()`，不占用交互区域，不拦截鼠标。

use eframe::egui;
use mydouyin_core::runtime::{Danmaku, DANMAKU_MAX_CHARS};

/// 单条弹幕在屏幕上存活（从进入右边界到移出左边界）的时间（毫秒）。
pub const DANMAKU_LIFETIME_MS: i64 = 6_000;
/// 同时使用的轨道数。
pub const DANMAKU_LANES: usize = 3;
/// 叠加层默认不透明度（0..=1）。
pub const DANMAKU_OPACITY: f32 = 1.0;
/// 弹幕画面顶部安全边距（避开左上角作者信息叠加层）。
const TOP_INSET: f32 = 44.0;

/// 单条弹幕的屏幕相对位置（纯数据，可离线单测）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DanmakuSprite {
    /// 相对视频画面宽度的横向位置（0..=1；1 为右边界，随进度推进减小）。
    pub x: f32,
    /// 轨道下标（0..lanes）。
    pub lane: usize,
    /// 淡出透明度（0..=1；存活后段线性淡出）。
    pub alpha: f32,
}

/// 淡出透明度（全整数毫秒计算后转 f32）：
/// 存活前 80% 为 1.0，最后 20% 从 1.0 线性降到接近 0。
fn fade_alpha(age_ms: i64, window_ms: i64) -> f32 {
    if window_ms <= 0 {
        return 0.0;
    }
    let fade_from = window_ms * 4 / 5;
    if age_ms <= fade_from {
        return 1.0;
    }
    let span = (window_ms - fade_from).max(1);
    let remain = (window_ms - age_ms).max(0);
    // 先按万分比取整再转 f32，减少浮点不稳定性。
    let q = (remain * 10_000 / span).clamp(0, 10_000);
    q as f32 / 10_000.0
}

/// 计算当前应显示的弹幕及其位置（纯布局，可离线单测）：
/// - 仅取 `position_ms - window_ms < at_ms <= position_ms` 的条目（存活 `window_ms`）；
/// - **稳定轨道规则（与 `position_ms` 无关）**：轨道按全部 `items`（按 `(at_ms, 原下标)`
///   升序，即缓存顺序）一次性贪心分配——优先选择最靠前的空闲轨道，同轨道再次占用需间隔
///   `window_ms / 4`；全轨道占用时**跳过该条**（不叠画），随后再按当前进度过滤存活项，
///   因此单条弹幕的 `lane` 在整段存活期内恒定（不会因更早的弹幕过期/新弹幕进入而跳轨）；
/// - 进入时间比例 `t = (position_ms - at_ms) / window_ms`（0→1 从右向左），
///   `x = 1.0 - t`（全整数千分比计算后转 f32）；
/// - `alpha` 在存活末尾 20% 淡出；
/// - `lanes == 0` / `window_ms <= 0` → 空。
///
/// 返回 `(item_index, sprite)`，按 `(at_ms, item_index)` 升序。
pub fn place_danmaku(
    items: &[Danmaku],
    position_ms: i64,
    window_ms: i64,
    lanes: usize,
) -> Vec<(usize, DanmakuSprite)> {
    if items.is_empty() || window_ms <= 0 || lanes == 0 {
        return Vec::new();
    }
    // 先按全部条目（缓存顺序）排序并分配轨道，再过滤存活项：轨道只取决于弹幕本身
    // 与全局顺序，不随播放位置推进而改变。
    let mut order: Vec<usize> = (0..items.len()).collect();
    order.sort_by_key(|&i| (items[i].at_ms, i));

    // 同轨道相邻弹幕的最小起始间隔：存活时长的 1/4（同速移动下保持约 1/4 屏间距）。
    let gap_ms = (window_ms / 4).max(1);
    let mut lane_free: Vec<i64> = vec![i64::MIN; lanes];
    let mut out = Vec::new();
    for idx in order {
        let at_ms = items[idx].at_ms;
        let mut lane = 0usize;
        let mut found = false;
        for (l, &free) in lane_free.iter().enumerate() {
            if free <= at_ms {
                lane = l;
                found = true;
                break;
            }
        }
        if !found {
            // 所有轨道在防重叠间隔内都已占用：跳过这条，宁可少画也不叠字。
            continue;
        }
        lane_free[lane] = at_ms.saturating_add(gap_ms);

        let age = position_ms - at_ms;
        if !(0..window_ms).contains(&age) {
            continue;
        }
        let t_permille = (age * 1000) / window_ms;
        let x = 1.0 - t_permille as f32 / 1000.0;
        let alpha = fade_alpha(age, window_ms);
        out.push((idx, DanmakuSprite { x, lane, alpha }));
    }
    out
}

/// 在视频画面矩形顶部绘制弹幕（只使用 `painter`，不创建交互控件/不拦截鼠标）。
///
/// 白色文字 + 黑色描边（对角偏移阴影），字号约 `rect.height() * 0.035`（16–32px）；
/// `opacity` 为全局不透明度（0..=1）。由调用方根据 `settings.danmaku_enabled` 决定
/// 是否调用。
pub fn draw_danmaku(
    painter: &egui::Painter,
    rect: egui::Rect,
    items: &[Danmaku],
    position_ms: i64,
    window_ms: i64,
    lanes: usize,
    opacity: f32,
) {
    if items.is_empty() || rect.width() <= 0.0 || rect.height() <= 0.0 {
        return;
    }
    let opacity = opacity.clamp(0.0, 1.0);
    if opacity <= 0.0 {
        return;
    }
    let font_size = (rect.height() * 0.035).clamp(16.0, 32.0);
    let row_h = font_size * 1.5;
    let top = rect.top() + (TOP_INSET.min(rect.height() * 0.25));
    // 按视频高度动态增加可用轨道（3–8 条），避免密集弹幕只挤在 3 条轨道里。
    let lanes = lanes.max(((rect.height() * 0.42 / row_h).floor() as usize).clamp(3, 8));
    let sprites = place_danmaku(items, position_ms, window_ms, lanes);
    if sprites.is_empty() {
        return;
    }
    let font = egui::FontId::proportional(font_size);
    for (idx, sprite) in sprites {
        let text = &items[idx].text;
        let alpha = (255.0 * opacity * sprite.alpha.clamp(0.0, 1.0)).round() as u8;
        if alpha == 0 {
            continue;
        }
        // x=1 时文字右边缘贴右边界，向左移动至 x=0 移出左边界。
        let pos = egui::pos2(
            rect.left() + sprite.x * rect.width(),
            top + (sprite.lane as f32 + 0.5) * row_h,
        );
        let fill = egui::Color32::from_rgba_unmultiplied(255, 255, 255, alpha);
        let shadow = egui::Color32::from_rgba_unmultiplied(0, 0, 0, alpha);
        for off in [egui::vec2(1.0, 1.0), egui::vec2(-1.0, -1.0)] {
            painter.text(
                pos + off,
                egui::Align2::RIGHT_CENTER,
                text,
                font.clone(),
                shadow,
            );
        }
        painter.text(pos, egui::Align2::RIGHT_CENTER, text, font.clone(), fill);
    }
}

/// 发送弹幕前的纯输入整理：trim 后为空返回 `None`；`at_ms` 钳制为非负（当前进度）。
pub fn prepare_danmaku_submission(text: &str, position_ms: i64) -> Option<(String, i64)> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some((trimmed.to_string(), position_ms.max(0)))
}

/// 弹幕叠加层 UI 状态（当前视频的可见集合 + 发送输入框）。
pub struct DanmakuOverlay {
    /// 当前可见集合所属视频 ID。
    pub video_id: String,
    /// 当前视频的弹幕（来自 `CoreEvent::Danmaku` 快照，按 `at_ms` 升序）。
    pub items: Vec<Danmaku>,
    /// 发送输入框是否打开。
    pub composer_open: bool,
    /// 单行输入内容。
    pub input: String,
    /// 下一帧是否需要把焦点放到输入框。
    pub focus_requested: bool,
}

impl Default for DanmakuOverlay {
    fn default() -> Self {
        Self::new()
    }
}

impl DanmakuOverlay {
    pub fn new() -> Self {
        Self {
            video_id: String::new(),
            items: Vec::new(),
            composer_open: false,
            input: String::new(),
            focus_requested: false,
        }
    }

    /// 切换视频：清空可见集合并记录新视频 ID（输入框/草稿保留，避免误丢正在输入的内容）。
    pub fn reset_for_video(&mut self, video_id: &str) {
        self.video_id = video_id.to_string();
        self.items.clear();
    }

    /// 应用 `CoreEvent::Danmaku` 快照：仅当事件属于当前播放视频时替换可见集合；
    /// 其它视频（切换/关闭弹幕后的迟到事件）忽略。返回是否应用。
    pub fn apply_snapshot(
        &mut self,
        video_id: &str,
        items: Vec<Danmaku>,
        current_video: Option<&str>,
    ) -> bool {
        if video_id.is_empty() || current_video != Some(video_id) {
            return false;
        }
        self.video_id = video_id.to_string();
        self.items = items;
        true
    }

    /// 切换发送输入框（打开时请求聚焦；关闭时清空提示但不强制清空草稿）。
    pub fn toggle_composer(&mut self) {
        if self.composer_open {
            self.close_composer();
        } else {
            self.open_composer();
        }
    }

    pub fn open_composer(&mut self) {
        self.composer_open = true;
        self.focus_requested = true;
    }

    pub fn close_composer(&mut self) {
        self.composer_open = false;
        self.focus_requested = false;
    }

    /// 取出发送内容并清空输入（trim 后为空返回 `None`，不发送）；发送后保持焦点。
    pub fn take_submission(&mut self, position_ms: i64) -> Option<(String, i64)> {
        let submission = prepare_danmaku_submission(&self.input, position_ms)?;
        self.input.clear();
        self.focus_requested = self.composer_open;
        Some(submission)
    }
}

/// 绘制发送弹幕的小输入框（单行 TextEdit）；返回 `Some((text, at_ms))` 表示应发送。
///
/// - 打开时自动聚焦（聚焦期间 `egui_wants_keyboard_input` 为真，快捷键自动被屏蔽）；
/// - 回车或点击“发送”提交当前进度，清空输入；空输入不发送也不清空；
/// - Esc 或“关闭”按钮关闭输入框（由 `app` 的 Escape 分支一并兜底）。
pub fn show_composer(
    ctx: &egui::Context,
    overlay: &mut DanmakuOverlay,
    progress_ms: i64,
) -> Option<(String, i64)> {
    if !overlay.composer_open {
        return None;
    }
    let mut submitted: Option<(String, i64)> = None;
    let mut close = false;

    egui::Area::new(egui::Id::unique("danmaku_composer"))
        .anchor(egui::Align2::CENTER_BOTTOM, egui::vec2(0.0, -92.0))
        .order(egui::Order::Foreground)
        .show(ctx, |ui| {
            egui::Frame::NONE
                .fill(egui::Color32::from_black_alpha(205))
                .inner_margin(egui::Margin::same(8))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        let resp = ui.add(
                            egui::TextEdit::singleline(&mut overlay.input)
                                .hint_text("发一条弹幕…")
                                .desired_width(260.0),
                        );
                        if overlay.focus_requested {
                            resp.request_focus();
                            overlay.focus_requested = false;
                        }
                        let enter =
                            resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                        let send = ui.button("发送").clicked();
                        if enter || send {
                            if let Some(sub) = overlay.take_submission(progress_ms) {
                                submitted = Some(sub);
                            }
                        }
                        if ui.button("关闭").clicked() {
                            close = true;
                        }
                        ui.small(format!(
                            "{}/{}",
                            overlay.input.chars().count(),
                            DANMAKU_MAX_CHARS
                        ));
                    });
                    ui.small("回车发送 · Esc 关闭（发送位置为当前播放进度）");
                });
        });

    if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
        close = true;
    }
    if close {
        overlay.close_composer();
    }
    submitted
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dm(at_ms: i64, text: &str) -> Danmaku {
        Danmaku {
            at_ms,
            text: text.to_string(),
        }
    }

    fn approx(a: f32, b: f32) -> bool {
        (a - b).abs() < 1e-4
    }

    fn approx_len(a: f32, b: f32) -> bool {
        (a - b).abs() < 1e-2
    }

    #[test]
    fn place_hides_before_enter_and_after_expiry() {
        let items = vec![dm(1_000, "未到"), dm(0, "已过期")];

        // 位置 999：at_ms=1000 未到时间不显示；at_ms=0 尚未过期（age 999 < window 6000）显示。
        let placed = place_danmaku(&items, 999, 6_000, 3);
        assert_eq!(placed.len(), 1);
        assert_eq!(placed[0].0, 1);

        // 位置正好等于 at_ms：进入显示（x=1.0，alpha=1.0）。
        let placed = place_danmaku(&items, 1_000, 6_000, 3);
        assert_eq!(placed.len(), 2);
        let entered = placed.iter().find(|(i, _)| *i == 0).unwrap().1;
        assert!(approx(entered.x, 1.0), "x={}", entered.x);
        assert!(approx(entered.alpha, 1.0), "alpha={}", entered.alpha);

        // 位置 6000：at_ms=0 的弹幕 age==window 过期不显示；at_ms=1000 仍存活。
        let placed = place_danmaku(&items, 6_000, 6_000, 3);
        assert_eq!(placed.len(), 1);
        assert_eq!(placed[0].0, 0);
        // age=5000 处于淡出区间（> 4800）。
        assert!(placed[0].1.alpha < 1.0 && placed[0].1.alpha > 0.0);

        // 全部过期/未到：空。
        let placed = place_danmaku(&[dm(100, "旧")], 6_100, 6_000, 3);
        assert!(placed.is_empty());
        let placed = place_danmaku(&[dm(9_000, "未来")], 100, 6_000, 3);
        assert!(placed.is_empty());
    }

    #[test]
    fn place_moves_left_as_position_advances_and_fades_near_end() {
        let items = vec![dm(1_000, "移动")];
        let early = place_danmaku(&items, 1_000, 6_000, 3)[0].1;
        let mid = place_danmaku(&items, 4_000, 6_000, 3)[0].1;
        let late = place_danmaku(&items, 6_999, 6_000, 3)[0].1;
        // 位置推进 x 减小；整数千分比计算：t=0.5 → x=0.5。
        assert!(approx(early.x, 1.0));
        assert!(approx(mid.x, 0.5), "mid.x={}", mid.x);
        assert!(late.x < 0.01, "late.x={}", late.x);
        assert!(approx_len(late.alpha, fade_alpha(5_999, 6_000)));
        assert!(late.alpha < mid.alpha);
        assert!(late.alpha >= 0.0);

        // 淡出边界：前 80%（age 4800）仍为 1.0；之后单调下降。
        assert!(approx(fade_alpha(0, 6_000), 1.0));
        assert!(approx(fade_alpha(4_800, 6_000), 1.0));
        assert!(fade_alpha(4_801, 6_000) < 1.0);
        assert!(fade_alpha(5_400, 6_000) > 0.0);
        assert!(fade_alpha(5_400, 6_000) < fade_alpha(5_000, 6_000));
        assert!(fade_alpha(5_400, 6_000) > fade_alpha(5_800, 6_000));
    }

    #[test]
    fn place_lanes_avoid_simultaneous_same_lane_and_are_deterministic() {
        // items 乱序：at_ms=0（lane0），at_ms=100（lane1），at_ms=200 两轨都忙 → 跳过不叠画。
        let items = vec![dm(200, "c"), dm(0, "a"), dm(100, "b")];
        let placed = place_danmaku(&items, 300, 6_000, 2);
        // 输出按 (at_ms, 原下标) 升序：原下标 1(at0), 2(at100)；idx0(at200) 被跳过。
        assert_eq!(
            placed.iter().map(|(i, _)| *i).collect::<Vec<_>>(),
            vec![1, 2]
        );
        assert_eq!(
            placed.iter().map(|(_, s)| s.lane).collect::<Vec<_>>(),
            vec![0, 1]
        );
        // 同一 at_ms 的不同弹幕优先分配到不同轨道。
        let same_time = vec![dm(0, "a"), dm(0, "b"), dm(0, "c")];
        let placed = place_danmaku(&same_time, 100, 6_000, 3);
        assert_eq!(
            placed.iter().map(|(_, s)| s.lane).collect::<Vec<_>>(),
            vec![0, 1, 2]
        );
        // 同一轨道再次占用需间隔 >= window/4（1500ms）：100 之后 2000 可复用 lane0。
        let spaced = vec![dm(0, "a"), dm(2_000, "b")];
        let placed = place_danmaku(&spaced, 2_100, 6_000, 1);
        assert_eq!(
            placed.iter().map(|(_, s)| s.lane).collect::<Vec<_>>(),
            vec![0, 0]
        );
        // 间隔不足且只有一条轨道：后一条跳过，不叠字。
        let crowded = vec![dm(0, "a"), dm(100, "b")];
        let placed = place_danmaku(&crowded, 200, 6_000, 1);
        assert_eq!(placed.len(), 1);
        assert_eq!(placed[0].0, 0);
        assert_eq!(placed[0].1.lane, 0);
        // 同一时刻大量弹幕：轨道占满后多余条目全部跳过（输出数量 ≤ lanes 且无同轨冲突）。
        let dense: Vec<_> = (0..20).map(|i| dm(0, &format!("d{i}"))).collect();
        let placed = place_danmaku(&dense, 100, 6_000, 3);
        assert_eq!(placed.len(), 3);
        assert_eq!(
            placed.iter().map(|(_, s)| s.lane).collect::<Vec<_>>(),
            vec![0, 1, 2]
        );
    }

    #[test]
    fn place_keeps_lanes_stable_as_position_advances_and_earlier_items_expire() {
        // 两条相邻弹幕：at_ms=0 → lane0，at_ms=100（间隔 < gap 1500）→ lane1。
        let items = vec![dm(0, "旧"), dm(100, "新")];
        let lanes_of = |placed: &[(usize, DanmakuSprite)]| {
            placed.iter().map(|(i, s)| (*i, s.lane)).collect::<Vec<_>>()
        };
        assert_eq!(
            lanes_of(&place_danmaku(&items, 100, 6_000, 2)),
            vec![(0, 0), (1, 1)]
        );
        // 位置推进但两条都存活：轨道不变。
        assert_eq!(
            lanes_of(&place_danmaku(&items, 3_000, 6_000, 2)),
            vec![(0, 0), (1, 1)]
        );
        // 较早的 at_ms=0 过期后，存活项 at_ms=100 仍保持 lane1（不跳到 lane0）。
        let after_expiry = place_danmaku(&items, 6_000, 6_000, 2);
        assert_eq!(after_expiry.len(), 1);
        assert_eq!(after_expiry[0].0, 1);
        assert_eq!(after_expiry[0].1.lane, 1);

        // 已过期条目在轨道分配中仍保持其占用：at_ms=0 占 lane0 至 1500ms，
        // 故 at_ms=1000 落到 lane1；位置 6500 时 at_ms=0 已过期、at_ms=1000 仍为 lane1。
        let more = vec![dm(0, "a"), dm(1_000, "b")];
        let placed = place_danmaku(&more, 6_500, 6_000, 2);
        assert_eq!(placed.len(), 1);
        assert_eq!(placed[0].0, 1);
        assert_eq!(placed[0].1.lane, 1);

        // 三条两轨（0,100,200）：第三条无空闲轨道被跳过；跨过过期边界后前两条轨道不变。
        let three = vec![dm(0, "a"), dm(100, "b"), dm(200, "c")];
        assert_eq!(
            lanes_of(&place_danmaku(&three, 300, 6_000, 2)),
            vec![(0, 0), (1, 1)]
        );
        assert_eq!(lanes_of(&place_danmaku(&three, 6_100, 6_000, 2)), vec![]);
        // 同一时刻、位置推进不影响轨道：在任意位置，同一 item 的 lane 只由全局缓存决定。
        let mut prev: Option<Vec<(usize, usize)>> = None;
        for pos in [200, 500, 1_500, 3_000, 5_999, 6_000, 6_100, 6_299] {
            let placed = place_danmaku(&three, pos, 6_000, 2);
            let lanes = lanes_of(&placed);
            if let Some(prev) = &prev {
                // 与前一个位置共同存活的条目 lane 必须一致。
                for (idx, lane) in &lanes {
                    if let Some((_, prev_lane)) = prev.iter().find(|(i, _)| i == idx) {
                        assert_eq!(prev_lane, lane, "item {idx} at pos {pos}");
                    }
                }
            }
            prev = Some(lanes);
        }
    }

    #[test]
    fn place_handles_empty_and_degenerate_inputs() {
        assert!(place_danmaku(&[], 1_000, 6_000, 3).is_empty());
        assert!(place_danmaku(&[dm(0, "x")], 100, 6_000, 0).is_empty());
        assert!(place_danmaku(&[dm(0, "x")], 100, 0, 3).is_empty());
        assert!(place_danmaku(&[dm(0, "x")], 100, -1, 3).is_empty());
        // 负位置不 panic 且不显示（age<0）。
        assert!(place_danmaku(&[dm(0, "x")], -100, 6_000, 3).is_empty());
        // 单条弹幕在边界：x 落在 [0,1]。
        let placed = place_danmaku(&[dm(0, "x")], 5_999, 6_000, 3);
        assert_eq!(placed.len(), 1);
        assert!(placed[0].1.x >= 0.0 && placed[0].1.x <= 1.0);
    }

    #[test]
    fn submission_preparation_trims_and_clamps_progress() {
        assert_eq!(prepare_danmaku_submission("", 100), None);
        assert_eq!(prepare_danmaku_submission("   \t ", 100), None);
        assert_eq!(
            prepare_danmaku_submission("  前方高能😀 ", 4_500),
            Some(("前方高能😀".to_string(), 4_500))
        );
        assert_eq!(
            prepare_danmaku_submission("hi", -20),
            Some(("hi".to_string(), 0))
        );
    }

    #[test]
    fn overlay_applies_only_current_video_snapshots_and_resets_on_switch() {
        let mut overlay = DanmakuOverlay::new();
        assert!(!overlay.apply_snapshot("v1", vec![dm(0, "a")], None));
        assert!(overlay.items.is_empty());

        // 当前视频匹配：替换可见集合。
        assert!(overlay.apply_snapshot("v1", vec![dm(0, "a")], Some("v1")));
        assert_eq!(overlay.video_id, "v1");
        assert_eq!(overlay.items, vec![dm(0, "a")]);

        // 后续窗口快照整体替换（核心下发合并后的完整列表）。
        assert!(overlay.apply_snapshot("v1", vec![dm(0, "a"), dm(32_000, "b")], Some("v1")));
        assert_eq!(overlay.items.len(), 2);

        // 其它视频（迟到/旧视频）事件忽略，不污染当前集合。
        assert!(!overlay.apply_snapshot("v2", vec![dm(0, "x")], Some("v1")));
        assert_eq!(overlay.video_id, "v1");
        assert_eq!(overlay.items.len(), 2);
        // 空视频 ID 事件忽略。
        assert!(!overlay.apply_snapshot("", vec![], Some("")));

        // 清空快照（关闭弹幕/切换）在当前视频匹配时应用为空列表。
        assert!(overlay.apply_snapshot("v1", Vec::new(), Some("v1")));
        assert!(overlay.items.is_empty());

        // 切换视频：清空可见集合并记录新 ID。
        assert!(overlay.apply_snapshot("v1", vec![dm(0, "a")], Some("v1")));
        overlay.reset_for_video("v2");
        assert_eq!(overlay.video_id, "v2");
        assert!(overlay.items.is_empty());
    }

    #[test]
    fn overlay_composer_toggle_submission_and_escape_state() {
        let mut overlay = DanmakuOverlay::new();
        assert!(!overlay.composer_open);

        overlay.toggle_composer();
        assert!(overlay.composer_open);
        assert!(overlay.focus_requested);

        // 空输入：不产生提交、不清空、保持打开。
        overlay.input = "   ".into();
        assert_eq!(overlay.take_submission(1_000), None);
        assert_eq!(overlay.input, "   ");

        // 有效输入：trim 后提交当前进度并清空输入、保持焦点。
        overlay.input = " 你好 ".into();
        assert_eq!(
            overlay.take_submission(2_500),
            Some(("你好".to_string(), 2_500))
        );
        assert!(overlay.input.is_empty());
        assert!(overlay.focus_requested);

        // 再次 toggle 关闭并清除焦点请求。
        overlay.toggle_composer();
        assert!(!overlay.composer_open);
        assert!(!overlay.focus_requested);
        overlay.open_composer();
        overlay.close_composer();
        assert!(!overlay.composer_open);
    }
}
