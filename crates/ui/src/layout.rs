//! 视频画面几何布局（纯逻辑，可离线单测）。
//!
//! 根据容器尺寸、视频原始尺寸与缩放模式计算目标矩形（相对容器左上角）与
//! 源纹理 UV 裁剪范围：
//! - `Fit`：保持比例完整显示并居中，UV 为 `0..1`；
//! - `Fill`：铺满容器，超出部分按容器比例裁剪 UV（居中裁剪）；
//! - `Stretch`：铺满容器且拉伸变形，UV 为 `0..1`。

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScaleMode {
    Fit,
    Fill,
    Stretch,
}

impl ScaleMode {
    /// 循环切换：Fit → Fill → Stretch → Fit。
    pub fn cycle(self) -> Self {
        match self {
            Self::Fit => Self::Fill,
            Self::Fill => Self::Stretch,
            Self::Stretch => Self::Fit,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Fit => "适应",
            Self::Fill => "填充",
            Self::Stretch => "拉伸",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VideoLayout {
    /// 目标矩形左上角相对容器左上角的偏移。
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    /// 纹理 UV 裁剪范围（`u0..u1`, `v0..v1`）。
    pub u0: f32,
    pub v0: f32,
    pub u1: f32,
    pub v1: f32,
}

/// 计算视频绘制布局。任一尺寸非正时返回退化布局（容器内全 UV），调用方应跳过绘制。
pub fn compute_video_layout(cw: f32, ch: f32, vw: f32, vh: f32, mode: ScaleMode) -> VideoLayout {
    let (cw, ch) = (cw.max(0.0), ch.max(0.0));
    if cw <= 0.0 || ch <= 0.0 || vw <= 0.0 || vh <= 0.0 {
        return VideoLayout {
            x: 0.0,
            y: 0.0,
            w: cw,
            h: ch,
            u0: 0.0,
            v0: 0.0,
            u1: 1.0,
            v1: 1.0,
        };
    }
    match mode {
        ScaleMode::Fit => {
            let scale = (cw / vw).min(ch / vh);
            let w = vw * scale;
            let h = vh * scale;
            VideoLayout {
                x: (cw - w) * 0.5,
                y: (ch - h) * 0.5,
                w,
                h,
                u0: 0.0,
                v0: 0.0,
                u1: 1.0,
                v1: 1.0,
            }
        }
        ScaleMode::Fill => {
            let scale = (cw / vw).max(ch / vh);
            // 容器内可见的源画面比例：小于 1 时居中裁剪。
            let visible_w = (cw / (vw * scale)).clamp(0.0, 1.0);
            let visible_h = (ch / (vh * scale)).clamp(0.0, 1.0);
            let u0 = (1.0 - visible_w) * 0.5;
            let v0 = (1.0 - visible_h) * 0.5;
            VideoLayout {
                x: 0.0,
                y: 0.0,
                w: cw,
                h: ch,
                u0,
                v0,
                u1: 1.0 - u0,
                v1: 1.0 - v0,
            }
        }
        ScaleMode::Stretch => VideoLayout {
            x: 0.0,
            y: 0.0,
            w: cw,
            h: ch,
            u0: 0.0,
            v0: 0.0,
            u1: 1.0,
            v1: 1.0,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn approx(a: f32, b: f32) -> bool {
        (a - b).abs() < 1e-4
    }

    #[test]
    fn fit_letterboxes_16_9_in_4_3() {
        // 16:9 (1600x900) 放入 4:3 容器 (800x600)：宽度撑满，上下各留 75 黑边。
        let l = compute_video_layout(800.0, 600.0, 1600.0, 900.0, ScaleMode::Fit);
        assert!(approx(l.x, 0.0), "x={}", l.x);
        assert!(approx(l.y, 75.0), "y={}", l.y);
        assert!(approx(l.w, 800.0), "w={}", l.w);
        assert!(approx(l.h, 450.0), "h={}", l.h);
        assert_eq!((l.u0, l.v0, l.u1, l.v1), (0.0, 0.0, 1.0, 1.0));
    }

    #[test]
    fn fit_pillarboxes_4_3_in_16_9() {
        // 4:3 (400x300) 放入 16:9 容器 (800x450)：高度撑满，左右各留 100。
        let l = compute_video_layout(800.0, 450.0, 400.0, 300.0, ScaleMode::Fit);
        assert!(approx(l.x, 100.0), "x={}", l.x);
        assert!(approx(l.y, 0.0), "y={}", l.y);
        assert!(approx(l.w, 600.0), "w={}", l.w);
        assert!(approx(l.h, 450.0), "h={}", l.h);
        assert_eq!((l.u0, l.v0, l.u1, l.v1), (0.0, 0.0, 1.0, 1.0));
    }

    #[test]
    fn fill_crops_sides_for_16_9_in_4_3() {
        // 16:9 视频填满 4:3 容器：上下铺满，左右各裁掉 12.5%。
        let l = compute_video_layout(800.0, 600.0, 1600.0, 900.0, ScaleMode::Fill);
        assert!(approx(l.x, 0.0));
        assert!(approx(l.y, 0.0));
        assert!(approx(l.w, 800.0));
        assert!(approx(l.h, 600.0));
        assert!(approx(l.u0, 0.125), "u0={}", l.u0);
        assert!(approx(l.u1, 0.875), "u1={}", l.u1);
        assert!(approx(l.v0, 0.0), "v0={}", l.v0);
        assert!(approx(l.v1, 1.0), "v1={}", l.v1);
    }

    #[test]
    fn fill_crops_top_bottom_for_4_3_in_16_9() {
        // 4:3 视频填满 16:9 容器：左右铺满，上下各裁掉 12.5%。
        let l = compute_video_layout(800.0, 450.0, 400.0, 300.0, ScaleMode::Fill);
        assert!(approx(l.w, 800.0));
        assert!(approx(l.h, 450.0));
        assert!(approx(l.u0, 0.0));
        assert!(approx(l.u1, 1.0));
        assert!(approx(l.v0, 0.125), "v0={}", l.v0);
        assert!(approx(l.v1, 0.875), "v1={}", l.v1);
    }

    #[test]
    fn fill_same_aspect_has_full_uv() {
        let l = compute_video_layout(1280.0, 720.0, 1920.0, 1080.0, ScaleMode::Fill);
        assert!(approx(l.w, 1280.0));
        assert!(approx(l.h, 720.0));
        assert_eq!((l.u0, l.v0, l.u1, l.v1), (0.0, 0.0, 1.0, 1.0));
    }

    #[test]
    fn stretch_fills_container_with_full_uv() {
        let l = compute_video_layout(800.0, 600.0, 1600.0, 900.0, ScaleMode::Stretch);
        assert_eq!(
            l,
            VideoLayout {
                x: 0.0,
                y: 0.0,
                w: 800.0,
                h: 600.0,
                u0: 0.0,
                v0: 0.0,
                u1: 1.0,
                v1: 1.0,
            }
        );
    }

    #[test]
    fn degenerate_inputs_do_not_panic() {
        let l = compute_video_layout(0.0, 600.0, 1600.0, 900.0, ScaleMode::Fit);
        assert_eq!(l.x, 0.0);
        assert_eq!(l.w, 0.0);
        assert_eq!((l.u0, l.v0, l.u1, l.v1), (0.0, 0.0, 1.0, 1.0));

        let l = compute_video_layout(800.0, 600.0, 0.0, 0.0, ScaleMode::Fill);
        assert_eq!((l.x, l.y, l.w, l.h), (0.0, 0.0, 800.0, 600.0));
        assert_eq!((l.u0, l.v0, l.u1, l.v1), (0.0, 0.0, 1.0, 1.0));
    }

    #[test]
    fn scale_mode_cycles_fit_fill_stretch() {
        assert_eq!(ScaleMode::Fit.cycle(), ScaleMode::Fill);
        assert_eq!(ScaleMode::Fill.cycle(), ScaleMode::Stretch);
        assert_eq!(ScaleMode::Stretch.cycle(), ScaleMode::Fit);
    }
}
