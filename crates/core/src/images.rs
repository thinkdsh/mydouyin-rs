//! 公共图片下载与内存缓存（评论头像、评论图、表情）。
//!
//! 约束：只允许 `http://` / `https://` 图片 URL；下载使用独立的 `reqwest::blocking::Client`
//! （10s 超时），**不携带任何 Cookie/session/referer**；响应体上限 5MB；内存缓存上限
//! 256 条 / 总字节 32MB，超出按最早插入顺序淘汰；不在日志输出 URL query。

use std::collections::{HashMap, VecDeque};
use std::io::Read;
use std::time::Duration;

/// 单张图片响应体上限（5MB）。
pub const MAX_IMAGE_BYTES: usize = 5 * 1024 * 1024;
/// 图片下载总超时。
pub const IMAGE_TIMEOUT: Duration = Duration::from_secs(10);
/// 内存缓存条目上限。
pub const IMAGE_CACHE_MAX_ENTRIES: usize = 256;
/// 内存缓存总字节上限（32MB）。
pub const IMAGE_CACHE_MAX_TOTAL_BYTES: usize = 32 * 1024 * 1024;
/// 同时进行的公共图片下载上限（长评论列表一次请求大量图片时不至于线程/连接爆炸）。
pub const MAX_CONCURRENT_IMAGE_DOWNLOADS: usize = 4;

/// 是否为允许下载的 http/https 图片 URL（非 http(s)、空主机或含空白/控制字符拒绝）。
pub fn is_image_url(url: &str) -> bool {
    let u = url.trim();
    let rest = if let Some(r) = u.strip_prefix("https://") {
        r
    } else if let Some(r) = u.strip_prefix("http://") {
        r
    } else {
        return false;
    };
    if u.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return false;
    }
    let host = rest.split(['/', '?', '#']).next().unwrap_or("").trim();
    !host.is_empty()
}

/// 有界的图片字节缓存（按键去重、按最早插入淘汰）。
#[derive(Debug)]
pub struct ImageCache {
    entries: HashMap<String, Vec<u8>>,
    order: VecDeque<String>,
    total_bytes: usize,
    max_entries: usize,
    max_total_bytes: usize,
}

impl Default for ImageCache {
    fn default() -> Self {
        Self::new()
    }
}

impl ImageCache {
    pub fn new() -> Self {
        Self::with_limits(IMAGE_CACHE_MAX_ENTRIES, IMAGE_CACHE_MAX_TOTAL_BYTES)
    }

    pub fn with_limits(max_entries: usize, max_total_bytes: usize) -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
            total_bytes: 0,
            max_entries,
            max_total_bytes,
        }
    }

    pub fn get(&self, url: &str) -> Option<&[u8]> {
        self.entries.get(url).map(Vec::as_slice)
    }

    /// 写入缓存：空字节（失败标记）不缓存；超出条目/总字节上限时按最早插入淘汰。
    /// 单条超过总字节上限或上限为 0 时跳过缓存。
    pub fn insert(&mut self, url: String, bytes: Vec<u8>) {
        if bytes.is_empty()
            || self.max_entries == 0
            || self.max_total_bytes == 0
            || bytes.len() > self.max_total_bytes
        {
            return;
        }
        // 覆盖已有键：先移除旧值与顺序，再在尾部重新插入（视为最近使用）。
        if let Some(old) = self.entries.remove(&url) {
            self.total_bytes = self.total_bytes.saturating_sub(old.len());
            self.order.retain(|k| k != &url);
        }
        while !self.order.is_empty()
            && (self.entries.len() >= self.max_entries
                || self.total_bytes + bytes.len() > self.max_total_bytes)
        {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            if let Some(old) = self.entries.remove(&oldest) {
                self.total_bytes = self.total_bytes.saturating_sub(old.len());
            }
        }
        if self.entries.len() >= self.max_entries
            || self.total_bytes + bytes.len() > self.max_total_bytes
        {
            return;
        }
        self.total_bytes += bytes.len();
        self.entries.insert(url.clone(), bytes);
        self.order.push_back(url);
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn total_bytes(&self) -> usize {
        self.total_bytes
    }
}

