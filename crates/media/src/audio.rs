//! Windows 音频输出：Media Foundation 音频流 → PCM 16bit/48kHz/2ch → WASAPI 共享模式。

use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use windows::core::{GUID, HSTRING};
use windows::Win32::Media::Audio::{
    eConsole, eRender, IAudioClient, IAudioRenderClient, IMMDeviceEnumerator, MMDeviceEnumerator,
    AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, WAVEFORMATEX,
};
use windows::Win32::Media::MediaFoundation::{
    IMFMediaType, IMFSample, IMFSourceReader, MFAudioFormat_PCM, MFCreateMediaType,
    MFCreateSourceReaderFromURL, MFMediaType_Audio, MFStartup, MFSTARTUP_FULL,
    MF_MT_AUDIO_AVG_BYTES_PER_SECOND, MF_MT_AUDIO_BITS_PER_SAMPLE, MF_MT_AUDIO_BLOCK_ALIGNMENT,
    MF_MT_AUDIO_NUM_CHANNELS, MF_MT_AUDIO_SAMPLES_PER_SECOND, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE,
    MF_SOURCE_READERF_ENDOFSTREAM, MF_SOURCE_READER_ALL_STREAMS,
    MF_SOURCE_READER_FIRST_AUDIO_STREAM,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CLSCTX_ALL, COINIT_MULTITHREADED,
};

use crate::mf::{seek_prop, MediaError};

const SAMPLE_RATE: u32 = 48_000;
const CHANNELS: u16 = 2;
const BITS: u16 = 16;
const FRAME_BYTES: usize = (CHANNELS as usize) * (BITS as usize) / 8;
/// 渲染缓冲持续无可用空间（端点停滞/设备拔出）的最大等待时长。
const STALL_TIMEOUT: Duration = Duration::from_secs(5);
const WRITE_POLL: Duration = Duration::from_millis(5);

/// 当前可写入的完整帧数；不足一帧的尾随字节被丢弃，绝不产生 0 帧死循环。
fn frames_to_write(remaining_bytes: usize, space_frames: usize) -> u32 {
    (remaining_bytes / FRAME_BYTES).min(space_frames) as u32
}

/// 渲染缓冲暂无空间时的等待决策：
/// - 已请求停止 → `Ok(false)`（调用方立即返回）；
/// - 首次无空间 → 记录起点并 `Ok(true)`（继续等待）；
/// - 持续无空间达到 `stall_timeout` → `Err`（端点停滞/设备拔出）。
fn wait_while_stalled(
    stop: &AtomicBool,
    stalled_since: &mut Option<Instant>,
    now: Instant,
    stall_timeout: Duration,
) -> Result<bool, MediaError> {
    if stop.load(Ordering::Relaxed) {
        return Ok(false);
    }
    match *stalled_since {
        None => {
            *stalled_since = Some(now);
            Ok(true)
        }
        Some(since) if now.saturating_duration_since(since) >= stall_timeout => {
            Err(MediaError::Msg(format!(
                "WASAPI buffer stalled for {:.1}s",
                now.saturating_duration_since(since).as_secs_f64()
            )))
        }
        Some(_) => Ok(true),
    }
}

