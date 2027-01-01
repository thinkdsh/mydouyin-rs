//! 本地数据目录解析：设置、历史与缓存均存放于此。

use std::path::PathBuf;

/// 优先级：显式覆盖目录 > `MYDOUYIN_CONFIG_DIR` > `LOCALAPPDATA/mydouyin-rs` > 临时目录。
pub fn data_dir(override_dir: Option<PathBuf>) -> PathBuf {
    if let Some(d) = override_dir {
        return d;
    }
    if let Some(d) = std::env::var_os("MYDOUYIN_CONFIG_DIR") {
        return PathBuf::from(d);
    }
    if let Some(base) = std::env::var_os("LOCALAPPDATA") {
        return PathBuf::from(base).join("mydouyin-rs");
    }
    std::env::temp_dir().join("mydouyin-rs")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn override_wins() {
        let dir = PathBuf::from(r"C:\custom\mydouyin");
        assert_eq!(data_dir(Some(dir.clone())), dir);
    }

    #[test]
    fn default_is_non_empty() {
        let dir = data_dir(None);
        assert!(!dir.as_os_str().is_empty());
    }
}
