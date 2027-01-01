//! 系统解码能力探测（无实际解码/网络副作用，结果进程内缓存）。

use std::sync::OnceLock;

/// 系统是否有硬件 HEVC 解码器（MFTEnumEx 枚举 MFT_CATEGORY_VIDEO_DECODER +
/// MFVideoFormat_HEVC，MFT_ENUM_FLAG_HARDWARE|SORTANDFILTER）。
///
/// 失败/枚举为空/非 Windows 平台一律返回 `false`，绝不 panic；首次调用后缓存结果。
pub fn hevc_hardware_available() -> bool {
    static CACHE: OnceLock<bool> = OnceLock::new();
    *CACHE.get_or_init(probe_hevc_hardware)
}

#[cfg(windows)]
fn probe_hevc_hardware() -> bool {
    use std::ptr;

    use windows::Win32::Media::MediaFoundation::{
        IMFActivate, MFMediaType_Video, MFStartup, MFTEnumEx, MFVideoFormat_HEVC, MFSTARTUP_FULL,
        MFT_CATEGORY_VIDEO_DECODER, MFT_ENUM_FLAG, MFT_ENUM_FLAG_HARDWARE,
        MFT_ENUM_FLAG_SORTANDFILTER, MFT_REGISTER_TYPE_INFO, MF_VERSION,
    };
    use windows::Win32::System::Com::{CoInitializeEx, CoTaskMemFree, COINIT_MULTITHREADED};

    unsafe {
        // 枚举通常不依赖 COM/MF 初始化，但先初始化可避免在未初始化线程上偶发失败；
        // RPC_E_CHANGED_MODE 等错误忽略。
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let _ = MFStartup(MF_VERSION, MFSTARTUP_FULL);

        // 硬件解码器注册的是输入子类型（MFVideoFormat_HEVC 作为 pInputType）；
        // windows 0.101 的 MFTEnumEx 第 3 参为 pinputtype、第 4 参为 poutputtype。
        // 之前误把 HEVC 当作输出类型查询，导致硬件 HEVC 解码器始终枚举为空。
        let input = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_HEVC,
        };
        let flags = MFT_ENUM_FLAG(MFT_ENUM_FLAG_HARDWARE.0 | MFT_ENUM_FLAG_SORTANDFILTER.0);
        let mut activates: *mut Option<IMFActivate> = ptr::null_mut();
        let mut count: u32 = 0;
        let result = MFTEnumEx(
            MFT_CATEGORY_VIDEO_DECODER,
            flags,
            Some(&input),
            None,
            &mut activates,
            &mut count,
        );
        if result.is_err() || activates.is_null() {
            return false;
        }
        // 先释放数组内每个 COM 引用，再用 CoTaskMemFree 释放 MFTEnumEx 分配的数组。
        for i in 0..count as usize {
            let _ = (*activates.add(i)).take();
        }
        CoTaskMemFree(Some(activates as *const _));
        count > 0
    }
}

#[cfg(not(windows))]
fn probe_hevc_hardware() -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hevc_probe_is_callable_and_cached_without_panic() {
        let first = hevc_hardware_available();
        let second = hevc_hardware_available();
        assert_eq!(first, second, "OnceLock cache must return a stable bool");
    }
}
