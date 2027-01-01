//! Windows Media Foundation 硬解播放内核原型（Spike）。
//!
//! 链路：D3D11 设备（开启 VIDEO_SUPPORT）→ `IMFDXGIDeviceManager` → `IMFSourceReader`
//! 硬件解码 → DXGI 表面 → staging 纹理回读 → RGBA → 交给 UI 上屏。
//! 跨 API 零拷贝共享纹理（D3D11→wgpu/D3D12）留待后续优化。

use std::fmt;
use std::path::Path;
use std::sync::OnceLock;

use windows::core::{Interface, GUID, HSTRING};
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
    MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE, MF_PD_DURATION, MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS,
    MF_SOURCE_READERF_ENDOFSTREAM, MF_SOURCE_READER_ALL_STREAMS, MF_SOURCE_READER_D3D_MANAGER,
    MF_SOURCE_READER_FIRST_VIDEO_STREAM, MF_SOURCE_READER_MEDIASOURCE,
};
use windows::Win32::System::Com::StructuredStorage::{PROPVARIANT, PROPVARIANT_0_0};
use windows::Win32::System::Variant::{VT_I8, VT_UI8};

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

/// 构造 seek 用的 `PROPVARIANT`：`VT_I8`，单位 100ns（Media Foundation 时间单位）。
pub(crate) fn seek_prop(ms: i64) -> PROPVARIANT {
    let mut pv = PROPVARIANT::default();
    unsafe {
        // windows 0.101 中 PROPVARIANT_0 是 `ManuallyDrop<PROPVARIANT_0_0>`，
        // 需显式解引用后再写字段（避免对 union 内 ManuallyDrop 自动 DerefMut）。
        let raw: &mut PROPVARIANT_0_0 = &mut pv.Anonymous.Anonymous;
        raw.vt = VT_I8;
        raw.Anonymous.hVal = ms.saturating_mul(10_000);
    }
    pv
}

