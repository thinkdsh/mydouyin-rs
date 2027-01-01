//! 快捷键映射（PRD FR-PLAY-10）。
//!
//! 纯函数实现，便于离线单测；UI 在每帧事件循环中调用 [`action_for`]。
//! 文本输入聚焦（`wants_keyboard_input == true`）时一律返回 `None`，
//! 带 Ctrl/Alt/Cmd 的组合键也不触发播放动作，避免与系统/输入法快捷键冲突。
//! M2 互动快捷键：`Z` 点赞、`C` 收藏、`X` 评论开关。

use eframe::egui::{Key, Modifiers};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShortcutAction {
    TogglePlay,
    PrevVideo,
    NextVideo,
    SeekBack,
    SeekForward,
    ToggleMute,
    ToggleFullscreen,
    /// 退出全屏 / 关闭面板 / 退出清屏。
    Escape,
    /// 点赞 / 取消点赞（Z）。
    ToggleLike,
    /// 收藏 / 取消收藏（C）。
    ToggleCollect,
    /// 打开/关闭评论（X，Task 6 渲染评论面板）。
    ToggleComments,
}

/// 将一次按键按下映射为播放动作。
pub fn action_for(
    key: Key,
    modifiers: Modifiers,
    wants_keyboard_input: bool,
) -> Option<ShortcutAction> {
    if wants_keyboard_input {
        return None;
    }
    if modifiers.ctrl || modifiers.alt || modifiers.command {
        return None;
    }
    match key {
        Key::Space => Some(ShortcutAction::TogglePlay),
        Key::W | Key::ArrowUp => Some(ShortcutAction::PrevVideo),
        Key::S | Key::ArrowDown => Some(ShortcutAction::NextVideo),
        Key::A | Key::ArrowLeft => Some(ShortcutAction::SeekBack),
        Key::D | Key::ArrowRight => Some(ShortcutAction::SeekForward),
        Key::M => Some(ShortcutAction::ToggleMute),
        Key::F => Some(ShortcutAction::ToggleFullscreen),
        Key::Escape => Some(ShortcutAction::Escape),
        Key::Z => Some(ShortcutAction::ToggleLike),
        Key::C => Some(ShortcutAction::ToggleCollect),
        Key::X => Some(ShortcutAction::ToggleComments),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn action(key: Key) -> Option<ShortcutAction> {
        action_for(key, Modifiers::NONE, false)
    }

    #[test]
    fn maps_all_documented_keys() {
        assert_eq!(action(Key::Space), Some(ShortcutAction::TogglePlay));
        assert_eq!(action(Key::W), Some(ShortcutAction::PrevVideo));
        assert_eq!(action(Key::ArrowUp), Some(ShortcutAction::PrevVideo));
        assert_eq!(action(Key::S), Some(ShortcutAction::NextVideo));
        assert_eq!(action(Key::ArrowDown), Some(ShortcutAction::NextVideo));
        assert_eq!(action(Key::A), Some(ShortcutAction::SeekBack));
        assert_eq!(action(Key::ArrowLeft), Some(ShortcutAction::SeekBack));
        assert_eq!(action(Key::D), Some(ShortcutAction::SeekForward));
        assert_eq!(action(Key::ArrowRight), Some(ShortcutAction::SeekForward));
        assert_eq!(action(Key::M), Some(ShortcutAction::ToggleMute));
        assert_eq!(action(Key::F), Some(ShortcutAction::ToggleFullscreen));
        assert_eq!(action(Key::Escape), Some(ShortcutAction::Escape));
        assert_eq!(action(Key::Z), Some(ShortcutAction::ToggleLike));
        assert_eq!(action(Key::C), Some(ShortcutAction::ToggleCollect));
        assert_eq!(action(Key::X), Some(ShortcutAction::ToggleComments));
    }

    #[test]
    fn ignores_when_typing() {
        for key in [
            Key::Space,
            Key::W,
            Key::ArrowUp,
            Key::S,
            Key::ArrowDown,
            Key::A,
            Key::ArrowLeft,
            Key::D,
            Key::ArrowRight,
            Key::M,
            Key::F,
            Key::Escape,
            Key::Z,
            Key::C,
            Key::X,
        ] {
            assert_eq!(action_for(key, Modifiers::NONE, true), None, "{key:?}");
        }
    }

    #[test]
    fn ignores_modifier_combos() {
        let ctrl = Modifiers {
            ctrl: true,
            command: true,
            ..Modifiers::NONE
        };
        let alt = Modifiers {
            alt: true,
            ..Modifiers::NONE
        };
        assert_eq!(action_for(Key::W, ctrl, false), None);
        assert_eq!(action_for(Key::Space, ctrl, false), None);
        assert_eq!(action_for(Key::D, alt, false), None);
        assert_eq!(action_for(Key::Z, ctrl, false), None);
        assert_eq!(action_for(Key::C, alt, false), None);
        assert_eq!(action_for(Key::X, ctrl, false), None);
        // 仅 Shift 不影响播放快捷键。
        let shift = Modifiers {
            shift: true,
            ..Modifiers::NONE
        };
        assert_eq!(
            action_for(Key::Space, shift, false),
            Some(ShortcutAction::TogglePlay)
        );
    }

    #[test]
    fn unrelated_keys_are_unmapped() {
        for key in [Key::Q, Key::Enter, Key::Tab, Key::Num1] {
            assert_eq!(action(key), None, "{key:?}");
        }
    }

    #[test]
    fn interaction_shortcuts_respect_typing_focus() {
        // 输入焦点下 Z/C/X 不触发互动。
        for key in [Key::Z, Key::C, Key::X] {
            assert_eq!(action_for(key, Modifiers::NONE, true), None, "{key:?}");
            assert!(
                action_for(key, Modifiers::NONE, false).is_some(),
                "{key:?} must map when not typing"
            );
        }
    }
}
