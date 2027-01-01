//! mydouyin-app：应用入口 crate。
//!
//! 负责启动流程、单实例、窗口生命周期、命令行参数（`--config-dir` / `--shot`）、
//! 全局事件调度与自动更新编排。

use std::path::PathBuf;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut config_dir: Option<PathBuf> = None;
    let mut shot: Option<PathBuf> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--config-dir" => {
                i += 1;
                let Some(value) = args.get(i) else {
                    eprintln!("missing value for --config-dir");
                    std::process::exit(2);
                };
                config_dir = Some(PathBuf::from(value));
            }
            "--shot" => {
                i += 1;
                let Some(value) = args.get(i) else {
                    eprintln!("missing value for --shot");
                    std::process::exit(2);
                };
                shot = Some(PathBuf::from(value));
            }
            "-h" | "--help" => {
                println!("usage: mydouyin-rs [--config-dir <dir>] [--shot <out.png>]");
                return;
            }
            other => {
                eprintln!("unknown argument: {other}");
                std::process::exit(2);
            }
        }
        i += 1;
    }
    let dir = mydouyin_core::paths::data_dir(config_dir);
    let handle = mydouyin_core::runtime::CoreHandle::spawn(dir.clone()).unwrap_or_else(|e| {
        eprintln!("startup failed: {e}");
        std::process::exit(1);
    });
    if let Err(e) = mydouyin_ui::run(handle, shot) {
        eprintln!("ui failed: {e}");
        std::process::exit(1);
    }
}
