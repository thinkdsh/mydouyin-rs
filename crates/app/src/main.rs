//! mydouyin-app：应用入口 crate。
//!
//! 负责启动流程、单实例、窗口生命周期、命令行恢复参数（`--resume`）、
//! 全局事件调度与自动更新编排。功能实现见后续里程碑。

fn main() {
    println!(
        "mydouyin-rs {}（骨架阶段，功能尚未实现）",
        env!("CARGO_PKG_VERSION")
    );
}