fn init_thread_com() {
    unsafe {
        // RPC_E_CHANGED_MODE（线程已按其他模式初始化 COM）可忽略。
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
}

pub struct PcmAudioDecoder {
    reader: IMFSourceReader,
}

impl PcmAudioDecoder {
    pub fn open(location: &str) -> Result<Self, MediaError> {
        init_thread_com();
        unsafe {
            let _ = MFStartup(0x0002_0070, MFSTARTUP_FULL);
            let url = HSTRING::from(location);
            let reader = MFCreateSourceReaderFromURL(&url, None)
                .map_err(|e| MediaError::Msg(format!("audio source reader: {e}")))?;
            reader.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)?;
            reader.SetStreamSelection(MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32, true)?;
            let mt: IMFMediaType = MFCreateMediaType()?;
            mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
            mt.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)?;
            mt.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, SAMPLE_RATE)?;
            mt.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, CHANNELS as u32)?;
            mt.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, BITS as u32)?;
            mt.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, CHANNELS as u32 * 2)?;
            mt.SetUINT32(
                &MF_MT_AUDIO_AVG_BYTES_PER_SECOND,
                SAMPLE_RATE * CHANNELS as u32 * 2,
            )?;
            reader
                .SetCurrentMediaType(MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32, None, &mt)
                .map_err(|e| MediaError::Msg(format!("audio output type: {e}")))?;
            Ok(Self { reader })
        }
    }

    pub fn read_pcm(&mut self) -> Result<Option<Vec<u8>>, MediaError> {
        unsafe {
            loop {
                let mut flags = 0u32;
                let mut sample: Option<IMFSample> = None;
                self.reader.ReadSample(
                    MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32,
                    0,
                    None,
                    Some(&mut flags),
                    None,
                    Some(&mut sample),
                )?;
                if flags & (MF_SOURCE_READERF_ENDOFSTREAM.0 as u32) != 0 {
                    return Ok(None);
                }
                let Some(sample) = sample else { continue };
                let buffer = sample.GetBufferByIndex(0)?;
                let mut data: *mut u8 = ptr::null_mut();
                let mut current = 0u32;
                buffer.Lock(&mut data, None, Some(&mut current))?;
                let bytes = std::slice::from_raw_parts(data, current as usize).to_vec();
                buffer.Unlock()?;
                if !bytes.is_empty() {
                    return Ok(Some(bytes));
                }
            }
        }
    }

    /// 跳转到指定媒体时间（毫秒，负值按 0）并清空已缓冲的音频样本。
    pub fn seek_ms(&self, ms: i64) -> Result<(), MediaError> {
        let target = seek_prop(ms.max(0));
        unsafe {
            self.reader.SetCurrentPosition(&GUID::zeroed(), &target)?;
            let _ = self
                .reader
                .Flush(MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32);
        }
        Ok(())
    }
}

pub struct AudioOut {
    client: IAudioClient,
    render: IAudioRenderClient,
    buffer_frames: u32,
}

impl AudioOut {
    pub fn start() -> Result<Self, MediaError> {
        init_thread_com();
        unsafe {
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let device = enumerator.GetDefaultAudioEndpoint(eRender, eConsole)?;
            let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
            let fmt = WAVEFORMATEX {
                wFormatTag: 1,
                nChannels: CHANNELS,
                nSamplesPerSec: SAMPLE_RATE,
                nAvgBytesPerSec: SAMPLE_RATE * CHANNELS as u32 * (BITS as u32 / 8),
                nBlockAlign: CHANNELS * (BITS / 8),
                wBitsPerSample: BITS,
                cbSize: 0,
            };
            let flags =
                AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
            client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 2_000_000, 0, &fmt, None)?;
            let render: IAudioRenderClient = client.GetService()?;
            let buffer_frames = client.GetBufferSize()?;
            client.Start()?;
            Ok(Self {
                client,
                render,
                buffer_frames,
            })
        }
    }

    pub fn write_pcm(&self, pcm: &[u8], stop: &AtomicBool) -> Result<(), MediaError> {
        unsafe {
            let mut offset = 0usize;
            let mut stalled_since: Option<Instant> = None;
            // 只写完整帧；尾随不足 FRAME_BYTES 的字节直接丢弃，避免永远等不到空间。
            while pcm.len() - offset >= FRAME_BYTES {
                if stop.load(Ordering::Relaxed) {
                    return Ok(());
                }
                let padding = self.client.GetCurrentPadding()?;
                let space = self.buffer_frames.saturating_sub(padding) as usize;
                let frames = frames_to_write(pcm.len() - offset, space);
                if frames == 0 {
                    if !wait_while_stalled(stop, &mut stalled_since, Instant::now(), STALL_TIMEOUT)?
                    {
                        return Ok(());
                    }
                    thread::sleep(WRITE_POLL);
                    continue;
                }
                stalled_since = None;
                let nbytes = frames as usize * FRAME_BYTES;
                let dst = self.render.GetBuffer(frames)?;
                ptr::copy_nonoverlapping(pcm.as_ptr().add(offset), dst, nbytes);
                self.render.ReleaseBuffer(frames, 0)?;
                offset += nbytes;
            }
            Ok(())
        }
    }

    pub fn stop(&self) {
        unsafe {
            let _ = self.client.Stop();
        }
    }

    /// 暂停播放（停止音频引擎但不重置缓冲）。
    pub fn pause(&self) {
        unsafe {
            let _ = self.client.Stop();
        }
    }

    /// 从暂停恢复播放。
    pub fn resume(&self) {
        unsafe {
            let _ = self.client.Start();
        }
    }

    /// seek 后清空音频引擎缓冲并重新开始渲染。
    pub fn reset(&self) {
        unsafe {
            let _ = self.client.Stop();
            let _ = self.client.Reset();
            let _ = self.client.Start();
        }
    }
}

impl Drop for AudioOut {
    fn drop(&mut self) {
        // 无论正常退出还是错误提前返回，都停止音频引擎，避免残留 WASAPI 客户端继续占用端点。
        self.stop();
    }
}

