//! M1 soak 验收示例：连续刷流稳定性、错误计数与内存漂移检查。
//!
//! 用法：
//!   m1_soak --config-dir <dir> [--minutes N=30] [--switch-secs 12] [--log <path>]
//!
//! - 未提供 `--config-dir` 时使用 `mydouyin_core::paths::data_dir(None)`。
//! - 启动 `CoreHandle::spawn` 后自动拉取推荐流并起播首条；每 `--switch-secs` 秒发送
//!   `UiCommand::Next` 模拟连续刷流。
//! - 每 10s 输出一行 `soak: t=...s frames=... switches=... cpu_total_pct=... working_set_mb=... errors=...`。
//! - 结束时发送 `UiCommand::Shutdown` 并输出最终汇总行：
//!   `soak summary: elapsed_s=... frames=... switches=... errors=... cpu_total_pct_avg=... working_set_mb_peak=... working_set_mb_end=... result=PASS|FAIL`
//! - 判定：`errors == 0`、`elapsed >= minutes*60*0.98`、末段工作集 ≤ 首段 + 50MB，且事件通道未意外断开 → PASS，否则 FAIL（退出码 1）。
//!
//! 日志不包含任何 URL 查询串/Cookie/session/token：`CoreEvent::Error` 文本中的 URL query 会被脱敏。

use std::fmt;
use std::fs::{File, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::mpsc::RecvTimeoutError;
use std::time::{Duration, Instant};

use mydouyin_core::paths::data_dir;
use mydouyin_core::runtime::{CoreEvent, CoreHandle, UiCommand};
use mydouyin_media::perf::cpu_total_percent;
use windows::Win32::Foundation::FILETIME;
use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};

/// 进程统计采样周期。
const SAMPLE_INTERVAL: Duration = Duration::from_secs(10);
/// 末段工作集相对首段的允许漂移上限（MB）。
const DRIFT_LIMIT_MB: f64 = 50.0;
/// 默认 soak 时长（分钟）。
const DEFAULT_MINUTES: f64 = 30.0;
/// 默认切视频间隔（秒）。
const DEFAULT_SWITCH_SECS: f64 = 12.0;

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

struct MemInfo {
    working_set_mb: f64,
    peak_working_set_mb: f64,
}

/// 当前工作集与峰值工作集（MB）。
fn process_mem() -> MemInfo {
    unsafe {
        let mut counters = PROCESS_MEMORY_COUNTERS::default();
        GetProcessMemoryInfo(
            GetCurrentProcess(),
            &mut counters,
            std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
        )
        .expect("GetProcessMemoryInfo");
        const MB: f64 = 1024.0 * 1024.0;
        MemInfo {
            working_set_mb: counters.WorkingSetSize as f64 / MB,
            peak_working_set_mb: counters.PeakWorkingSetSize as f64 / MB,
        }
    }
}

/// 错误文本脱敏：把 URL 的查询串截掉，避免把 sign/biz_sign/token 等写入日志。
fn redact_error(msg: &str) -> String {
    let mut out = String::with_capacity(msg.len());
    for (i, tok) in msg.split_whitespace().enumerate() {
        if i > 0 {
            out.push(' ');
        }
        let lower = tok.to_ascii_lowercase();
        let is_url = lower.starts_with("http://") || lower.starts_with("https://");
        if is_url && tok.contains('?') {
            out.push_str(tok.split('?').next().unwrap_or(tok));
            out.push_str("?<redacted>");
        } else {
            out.push_str(tok);
        }
    }
    out
}

struct Logger {
    file: Option<File>,
}

impl Logger {
    fn open(path: Option<&Path>) -> Result<Self, String> {
        let file = match path {
            Some(p) => {
                if let Some(parent) = p.parent() {
                    if !parent.as_os_str().is_empty() {
                        let _ = std::fs::create_dir_all(parent);
                    }
                }
                Some(
                    OpenOptions::new()
                        .create(true)
                        .write(true)
                        .truncate(true)
                        .open(p)
                        .map_err(|e| format!("open log {}: {e}", p.display()))?,
                )
            }
            None => None,
        };
        Ok(Self { file })
    }

    fn line(&mut self, s: &str) {
        println!("{s}");
        if let Some(f) = self.file.as_mut() {
            let _ = writeln!(f, "{s}");
            let _ = f.flush();
        }
    }
}

#[derive(Clone, Copy)]
struct Sample {
    cpu_total_pct: f64,
    working_set_mb: f64,
}

struct Options {
    config_dir: Option<PathBuf>,
    minutes: f64,
    switch_secs: f64,
    log: Option<PathBuf>,
}

impl fmt::Display for Options {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "minutes={} switch_secs={}",
            self.minutes, self.switch_secs
        )
    }
}