/// 读取 `VT_I8`/`VT_UI8` 类型的 `PROPVARIANT` 数值（其余类型返回 0）。
pub(crate) fn prop_to_i64(pv: &PROPVARIANT) -> i64 {
    unsafe {
        let raw: &PROPVARIANT_0_0 = &pv.Anonymous.Anonymous;
        let vt = raw.vt;
        if vt == VT_I8 {
            raw.Anonymous.hVal
        } else if vt == VT_UI8 {
            raw.Anonymous.uhVal as i64
        } else {
            0
        }
    }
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

    /// 媒体时长（毫秒）；源不支持时长时返回 0。
    pub fn duration_ms(&self) -> i64 {
        unsafe {
            self.reader
                .GetPresentationAttribute(MF_SOURCE_READER_MEDIASOURCE.0 as u32, &MF_PD_DURATION)
                .map(|pv| prop_to_i64(&pv) / 10_000)
                .unwrap_or(0)
        }
    }

    /// 跳转到指定媒体时间（毫秒，负值按 0）并清空已缓冲样本。
    pub fn seek_ms(&self, ms: i64) -> Result<()> {
        let target = seek_prop(ms.max(0));
        unsafe {
            self.reader.SetCurrentPosition(&GUID::zeroed(), &target)?;
            let _ = self
                .reader
                .Flush(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32);
        }
        Ok(())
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
            (result?, true)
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
            (result?, false)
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

/// 单个 NV12 像素的 BT.601 limited-range 整型定点 → 打包 RGBA（小端 `[r,g,b,255]`）。
///
/// `d = u - 128`、`e = v - 128` 由调用方预先计算，便于一对像素共享同一组色度。
#[inline(always)]
fn nv12_pixel_u32(y: i32, d: i32, e: i32) -> u32 {
    let c = 298 * (y - 16);
    let r = ((c + 409 * e + 128) >> 8).clamp(0, 255) as u32;
    let g = ((c - 100 * d - 208 * e + 128) >> 8).clamp(0, 255) as u32;
    let b = ((c + 516 * d + 128) >> 8).clamp(0, 255) as u32;
    r | (g << 8) | (b << 16) | 0xff00_0000
}

/// 纯像素转换辅助函数（单测校验使用；生产路径直接走 `nv12_pixel_u32` 打包写出）。
#[cfg(test)]
fn nv12_to_rgba(y: u8, u: u8, v: u8) -> [u8; 4] {
    let px = nv12_pixel_u32(y as i32, u as i32 - 128, v as i32 - 128);
    [
        px as u8,
        (px >> 8) as u8,
        (px >> 16) as u8,
        (px >> 24) as u8,
    ]
}

/// `storage_h` 是解码纹理的分配高度（可能大于可见高度），`w`/`h` 为可见视频尺寸。
///
/// 输出直接写入 `Vec::with_capacity(w * h * 4)` 的未初始化内存，所有字节写完后才 `set_len`，
/// 避免逐帧 `vec![0u8; …]` 的零初始化开销。
unsafe fn convert_surface(
    ptr: *const u8,
    pitch: usize,
    storage_h: usize,
    w: usize,
    h: usize,
    format: DXGI_FORMAT,
) -> Result<Vec<u8>> {
    let len = w
        .checked_mul(h)
        .and_then(|n| n.checked_mul(4))
        .ok_or_else(|| MediaError::Msg("frame dimensions too large".into()))?;
    let mut out: Vec<u8> = Vec::with_capacity(len);
    let dst_base = out.as_mut_ptr();
    if format == DXGI_FORMAT_B8G8R8A8_UNORM || format == DXGI_FORMAT_R8G8B8A8_UNORM {
        let swap = format == DXGI_FORMAT_B8G8R8A8_UNORM;
        for row in 0..h {
            let src = ptr.add(row * pitch) as *const u32;
            let dst = dst_base.add(row * w * 4) as *mut u32;
            if swap {
                // BGRA（内存序 B,G,R,A）→ RGBA，整像素 u32 读写。
                for x in 0..w {
                    let px = src.add(x).read_unaligned();
                    let r = (px >> 16) & 0xff;
                    let g = (px >> 8) & 0xff;
                    let b = px & 0xff;
                    dst.add(x)
                        .write_unaligned(r | (g << 8) | (b << 16) | (0xff << 24));
                }
            } else {
                // RGBA：保留 RGB，Alpha 固定 255。
                for x in 0..w {
                    let px = src.add(x).read_unaligned();
                    dst.add(x).write_unaligned((px & 0x00ff_ffff) | 0xff00_0000);
                }
            }
        }
    } else if format == DXGI_FORMAT_NV12 {
        // 平面布局：Y 平面 storage_h 行，其后 UV 平面 storage_h/2 行，行跨距均为 pitch。
        let y_ptr = ptr;
        let uv_ptr = ptr.add(pitch * storage_h);
        // 水平相邻两像素共享同一组 U/V：成对处理并用 u32 打包写出；奇数宽度末尾单独处理一列。
        let pairs = w / 2;
        let has_tail = w % 2 != 0;
        for row in 0..h {
            let y_row = y_ptr.add(row * pitch);
            let uv_row = uv_ptr.add((row / 2) * pitch);
            let dst = dst_base.add(row * w * 4) as *mut u32;
            for pair in 0..pairs {
                let u = *uv_row.add(pair * 2) as i32 - 128;
                let v = *uv_row.add(pair * 2 + 1) as i32 - 128;
                let y0 = *y_row.add(pair * 2) as i32;
                let y1 = *y_row.add(pair * 2 + 1) as i32;
                dst.add(pair * 2).write_unaligned(nv12_pixel_u32(y0, u, v));
                dst.add(pair * 2 + 1)
                    .write_unaligned(nv12_pixel_u32(y1, u, v));
            }
            if has_tail {
                let col = w - 1;
                let uv_col = (col / 2) * 2;
                let u = *uv_row.add(uv_col) as i32 - 128;
                let v = *uv_row.add(uv_col + 1) as i32 - 128;
                let y = *y_row.add(col) as i32;
                dst.add(col).write_unaligned(nv12_pixel_u32(y, u, v));
            }
        }
    } else {
        return Err(MediaError::Msg(format!(
            "unsupported decoded surface format {format:?}"
        )));
    }
    out.set_len(len);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 旧 f32 标量参考实现（Task 1 基线），用于校验整型定点转换误差。
    fn f32_reference(y: u8, u: u8, v: u8) -> [u8; 4] {
        let y = y as f32;
        let u = u as f32 - 128.0;
        let v = v as f32 - 128.0;
        let yy = (y - 16.0) * 1.164;
        let r = (yy + 1.596 * v).clamp(0.0, 255.0) as u8;
        let g = (yy - 0.392 * u - 0.813 * v).clamp(0.0, 255.0) as u8;
        let b = (yy + 2.017 * u).clamp(0.0, 255.0) as u8;
        [r, g, b, 255]
    }

    #[test]
    fn nv12_helper_known_values() {
        assert_eq!(nv12_to_rgba(16, 128, 128), [0, 0, 0, 255]);
        assert_eq!(nv12_to_rgba(235, 128, 128), [255, 255, 255, 255]);
    }

    #[test]
    fn nv12_helper_matches_f32_reference() {
        let luma = [0u8, 16, 32, 64, 100, 128, 160, 200, 235, 255];
        let chroma = [0u8, 64, 128, 192, 255];
        for &y in &luma {
            for &u in &chroma {
                for &v in &chroma {
                    let got = nv12_to_rgba(y, u, v);
                    let reference = f32_reference(y, u, v);
                    assert_eq!(got[3], 255, "alpha: y={y} u={u} v={v}");
                    for ch in 0..3 {
                        let diff = (got[ch] as i32 - reference[ch] as i32).abs();
                        assert!(
                            diff <= 2,
                            "ch{ch} y={y} u={u} v={v}: got={} ref={} diff={diff}",
                            got[ch],
                            reference[ch]
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn convert_surface_nv12_pitch_storage_and_pairs() {
        // 可见 4x2，pitch=8，storage_h=4（纹理分配高度大于可见高度）。
        let (w, h, pitch, storage_h) = (4usize, 2usize, 8usize, 4usize);
        let mut buf = vec![0u8; pitch * storage_h + pitch * (storage_h / 2)];
        let y_rows: [[u8; 4]; 2] = [[16, 40, 80, 120], [160, 200, 235, 255]];
        for (row, values) in y_rows.iter().enumerate() {
            buf[row * pitch..row * pitch + w].copy_from_slice(values);
        }
        // UV 平面位于 pitch * storage_h，两行共享同一 UV 行：pair0=(128,128)，pair1=(180,90)。
        let uv_off = pitch * storage_h;
        buf[uv_off] = 128;
        buf[uv_off + 1] = 128;
        buf[uv_off + 2] = 180;
        buf[uv_off + 3] = 90;
        let out = unsafe {
            convert_surface(buf.as_ptr(), pitch, storage_h, w, h, DXGI_FORMAT_NV12)
                .expect("convert NV12")
        };
        assert_eq!(out.len(), w * h * 4);
        let expected = |y: u8, u: u8, v: u8| nv12_to_rgba(y, u, v);
        for (row, values) in y_rows.iter().enumerate() {
            for (col, &y) in values.iter().enumerate() {
                let (u, v) = if col < 2 { (128, 128) } else { (180, 90) };
                let exp = expected(y, u, v);
                let i = (row * w + col) * 4;
                assert_eq!(
                    out[i..i + 4],
                    exp,
                    "row={row} col={col} got={:?} exp={exp:?}",
                    &out[i..i + 4]
                );
                assert_eq!(out[i + 3], 255);
            }
        }
    }

    #[test]
    fn convert_surface_nv12_odd_width() {
        // 奇数宽度 3x2：前两列共享 pair0，末列使用 pair1 的 U/V。
        let (w, h, pitch, storage_h) = (3usize, 2usize, 6usize, 2usize);
        let mut buf = vec![0u8; pitch * storage_h + pitch * (storage_h / 2)];
        let y_rows: [[u8; 3]; 2] = [[16, 100, 235], [50, 150, 220]];
        for (row, values) in y_rows.iter().enumerate() {
            buf[row * pitch..row * pitch + w].copy_from_slice(values);
        }
        let uv_off = pitch * storage_h;
        // pair0: u=100,v=200；pair1: u=60,v=180。
        buf[uv_off] = 100;
        buf[uv_off + 1] = 200;
        buf[uv_off + 2] = 60;
        buf[uv_off + 3] = 180;
        let out = unsafe {
            convert_surface(buf.as_ptr(), pitch, storage_h, w, h, DXGI_FORMAT_NV12)
                .expect("convert NV12 odd width")
        };
        assert_eq!(out.len(), w * h * 4);
        for (row, values) in y_rows.iter().enumerate() {
            for (col, &y) in values.iter().enumerate() {
                let (u, v) = if col < 2 { (100, 200) } else { (60, 180) };
                let exp = nv12_to_rgba(y, u, v);
                let i = (row * w + col) * 4;
                assert_eq!(out[i..i + 4], exp, "row={row} col={col}");
                assert_eq!(out[i + 3], 255);
            }
        }
    }

    #[test]
    fn convert_surface_bgra_and_rgba() {
        let bgra = [10u8, 20, 30, 40, 50, 60, 70, 80];
        let out = unsafe {
            convert_surface(bgra.as_ptr(), 8, 1, 2, 1, DXGI_FORMAT_B8G8R8A8_UNORM)
                .expect("convert BGRA")
        };
        assert_eq!(out, vec![30, 20, 10, 255, 70, 60, 50, 255]);

        let rgba = [1u8, 2, 3, 4, 5, 6, 7, 8];
        let out = unsafe {
            convert_surface(rgba.as_ptr(), 8, 1, 2, 1, DXGI_FORMAT_R8G8B8A8_UNORM)
                .expect("convert RGBA")
        };
        assert_eq!(out, vec![1, 2, 3, 255, 5, 6, 7, 255]);
    }

    #[test]
    fn seek_prop_roundtrip_and_units() {
        let pv = seek_prop(1234);
        assert_eq!(prop_to_i64(&pv), 12_340_000); // 100ns 单位
        assert_eq!(prop_to_i64(&seek_prop(0)), 0);
        // 非 I8/UI8 类型返回 0。
        let other = PROPVARIANT::default();
        assert_eq!(prop_to_i64(&other), 0);
    }

    #[test]
    fn convert_surface_rejects_unknown_format() {
        let buf = [0u8; 16];
        let res = unsafe { convert_surface(buf.as_ptr(), 8, 1, 2, 1, DXGI_FORMAT(0)) };
        assert!(res.is_err());
    }

    #[test]
    fn convert_surface_rejects_overflow_dimensions() {
        let buf = [0u8; 16];
        // w * h * 4 溢出必须返回错误而不是分配不足后越界写。
        let res = unsafe { convert_surface(buf.as_ptr(), 8, 1, usize::MAX, 2, DXGI_FORMAT_NV12) };
        assert!(matches!(res, Err(MediaError::Msg(_))));
        let res =
            unsafe { convert_surface(buf.as_ptr(), 8, 1, usize::MAX / 2, 2, DXGI_FORMAT_NV12) };
        assert!(matches!(res, Err(MediaError::Msg(_))));
    }
}