/// 对 PCM16 小端字节应用线性增益（0.0~1.0，负值按 0）。
pub fn apply_gain_i16(pcm: &[u8], gain: f32) -> Vec<u8> {
    let g = if gain.is_finite() {
        gain.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let mut out = Vec::with_capacity(pcm.len());
    for chunk in pcm.as_chunks::<2>().0 {
        let s = i16::from_le_bytes(*chunk);
        let v = (s as f32 * g)
            .clamp(i16::MIN as f32, i16::MAX as f32)
            .round() as i16;
        out.extend_from_slice(&v.to_le_bytes());
    }
    out
}

/// step = 播放倍速：2.0 时每输出帧消耗 2 输入帧（时长减半、音调升高）；
/// 0.5 时输出帧数翻倍。M1 允许音调随速度变化（保调留后续版本）。
pub fn resample_frames(input: &[i16], channels: usize, step: f64) -> Vec<i16> {
    let channels = channels.max(1);
    let frames = input.len() / channels;
    if frames == 0 || step.is_nan() || step <= 0.0 {
        return Vec::new();
    }
    let out_frames = ((frames as f64 / step).ceil() as usize).max(1);
    let mut out = Vec::with_capacity(out_frames * channels);
    for i in 0..out_frames {
        let src = i as f64 * step;
        let i0 = (src.floor() as usize).min(frames - 1);
        let i1 = (i0 + 1).min(frames - 1);
        let t = (src - src.floor()) as f32;
        for c in 0..channels {
            let a = input[i0 * channels + c] as f32;
            let b = input[i1 * channels + c] as f32;
            out.push((a + (b - a) * t).round() as i16);
        }
    }
    out
}

pub fn run_audio_loop(url: String, stop: Arc<AtomicBool>) {
    let result = (|| -> Result<(), MediaError> {
        let mut dec = PcmAudioDecoder::open(&url)?;
        let out = AudioOut::start()?;
        println!(
            "audio: pcm {}Hz {}ch {}bit -> WASAPI shared",
            SAMPLE_RATE, CHANNELS, BITS
        );
        while !stop.load(Ordering::Relaxed) {
            match dec.read_pcm()? {
                Some(pcm) => out.write_pcm(&pcm, &stop)?,
                None => {
                    println!("audio: EOS");
                    break;
                }
            }
        }
        Ok(())
    })();
    if let Err(e) = result {
        eprintln!("audio stopped: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_to_write_drops_partial_trailing_frame() {
        assert_eq!(FRAME_BYTES, 4);
        assert_eq!(frames_to_write(0, 8), 0);
        assert_eq!(frames_to_write(3, 8), 0);
        assert_eq!(frames_to_write(4, 8), 1);
        assert_eq!(frames_to_write(7, 8), 1);
        assert_eq!(frames_to_write(8, 1), 1);
    }

    #[test]
    fn non_aligned_pcm_terminates_and_only_writes_whole_frames() {
        // 模拟 write_pcm 的推进：11 字节 = 2 完整帧 + 3 字节余量。
        // 余量必须被丢弃，循环必须终止，且写出字节数始终是 FRAME_BYTES 的倍数。
        let pcm = [0u8; 11];
        let mut offset = 0usize;
        let mut steps = 0usize;
        while pcm.len() - offset >= FRAME_BYTES {
            let frames = frames_to_write(pcm.len() - offset, 2) as usize;
            assert!(frames > 0, "frames must be non-zero inside loop");
            offset += frames * FRAME_BYTES;
            steps += 1;
            assert!(steps <= 4, "unexpected extra iterations: {steps}");
        }
        assert_eq!(offset, 8);
        assert_eq!(offset % FRAME_BYTES, 0);
    }

    #[test]
    fn stall_wait_stops_promptly_when_stop_set() {
        let stop = AtomicBool::new(true);
        let mut since = None;
        let now = Instant::now();
        assert!(!wait_while_stalled(&stop, &mut since, now, STALL_TIMEOUT).unwrap());
        assert!(since.is_none());
    }

    #[test]
    fn stall_wait_errors_after_timeout() {
        let stop = AtomicBool::new(false);
        let mut since = None;
        let t0 = Instant::now();
        let timeout = Duration::from_millis(100);

        // 首次无空间：记录起点并继续等待。
        assert!(wait_while_stalled(&stop, &mut since, t0, timeout).unwrap());
        assert_eq!(since, Some(t0));
        // 未超时：继续等待。
        assert!(
            wait_while_stalled(&stop, &mut since, t0 + Duration::from_millis(50), timeout).unwrap()
        );
        // 超过阈值：返回错误，不再无限等待。
        let err = wait_while_stalled(&stop, &mut since, t0 + timeout, timeout).unwrap_err();
        assert!(err.to_string().contains("WASAPI"));
        // 前缀由播放器统一添加，底层错误不得再带 `audio: `（避免重复 `audio: audio:`）。
        assert!(!err.to_string().starts_with("audio:"));
    }

    fn pcm_bytes(samples: &[i16]) -> Vec<u8> {
        let mut out = Vec::with_capacity(samples.len() * 2);
        for s in samples {
            out.extend_from_slice(&s.to_le_bytes());
        }
        out
    }

    fn bytes_to_samples(bytes: &[u8]) -> Vec<i16> {
        bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| i16::from_le_bytes(*c))
            .collect()
    }

    #[test]
    fn apply_gain_half_and_mute() {
        let pcm = pcm_bytes(&[1000, -1000, 0, i16::MAX, i16::MIN]);
        let half = bytes_to_samples(&apply_gain_i16(&pcm, 0.5));
        assert_eq!(half, vec![500, -500, 0, 16384, -16384]);
        let muted = bytes_to_samples(&apply_gain_i16(&pcm, 0.0));
        assert_eq!(muted, vec![0, 0, 0, 0, 0]);
    }

    #[test]
    fn apply_gain_clamps_out_of_range() {
        let pcm = pcm_bytes(&[1000, -1000]);
        // 负增益按 0 处理（静音）。
        assert_eq!(bytes_to_samples(&apply_gain_i16(&pcm, -1.0)), vec![0, 0]);
        // 超过 1.0 按 1.0 处理，且极值不溢出。
        assert_eq!(
            bytes_to_samples(&apply_gain_i16(&pcm, 5.0)),
            vec![1000, -1000]
        );
        let extreme = pcm_bytes(&[i16::MIN, i16::MAX]);
        assert_eq!(
            bytes_to_samples(&apply_gain_i16(&extreme, 1.0)),
            vec![i16::MIN, i16::MAX]
        );
    }

    #[test]
    fn resample_1x_keeps_length_and_values() {
        let input = [100i16, -100, 200, -200, 300, -300, 400, -400];
        let out = resample_frames(&input, 2, 1.0);
        assert_eq!(out, input);
    }

    #[test]
    fn resample_2x_halves_frames() {
        let input: Vec<i16> = (0..16).collect(); // 8 帧立体声
        let out = resample_frames(&input, 2, 2.0);
        assert_eq!(out.len(), 8); // 4 帧
                                  // 2x 采样命中偶数输入帧：0,2,4,6。
        assert_eq!(out, vec![0, 1, 4, 5, 8, 9, 12, 13]);
    }

    #[test]
    fn resample_half_speed_doubles_frames() {
        let input: Vec<i16> = (0..8).collect(); // 4 帧立体声
        let out = resample_frames(&input, 2, 0.5);
        assert_eq!(out.len(), 16); // 8 帧
                                   // 输入帧 0=(0,1)、1=(2,3)、2=(4,5)、3=(6,7)；0.5 倍速逐半帧线性插值。
        assert_eq!(&out[..4], &[0, 1, 1, 2]);
        assert_eq!(&out[4..8], &[2, 3, 3, 4]);
        assert_eq!(&out[8..12], &[4, 5, 5, 6]);
        assert_eq!(&out[12..16], &[6, 7, 6, 7]); // 末帧 clamp 到自身
    }

    #[test]
    fn resample_keeps_stereo_channels_separate() {
        // 左声道恒为 1000，右声道恒为 -1000；任意倍速下都不应串声道。
        let mut input = Vec::new();
        for _ in 0..10 {
            input.push(1000i16);
            input.push(-1000i16);
        }
        for step in [0.5, 1.0, 2.0, 3.0] {
            let out = resample_frames(&input, 2, step);
            assert!(!out.is_empty());
            for frame in out.as_chunks::<2>().0 {
                assert_eq!(frame[0], 1000, "left channel corrupted at step={step}");
                assert_eq!(frame[1], -1000, "right channel corrupted at step={step}");
            }
        }
    }

    #[test]
    fn resample_empty_or_invalid_step_returns_empty() {
        assert!(resample_frames(&[], 2, 1.0).is_empty());
        assert!(resample_frames(&[1, 2, 3], 2, 0.0).is_empty());
        assert!(resample_frames(&[1, 2, 3], 2, -1.0).is_empty());
    }
}