fn parse_args() -> Result<Options, String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut opts = Options {
        config_dir: None,
        minutes: DEFAULT_MINUTES,
        switch_secs: DEFAULT_SWITCH_SECS,
        log: None,
    };
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--config-dir" => {
                i += 1;
                let v = args.get(i).ok_or("--config-dir requires a value")?;
                opts.config_dir = Some(PathBuf::from(v));
            }
            "--minutes" => {
                i += 1;
                let v = args.get(i).ok_or("--minutes requires a value")?;
                opts.minutes = v
                    .parse::<f64>()
                    .ok()
                    .filter(|m| m.is_finite() && *m > 0.0)
                    .ok_or_else(|| format!("invalid --minutes: {v}"))?;
            }
            "--switch-secs" => {
                i += 1;
                let v = args.get(i).ok_or("--switch-secs requires a value")?;
                opts.switch_secs = v
                    .parse::<f64>()
                    .ok()
                    .filter(|s| s.is_finite() && *s >= 0.0)
                    .ok_or_else(|| format!("invalid --switch-secs: {v}"))?;
            }
            "--log" => {
                i += 1;
                let v = args.get(i).ok_or("--log requires a value")?;
                opts.log = Some(PathBuf::from(v));
            }
            "-h" | "--help" => {
                return Err(
                    "usage: m1_soak --config-dir <dir> [--minutes N=30] [--switch-secs 12] [--log <path>]"
                        .to_string(),
                );
            }
            other => return Err(format!("unknown argument: {other}")),
        }
        i += 1;
    }
    Ok(opts)
}

fn mean(v: &[f64]) -> f64 {
    if v.is_empty() {
        0.0
    } else {
        v.iter().sum::<f64>() / v.len() as f64
    }
}

