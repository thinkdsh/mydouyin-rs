//! 播放器会话：命令驱动 + 独立解码/音频线程 + 干净退出。
//!
//! 视频与会话命令在会话线程中处理（读帧 → 按 `frame_due` 节拍上屏 → 发 `PlayerEvent`）；
//! 音频在独立线程中处理（解码 → 重采样 → 增益 → WASAPI 输出），通过共享原子量接收
//! 倍速/增益/暂停/停止，通过命令通道接收 seek。`Player::drop` 发送 `Stop` 并做**有界**等待后
//! join，保证正常退出不泄漏线程与 WASAPI 客户端、且 Drop 不会无限挂起。

use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::audio::{self, AudioOut, PcmAudioDecoder};
use crate::mf::{MediaError, MfDecoder, VideoFrame};
use crate::proxy::MediaProxy;

/// 进度事件发送间隔（约 250ms）。
const PROGRESS_INTERVAL: Duration = Duration::from_millis(250);
/// 帧节拍等待的最大单次切片（保证停止/命令响应及时）。
const PACE_SLICE: Duration = Duration::from_millis(5);
/// 暂停或 Ended 状态下的命令轮询间隔。
const PAUSE_POLL: Duration = Duration::from_millis(10);
const EOS_POLL: Duration = Duration::from_millis(50);
/// 启动时等待音频探测（`PcmAudioDecoder::open` + `AudioOut::start`）的上限。
const AUDIO_PROBE_TIMEOUT: Duration = Duration::from_secs(4);
/// 退出时等待音频线程自行结束的上限（超时后不无限 join）。
const AUDIO_JOIN_TIMEOUT: Duration = Duration::from_secs(1);
/// `Player::drop` 等待会话线程结束的上限。
const SESSION_JOIN_TIMEOUT: Duration = Duration::from_millis(2500);
/// 音频每次写给 WASAPI 的块大小（约 10.7ms @48kHz/2ch/16bit），块间响应暂停/seek/停止。
const AUDIO_CHUNK_BYTES: usize = 2048;
const AUDIO_CHANNELS: usize = 2;

#[derive(Debug, Clone)]
pub struct PlayerOptions {
    pub upstreams: Vec<String>,
    pub referer: String,
    pub start_ms: i64,
    pub rate: f32,
    pub volume: f32,
    pub muted: bool,
    pub autoplay: bool,
    pub loop_one: bool,
}

#[derive(Debug, Clone, Copy)]
pub enum PlayerCommand {
    Play,
    Pause,
    Seek(i64),
    SetRate(f32),
    SetVolume(f32),
    SetMuted(bool),
    Stop,
}

#[derive(Debug, Clone)]
pub struct PlayerMeta {
    pub width: u32,
    pub height: u32,
    pub duration_ms: i64,
    pub has_audio: bool,
    pub hardware: bool,
    pub adapter: String,
}

pub enum PlayerEvent {
    Ready(PlayerMeta),
    Frame(VideoFrame),
    Progress { position_ms: i64, duration_ms: i64 },
    Ended,
    Error(String),
}

impl fmt::Debug for PlayerEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PlayerEvent::Ready(meta) => write!(f, "Ready({meta:?})"),
            // 不打印 RGBA 像素数据，避免 {:?} 输出数 MB。
            PlayerEvent::Frame(frame) => write!(
                f,
                "Frame({}x{} pts_ms={})",
                frame.width, frame.height, frame.pts_ms
            ),
            PlayerEvent::Progress {
                position_ms,
                duration_ms,
            } => write!(
                f,
                "Progress {{ position_ms: {position_ms}, duration_ms: {duration_ms} }}"
            ),
            PlayerEvent::Ended => write!(f, "Ended"),
            PlayerEvent::Error(msg) => write!(f, "Error({msg:?})"),
        }
    }
}

/// 纯函数：按 PTS 与倍速计算相对起点的帧应呈现时刻（偏移为负按 0）。
pub fn frame_due(base_start_ms: i64, pts_ms: i64, rate: f32) -> Duration {
    let delta_ms = (pts_ms - base_start_ms).max(0) as f64 / rate.clamp(0.5, 3.0) as f64;
    Duration::from_millis(delta_ms as u64)
}