/// 下载公共图片字节（不带 Cookie）。失败/超限/非图片 URL 返回空 vec（由调用方用空
/// 字节事件标记失败占位）；不打印任何 URL（避免 query 泄露）。
pub fn download_image(url: &str) -> Vec<u8> {
    if !is_image_url(url) {
        return Vec::new();
    }
    let client = match reqwest::blocking::Client::builder()
        .timeout(IMAGE_TIMEOUT)
        .connect_timeout(Duration::from_secs(5))
        .use_rustls_tls()
        .build()
    {
        Ok(c) => c,
        Err(_) => return Vec::new(),
    };
    let resp = match client.get(url).send() {
        Ok(r) => r,
        Err(_) => return Vec::new(),
    };
    if !resp.status().is_success() {
        return Vec::new();
    }
    if let Some(len) = resp.content_length() {
        if len as usize > MAX_IMAGE_BYTES {
            return Vec::new();
        }
    }
    let mut buf = Vec::new();
    let mut limited = resp.take((MAX_IMAGE_BYTES + 1) as u64);
    if limited.read_to_end(&mut buf).is_err() {
        return Vec::new();
    }
    if buf.is_empty() || buf.len() > MAX_IMAGE_BYTES {
        return Vec::new();
    }
    buf
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_http_image_urls_only() {
        assert!(is_image_url("http://p.example/a.jpg"));
        assert!(is_image_url("https://p.example/a.jpg?x=1"));
        assert!(is_image_url("https://p.example:443/a.png"));
        assert!(!is_image_url(""));
        assert!(!is_image_url("ftp://p.example/a.jpg"));
        assert!(!is_image_url("file:///c:/a.png"));
        assert!(!is_image_url("/relative/path.png"));
        assert!(!is_image_url("https://"));
        assert!(!is_image_url("https:///nohost.png"));
        assert!(!is_image_url("https://p.example/a b.png"));
        assert!(!is_image_url("javascript:alert(1)"));
    }

    #[test]
    fn cache_evicts_oldest_by_entries() {
        let mut cache = ImageCache::with_limits(2, 1024);
        cache.insert("u1".into(), vec![1, 2, 3]);
        cache.insert("u2".into(), vec![4, 5]);
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.total_bytes(), 5);
        assert_eq!(cache.get("u1"), Some(&[1u8, 2, 3][..]));

        // 第三条超出条目上限：淘汰最早插入的 u1。
        cache.insert("u3".into(), vec![6]);
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.total_bytes(), 3);
        assert!(cache.get("u1").is_none());
        assert_eq!(cache.get("u2"), Some(&[4u8, 5][..]));
        assert_eq!(cache.get("u3"), Some(&[6u8][..]));
        assert!(!cache.is_empty());
    }

    #[test]
    fn cache_evicts_by_total_bytes_and_refreshes_overwritten_key() {
        let mut cache = ImageCache::with_limits(10, 10);
        cache.insert("a".into(), vec![0; 4]);
        cache.insert("b".into(), vec![0; 4]);
        assert_eq!(cache.total_bytes(), 8);
        // 覆盖 a：旧字节回收，a 视为最近插入。
        cache.insert("a".into(), vec![1; 5]);
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.total_bytes(), 9);
        // 再插入 3 字节：超总字节上限，先淘汰 b（a 被刷新到尾部）。
        cache.insert("c".into(), vec![0; 3]);
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.total_bytes(), 8);
        assert!(cache.get("b").is_none());
        assert_eq!(cache.get("a").map(|b| b[0]), Some(1));
        assert_eq!(cache.get("c").map(|b| b.len()), Some(3));
    }

    #[test]
    fn cache_skips_empty_and_oversized_values() {
        let mut cache = ImageCache::with_limits(4, 8);
        cache.insert("fail".into(), Vec::new());
        assert!(cache.is_empty());
        assert_eq!(cache.total_bytes(), 0);

        // 单条超过总字节上限：不缓存，也不破坏已有条目。
        cache.insert("ok".into(), vec![1, 2, 3]);
        cache.insert("big".into(), vec![0; 9]);
        assert_eq!(cache.len(), 1);
        assert!(cache.get("big").is_none());
        assert_eq!(cache.get("ok"), Some(&[1u8, 2, 3][..]));

        // 上限为 0：全部跳过。
        let mut zero = ImageCache::with_limits(0, 0);
        zero.insert("x".into(), vec![1]);
        assert!(zero.is_empty());
    }

    #[test]
    fn default_limits_match_contract() {
        assert_eq!(IMAGE_CACHE_MAX_ENTRIES, 256);
        assert_eq!(IMAGE_CACHE_MAX_TOTAL_BYTES, 32 * 1024 * 1024);
        assert_eq!(MAX_CONCURRENT_IMAGE_DOWNLOADS, 4);
        assert_eq!(MAX_IMAGE_BYTES, 5 * 1024 * 1024);
        assert_eq!(IMAGE_TIMEOUT, Duration::from_secs(10));
        let cache = ImageCache::new();
        assert!(cache.is_empty());
        // 非法 URL 直接返回空字节，不触网。
        assert!(download_image("not-a-url").is_empty());
        assert!(download_image("file:///c:/a.png").is_empty());
    }
}
