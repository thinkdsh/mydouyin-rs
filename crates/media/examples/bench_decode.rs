//! 1080p 硬解 + RGBA 转换性能基准（M1 Task 1 决策门）。
//!
//! 只测视频解码 + 转换路径，不启动音频线程（`--no-audio` 为兼容保留的空操作参数）。
//!
//! 用法：
//!   cargo run --release -p mydouyin-media --example bench_decode -- --douyin-url <PLAY_URL> [--frames N]
//!   cargo run --release -p mydouyin-media --example bench_decode -- <local.mp4> [--frames N]

use std::path::PathBuf;
use std::time::{Duration, Instant};

use mydouyin_media::mf::MfDecoder;
use mydouyin_media::perf::cpu_total_percent;
use mydouyin_media::proxy::MediaProxy;
use windows::Win32::Foundation::FILETIME;
use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};

fn filetime_100ns(ft: FILETIME) -> u64 {
    ((ft.dwHighDateTime as u64) << 32) | ft.dwLowDateTime as u64
}

/// 进程 CPU 时间（user + kernel）。
fn process_cpu_time() -> Duration {
    unsafe {
        let mut creation = FILETIME::default();
        let mut exit = FILETIME::default();
        let mut kernel = FILETIME::default();
        let mut user = FILETIME::default();
        GetProcessTimes(
            GetCurrentProcess(),
            &mut creation,
            &mut exit,
            &mut kernel,
            &mut user,
        )
        .expect("GetProcessTimes");
        let total_100ns = filetime_100ns(kernel) + filetime_100ns(user);
        Duration::from_nanos(total_100ns * 100)
    }
}

/// 进程峰值工作集（MB）。
fn peak_working_set_mb() -> f64 {
    unsafe {
        let mut counters = PROCESS_MEMORY_COUNTERS::default();
        GetProcessMemoryInfo(
            GetCurrentProcess(),
            &mut counters,
            std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
        )
        .expect("GetProcessMemoryInfo");
        counters.PeakWorkingSetSize as f64 / (1024.0 * 1024.0)
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut douyin_url: Option<String> = None;
    let mut file: Option<PathBuf> = None;
    let mut frames: u32 = 300;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--douyin-url" => {
                i += 1;
                douyin_url = args.get(i).cloned();
            }
            "--frames" => {
                i += 1;
                frames = args.get(i).and_then(|s| s.parse().ok()).unwrap_or(300);
            }
            // 基准只测视频解码 + 转换，从不启动音频线程；接受该参数以兼容计划中的 CLI。
            "--no-audio" => {}
            other => file = Some(PathBuf::from(other)),
        }
        i += 1;
    }
    let _proxy;
    let location = if let Some(up) = douyin_url {
        let proxy = MediaProxy::start().expect("proxy");
        let loc = proxy.local_url(vec![up], "https://www.douyin.com/");
        _proxy = Some(proxy);
        loc
    } else {
        _proxy = None;
        file.expect("usage: bench_decode (--douyin-url URL | file.mp4) [--frames N]")
            .to_string_lossy()
            .into_owned()
    };
    let mut dec = MfDecoder::open_url(&location).expect("open decoder");
    let info = dec.info();
    println!(
        "decoder: {}x{} subtype={} adapter=\"{}\"",
        info.width, info.height, info.output_subtype, info.adapter_name
    );

    let cpu0 = process_cpu_time();
    let t0 = Instant::now();
    let mut decoded = 0u32;
    let mut dxgi = 0u32;
    let mut last_pts = 0i64;
    let mut first_pts = None;
    while decoded < frames {
        match dec.read_frame().expect("read frame") {
            Some(f) => {
                if first_pts.is_none() {
                    first_pts = Some(f.pts_ms);
                }
                last_pts = f.pts_ms;
                if f.from_dxgi_surface {
                    dxgi += 1;
                }
                decoded += 1;
            }
            None => break,
        }
    }
    let wall = t0.elapsed();
    let cpu = process_cpu_time().saturating_sub(cpu0);
    let logical = std::thread::available_parallelism()
        .map(|n| n.get() as u32)
        .unwrap_or(1);
    let avg_ms = wall.as_secs_f64() * 1000.0 / decoded.max(1) as f64;
    println!(
        "bench: frames={decoded} dxgi={dxgi} wall_ms={:.1} avg_frame_ms={:.2} fps={:.1} cpu_one_core_pct={:.1} cpu_total_pct={:.2} peak_working_set_mb={:.1} pts={}..{} logical_cpus={logical}",
        wall.as_secs_f64() * 1000.0,
        avg_ms,
        1000.0 / avg_ms.max(0.001),
        cpu.as_secs_f64() / wall.as_secs_f64() * 100.0,
        cpu_total_percent(cpu, wall, logical),
        peak_working_set_mb(),
        first_pts.unwrap_or(-1),
        last_pts,
    );
}