/// 纯函数：迟到超过 200ms 的帧不再上屏（倍速/解码跟不上时丢弃，避免越积越多）。
pub fn frame_is_late(due: Duration, elapsed: Duration) -> bool {
    elapsed > due + Duration::from_millis(200)
}

/// 会话与音频线程共享的实时状态（原子量，避免锁）。
#[derive(Debug)]
struct Shared {
    stop: AtomicBool,
    paused: AtomicBool,
    rate_bits: AtomicU32,
    gain_bits: AtomicU32,
}

impl Shared {
    fn new(rate: f32, volume: f32, muted: bool) -> Self {
        let s = Self {
            stop: AtomicBool::new(false),
            paused: AtomicBool::new(false),
            rate_bits: AtomicU32::new(1.0f32.to_bits()),
            gain_bits: AtomicU32::new(1.0f32.to_bits()),
        };
        s.set_rate(rate);
        s.set_volume(volume, muted);
        s
    }

    fn rate(&self) -> f32 {
        f32::from_bits(self.rate_bits.load(Ordering::Relaxed))
    }

    fn gain(&self) -> f32 {
        f32::from_bits(self.gain_bits.load(Ordering::Relaxed))
    }

    fn set_rate(&self, r: f32) {
        let r = if r.is_finite() {
            r.clamp(0.5, 3.0)
        } else {
            1.0
        };
        self.rate_bits.store(r.to_bits(), Ordering::Relaxed);
    }

    fn set_volume(&self, v: f32, muted: bool) {
        let v = sanitize_volume(v);
        let g = if muted { 0.0 } else { v };
        self.gain_bits.store(g.to_bits(), Ordering::Relaxed);
    }
}

fn sanitize_volume(v: f32) -> f32 {
    if v.is_finite() {
        v.clamp(0.0, 1.0)
    } else {
        1.0
    }
}

fn clamp_seek_ms(ms: i64, duration_ms: i64) -> i64 {
    let ms = ms.max(0);
    if duration_ms > 0 {
        ms.min(duration_ms.saturating_sub(1).max(0))
    } else {
        ms
    }
}

/// 会话状态：时钟 = `base_start_ms` 对应媒体时间，`elapsed()` 为当前播放经过的（已扣除暂停）。
struct SessionState {
    paused: bool,
    ended: bool,
    rate: f32,
    volume: f32,
    muted: bool,
    base_start_ms: i64,
    paused_elapsed: Duration,
    resume_at: Instant,
    pending: Option<VideoFrame>,
}

impl SessionState {
    fn elapsed(&self, now: Instant) -> Duration {
        if self.paused {
            self.paused_elapsed
        } else {
            self.paused_elapsed + now.saturating_duration_since(self.resume_at)
        }
    }

    fn position_ms(&self, now: Instant, duration_ms: i64) -> i64 {
        let pos =
            self.base_start_ms as f64 + self.elapsed(now).as_secs_f64() * 1000.0 * self.rate as f64;
        let pos = pos.max(0.0) as i64;
        if duration_ms > 0 {
            pos.min(duration_ms)
        } else {
            pos
        }
    }

    fn pause(&mut self, now: Instant) {
        if !self.paused {
            self.paused_elapsed = self.elapsed(now);
            self.paused = true;
        }
    }

    fn resume(&mut self, now: Instant) {
        if self.paused {
            self.resume_at = now;
            self.paused = false;
        }
    }

    /// 以 `target_ms` 为新的播放起点重置时钟（seek / 循环）。
    fn rebase(&mut self, target_ms: i64, now: Instant) {
        self.base_start_ms = target_ms;
        self.paused_elapsed = Duration::ZERO;
        self.resume_at = now;
        self.pending = None;
        self.ended = false;
    }
}

pub struct Player {
    cmd_tx: Sender<PlayerCommand>,
    evt_rx: Receiver<PlayerEvent>,
    shared: Arc<Shared>,
    join: Option<JoinHandle<()>>,
    done_rx: Option<Receiver<()>>,
}