fn run() -> Result<bool, String> {
    let opts = parse_args()?;
    let dir = data_dir(opts.config_dir.clone());
    let target = Duration::from_secs_f64(opts.minutes * 60.0);
    let switch_every = Duration::from_secs_f64(opts.switch_secs);
    let mut logger = Logger::open(opts.log.as_deref())?;
    logger.line(&format!("soak start: {opts} config_dir={}", dir.display()));

    let handle = match CoreHandle::spawn(dir) {
        Ok(h) => h,
        Err(e) => {
            logger.line(&format!("soak fatal: spawn failed: {}", redact_error(&e)));
            return Ok(false);
        }
    };

    let start = Instant::now();
    let logical = std::thread::available_parallelism()
        .map(|n| n.get() as u32)
        .unwrap_or(1);
    let mut cpu_mark = process_cpu_time();
    let mut mark_at = Duration::ZERO;

    let mut frames: u64 = 0;
    let mut switches: u64 = 0;
    let mut progress_events: u64 = 0;
    let mut last_position_ms: i64 = 0;
    let mut last_duration_ms: i64 = 0;
    let mut errors: Vec<String> = Vec::new();
    let mut samples: Vec<Sample> = Vec::new();
    let mut peak_ws_mb = process_mem().peak_working_set_mb;
    let mut disconnected = false;
    let mut next_sample_at = SAMPLE_INTERVAL;
    let mut next_switch_at = switch_every;

    while start.elapsed() < target {
        match handle.recv_timeout(Duration::from_millis(200)) {
            Ok(ev) => match ev {
                CoreEvent::Frame(_) => frames += 1,
                CoreEvent::VideoStarted {
                    width,
                    height,
                    duration_ms,
                    has_audio,
                    hardware,
                    quality,
                    resumed_from_ms,
                    ..
                } => {
                    switches += 1;
                    if switches <= 10 || switches % 20 == 0 {
                        logger.line(&format!(
                            "soak: video_started n={switches} t={:.1}s size={width}x{height} duration_ms={duration_ms} has_audio={has_audio} hardware={hardware} quality={quality} resumed_from_ms={resumed_from_ms}",
                            start.elapsed().as_secs_f64()
                        ));
                    }
                }
                CoreEvent::Progress {
                    position_ms,
                    duration_ms,
                } => {
                    progress_events += 1;
                    last_position_ms = position_ms;
                    last_duration_ms = duration_ms;
                }
                CoreEvent::Error(msg) => {
                    let safe = redact_error(&msg);
                    logger.line(&format!(
                        "soak: error t={:.1}s msg={safe}",
                        start.elapsed().as_secs_f64()
                    ));
                    errors.push(safe);
                }
                CoreEvent::Settings(_)
                | CoreEvent::History(_)
                | CoreEvent::Accounts { .. }
                | CoreEvent::LoginState { .. }
                | CoreEvent::VerifyRequired { .. }
                | CoreEvent::VerifyState { .. }
                | CoreEvent::ReadData { .. }
                | CoreEvent::Interaction(_)
                | CoreEvent::Comments { .. }
                | CoreEvent::Replies { .. }
                | CoreEvent::Emojis { .. }
                | CoreEvent::CommentLikeUpdated { .. }
                | CoreEvent::CommentPublishState { .. }
                | CoreEvent::CommentPublished { .. }
                | CoreEvent::Image { .. }
                | CoreEvent::Danmaku { .. }
                | CoreEvent::PlaybackState { .. } => {}
            },
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                disconnected = true;
                logger.line(&format!(
                    "soak fatal: core event channel disconnected at t={:.1}s",
                    start.elapsed().as_secs_f64()
                ));
                break;
            }
        }

        let now = start.elapsed();
        if !switch_every.is_zero() && now >= next_switch_at && now < target {
            handle.send(UiCommand::Next);
            next_switch_at += switch_every;
        }
        if now >= next_sample_at && now < target {
            let mem = process_mem();
            peak_ws_mb = peak_ws_mb.max(mem.peak_working_set_mb);
            let cpu_now = process_cpu_time();
            let total_pct =
                cpu_total_percent(cpu_now.saturating_sub(cpu_mark), now - mark_at, logical);
            logger.line(&format!(
                "soak: t={:.1}s frames={frames} switches={switches} cpu_total_pct={total_pct:.2} working_set_mb={:.1} errors={}",
                now.as_secs_f64(),
                mem.working_set_mb,
                errors.len()
            ));
            samples.push(Sample {
                cpu_total_pct: total_pct,
                working_set_mb: mem.working_set_mb,
            });
            cpu_mark = cpu_now;
            mark_at = now;
            next_sample_at += SAMPLE_INTERVAL;
        }
    }

    let elapsed = start.elapsed();

    // 结束时通知 core 退出并短暂消费剩余事件，等待进度落盘与播放器释放。
    if !disconnected {
        handle.send(UiCommand::Shutdown);
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            match handle.recv_timeout(Duration::from_millis(100)) {
                Ok(CoreEvent::Frame(_)) => frames += 1,
                Ok(CoreEvent::Error(msg)) => {
                    let safe = redact_error(&msg);
                    logger.line(&format!("soak: error during shutdown: msg={safe}"));
                    errors.push(safe);
                }
                Ok(_) => {}
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
    }

    let end_mem = process_mem();
    peak_ws_mb = peak_ws_mb.max(end_mem.peak_working_set_mb);
    let cpu_end = process_cpu_time();
    let tail_wall = elapsed.saturating_sub(mark_at);
    if tail_wall > Duration::ZERO {
        let total_pct = cpu_total_percent(cpu_end.saturating_sub(cpu_mark), tail_wall, logical);
        samples.push(Sample {
            cpu_total_pct: total_pct,
            working_set_mb: end_mem.working_set_mb,
        });
    }

    let cpu_avg = if samples.is_empty() {
        cpu_total_percent(cpu_end, elapsed.max(Duration::from_nanos(1)), logical)
    } else {
        mean(&samples.iter().map(|s| s.cpu_total_pct).collect::<Vec<_>>())
    };
    let ws: Vec<f64> = samples.iter().map(|s| s.working_set_mb).collect();
    let (first_segment_mb, last_segment_mb) = if ws.is_empty() {
        (end_mem.working_set_mb, end_mem.working_set_mb)
    } else {
        let n = ws.len().min(3);
        (mean(&ws[..n]), mean(&ws[ws.len() - n..]))
    };
    let drift_ok = last_segment_mb <= first_segment_mb + DRIFT_LIMIT_MB;
    let elapsed_ok = elapsed.as_secs_f64() >= target.as_secs_f64() * 0.98;
    let errors_ok = errors.is_empty();
    let pass = !disconnected && elapsed_ok && errors_ok && drift_ok;

    logger.line(&format!(
        "soak drift: samples={} first_segment_mb={first_segment_mb:.1} last_segment_mb={last_segment_mb:.1} delta_mb={:.1} limit_mb={DRIFT_LIMIT_MB:.1}",
        samples.len(),
        last_segment_mb - first_segment_mb
    ));
    logger.line(&format!(
        "soak stats: progress_events={progress_events} last_position_ms={last_position_ms} last_duration_ms={last_duration_ms} logical_cpus={logical} disconnected={disconnected} elapsed_ok={elapsed_ok} errors_ok={errors_ok} drift_ok={drift_ok}"
    ));
    logger.line(&format!(
        "soak summary: elapsed_s={:.1} frames={frames} switches={switches} errors={} cpu_total_pct_avg={cpu_avg:.2} working_set_mb_peak={peak_ws_mb:.1} working_set_mb_end={:.1} result={}",
        elapsed.as_secs_f64(),
        errors.len(),
        end_mem.working_set_mb,
        if pass { "PASS" } else { "FAIL" }
    ));
    Ok(pass)
}

fn main() {
    match run() {
        Ok(true) => {}
        Ok(false) => std::process::exit(1),
        Err(e) => {
            eprintln!("soak fatal: {}", redact_error(&e));
            std::process::exit(2);
        }
    }
}
