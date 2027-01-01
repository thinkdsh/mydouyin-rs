//! mydouyin-ui：原生界面（egui/eframe + wgpu）。
//!
//! 负责主框架、信息流与卡片、播放器叠加层、评论区、直播、私信、设置、
//! 更新提示等界面与交互，不直接发起网络请求。

pub mod app;
pub mod layout;
pub mod settings_panel;
pub mod shortcuts;

use std::path::PathBuf;
use std::sync::Arc;

/// 系统 CJK 字体候选（按优先级）：Windows 自带的微软雅黑/黑体/等线/宋体/微软正黑。
const CJK_FONT_CANDIDATES: [&str; 6] = [
    "msyh.ttc",
    "msyh.ttf",
    "simhei.ttf",
    "Deng.ttf",
    "simsun.ttc",
    "msjh.ttc",
];

/// 加载系统 CJK 字体到 egui 字体回退链（egui 默认字体不含中文，不加载会显示方块）。
/// 失败时保持 egui 默认字体，不阻塞启动。
fn install_cjk_font(ctx: &eframe::egui::Context) {
    let mut fonts = eframe::egui::FontDefinitions::default();
    let windir = std::env::var_os("WINDIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    let fonts_dir = windir.join("Fonts");
    for candidate in CJK_FONT_CANDIDATES {
        let path = fonts_dir.join(candidate);
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        let name = format!("system:{candidate}");
        fonts.font_data.insert(
            name.clone(),
            Arc::new(eframe::egui::FontData::from_owned(bytes)),
        );
        for family in [
            eframe::egui::FontFamily::Proportional,
            eframe::egui::FontFamily::Monospace,
        ] {
            fonts.families.entry(family).or_default().push(name.clone());
        }
        break;
    }
    ctx.set_fonts(fonts);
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
