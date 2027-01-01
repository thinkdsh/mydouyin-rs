//! Windows 音频输出：Media Foundation 音频流 → PCM 16bit/48kHz/2ch → WASAPI 共享模式。

use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use windows::core::HSTRING;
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

use crate::mf::MediaError;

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
                "audio: WASAPI buffer stalled for {:.1}s",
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
}

pub fn run_audio_loop(url: String, stop: Arc<AtomicBool>) {
    let result = (|| -> Result<(), MediaError> {
        let mut dec = PcmAudioDecoder::open(&url)?;
        let out = AudioOut::start()?;
        // 错误路径也保证停止音频引擎（正常路径用尽作用域后同样停止）。
        let _stop_guard = StopGuard(&out);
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

/// RAII：离开作用域时调用 `AudioOut::stop`（含提前 `?` 返回的错误路径）。
struct StopGuard<'a>(&'a AudioOut);

impl Drop for StopGuard<'_> {
    fn drop(&mut self) {
        self.0.stop();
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
    }
}
