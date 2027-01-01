//! 右侧设置/历史侧栏与展示格式化辅助函数。

use eframe::egui;
use mydouyin_core::history::HistoryEntry;
use mydouyin_core::runtime::{CoreHandle, UiCommand};
use mydouyin_core::settings::Settings;

pub const SMART_QUALITY: &str = "智能";
/// 与 core 设置允许的清晰度档位一致。
pub const QUALITY_OPTIONS: [&str; 7] = ["智能", "8K", "4K", "2K", "1080P", "720P", "540P"];
pub const RATE_OPTIONS: [f32; 8] = [0.5, 0.75, 1.0, 1.25, 1.5, 2.0, 2.5, 3.0];

/// 毫秒 → `mm:ss`（负值按 0，超过 99 分钟继续按分钟累加）。
pub fn format_time(ms: i64) -> String {
    let total_secs = ms.max(0) / 1000;
    format!("{:02}:{:02}", total_secs / 60, total_secs % 60)
}

/// 倍速展示标签：0.75 → "0.75x"，1.0 → "1.0x"。
pub fn rate_label(rate: f32) -> String {
    if (rate.fract()).abs() < 0.001 {
        format!("{rate:.1}x")
    } else {
        format!("{rate}x")
    }
}

/// 按字符数截断并追加省略号（不会截断 UTF-8 字符）。
pub fn truncate_chars(s: &str, max_chars: usize) -> String {
    let trimmed = s.trim();
    if trimmed.chars().count() <= max_chars {
        return trimmed.to_string();
    }
    if max_chars == 0 {
        return String::new();
    }
    let mut out: String = trimmed.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// 设置侧栏：所有改动即时通过 `UiCommand` 发给 core（由 core 持久化并广播 Settings）。
pub fn show_settings(ui: &mut egui::Ui, settings: &mut Settings, handle: &CoreHandle) {
    ui.heading("设置");
    ui.separator();

    ui.label("清晰度偏好");
    let mut quality = settings.quality.clone();
    egui::ComboBox::from_id_salt("settings_quality")
        .selected_text(quality.clone())
        .width(140.0)
        .show_ui(ui, |ui| {
            for q in QUALITY_OPTIONS {
                ui.selectable_value(&mut quality, q.to_string(), q);
            }
        });
    if quality != settings.quality {
        settings.quality = quality.clone();
        handle.send(UiCommand::SetQuality(quality));
    }

    ui.label("默认倍速");
    let mut rate = settings.default_rate;
    egui::ComboBox::from_id_salt("settings_rate")
        .selected_text(rate_label(rate))
        .width(140.0)
        .show_ui(ui, |ui| {
            for r in RATE_OPTIONS {
                ui.selectable_value(&mut rate, r, rate_label(r));
            }
        });
    if (rate - settings.default_rate).abs() > f32::EPSILON {
        settings.default_rate = rate;
        handle.send(UiCommand::SetRate(rate));
    }

    ui.separator();

    let mut skip_live = settings.skip_live;
    if ui.checkbox(&mut skip_live, "跳过直播").changed() {
        settings.skip_live = skip_live;
        handle.send(UiCommand::SetSkipLive(skip_live));
    }
    let mut filter_commerce = settings.filter_commerce;
    if ui.checkbox(&mut filter_commerce, "过滤商单/带货").changed() {
        settings.filter_commerce = filter_commerce;
        handle.send(UiCommand::SetFilterCommerce(filter_commerce));
    }
    let mut prefetch = settings.prefetch;
    if ui.checkbox(&mut prefetch, "预取下一条").changed() {
        settings.prefetch = prefetch;
        handle.send(UiCommand::SetPrefetch(prefetch));
    }
    let mut autoplay_next = settings.autoplay_next;
    if ui.checkbox(&mut autoplay_next, "自动连播").changed() {
        settings.autoplay_next = autoplay_next;
        handle.send(UiCommand::SetAutoplayNext(autoplay_next));
    }
    let mut danmaku_enabled = settings.danmaku_enabled;
    if ui.checkbox(&mut danmaku_enabled, "显示弹幕").changed() {
        settings.danmaku_enabled = danmaku_enabled;
        handle.send(UiCommand::SetDanmakuEnabled(danmaku_enabled));
    }
    let mut loop_one = settings.loop_one;
    if ui.checkbox(&mut loop_one, "循环单集").changed() {
        // core 只提供 ToggleLoop 切换命令。
        if loop_one != settings.loop_one {
            settings.loop_one = loop_one;
            handle.send(UiCommand::ToggleLoop);
        }
    }

    ui.separator();

    ui.label("音量");
    let mut volume = settings.volume;
    let resp = ui.add(egui::Slider::new(&mut volume, 0.0..=1.0).show_value(true));
    if resp.changed() {
        settings.volume = volume;
        handle.send(UiCommand::SetVolume(volume));
    }
    let mut muted = settings.muted;
    if ui.checkbox(&mut muted, "静音").changed() {
        settings.muted = muted;
        handle.send(UiCommand::SetMuted(muted));
    }

    ui.separator();
    ui.small("快捷键：空格 播放/暂停 · W/S 上一条/下一条 · A/D ±5s · M 静音 · F 全屏 · Esc 退出");
}

/// 历史侧栏：点击条目发 `PlayHistory`，单项删除发 `RemoveHistory`，清空发 `ClearHistory`。
pub fn show_history(ui: &mut egui::Ui, history: &[HistoryEntry], handle: &CoreHandle) {
    ui.horizontal(|ui| {
        ui.heading("观看历史");
        if !history.is_empty() && ui.small_button("清空").clicked() {
            handle.send(UiCommand::ClearHistory);
        }
    });
    ui.separator();
    egui::ScrollArea::vertical().show(ui, |ui| {
        if history.is_empty() {
            ui.label("暂无观看历史");
        }
        for e in history {
            let title = if e.title.trim().is_empty() {
                e.aweme_id.clone()
            } else {
                truncate_chars(&e.title, 24)
            };
            ui.horizontal(|ui| {
                if ui.selectable_label(false, title).clicked() {
                    handle.send(UiCommand::PlayHistory(e.aweme_id.clone()));
                }
                if ui.small_button("删").clicked() {
                    handle.send(UiCommand::RemoveHistory(e.aweme_id.clone()));
                }
            });
            ui.small(format!(
                "{} · {} / {}",
                truncate_chars(&e.author, 12),
                format_time(e.position_ms),
                format_time(e.duration_ms)
            ));
            ui.separator();
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_time_formats_minutes_and_seconds() {
        assert_eq!(format_time(0), "00:00");
        assert_eq!(format_time(-500), "00:00");
        assert_eq!(format_time(9_999), "00:09");
        assert_eq!(format_time(65_000), "01:05");
        assert_eq!(format_time(3_725_000), "62:05");
    }

    #[test]
    fn rate_label_matches_options() {
        assert_eq!(rate_label(1.0), "1.0x");
        assert_eq!(rate_label(2.0), "2.0x");
        assert_eq!(rate_label(0.75), "0.75x");
        assert_eq!(rate_label(1.25), "1.25x");
    }

    #[test]
    fn truncate_chars_respects_char_boundaries() {
        assert_eq!(truncate_chars("短标题", 10), "短标题");
        assert_eq!(truncate_chars("  前后空格  ", 10), "前后空格");
        let long = "一二三四五六七八九十";
        assert_eq!(truncate_chars(long, 5), "一二三四…");
        assert_eq!(truncate_chars(long, 0), "");
        let ascii = "abcdefghij";
        assert_eq!(truncate_chars(ascii, 4), "abc…");
    }
}
