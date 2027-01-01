//! Windows Media Foundation 硬解播放内核原型（Spike）。
//!
//! 链路：D3D11 设备（开启 VIDEO_SUPPORT）→ `IMFDXGIDeviceManager` → `IMFSourceReader`
//! 硬件解码 → DXGI 表面 → staging 纹理回读 → RGBA → 交给 UI 上屏。
//! 跨 API 零拷贝共享纹理（D3D11→wgpu/D3D12）留待后续优化。

use std::fmt;
use std::path::Path;
use std::sync::OnceLock;

use windows::core::{Interface, HSTRING};
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D10::ID3D10Multithread;
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, D3D11_CPU_ACCESS_READ,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_FLAG, D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
    D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_FORMAT_R8G8B8A8_UNORM,
};
use windows::Win32::Graphics::Dxgi::{IDXGIAdapter, IDXGIDevice};
use windows::Win32::Media::MediaFoundation::{
    IMFDXGIBuffer, IMFDXGIDeviceManager, IMFMediaType, IMFSourceReader, MFCreateAttributes,
    MFCreateDXGIDeviceManager, MFCreateMediaType, MFCreateSourceReaderFromURL, MFMediaType_Video,
    MFStartup, MFVideoFormat_NV12, MFVideoFormat_RGB32, MFSTARTUP_FULL, MF_MT_FRAME_SIZE,
    MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE, MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS,
    MF_SOURCE_READERF_ENDOFSTREAM, MF_SOURCE_READER_ALL_STREAMS, MF_SOURCE_READER_D3D_MANAGER,
    MF_SOURCE_READER_FIRST_VIDEO_STREAM,
};

const MF_VERSION: u32 = 0x0002_0070;

#[derive(Debug)]
pub enum MediaError {
    Hr(windows::core::Error),
    Msg(String),
}

impl fmt::Display for MediaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MediaError::Hr(e) => write!(f, "windows error: {e}"),
            MediaError::Msg(m) => write!(f, "{m}"),
        }
    }
}

impl std::error::Error for MediaError {}

impl From<windows::core::Error> for MediaError {
    fn from(e: windows::core::Error) -> Self {
        MediaError::Hr(e)
    }
}

type Result<T> = std::result::Result<T, MediaError>;

fn init_mf() -> Result<()> {
    static INIT: OnceLock<std::result::Result<(), String>> = OnceLock::new();
    let r = INIT.get_or_init(|| unsafe {
        MFStartup(MF_VERSION, MFSTARTUP_FULL).map_err(|e| e.to_string())
    });
    match r {
        Ok(()) => Ok(()),
        Err(msg) => Err(MediaError::Msg(format!("MFStartup failed: {msg}"))),
    }
}

pub struct VideoInfo {
    pub width: u32,
    pub height: u32,
    pub output_subtype: String,
    pub adapter_name: String,
    pub hardware: bool,
}

pub struct VideoFrame {
    pub width: u32,
    pub height: u32,
    /// 紧密排列的 RGBA8（Alpha 固定 255）。
    pub rgba: Vec<u8>,
    pub pts_ms: i64,
    pub from_dxgi_surface: bool,
}

struct StagingTexture {
    texture: ID3D11Texture2D,
    format: DXGI_FORMAT,
    width: u32,
    height: u32,
}

pub struct MfDecoder {
    reader: IMFSourceReader,
    _context: ID3D11DeviceContext,
    _device: ID3D11Device,
    staging: Option<StagingTexture>,
    info: VideoInfo,
    expected_subresource: Option<u32>,
}

impl MfDecoder {
    pub fn open(path: &Path) -> Result<Self> {
        Self::open_url(&path.to_string_lossy())
    }

    pub fn open_url(location: &str) -> Result<Self> {
        init_mf()?;
        unsafe {
            // 1. D3D11 硬件设备（视频解码支持）
            let mut device: Option<ID3D11Device> = None;
            let mut context: Option<ID3D11DeviceContext> = None;
            let flags = D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT;
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_FLAG(flags.0),
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )?;
            let device =
                device.ok_or_else(|| MediaError::Msg("D3D11CreateDevice: no device".into()))?;
            let context =
                context.ok_or_else(|| MediaError::Msg("D3D11CreateDevice: no context".into()))?;

            let mt: ID3D10Multithread = device.cast()?;
            let _ = mt.SetMultithreadProtected(true);

            let adapter_name = {
                let dxgi_device: IDXGIDevice = device.cast()?;
                let adapter: IDXGIAdapter = dxgi_device.GetAdapter()?;
                let desc = adapter.GetDesc()?;
                let end = desc.Description.iter().position(|&c| c == 0).unwrap_or(128);
                String::from_utf16_lossy(&desc.Description[..end])
            };

            // 2. DXGI 设备管理器挂到 SourceReader 属性
            let mut reset_token = 0u32;
            let mut manager: Option<IMFDXGIDeviceManager> = None;
            MFCreateDXGIDeviceManager(&mut reset_token, &mut manager)?;
            let manager = manager
                .ok_or_else(|| MediaError::Msg("MFCreateDXGIDeviceManager failed".into()))?;
            manager.ResetDevice(&device, reset_token)?;

            let mut attrs = None;
            MFCreateAttributes(&mut attrs, 2)?;
            let attrs = attrs.ok_or_else(|| MediaError::Msg("MFCreateAttributes failed".into()))?;
            attrs.SetUnknown(&MF_SOURCE_READER_D3D_MANAGER, &manager)?;
            attrs.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1)?;

