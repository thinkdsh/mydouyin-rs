//! Spike：Media Foundation 硬解 + egui/wgpu 上屏验证工具。
//!
//! 用法：
//!   cargo run -p mydouyin-media --example mf_egui_spike -- <video.mp4> --decode-only [N]
//!   cargo run -p mydouyin-media --example mf_egui_spike -- --douyin-url <cdn url> --decode-only [N]
//!   cargo run -p mydouyin-media --example mf_egui_spike -- <video.mp4> --shot out.png
//!   cargo run -p mydouyin-media --example mf_egui_spike -- --douyin-url <cdn url> [--no-audio]

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui;
use mydouyin_media::audio::PcmAudioDecoder;
use mydouyin_media::mf::{MfDecoder, VideoFrame, VideoInfo};
use mydouyin_media::proxy::MediaProxy;

const DOUYIN_REFERER: &str = "https://www.douyin.com/";

enum Msg {
    Info(VideoInfo),
    Frame(VideoFrame),
    Eos,
    Err(String),
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mut video: Option<PathBuf> = None;
    let mut douyin_url: Option<String> = None;
    let mut decode_only = false;
    let mut no_audio = false;
    let mut max_frames: Option<u32> = None;
    let mut shot: Option<PathBuf> = None;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--shot" => {
                i += 1;
                shot = args.get(i).map(PathBuf::from);
            }
            "--decode-only" => {
                decode_only = true;
                if let Some(n) = args.get(i + 1).and_then(|s| s.parse::<u32>().ok()) {
                    max_frames = Some(n);
                    i += 1;
                }
            }
            "--douyin-url" => {
                i += 1;
                match args.get(i) {
                    Some(url) => douyin_url = Some(url.clone()),
                    None => {
                        eprintln!("--douyin-url requires a URL");
                        std::process::exit(2);
                    }
                }
            }
            "--no-audio" => {
                no_audio = true;
            }
            other if video.is_none() && !other.starts_with("--") => {
                video = Some(PathBuf::from(other));
            }
            _ => {}
        }
        i += 1;
    }
    if video.is_none() && douyin_url.is_none() {
        eprintln!(
            "usage: mf_egui_spike [<video>] [--douyin-url <url>] [--decode-only [N]] [--shot out.png] [--no-audio]"
        );
        std::process::exit(2);
    }

    if decode_only {
        if let Err(e) = run_decode_only(video, douyin_url, no_audio, max_frames) {
            eprintln!("FAILED: {e}");
            std::process::exit(1);
        }
        return;
    }

    if let Err(e) = run_gui(video, douyin_url, no_audio, shot) {
        eprintln!("GUI FAILED: {e}");
        std::process::exit(1);
    }
}

/// 解析播放源：`--douyin-url` 时启动本地回环代理，返回 (待保活的代理, 解码地址)。
fn resolve_location(
    video: Option<PathBuf>,
    douyin_url: Option<String>,
) -> Result<(Option<MediaProxy>, String), Box<dyn std::error::Error>> {
    if let Some(upstream) = douyin_url {
        let proxy = MediaProxy::start().map_err(|e| e.to_string())?;
        let local = proxy.local_url(vec![upstream], DOUYIN_REFERER);
        Ok((Some(proxy), local))
    } else {
        let video = video.ok_or("missing video path")?;
        Ok((None, video.to_string_lossy().into_owned()))
    }
}

fn run_decode_only(
    video: Option<PathBuf>,
    douyin_url: Option<String>,
    no_audio: bool,
    max_frames: Option<u32>,
) -> Result<(), Box<dyn std::error::Error>> {
    let (_proxy, location) = resolve_location(video, douyin_url)?;
    let mut dec = MfDecoder::open_url(&location)?;
    {
        let info = dec.info();
        println!(
            "decoder: {}x{} subtype={} adapter=\"{}\"",
            info.width, info.height, info.output_subtype, info.adapter_name
        );
    }

    let mut audio_stop: Option<Arc<AtomicBool>> = None;
    if no_audio {
        println!("audio: disabled (--no-audio)");
    } else {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = stop.clone();
        let audio_url = location.clone();
        std::thread::spawn(move || mydouyin_media::audio::run_audio_loop(audio_url, stop_bg));
        audio_stop = Some(stop);
        println!("audio thread started");
    }

    let mut frames = 0u32;
    let mut dxgi_frames = 0u32;
    let mut first_pts = None;
    let mut last_pts = 0i64;
    let t0 = Instant::now();
    let mut sample_stats: Option<(f32, f32)> = None;
    while max_frames.map_or(true, |n| frames < n) {
        match dec.read_frame()? {
            Some(f) => {
                if first_pts.is_none() {
                    first_pts = Some(f.pts_ms);
                }
                last_pts = f.pts_ms;
                if f.from_dxgi_surface {
                    dxgi_frames += 1;
                }
                if frames == 0 {
                    sample_stats = Some(frame_stats(&f));
                }
                frames += 1;
            }
            None => break,
        }
    }
    let elapsed = t0.elapsed();
    let info = dec.info();
    println!(
        "decoded {frames} frames ({dxgi_frames} from DXGI surfaces) in {:.1}ms; pts {}..{} ms; hardware_surface={}",
        elapsed.as_secs_f64() * 1000.0,
        first_pts.unwrap_or(-1),
        last_pts,
        dxgi_frames > 0
    );
    if let Some((mean, non_black)) = sample_stats {
        println!("frame0 stats: mean_luma={mean:.1} non_black_frac={non_black:.3}");
    }
    if info.hardware && dxgi_frames == 0 {
        return Err("DXGI device manager active but samples were not DXGI surfaces".into());
    }

    if !no_audio {
        // 统计音频 PCM 包（音频线程同时负责 WASAPI 输出）。
        match PcmAudioDecoder::open(&location) {
            Ok(mut adec) => {
                let mut packets = 0usize;
                let mut bytes = 0usize;
                loop {
                    match adec.read_pcm() {
                        Ok(Some(pcm)) => {
                            packets += 1;
                            bytes += pcm.len();
                        }
                        Ok(None) => break,
                        Err(e) => {
                            eprintln!("audio: pcm read stopped: {e}");
                            break;
                        }
                    }
                }
                println!("audio: pcm bytes={bytes} packets={packets}");
            }
            Err(e) => println!("audio: pcm decoder unavailable: {e}"),
        }
        if let Some(stop) = audio_stop {
            stop.store(true, Ordering::Relaxed);
        }
    }
    Ok(())
}

