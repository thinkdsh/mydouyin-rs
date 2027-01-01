//! 用户设置：JSON 持久化于数据目录，缺失或损坏时回落默认值。

use std::path::Path;

use serde::{Deserialize, Serialize};

const SMART_QUALITY: &str = "智能";
/// 与 `mydouyin_api::feed::QUALITY_CLASSES` 的档位名保持一致（core 不依赖 api）。
const QUALITY_NAMES: [&str; 6] = ["8K", "4K", "2K", "1080P", "720P", "540P"];

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub quality: String,
    pub default_rate: f32,
    pub skip_live: bool,
    pub filter_commerce: bool,
    pub prefetch: bool,
    pub autoplay_next: bool,
    pub loop_one: bool,
    pub volume: f32,
    pub muted: bool,
    /// 是否显示/拉取弹幕（默认开启）。
    pub danmaku_enabled: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            quality: SMART_QUALITY.to_string(),
            default_rate: 1.0,
            skip_live: true,
            filter_commerce: true,
            prefetch: true,
            autoplay_next: true,
            loop_one: false,
            volume: 0.8,
            muted: false,
            danmaku_enabled: true,
        }
    }
}

#[derive(Debug)]
pub enum SettingsError {
    Io(std::io::Error),
    Json(serde_json::Error),
}

impl std::fmt::Display for SettingsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SettingsError::Io(e) => write!(f, "io: {e}"),
            SettingsError::Json(e) => write!(f, "json: {e}"),
        }
    }
}
impl std::error::Error for SettingsError {}
impl From<std::io::Error> for SettingsError {
    fn from(e: std::io::Error) -> Self {
        SettingsError::Io(e)
    }
}
impl From<serde_json::Error> for SettingsError {
    fn from(e: serde_json::Error) -> Self {
        SettingsError::Json(e)
    }
}

impl Settings {
    /// 读取设置：文件缺失、不可读或 JSON 损坏均返回默认值（归一化后）。
    pub fn load(path: &Path) -> Self {
        let Ok(text) = std::fs::read_to_string(path) else {
            return Settings::default().normalized();
        };
        match serde_json::from_str::<Settings>(&text) {
            Ok(s) => s.normalized(),
            Err(_) => Settings::default().normalized(),
        }
    }

    /// 原子保存：先写 `<path>.tmp`，再重命名覆盖目标文件。
    pub fn save(&self, path: &Path) -> Result<(), SettingsError> {
        let normalized = self.normalized();
        let data = serde_json::to_vec_pretty(&normalized)?;
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let mut tmp = path.as_os_str().to_os_string();
        tmp.push(".tmp");
        let tmp = std::path::PathBuf::from(tmp);
        std::fs::write(&tmp, data)?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    }

    /// 归一化：倍速 0.5..=3.0、音量 0..=1，非法清晰度回落 "智能"。
    pub fn normalized(&self) -> Self {
        let mut s = self.clone();
        s.default_rate = if s.default_rate.is_nan() {
            1.0
        } else {
            s.default_rate.clamp(0.5, 3.0)
        };
        s.volume = if s.volume.is_nan() {
            0.8
        } else {
            s.volume.clamp(0.0, 1.0)
        };
        let q = s.quality.trim();
        s.quality = if q == SMART_QUALITY || QUALITY_NAMES.contains(&q) {
            q.to_string()
        } else {
            SMART_QUALITY.to_string()
        };
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn temp_file(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "mydouyin-settings-test-{}-{}",
            std::process::id(),
            name
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir.join("settings.json")
    }

    #[test]
    fn defaults_match_spec() {
        let s = Settings::default();
        assert_eq!(s.quality, "智能");
        assert_eq!(s.default_rate, 1.0);
        assert!(s.skip_live);
        assert!(s.filter_commerce);
        assert!(s.prefetch);
        assert!(s.autoplay_next);
        assert!(!s.loop_one);
        assert_eq!(s.volume, 0.8);
        assert!(!s.muted);
        assert!(s.danmaku_enabled);
        assert_eq!(s, s.normalized());
    }

    #[test]
    fn save_and_load_roundtrip() {
        let path = temp_file("roundtrip");
        let s = Settings {
            quality: "720P".into(),
            default_rate: 1.5,
            volume: 0.35,
            skip_live: false,
            loop_one: true,
            muted: true,
            ..Default::default()
        };
        s.save(&path).unwrap();
        let tmp = {
            let mut p = path.as_os_str().to_os_string();
            p.push(".tmp");
            PathBuf::from(p)
        };
        assert!(!tmp.exists(), "tmp file should be renamed away");
        let loaded = Settings::load(&path);
        assert_eq!(loaded, s);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn corrupted_or_missing_falls_back_to_default() {
        let path = temp_file("corrupt");
        assert_eq!(Settings::load(&path), Settings::default());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"{ not json").unwrap();
        assert_eq!(Settings::load(&path), Settings::default());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn normalized_clamps_out_of_range() {
        let s = Settings {
            quality: "12K".into(),
            default_rate: 9.0,
            volume: 3.0,
            ..Default::default()
        };
        let n = s.normalized();
        assert_eq!(n.quality, "智能");
        assert_eq!(n.default_rate, 3.0);
        assert_eq!(n.volume, 1.0);

        let s = Settings {
            quality: "2K".into(),
            default_rate: 0.1,
            volume: -1.0,
            ..Default::default()
        };
        let n = s.normalized();
        assert_eq!(n.quality, "2K");
        assert_eq!(n.default_rate, 0.5);
        assert_eq!(n.volume, 0.0);

        let s = Settings {
            default_rate: f32::NAN,
            volume: f32::NAN,
            ..Default::default()
        };
        let n = s.normalized();
        assert_eq!(n.default_rate, 1.0);
        assert_eq!(n.volume, 0.8);
    }

    #[test]
    fn partial_json_uses_defaults() {
        let path = temp_file("partial");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, br#"{"quality":"4K","volume":0.5}"#).unwrap();
        let s = Settings::load(&path);
        assert_eq!(s.quality, "4K");
        assert_eq!(s.volume, 0.5);
        assert_eq!(s.default_rate, 1.0);
        assert!(s.skip_live);
        assert!(s.danmaku_enabled);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }
}
