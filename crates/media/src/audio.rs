//! Windows 音频输出：Media Foundation 音频流 → PCM 16bit/48kHz/2ch → WASAPI 共享模式。

use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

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

    pub fn write_pcm(&self, pcm: &[u8]) -> Result<(), MediaError> {
        unsafe {
            let mut offset = 0usize;
            while offset < pcm.len() {
                let padding = self.client.GetCurrentPadding()?;
                let space = self.buffer_frames.saturating_sub(padding);
                let want_frames = (pcm.len() - offset) / FRAME_BYTES;
                let frames = want_frames.min(space as usize) as u32;
                if frames == 0 {
                    thread::sleep(Duration::from_millis(5));
                    continue;
                }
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
        println!(
            "audio: pcm {}Hz {}ch {}bit -> WASAPI shared",
            SAMPLE_RATE, CHANNELS, BITS
        );
        while !stop.load(Ordering::Relaxed) {
            match dec.read_pcm()? {
                Some(pcm) => out.write_pcm(&pcm)?,
                None => {
                    println!("audio: EOS");
                    break;
                }
            }
        }
        out.stop();
        Ok(())
    })();
    if let Err(e) = result {
        eprintln!("audio stopped: {e}");
    }
}