fn frame_stats(f: &VideoFrame) -> (f32, f32) {
    let mut sum = 0.0f32;
    let mut non_black = 0usize;
    let total = f.width as usize * f.height as usize;
    let step = (total / 20000).max(1);
    let mut n = 0usize;
    let mut idx = 0usize;
    while idx < total {
        let r = f.rgba[idx * 4] as f32;
        let g = f.rgba[idx * 4 + 1] as f32;
        let b = f.rgba[idx * 4 + 2] as f32;
        let luma = 0.299 * r + 0.587 * g + 0.114 * b;
        sum += luma;
        if luma > 16.0 {
            non_black += 1;
        }
        n += 1;
        idx += step;
    }
    (sum / n as f32, non_black as f32 / n as f32)
}

fn spawn_decoder(location: String) -> (Receiver<Msg>, SyncSender<Msg>) {
    let (tx, rx) = mpsc::sync_channel::<Msg>(8);
    let txc = tx.clone();
    std::thread::spawn(move || {
        let mut dec = match MfDecoder::open_url(&location) {
            Ok(d) => d,
            Err(e) => {
                let _ = tx.send(Msg::Err(format!("open failed: {e}")));
                return;
            }
        };
        let info = VideoInfo {
            width: dec.info().width,
            height: dec.info().height,
            output_subtype: dec.info().output_subtype.clone(),
            adapter_name: dec.info().adapter_name.clone(),
            hardware: dec.info().hardware,
        };
        let _ = tx.send(Msg::Info(info));
        let start = Instant::now();
        loop {
            match dec.read_frame() {
                Ok(Some(f)) => {
                    if f.pts_ms > 0 {
                        let target = Duration::from_millis(f.pts_ms as u64);
                        if let Some(rem) = target.checked_sub(start.elapsed()) {
                            std::thread::sleep(rem);
                        }
                    }
                    let _ = tx.try_send(Msg::Frame(f));
                }
                Ok(None) => {
                    let _ = tx.send(Msg::Eos);
                    return;
                }
                Err(e) => {
                    let _ = tx.send(Msg::Err(format!("decode failed: {e}")));
                    return;
                }
            }
        }
    });
    (rx, txc)
}

fn run_gui(
    video: Option<PathBuf>,
    douyin_url: Option<String>,
    no_audio: bool,
    shot: Option<PathBuf>,
) -> Result<(), Box<dyn std::error::Error>> {
    let (proxy, location) = resolve_location(video, douyin_url)?;
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([960.0, 540.0])
            .with_title("mydouyin-rs MF spike"),
        renderer: eframe::Renderer::Wgpu,
        ..Default::default()
    };
    eframe::run_native(
        "mydouyin-rs MF spike",
        options,
        Box::new(move |_cc| Ok(Box::new(SpikeApp::new(location, no_audio, shot, proxy)))),
    )?;
    Ok(())
}

struct SpikeApp {
    rx: Receiver<Msg>,
    tx: SyncSender<Msg>,
    tex: Option<egui::TextureHandle>,
    info_line: String,
    status: String,
    frames_seen: u64,
    frames_shown: u64,
    started: Instant,
    shot: Option<PathBuf>,
    shot_requested: bool,
    shot_done: Arc<AtomicBool>,
    first_frame_at: Option<Instant>,
    audio_stop: Arc<AtomicBool>,
    /// 代理需存活至窗口关闭；窗口关闭时随 app drop 释放。
    _proxy: Option<MediaProxy>,
}