            let url = HSTRING::from(location);
            let reader = MFCreateSourceReaderFromURL(&url, &attrs)?;

            // 只选视频流
            reader.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)?;
            reader.SetStreamSelection(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32, true)?;

            // 原生媒体类型：分辨率
            let native: IMFMediaType =
                reader.GetNativeMediaType(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32, 0)?;
            let size = native.GetUINT64(&MF_MT_FRAME_SIZE)?;
            let width = (size >> 32) as u32;
            let height = (size & 0xFFFF_FFFF) as u32;

            // 3. 输出类型：优先 RGB32（BGRA），失败退回 NV12
            let mut chosen = None;
            let mut last_err = String::new();
            for (name, guid) in [("RGB32", MFVideoFormat_RGB32), ("NV12", MFVideoFormat_NV12)] {
                let mt: IMFMediaType = MFCreateMediaType()?;
                mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
                mt.SetGUID(&MF_MT_SUBTYPE, &guid)?;
                match reader.SetCurrentMediaType(
                    MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32,
                    None,
                    &mt,
                ) {
                    Ok(()) => {
                        chosen = Some(name);
                        break;
                    }
                    Err(e) => last_err = format!("{name}: {e}"),
                }
            }
            let output_subtype = chosen
                .ok_or_else(|| MediaError::Msg(format!("SetCurrentMediaType failed ({last_err})")))?
                .to_string();

            Ok(Self {
                reader,
                _context: context,
                _device: device,
                staging: None,
                info: VideoInfo {
                    width,
                    height,
                    output_subtype,
                    adapter_name,
                    hardware: false,
                },
                expected_subresource: None,
            })
        }
    }

    pub fn info(&self) -> &VideoInfo {
        &self.info
    }

    /// 读取下一帧；`Ok(None)` 表示流结束。
    pub fn read_frame(&mut self) -> Result<Option<VideoFrame>> {
        unsafe {
            loop {
                let mut stream_index = 0u32;
                let mut flags = 0u32;
                let mut timestamp = 0i64;
                let mut sample = None;
                self.reader.ReadSample(
                    MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32,
                    0,
                    Some(&mut stream_index),
                    Some(&mut flags),
                    Some(&mut timestamp),
                    Some(&mut sample),
                )?;
                if flags & (MF_SOURCE_READERF_ENDOFSTREAM.0 as u32) != 0 {
                    return Ok(None);
                }
                let Some(sample) = sample else {
                    continue;
                };
                let buffer = sample.GetBufferByIndex(0)?;
                let frame = self.extract_rgba(&buffer, timestamp / 10_000)?;
                return Ok(Some(frame));
            }
        }
    }

    unsafe fn extract_rgba(
        &mut self,
        buffer: &windows::Win32::Media::MediaFoundation::IMFMediaBuffer,
        pts_ms: i64,
    ) -> Result<VideoFrame> {
        let dxgi = buffer.cast::<IMFDXGIBuffer>().ok();
        let (rgba, from_dxgi) = if let Some(dxgi) = dxgi {
            let mut raw: *mut std::ffi::c_void = std::ptr::null_mut();
            dxgi.GetResource(&ID3D11Texture2D::IID, &mut raw)?;
            if raw.is_null() {
                return Err(MediaError::Msg("GetResource returned null".into()));
            }
            let texture = ID3D11Texture2D::from_raw(raw);
            let subresource = dxgi.GetSubresourceIndex()?;
            self.info.hardware = true;

            let mut desc = D3D11_TEXTURE2D_DESC::default();
            texture.GetDesc(&mut desc);
            let need_new = match &self.staging {
                Some(s) => {
                    s.width != desc.Width
                        || s.height != desc.Height
                        || s.format != desc.Format
                        || self.expected_subresource != Some(subresource)
                }
                None => true,
            };
            if need_new {
                let sdesc = D3D11_TEXTURE2D_DESC {
                    Width: desc.Width,
                    Height: desc.Height,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: desc.Format,
                    SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Usage: D3D11_USAGE_STAGING,
                    BindFlags: 0,
                    CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                    MiscFlags: 0,
                };
                let mut staging: Option<ID3D11Texture2D> = None;
                self._device
                    .CreateTexture2D(&sdesc, None, Some(&mut staging))?;
                self.staging = Some(StagingTexture {
                    texture: staging.unwrap(),
                    format: desc.Format,
                    width: desc.Width,
                    height: desc.Height,
                });
                self.expected_subresource = Some(subresource);
            }
            let st = self.staging.as_ref().unwrap();
            self._context.CopySubresourceRegion(
                &st.texture,
                0,
                0,
                0,
                0,
                &texture,
                subresource,
                None,
            );
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self._context
                .Map(&st.texture, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
            let pitch = mapped.RowPitch as usize;
            let ptr = mapped.pData as *const u8;
            let result = convert_surface(
                ptr,
                pitch,
                st.height as usize,
                self.info.width as usize,
                self.info.height as usize,
                st.format,
            );
            self._context.Unmap(&st.texture, 0);
            match result {
                Ok(rgba) => (rgba, true),
                Err(e) => return Err(e),
            }
        } else {
            // 非 DXGI 缓冲（可能是软件解码回退）：按 RGB32/NV12 连续内存读取
            let mut data: *mut u8 = std::ptr::null_mut();
            let mut len = 0u32;
            buffer.Lock(&mut data, None, Some(&mut len))?;
            let slice = std::slice::from_raw_parts(data as *const u8, len as usize);
            let w = self.info.width as usize;
            let h = self.info.height as usize;
            let format = if self.info.output_subtype == "NV12" {
                DXGI_FORMAT_NV12
            } else {
                DXGI_FORMAT_B8G8R8A8_UNORM
            };
            let result = convert_surface(slice.as_ptr(), w * 4, h, w, h, format);
            buffer.Unlock()?;
            match result {
                Ok(rgba) => (rgba, false),
                Err(e) => return Err(e),
            }
        };

        Ok(VideoFrame {
            width: self.info.width,
            height: self.info.height,
            rgba,
            pts_ms,
            from_dxgi_surface: from_dxgi,
        })
    }
}