impl Player {
    pub fn start(proxy: &MediaProxy, opts: PlayerOptions) -> Result<Self, MediaError> {
        let local_url = proxy.local_url(opts.upstreams.clone(), &opts.referer);
        let (cmd_tx, cmd_rx) = mpsc::channel::<PlayerCommand>();
        let (evt_tx, evt_rx) = mpsc::channel::<PlayerEvent>();
        let (done_tx, done_rx) = mpsc::channel::<()>();
        // 解码器在会话线程内打开（COM 接口不跨线程移动），并通过握手通道把打开结果
        // 同步返回给调用方：失败时 `start` 直接返回 Err（便于上层 URL 过期重试）。
        let (open_tx, open_rx) = mpsc::channel::<Result<(), String>>();
        let shared = Arc::new(Shared::new(opts.rate, opts.volume, opts.muted));
        let shared_bg = shared.clone();
        let join = thread::spawn(move || {
            run_session(local_url, opts, cmd_rx, evt_tx, shared_bg, open_tx);
            let _ = done_tx.send(());
        });
        match open_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                cmd_tx,
                evt_rx,
                shared,
                join: Some(join),
                done_rx: Some(done_rx),
            }),
            Ok(Err(msg)) => {
                let _ = join.join();
                Err(MediaError::Msg(msg))
            }
            Err(_) => {
                let _ = join.join();
                Err(MediaError::Msg(
                    "player session ended before decoder opened".into(),
                ))
            }
        }
    }

    pub fn send(&self, cmd: PlayerCommand) {
        let _ = self.cmd_tx.send(cmd);
    }

    pub fn try_recv(&self) -> Option<PlayerEvent> {
        self.evt_rx.try_recv().ok()
    }

    pub fn recv_timeout(&self, timeout: Duration) -> Result<PlayerEvent, RecvTimeoutError> {
        self.evt_rx.recv_timeout(timeout)
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        // 先置共享停止位：即使会话线程卡在解码器 I/O，音频线程也能立即开始退出。
        self.shared.stop.store(true, Ordering::Relaxed);
        let _ = self.cmd_tx.send(PlayerCommand::Stop);
        if let Some(done_rx) = self.done_rx.take() {
            // 有界等待：正常路径会话线程在 ~数十 ms 内完成音频 join 并退出；
            // 阻塞在网络解码 I/O 时不无限等待（stop 已置位，I/O 返回后线程自行退出）。
            if done_rx.recv_timeout(SESSION_JOIN_TIMEOUT).is_ok() {
                if let Some(join) = self.join.take() {
                    let _ = join.join();
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CmdOutcome {
    Continue,
    Stop,
}

fn emit_progress(state: &SessionState, evt_tx: &Sender<PlayerEvent>, duration_ms: i64) {
    let position_ms = state.position_ms(Instant::now(), duration_ms);
    let _ = evt_tx.send(PlayerEvent::Progress {
        position_ms,
        duration_ms,
    });
}

fn seek_to(
    target_ms: i64,
    state: &mut SessionState,
    dec: &MfDecoder,
    audio_cmd_tx: Option<&Sender<AudioCommand>>,
    evt_tx: &Sender<PlayerEvent>,
    duration_ms: i64,
) {
    let target = clamp_seek_ms(target_ms, duration_ms);
    if let Err(e) = dec.seek_ms(target) {
        let _ = evt_tx.send(PlayerEvent::Error(format!("video seek: {e}")));
    }
    if let Some(tx) = audio_cmd_tx {
        let _ = tx.send(AudioCommand::Seek(target));
    }
    state.rebase(target, Instant::now());
    emit_progress(state, evt_tx, duration_ms);
}

#[allow(clippy::too_many_arguments)]
fn apply_command(
    cmd: PlayerCommand,
    state: &mut SessionState,
    dec: &MfDecoder,
    audio_cmd_tx: Option<&Sender<AudioCommand>>,
    shared: &Shared,
    evt_tx: &Sender<PlayerEvent>,
    duration_ms: i64,
) -> CmdOutcome {
    let now = Instant::now();
    match cmd {
        PlayerCommand::Play => {
            // Ended 之后 Play 不自动重播，需要 Seek 或 loop_one。
            if !state.ended {
                state.resume(now);
                shared.paused.store(false, Ordering::Relaxed);
            }
        }
        PlayerCommand::Pause => {
            state.pause(now);
            shared.paused.store(true, Ordering::Relaxed);
            emit_progress(state, evt_tx, duration_ms);
        }
        PlayerCommand::Seek(ms) => {
            seek_to(ms, state, dec, audio_cmd_tx, evt_tx, duration_ms);
        }
        PlayerCommand::SetRate(r) => {
            shared.set_rate(r);
            let new_rate = shared.rate();
            if (new_rate - state.rate).abs() > f32::EPSILON {
                // 以当前播放位置为新基准，避免倍速切换导致时间跳变。
                let cur = state.position_ms(now, duration_ms);
                state.base_start_ms = cur;
                state.paused_elapsed = Duration::ZERO;
                state.resume_at = now;
                state.rate = new_rate;
            }
        }
        PlayerCommand::SetVolume(v) => {
            state.volume = sanitize_volume(v);
            shared.set_volume(state.volume, state.muted);
        }
        PlayerCommand::SetMuted(m) => {
            state.muted = m;
            shared.set_volume(state.volume, state.muted);
        }
        PlayerCommand::Stop => {
            shared.stop.store(true, Ordering::Relaxed);
            return CmdOutcome::Stop;
        }
    }
    CmdOutcome::Continue
}

#[allow(clippy::too_many_arguments)]
fn wait_command(
    cmd_rx: &Receiver<PlayerCommand>,
    timeout: Duration,
    state: &mut SessionState,
    dec: &MfDecoder,
    audio_cmd_tx: &Sender<AudioCommand>,
    shared: &Shared,
    evt_tx: &Sender<PlayerEvent>,
    duration_ms: i64,
) -> CmdOutcome {
    match cmd_rx.recv_timeout(timeout) {
        Ok(cmd) => apply_command(
            cmd,
            state,
            dec,
            Some(audio_cmd_tx),
            shared,
            evt_tx,
            duration_ms,
        ),
        Err(RecvTimeoutError::Timeout) => CmdOutcome::Continue,
        Err(RecvTimeoutError::Disconnected) => CmdOutcome::Stop,
    }
}

fn run_session(
    url: String,
    opts: PlayerOptions,
    cmd_rx: Receiver<PlayerCommand>,
    evt_tx: Sender<PlayerEvent>,
    shared: Arc<Shared>,
    open_tx: Sender<Result<(), String>>,
) {
    // 解码器必须在会话线程内打开（windows 0.101 的 COM 接口不是 Send，不能跨线程移动）；
    // 打开结果通过握手通道同步返回 `Player::start`。
    let mut dec = match MfDecoder::open_url(&url) {
        Ok(dec) => dec,
        Err(e) => {
            let _ = open_tx.send(Err(e.to_string()));
            return;
        }
    };
    let (width, height, hardware, adapter) = {
        let info = dec.info();
        (
            info.width,
            info.height,
            info.hardware,
            info.adapter_name.clone(),
        )
    };
    let mut meta = PlayerMeta {
        width,
        height,
        duration_ms: dec.duration_ms(),
        has_audio: false, // 探测音频后再更新（Ready 之前）
        hardware,
        adapter,
    };
    if open_tx.send(Ok(())).is_err() {
        return;
    }
    drop(open_tx);

    let duration_ms = meta.duration_ms;
    let mut start_ms = if opts.start_ms > 0 {
        clamp_seek_ms(opts.start_ms, duration_ms)
    } else {
        0
    };
    if start_ms > 0 && dec.seek_ms(start_ms).is_err() {
        // 起点 seek 失败时退化为从头播放。
        start_ms = 0;
    }

    // 启动音频线程，并在 Ready 之前同步探测音频（失败则降级静音视频，has_audio=false）。
    let (audio_cmd_tx, audio_cmd_rx) = mpsc::channel::<AudioCommand>();
    let (audio_ready_tx, audio_ready_rx) = mpsc::channel::<Result<(), String>>();
    let (audio_done_tx, audio_done_rx) = mpsc::channel::<()>();
    let evt_tx_audio = evt_tx.clone();
    let shared_audio = shared.clone();
    let audio_handle = thread::spawn(move || {
        run_audio(
            url,
            start_ms,
            audio_cmd_rx,
            shared_audio,
            evt_tx_audio,
            audio_ready_tx,
            audio_done_tx,
        );
    });

    let mut has_audio = false;
    let probe_deadline = Instant::now() + AUDIO_PROBE_TIMEOUT;
    loop {
        if shared.stop.load(Ordering::Relaxed) {
            break;
        }
        let remaining = probe_deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        match audio_ready_rx.recv_timeout(remaining.min(Duration::from_millis(100))) {
            Ok(Ok(())) => {
                has_audio = true;
                break;
            }
            Ok(Err(_)) => break,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    // 探测失败/超时：降级为静音视频继续播放，meta.has_audio=false 即为告警信号。
    // 丢弃接收端使音频线程迟到的 ready 发送失败并自行退出。
    drop(audio_ready_rx);
    meta.has_audio = has_audio;

    if evt_tx.send(PlayerEvent::Ready(meta)).is_err() {
        shutdown_audio(
            &shared,
            Some(audio_cmd_tx),
            Some(audio_handle),
            Some(audio_done_rx),
        );
        return;
    }

    let mut state = SessionState {
        paused: !opts.autoplay,
        ended: false,
        rate: shared.rate(),
        volume: sanitize_volume(opts.volume),
        muted: opts.muted,
        base_start_ms: start_ms,
        paused_elapsed: Duration::ZERO,
        resume_at: Instant::now(),
        pending: None,
    };
    shared.paused.store(state.paused, Ordering::Relaxed);
    let mut last_progress: Option<Instant> = None;

    'outer: loop {
        if shared.stop.load(Ordering::Relaxed) {
            break;
        }
        // 1. 处理所有已排队命令。
        loop {
            match cmd_rx.try_recv() {
                Ok(cmd) => {
                    if apply_command(
                        cmd,
                        &mut state,
                        &dec,
                        Some(&audio_cmd_tx),
                        &shared,
                        &evt_tx,
                        duration_ms,
                    ) == CmdOutcome::Stop
                    {
                        break 'outer;
                    }
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => break 'outer,
            }
        }
        if shared.stop.load(Ordering::Relaxed) {
            break;
        }

        // 2. 进度节拍（~250ms）。
        let now = Instant::now();
        if last_progress.is_none_or(|t| now.saturating_duration_since(t) >= PROGRESS_INTERVAL) {
            emit_progress(&state, &evt_tx, duration_ms);
            last_progress = Some(now);
        }

        // 3. Ended 状态：只等 Seek / Stop。
        if state.ended {
            if wait_command(
                &cmd_rx,
                EOS_POLL,
                &mut state,
                &dec,
                &audio_cmd_tx,
                &shared,
                &evt_tx,
                duration_ms,
            ) == CmdOutcome::Stop
            {
                break 'outer;
            }
            continue;
        }

        // 4. 暂停状态：等命令（不读帧、不上屏）。
        if state.paused {
            if wait_command(
                &cmd_rx,
                PAUSE_POLL,
                &mut state,
                &dec,
                &audio_cmd_tx,
                &shared,
                &evt_tx,
                duration_ms,
            ) == CmdOutcome::Stop
            {
                break 'outer;
            }
            continue;
        }

        // 5. 需要时解码下一帧。
        if state.pending.is_none() {
            match dec.read_frame() {
                Ok(Some(frame)) => state.pending = Some(frame),
                Ok(None) => {
                    if opts.loop_one {
                        seek_to(
                            0,
                            &mut state,
                            &dec,
                            Some(&audio_cmd_tx),
                            &evt_tx,
                            duration_ms,
                        );
                        continue;
                    }
                    state.ended = true;
                    emit_progress(&state, &evt_tx, duration_ms);
                    let _ = evt_tx.send(PlayerEvent::Ended);
                    continue;
                }
                Err(e) => {
                    let _ = evt_tx.send(PlayerEvent::Error(format!("video: {e}")));
                    break;
                }
            }
        }

        // 6. 按 PTS 与倍速节拍呈现在点帧；迟到 >200ms 的帧丢弃。
        if let Some(frame) = state.pending.take() {
            let now = Instant::now();
            let elapsed = state.elapsed(now);
            let due = frame_due(state.base_start_ms, frame.pts_ms, state.rate);
            if elapsed < due {
                state.pending = Some(frame);
                let wait = (due - elapsed).min(PACE_SLICE);
                if wait_command(
                    &cmd_rx,
                    wait,
                    &mut state,
                    &dec,
                    &audio_cmd_tx,
                    &shared,
                    &evt_tx,
                    duration_ms,
                ) == CmdOutcome::Stop
                {
                    break 'outer;
                }
                continue;
            }
            if frame_is_late(due, elapsed) {
                // 丢弃迟到帧并把时间基准前移到该帧 PTS：解码速度不足时不会永久落后，
                // 后续帧仍能按节拍继续呈现。
                state.base_start_ms = frame.pts_ms;
                state.paused_elapsed = Duration::ZERO;
                state.resume_at = now;
            } else if evt_tx.send(PlayerEvent::Frame(frame)).is_err() {
                // 事件接收端已关闭（Player 已被 drop）。
                break;
            }
        }
    }

    shutdown_audio(
        &shared,
        Some(audio_cmd_tx),
        Some(audio_handle),
        Some(audio_done_rx),
    );
}

/// 通知音频线程停止并做有界等待：正常路径 join；若音频线程仍阻塞在解码器 I/O，
/// 超时后不再等待（`stop` 已置位，I/O 返回后其自行退出并停止音频引擎）。
fn shutdown_audio(
    shared: &Shared,
    audio_cmd_tx: Option<Sender<AudioCommand>>,
    audio_handle: Option<JoinHandle<()>>,
    audio_done_rx: Option<Receiver<()>>,
) {
    shared.stop.store(true, Ordering::Relaxed);
    // 断开命令通道：处于暂停/EOS 等待中的音频线程立即收到 Disconnected 退出。
    drop(audio_cmd_tx);
    let done = match audio_done_rx {
        Some(rx) => rx.recv_timeout(AUDIO_JOIN_TIMEOUT).is_ok(),
        None => true,
    };
    if done {
        if let Some(handle) = audio_handle {
            let _ = handle.join();
        }
    }
}

enum AudioCommand {
    Seek(i64),
}

/// 运行期音频错误统一加 `audio:` 前缀；若底层错误文本已带该前缀则不重复添加。
fn audio_error_message(err: &str) -> String {
    if err.starts_with("audio:") {
        err.to_string()
    } else {
        format!("audio: {err}")
    }
}

fn run_audio(
    url: String,
    initial_start_ms: i64,
    cmd_rx: Receiver<AudioCommand>,
    shared: Arc<Shared>,
    evt_tx: Sender<PlayerEvent>,
    ready_tx: Sender<Result<(), String>>,
    done_tx: Sender<()>,
) {
    if let Err(e) = audio_main(&url, initial_start_ms, &cmd_rx, &shared, &ready_tx) {
        // 运行期音频错误：向会话上报（视频继续静音播放），不使进程崩溃。
        let _ = evt_tx.send(PlayerEvent::Error(audio_error_message(&e.to_string())));
    }
    let _ = done_tx.send(());
}

fn audio_main(
    url: &str,
    initial_start_ms: i64,
    cmd_rx: &Receiver<AudioCommand>,
    shared: &Shared,
    ready_tx: &Sender<Result<(), String>>,
) -> Result<(), MediaError> {
    let mut dec = match PcmAudioDecoder::open(url) {
        Ok(d) => d,
        Err(e) => {
            let _ = ready_tx.send(Err(e.to_string()));
            return Ok(());
        }
    };
    if initial_start_ms > 0 {
        if let Err(e) = dec.seek_ms(initial_start_ms) {
            let _ = ready_tx.send(Err(e.to_string()));
            return Ok(());
        }
    }
    let out = match AudioOut::start() {
        Ok(o) => o,
        Err(e) => {
            let _ = ready_tx.send(Err(e.to_string()));
            return Ok(());
        }
    };
    if ready_tx.send(Ok(())).is_err() {
        // 会话已放弃音频（探测超时）→ 直接退出；AudioOut 的 Drop 会停止音频引擎。
        return Ok(());
    }

    let mut out_paused = false;
    let mut at_eos = false;
    'audio: loop {
        if shared.stop.load(Ordering::Relaxed) {
            break;
        }
        // 1. 处理转发命令（seek）。
        while let Ok(cmd) = cmd_rx.try_recv() {
            match cmd {
                AudioCommand::Seek(ms) => {
                    dec.seek_ms(ms)?;
                    out.reset();
                    if out_paused {
                        out.pause();
                    }
                    at_eos = false;
                }
            }
        }
        // 2. 同步暂停状态（会话通过 Shared::paused 置位）。
        let want_paused = shared.paused.load(Ordering::Relaxed);
        if want_paused != out_paused {
            if want_paused {
                out.pause();
            } else {
                out.resume();
            }
            out_paused = want_paused;
        }
        if out_paused {
            // 暂停中：10ms 轮询停止/命令。
            match cmd_rx.recv_timeout(PAUSE_POLL) {
                Ok(AudioCommand::Seek(ms)) => {
                    dec.seek_ms(ms)?;
                    out.reset();
                    out.pause(); // 保持暂停态
                    at_eos = false;
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
            continue;
        }
        if at_eos {
            // EOS：等待 Seek（循环播放/回跳）或停止。
            match cmd_rx.recv_timeout(EOS_POLL) {
                Ok(AudioCommand::Seek(ms)) => {
                    dec.seek_ms(ms)?;
                    out.reset();
                    if shared.paused.load(Ordering::Relaxed) {
                        out.pause();
                        out_paused = true;
                    }
                    at_eos = false;
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
            continue;
        }
        // 3. 读取一包 PCM → 重采样（当前倍速）→ 增益（当前音量/静音）→ 分块写出。
        match dec.read_pcm()? {
            Some(pcm) => {
                let samples: Vec<i16> = pcm
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|c| i16::from_le_bytes(*c))
                    .collect();
                let rate = shared.rate() as f64;
                let resampled = audio::resample_frames(&samples, AUDIO_CHANNELS, rate);
                let bytes = samples_to_bytes(&resampled);
                let out_bytes = audio::apply_gain_i16(&bytes, shared.gain());
                let mut offset = 0usize;
                while offset < out_bytes.len() {
                    if shared.stop.load(Ordering::Relaxed) {
                        break 'audio;
                    }
                    // 块间响应 seek：丢弃本包剩余字节，重新读取新位置。
                    let mut discarded = false;
                    while let Ok(cmd) = cmd_rx.try_recv() {
                        match cmd {
                            AudioCommand::Seek(ms) => {
                                dec.seek_ms(ms)?;
                                out.reset();
                                if out_paused {
                                    out.pause();
                                }
                                at_eos = false;
                                discarded = true;
                            }
                        }
                    }
                    if discarded {
                        break;
                    }
                    // 块间响应暂停：丢弃剩余字节；恢复后从下一包继续。
                    let want_paused = shared.paused.load(Ordering::Relaxed);
                    if want_paused != out_paused {
                        if want_paused {
                            out.pause();
                        } else {
                            out.resume();
                        }
                        out_paused = want_paused;
                    }
                    if out_paused {
                        break;
                    }
                    let end = (offset + AUDIO_CHUNK_BYTES).min(out_bytes.len());
                    out.write_pcm(&out_bytes[offset..end], &shared.stop)?;
                    offset = end;
                }
            }
            None => at_eos = true,
        }
    }
    Ok(())
}

fn samples_to_bytes(samples: &[i16]) -> Vec<u8> {
    let mut out = Vec::with_capacity(samples.len() * 2);
    for s in samples {
        out.extend_from_slice(&s.to_le_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_due_2x_halves_time() {
        assert_eq!(frame_due(0, 1000, 2.0), Duration::from_millis(500));
        assert_eq!(frame_due(0, 1000, 1.0), Duration::from_millis(1000));
        assert_eq!(frame_due(0, 1000, 0.5), Duration::from_millis(2000));
    }

    #[test]
    fn frame_due_negative_offset_clamps_to_zero() {
        assert_eq!(frame_due(3000, 2000, 1.0), Duration::ZERO);
        assert_eq!(frame_due(0, -500, 2.0), Duration::ZERO);
        assert_eq!(frame_due(1000, 1000, 3.0), Duration::ZERO);
    }

    #[test]
    fn frame_due_clamps_rate_to_supported_range() {
        // rate 超界按 3.0（上限），低于下限按 0.5。
        assert_eq!(frame_due(0, 3000, 10.0), Duration::from_millis(1000));
        assert_eq!(frame_due(0, 1000, 0.1), Duration::from_millis(2000));
    }

    #[test]
    fn frame_is_late_200ms_boundary() {
        let due = Duration::from_millis(100);
        assert!(!frame_is_late(due, Duration::from_millis(100)));
        assert!(!frame_is_late(due, Duration::from_millis(299)));
        // 恰好 +200ms 不算迟到，超过 1ms 才算。
        assert!(!frame_is_late(due, Duration::from_millis(300)));
        assert!(frame_is_late(due, Duration::from_millis(301)));
    }

    #[test]
    fn shared_clamps_rate_and_gain_mute() {
        let s = Shared::new(9.0, 2.0, false);
        assert_eq!(s.rate(), 3.0);
        assert_eq!(s.gain(), 1.0);
        s.set_rate(0.1);
        assert_eq!(s.rate(), 0.5);
        s.set_volume(0.4, true);
        assert_eq!(s.gain(), 0.0);
        s.set_volume(0.4, false);
        assert_eq!(s.gain(), 0.4);
        s.set_volume(-1.0, false);
        assert_eq!(s.gain(), 0.0);
        s.set_rate(f32::NAN);
        assert_eq!(s.rate(), 1.0);
    }

    #[test]
    fn audio_error_prefix_is_not_duplicated() {
        assert_eq!(
            audio_error_message("WASAPI stalled"),
            "audio: WASAPI stalled"
        );
        assert_eq!(
            audio_error_message("audio: already prefixed"),
            "audio: already prefixed"
        );
        assert_eq!(audio_error_message("audio: stalled"), "audio: stalled");
    }

    #[test]
    fn session_state_pause_resume_freezes_clock() {
        let t0 = Instant::now();
        let mut st = SessionState {
            paused: false,
            ended: false,
            rate: 2.0,
            volume: 1.0,
            muted: false,
            base_start_ms: 1000,
            paused_elapsed: Duration::ZERO,
            resume_at: t0,
            pending: None,
        };
        assert_eq!(st.position_ms(t0 + Duration::from_millis(100), 5000), 1200);
        st.pause(t0 + Duration::from_millis(100));
        // 暂停期间时钟冻结。
        assert_eq!(st.position_ms(t0 + Duration::from_millis(500), 5000), 1200);
        st.resume(t0 + Duration::from_millis(500));
        assert_eq!(st.position_ms(t0 + Duration::from_millis(600), 5000), 1400);
        // 进度不会超过时长。
        assert_eq!(st.position_ms(t0 + Duration::from_secs(60), 5000), 5000);
    }

    #[test]
    fn clamp_seek_and_rebase() {
        assert_eq!(clamp_seek_ms(-10, 5000), 0);
        assert_eq!(clamp_seek_ms(6000, 5000), 4999);
        assert_eq!(clamp_seek_ms(3000, 5000), 3000);
        assert_eq!(clamp_seek_ms(3000, 0), 3000);

        let t0 = Instant::now();
        let mut st = SessionState {
            paused: false,
            ended: true,
            rate: 1.0,
            volume: 1.0,
            muted: false,
            base_start_ms: 0,
            paused_elapsed: Duration::from_millis(900),
            resume_at: t0,
            pending: None,
        };
        st.rebase(3000, t0);
        assert!(!st.ended);
        assert_eq!(st.base_start_ms, 3000);
        assert_eq!(st.elapsed(t0), Duration::ZERO);
        assert_eq!(st.position_ms(t0, 5000), 3000);
    }
}
