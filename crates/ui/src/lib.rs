//! mydouyin-ui：原生界面（egui/eframe + wgpu）。
//!
//! 负责主框架、信息流与卡片、播放器叠加层、评论区、直播、私信、设置、
//! 更新提示等界面与交互，不直接发起网络请求。

pub mod accounts_ui;
pub mod app;
pub mod comments;
pub mod danmaku;
pub mod layout;
pub mod settings_panel;
pub mod shortcuts;

use std::path::PathBuf;
use std::sync::Arc;

/// 内嵌中文字体：Noto Sans SC Regular（SIL OFL 1.1，见 `assets/fonts/OFL.txt`）。
/// 子集覆盖 ASCII + Latin-1 + 常用中英文标点 + GB2312 6763 汉字 + 全角符号，
/// 满足 PRD §7.2「内置中文字体、不依赖系统字体」。
const EMBEDDED_CJK_FONT_NAME: &str = "NotoSansSC-Regular";
const EMBEDDED_CJK_FONT: &[u8] = include_bytes!("../assets/fonts/NotoSansSC-Regular.ttf");

/// 构建 egui 字体定义：内嵌中文字体作为 Proportional 首选（同时追加到 Monospace 回退链），
/// egui 自带字体保留为后续回退；不读取任何系统字体，结果确定。
fn font_definitions() -> eframe::egui::FontDefinitions {
    let mut fonts = eframe::egui::FontDefinitions::default();
    fonts.font_data.insert(
        EMBEDDED_CJK_FONT_NAME.to_owned(),
        Arc::new(eframe::egui::FontData::from_static(EMBEDDED_CJK_FONT)),
    );
    fonts
        .families
        .entry(eframe::egui::FontFamily::Proportional)
        .or_default()
        .insert(0, EMBEDDED_CJK_FONT_NAME.to_owned());
    // Monospace 保留 egui 默认等宽字体处理 ASCII，中文等缺失字形回退到内嵌字体。
    fonts
        .families
        .entry(eframe::egui::FontFamily::Monospace)
        .or_default()
        .push(EMBEDDED_CJK_FONT_NAME.to_owned());
    fonts
}

/// 注册内嵌中文字体（egui 默认字体不含中文，内嵌字体保证中文正常显示且不依赖系统字体）。
fn install_cjk_font(ctx: &eframe::egui::Context) {
    ctx.set_fonts(font_definitions());
}

/// 启动原生界面主窗口。`shot` 为 `Some` 时在首帧渲染后自动截图、保存 PNG 并关闭窗口。
pub fn run(
    handle: mydouyin_core::runtime::CoreHandle,
    shot: Option<PathBuf>,
) -> eframe::Result<()> {
    let options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_inner_size([1280.0, 800.0])
            .with_title("mydouyin-rs"),
        renderer: eframe::Renderer::Wgpu,
        ..Default::default()
    };
    eframe::run_native(
        "mydouyin-rs",
        options,
        Box::new(move |cc| {
            install_cjk_font(&cc.egui_ctx);
            Ok(Box::new(app::MydouyinApp::new(handle, shot)))
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_cjk_font_is_bundled_and_primary() {
        // 真实 TTF 字节（非空占位）且带 TrueType 魔数。
        assert!(EMBEDDED_CJK_FONT.len() > 1_000_000);
        assert!(EMBEDDED_CJK_FONT.starts_with(&[0x00, 0x01, 0x00, 0x00]));

        let fonts = font_definitions();
        assert!(fonts.font_data.contains_key(EMBEDDED_CJK_FONT_NAME));
        assert!(!fonts
            .font_data
            .keys()
            .any(|name| name.starts_with("system:")));

        let proportional = &fonts.families[&eframe::egui::FontFamily::Proportional];
        assert_eq!(
            proportional.first().map(String::as_str),
            Some(EMBEDDED_CJK_FONT_NAME)
        );
        let monospace = &fonts.families[&eframe::egui::FontFamily::Monospace];
        assert_eq!(
            monospace.last().map(String::as_str),
            Some(EMBEDDED_CJK_FONT_NAME)
        );
    }
}