/// `storage_h` 是解码纹理的分配高度（可能大于可见高度），`w`/`h` 为可见视频尺寸。
unsafe fn convert_surface(
    ptr: *const u8,
    pitch: usize,
    storage_h: usize,
    w: usize,
    h: usize,
    format: DXGI_FORMAT,
) -> Result<Vec<u8>> {
    let mut out = vec![0u8; w * h * 4];
    if format == DXGI_FORMAT_B8G8R8A8_UNORM || format == DXGI_FORMAT_R8G8B8A8_UNORM {
        let swap = format == DXGI_FORMAT_B8G8R8A8_UNORM;
        for row in 0..h {
            let src = std::slice::from_raw_parts(ptr.add(row * pitch), w * 4);
            let dst = &mut out[row * w * 4..(row + 1) * w * 4];
            for x in 0..w {
                let (r, g, b) = if swap {
                    (src[x * 4 + 2], src[x * 4 + 1], src[x * 4])
                } else {
                    (src[x * 4], src[x * 4 + 1], src[x * 4 + 2])
                };
                dst[x * 4] = r;
                dst[x * 4 + 1] = g;
                dst[x * 4 + 2] = b;
                dst[x * 4 + 3] = 255;
            }
        }
        Ok(out)
    } else if format == DXGI_FORMAT_NV12 {
        // 平面布局：Y 平面 h 行，其后 UV 平面 h/2 行，行跨距相同。
        let y_ptr = ptr;
        let uv_ptr = ptr.add(pitch * storage_h);
        for row in 0..h {
            for col in 0..w {
                let y = *y_ptr.add(row * pitch + col) as f32;
                let uv_row = row / 2;
                let uv_col = (col / 2) * 2;
                let u = *uv_ptr.add(uv_row * pitch + uv_col) as f32 - 128.0;
                let v = *uv_ptr.add(uv_row * pitch + uv_col + 1) as f32 - 128.0;
                let yy = (y - 16.0) * 1.164;
                let r = (yy + 1.596 * v).clamp(0.0, 255.0) as u8;
                let g = (yy - 0.392 * u - 0.813 * v).clamp(0.0, 255.0) as u8;
                let b = (yy + 2.017 * u).clamp(0.0, 255.0) as u8;
                let i = (row * w + col) * 4;
                out[i] = r;
                out[i + 1] = g;
                out[i + 2] = b;
                out[i + 3] = 255;
            }
        }
        Ok(out)
    } else {
        Err(MediaError::Msg(format!(
            "unsupported decoded surface format {format:?}"
        )))
    }
}
