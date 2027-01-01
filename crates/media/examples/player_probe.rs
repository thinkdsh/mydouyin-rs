//! 脚本化播放器自检（真实 Douyin 播放地址）。
//!
//! 用法：
//!   player_probe --douyin-url <PLAY_URL>
//!
//! 流程：Ready → 收集 ≥5 帧 → Pause/Play → Seek(3000) 等 Progress≥3000 →
//! SetRate(2.0)+SetMuted(true) 再收 ≥5 帧 → drop(Player)（Stop + join）→ PASS（总耗时 <15s）。
//! 注意：不打印 URL（含签名查询参数）。

use std::time::{Duration, Instant};

use mydouyin_media::player::{Player, PlayerCommand, PlayerEvent, PlayerOptions};
use mydouyin_media::proxy::MediaProxy;

const REFERER: &str = "https://www.douyin.com/";

fn fail(msg: &str) -> ! {
    eprintln!("probe FAIL: {msg}");
    std::process::exit(1);
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mut douyin_url: Option<String> = None;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--douyin-url" => {
                i += 1;
                douyin_url = args.get(i).cloned();
            }
            other => fail(&format!("unknown argument: {other}")),
        }
        i += 1;
    }
    let Some(url) = douyin_url.filter(|u| !u.is_empty()) else {
        eprintln!("usage: player_probe --douyin-url <PLAY_URL>");
        std::process::exit(2);
    };

    let started = Instant::now();
    let proxy = MediaProxy::start().unwrap_or_else(|e| fail(&format!("proxy start: {e}")));
    let opts = PlayerOptions {
        upstreams: vec![url],
        referer: REFERER.to_string(),
        start_ms: 0,
        rate: 1.0,
        volume: 1.0,
        muted: false,
        autoplay: true,
        loop_one: false,
    };
    let player =
        Player::start(&proxy, opts).unwrap_or_else(|e| fail(&format!("player start: {e}")));

    // 1) 等待 Ready。
    let ready_deadline = Instant::now() + Duration::from_secs(8);
    let meta = loop {
        if Instant::now() > ready_deadline {
            fail("timeout waiting Ready");
        }
        match player.recv_timeout(Duration::from_millis(200)) {
            Ok(PlayerEvent::Ready(meta)) => break meta,
            Ok(PlayerEvent::Error(e)) => fail(&format!("error before Ready: {e}")),
            Ok(_) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => fail("player disconnected"),
        }
    };
    println!(
        "probe ready: {}x{} duration={} has_audio={}",
        meta.width, meta.height, meta.duration_ms, meta.has_audio
    );

    // 2) 收集至少 5 帧。
    collect_frames(&player, 5, Duration::from_secs(6), "initial");
    println!("probe frames>=5");

    // 3) Pause → 观察（暂停期间不应再出帧）→ Play。
    player.send(PlayerCommand::Pause);
    let pause_until = Instant::now() + Duration::from_millis(200);
    let mut frames_while_paused = 0usize;
    while Instant::now() < pause_until {
        if let Ok(ev) = player.recv_timeout(Duration::from_millis(20)) {
            match ev {
                PlayerEvent::Frame(_) => frames_while_paused += 1,
                PlayerEvent::Error(e) => fail(&format!("error while paused: {e}")),
                _ => {}
            }
        }
    }
    player.send(PlayerCommand::Play);
    if frames_while_paused > 1 {
        fail(&format!(
            "pause did not stop video: {frames_while_paused} frames while paused"
        ));
    }

    // 4) Seek(3000) 并等待 Progress.position_ms >= 3000。
    player.send(PlayerCommand::Seek(3000));
    let seek_deadline = Instant::now() + Duration::from_secs(5);
    let mut seek_pos: Option<i64> = None;
    while Instant::now() < seek_deadline {
        match player.recv_timeout(Duration::from_millis(200)) {
            Ok(PlayerEvent::Progress { position_ms, .. }) if position_ms >= 3000 => {
                seek_pos = Some(position_ms);
                break;
            }
            Ok(PlayerEvent::Error(e)) => fail(&format!("error during seek: {e}")),
            Ok(_) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => fail("player disconnected"),
        }
    }
    let Some(pos) = seek_pos else {
        fail("timeout waiting Progress.position_ms >= 3000 after Seek(3000)");
    };
    println!("probe seek ok: position={pos}");

    // 5) 2 倍速 + 静音，再收集 5 帧。
    player.send(PlayerCommand::SetRate(2.0));
    player.send(PlayerCommand::SetMuted(true));
    collect_frames(&player, 5, Duration::from_secs(6), "rate/mute");
    println!("probe rate/mute ok");

    // 6) drop（内部 Stop + 有界 join 会话/音频线程），总耗时 < 15s。
    let drop_start = Instant::now();
    drop(player);
    let drop_ms = drop_start.elapsed().as_millis();
    let total = started.elapsed();
    eprintln!("probe drop_ms={drop_ms} total_ms={}", total.as_millis());
    if total >= Duration::from_secs(15) {
        fail(&format!("total elapsed {total:?} >= 15s"));
    }
    println!("probe PASS");
}

fn collect_frames(player: &Player, need: usize, timeout: Duration, stage: &str) {
    let deadline = Instant::now() + timeout;
    let mut got = 0usize;
    while got < need {
        if Instant::now() > deadline {
            fail(&format!(
                "timeout collecting frames ({stage}): got {got}/{need}"
            ));
        }
        match player.recv_timeout(Duration::from_millis(200)) {
            Ok(PlayerEvent::Frame(_)) => got += 1,
            Ok(PlayerEvent::Error(e)) => fail(&format!("player error ({stage}): {e}")),
            Ok(PlayerEvent::Ended) => fail(&format!("unexpected Ended ({stage})")),
            Ok(_) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                fail(&format!("player disconnected ({stage})"))
            }
        }
    }
}