impl SpikeApp {
    fn new(
        location: String,
        no_audio: bool,
        shot: Option<PathBuf>,
        proxy: Option<MediaProxy>,
    ) -> Self {
        let (rx, tx) = spawn_decoder(location.clone());
        let audio_stop = Arc::new(AtomicBool::new(false));
        if no_audio {
            println!("audio: disabled (--no-audio)");
        } else {
            let stop_bg = audio_stop.clone();
            let audio_url = location;
            std::thread::spawn(move || mydouyin_media::audio::run_audio_loop(audio_url, stop_bg));
            println!("audio thread started");
        }
        Self {
            rx,
            tx,
            tex: None,
            info_line: String::new(),
            status: "opening decoder...".into(),
            frames_seen: 0,
            frames_shown: 0,
            started: Instant::now(),
            shot,
            shot_requested: false,
            shot_done: Arc::new(AtomicBool::new(false)),
            first_frame_at: None,
            audio_stop,
            _proxy: proxy,
        }
    }
}

impl Drop for SpikeApp {
    fn drop(&mut self) {
        self.audio_stop.store(true, Ordering::Relaxed);
    }
}

impl eframe::App for SpikeApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();

        let mut latest: Option<VideoFrame> = None;
        loop {
            match self.rx.try_recv() {
                Ok(Msg::Info(info)) => {
                    self.info_line = format!(
                        "{}x{} {} | {}",
                        info.width, info.height, info.output_subtype, info.adapter_name
                    );
                }
                Ok(Msg::Frame(f)) => {
                    self.frames_seen += 1;
                    latest = Some(f);
                }
                Ok(Msg::Eos) => {
                    self.status = format!("EOS after {} frames", self.frames_seen);
                }
                Ok(Msg::Err(e)) => {
                    self.status = e;
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => break,
            }
        }

        if let Some(f) = latest {
            let image = egui::ColorImage::from_rgba_unmultiplied(
                [f.width as usize, f.height as usize],
                &f.rgba,
            );
            match &mut self.tex {
                Some(tex) => tex.set(image, egui::TextureOptions::LINEAR),
                None => {
                    self.tex = Some(ctx.load_texture("frame", image, egui::TextureOptions::LINEAR));
                }
            }
            self.frames_shown += 1;
            if self.first_frame_at.is_none() {
                self.first_frame_at = Some(Instant::now());
            }
            if self.status.starts_with("opening") {
                self.status = "playing".into();
            }
        }

        egui::CentralPanel::default().show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(format!(
                    "frames: shown {} / decoded {} | {}",
                    self.frames_shown, self.frames_seen, self.info_line
                ));
            });
            ui.label(&self.status);
            if let Some(tex) = &self.tex {
                let avail = ui.available_size();
                let size = egui::vec2(avail.x, (avail.y - 4.0).max(1.0));
                ui.add(egui::Image::from_texture((tex.id(), size)).fit_to_exact_size(size));
            } else {
                ui.centered_and_justified(|ui| ui.label("waiting for first frame..."));
            }
        });

        if let Some(path) = self.shot.clone() {
            if !self.shot_requested {
                let ready = self.frames_shown >= 10
                    || self
                        .first_frame_at
                        .map_or(false, |t| t.elapsed() > Duration::from_millis(2500));
                if ready {
                    self.shot_requested = true;
                    let done = self.shot_done.clone();
                    let frames_shown = self.frames_shown;
                    ctx.request_screenshot(move |img| {
                        match save_png(&path, &img) {
                            Ok(()) => {
                                let size = img.resolution();
                                let stats = image_stats(&img);
                                println!(
                                    "screenshot saved: {} ({}x{}, mean_luma={:.1}, non_black_frac={:.3}, frames_shown={})",
                                    path.display(),
                                    size[0],
                                    size[1],
                                    stats.0,
                                    stats.1,
                                    frames_shown
                                );
                            }
                            Err(e) => {
                                eprintln!("screenshot save failed: {e}");
                            }
                        }
                        done.store(true, Ordering::SeqCst);
                    });
                }
            }
            if self.shot_done.load(Ordering::SeqCst) {
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
        }

        ctx.request_repaint_after(Duration::from_millis(16));
        let _ = &self.tx;
        let _ = self.started;
    }
}

fn image_stats(img: &egui::ColorImage) -> (f32, f32) {
    let pixels = img.pixels();
    let total = pixels.len();
    let mut sum = 0.0f32;
    let mut non_black = 0usize;
    for p in pixels {
        let luma = 0.299 * p.r() as f32 + 0.587 * p.g() as f32 + 0.114 * p.b() as f32;
        sum += luma;
        if luma > 16.0 {
            non_black += 1;
        }
    }
    (
        sum / total.max(1) as f32,
        non_black as f32 / total.max(1) as f32,
    )
}

fn save_png(path: &PathBuf, img: &egui::ColorImage) -> Result<(), Box<dyn std::error::Error>> {
    let file = std::fs::File::create(path)?;
    let w = std::io::BufWriter::new(file);
    let size = img.resolution();
    let mut enc = png::Encoder::new(w, size[0] as u32, size[1] as u32);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    let mut writer = enc.write_header()?;
    let mut raw = Vec::with_capacity(img.pixels().len() * 4);
    for p in img.pixels() {
        raw.extend_from_slice(&p.to_array());
    }
    writer.write_image_data(&raw)?;
    Ok(())
}
