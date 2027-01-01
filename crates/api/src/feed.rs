use serde_json::Value;

use crate::http::ApiError;

pub const FEED_PATH: &str = "/aweme/v1/web/tab/feed/";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoCodec {
    H264,
    Hevc,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Quality {
    pub name: String,
    pub codec: VideoCodec,
    pub url: String,
    pub backup_urls: Vec<String>,
    pub size: i64,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeedItem {
    pub id: String,
    pub desc: String,
    pub author: String,
    pub author_avatar: String,
    /// 作者数字 UID（`author.uid`，字符串或数字）。
    pub author_uid: String,
    /// 作者 sec_uid（`author.sec_uid`）。
    pub author_sec_uid: String,
    pub cover: String,
    pub play_url: String,
    pub backup_urls: Vec<String>,
    pub duration_ms: i64,
    pub width: u32,
    pub height: u32,
    pub qualities: Vec<Quality>,
    pub is_live: bool,
    pub live_room_id: Option<String>,
    pub commerce: bool,
    pub likes: i64,
    pub comments: i64,
    /// 作品类型（`aweme_type`，68 为图文）。
    pub aweme_type: i64,
    /// 作者关注状态（0 未关注 / 1 已关注 / 2 互关）。
    pub follow_status: i64,
    /// 当前账号是否已点赞（`user_digged == 1`，兼容旧字段 `digged`）。
    pub liked: bool,
    /// 当前账号是否已收藏（`collect_stat == 1`，兼容旧字段 `saved`）。
    pub saved: bool,
}

pub const QUALITY_CLASSES: [(&str, u32, u32); 6] = [
    ("8K", 4320, 7680),
    ("4K", 2000, 3840),
    ("2K", 1400, 2560),
    ("1080P", 1080, 0),
    ("720P", 720, 0),
    ("540P", 540, 0),
];

pub fn match_quality_class(w: u32, h: u32) -> Option<&'static str> {
    let short = w.min(h);
    let long = w.max(h);
    QUALITY_CLASSES
        .iter()
        .find_map(|&(name, min_short, min_long)| {
            if short >= min_short || (min_long > 0 && long >= min_long) {
                Some(name)
            } else {
                None
            }
        })
}

impl FeedItem {
    /// quality_pref: "智能" 或 QUALITY_CLASSES 中名字；hevc_ok 为设备是否具备 HEVC 解码。
    /// 返回 (主地址, 备份地址列表, 实际档位名)。
    pub fn select(
        &self,
        quality_pref: &str,
        hevc_ok: bool,
    ) -> Option<(String, Vec<String>, String)> {
        let pref = quality_pref.trim();
        if pref != "智能" && !pref.is_empty() {
            if let Some(q) = self
                .qualities
                .iter()
                .find(|q| q.name == pref && (q.codec == VideoCodec::H264 || hevc_ok))
            {
                return Some((q.url.clone(), q.backup_urls.clone(), q.name.clone()));
            }
            // 指定档不存在/不可解码：回退智能
        }
        // 智能：最优 H.264（最小体积）已在 play_url；返回它
        if !self.play_url.is_empty() {
            let name = self
                .qualities
                .iter()
                .filter(|q| q.codec == VideoCodec::H264 && q.url == self.play_url)
                .map(|q| q.name.clone())
                .next()
                .unwrap_or_else(|| "智能".into());
            return Some((self.play_url.clone(), self.backup_urls.clone(), name));
        }
        // 无 H.264 且允许 HEVC：取体积最小的 HEVC 档
        if hevc_ok {
            if let Some(q) = self
                .qualities
                .iter()
                .filter(|q| q.codec == VideoCodec::Hevc)
                .min_by_key(|q| q.size)
            {
                return Some((q.url.clone(), q.backup_urls.clone(), q.name.clone()));
            }
        }
        None
    }
}

/// 在 `url_list` 中优先取含 `aweme/v1/play` 的地址为主地址，其余为备份。
pub fn pick_play_urls(url_list: &[Value]) -> Option<(String, Vec<String>)> {
    let urls: Vec<String> = url_list
        .iter()
        .filter_map(|v| v.as_str())
        .filter(|u| u.starts_with("http://") || u.starts_with("https://"))
        .map(str::to_string)
        .collect();
    if urls.is_empty() {
        return None;
    }
    let main_idx = urls.iter().position(|u| u.contains("aweme/v1/play"));
    let (main, backups) = match main_idx {
        Some(i) => {
            let main = urls[i].clone();
            let backups = urls
                .into_iter()
                .enumerate()
                .filter(|(j, _)| *j != i)
                .map(|(_, u)| u)
                .collect();
            (main, backups)
        }
        None => (urls[0].clone(), urls[1..].to_vec()),
    };
    Some((main, backups))
}

fn truthy(v: &Value) -> bool {
    match v {
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().map(|x| x != 0.0).unwrap_or(false),
        Value::String(s) => {
            let t = s.trim();
            if t.starts_with('{') || t.starts_with('[') {
                serde_json::from_str::<Value>(t)
                    .map(|v| truthy(&v))
                    .unwrap_or(false)
            } else {
                !matches!(t.to_ascii_lowercase().as_str(), "" | "0" | "false" | "null")
            }
        }
        Value::Array(a) => a.iter().any(truthy),
        Value::Object(o) => o.values().any(truthy),
        Value::Null => false,
    }
}

fn unquote_json(v: &Value) -> Value {
    if let Some(s) = v.as_str() {
        let t = s.trim();
        if t.starts_with('{') || t.starts_with('[') {
            if let Ok(parsed) = serde_json::from_str::<Value>(t) {
                return parsed;
            }
        }
    }
    v.clone()
}

fn product_anchor(v: &Value) -> bool {
    let parsed = unquote_json(v);
    let list = match &parsed {
        Value::Array(a) => a.iter().collect::<Vec<_>>(),
        Value::Object(_) => vec![&parsed],
        _ => return false,
    };
    list.iter().any(|a| {
        let ty = a.get("type").and_then(Value::as_i64).unwrap_or(0);
        if ty == 3 || ty == 33 {
            return true;
        }
        let extra = unquote_json(a.get("extra").unwrap_or(&Value::Null));
        extra.as_object().is_some_and(|o| {
            o.keys().any(|k| {
                let k = k.to_ascii_lowercase();
                k.starts_with("ec_")
                    || k.contains("product_id")
                    || k.contains("commodity")
                    || k.contains("goods")
            })
        })
    })
}

fn is_commerce(a: &Value) -> bool {
    if product_anchor(a.get("anchor_info").unwrap_or(&Value::Null))
        || product_anchor(a.get("anchors").unwrap_or(&Value::Null))
    {
        return true;
    }
    for key in [
        "simple_promotions",
        "promotion_other_info",
        "with_promotional_content",
        "is_commerce_card",
        "is_star_atlas",
        "star_atlas_info",
        "ad_info",
        "raw_ad_data",
    ] {
        if a.get(key).map(truthy).unwrap_or(false) {
            return true;
        }
    }
    if let Some(Value::Object(obj)) = a.get("commerce_info").map(unquote_json).as_ref() {
        return obj
            .iter()
            .any(|(k, v)| (k.starts_with("is_") || k.starts_with("has_")) && truthy(v));
    }
    false
}

#[derive(Clone)]
struct Gear {
    main: String,
    backups: Vec<String>,
    size: i64,
    width: u32,
    height: u32,
}

fn insert_largest(
    map: &mut std::collections::HashMap<&'static str, Gear>,
    class: &'static str,
    g: Gear,
) {
    let replace = map.get(class).is_none_or(|have| g.size > have.size);
    if replace {
        map.insert(class, g);
    }
}

/// 解析 `video.bit_rate[]`：跳过 dash/adapt/无 play 主地址的档位，同档保留最大体积，
/// 同档 HEVC 体积大于 H.264 时采用 HEVC。结果按档位从高到低排列。
fn parse_qualities(video: &Value) -> Vec<Quality> {
    let Some(gears) = video.get("bit_rate").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut h264: std::collections::HashMap<&'static str, Gear> = std::collections::HashMap::new();
    let mut hevc: std::collections::HashMap<&'static str, Gear> = std::collections::HashMap::new();
    for gear in gears {
        let name = gear.get("gear_name").and_then(Value::as_str).unwrap_or("");
        let is_h265 = gear.get("is_h265").and_then(Value::as_i64).unwrap_or(0) != 0;
        let format = gear.get("format").and_then(Value::as_str).unwrap_or("");
        // A dash gear is the picture alone without audio.
        if format == "dash" {
            continue;
        }
        let Some(addr) = gear.get("play_addr") else {
            continue;
        };
        let Some(url_list) = addr.get("url_list").and_then(Value::as_array) else {
            continue;
        };
        let Some((main, backups)) = pick_play_urls(url_list) else {
            continue;
        };
        if !main.contains("aweme/v1/play") {
            continue;
        }
        let width = addr.get("width").and_then(Value::as_u64).unwrap_or(0) as u32;
        let height = addr.get("height").and_then(Value::as_u64).unwrap_or(0) as u32;
        let Some(class) = match_quality_class(width, height) else {
            continue;
        };
        let g = Gear {
            main,
            backups,
            size: addr.get("data_size").and_then(Value::as_i64).unwrap_or(0),
            width,
            height,
        };
        if !is_h265 {
            if name.starts_with("adapt") {
                continue;
            }
            insert_largest(&mut h264, class, g);
        } else if format == "mp4" {
            insert_largest(&mut hevc, class, g);
        }
    }
    let mut out = Vec::new();
    for &(class, _, _) in QUALITY_CLASSES.iter() {
        let h264_gear = h264.get(class);
        let hevc_gear = hevc.get(class);
        let (codec, g) = match (h264_gear, hevc_gear) {
            (Some(h), Some(e)) if e.size > h.size => (VideoCodec::Hevc, e),
            (Some(h), _) => (VideoCodec::H264, h),
            (None, Some(e)) => (VideoCodec::Hevc, e),
            (None, None) => continue,
        };
        out.push(Quality {
            name: class.to_string(),
            codec,
            url: g.main.clone(),
            backup_urls: g.backups.clone(),
            size: g.size,
            width: g.width,
            height: g.height,
        });
    }
    out
}

fn first_url(v: Option<&Value>) -> String {
    v.and_then(|v| v.get("url_list"))
        .and_then(Value::as_array)
        .and_then(|list| {
            list.iter()
                .filter_map(Value::as_str)
                .find(|u| !u.is_empty())
        })
        .unwrap_or("")
        .to_string()
}

/// 字符串或数字统一转字符串（缺失/其它类型 → 空串）。
fn string_or_number(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

/// 互动标记：1 / true / "1" / "true" 视为 true（缺失/其它 → false）。
///
/// 抖音真实字段为数字 0/1，这里兼容布尔与字符串形式。
fn flag_is_truthy(v: Option<&Value>) -> bool {
    match v {
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_i64() == Some(1) || n.as_f64() == Some(1.0),
        Some(Value::String(s)) => {
            let s = s.trim();
            s == "1" || s.eq_ignore_ascii_case("true")
        }
        _ => false,
    }
}

/// 互动标记解析：优先真实字段名，缺失/null 时回退旧字段名（向后兼容）。
fn interaction_flag(a: &Value, key: &str, legacy: &str) -> bool {
    let v = match a.get(key) {
        Some(v) if !v.is_null() => Some(v),
        _ => a.get(legacy),
    };
    flag_is_truthy(v)
}

/// 是否已点赞：`user_digged`（真实 feed/detail 字段），缺失回退 `digged`。
fn parse_liked(a: &Value) -> bool {
    interaction_flag(a, "user_digged", "digged")
}

/// 是否已收藏：`collect_stat`（真实 feed/detail 字段），缺失回退 `saved`。
fn parse_saved(a: &Value) -> bool {
    interaction_flag(a, "collect_stat", "saved")
}

fn parse_live_card(a: &Value, id: &str) -> FeedItem {
    let cell = a.get("cell_room").unwrap_or(&Value::Null);
    let raw = match cell.get("rawdata") {
        Some(rawdata) => unquote_json(rawdata),
        None => unquote_json(cell),
    };
    let room_id = raw
        .get("id_str")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            raw.get("id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })
        .map(str::to_string);
    let desc = raw
        .get("title")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| a.get("desc").and_then(Value::as_str))
        .unwrap_or("")
        .to_string();
    let author = raw
        .pointer("/owner/nickname")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| a.pointer("/author/nickname").and_then(Value::as_str))
        .unwrap_or("")
        .to_string();
    let cover = {
        let c = first_url(raw.get("cover"));
        if c.is_empty() {
            first_url(a.pointer("/video/cover"))
        } else {
            c
        }
    };
    let author_avatar = {
        let av = first_url(raw.pointer("/owner/avatar_thumb"));
        if av.is_empty() {
            first_url(a.pointer("/author/avatar_thumb"))
        } else {
            av
        }
    };
    FeedItem {
        id: id.to_string(),
        desc,
        author,
        author_avatar,
        author_uid: string_or_number(a.pointer("/author/uid")),
        author_sec_uid: a
            .pointer("/author/sec_uid")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        cover,
        play_url: String::new(),
        backup_urls: Vec::new(),
        duration_ms: 0,
        width: 0,
        height: 0,
        qualities: Vec::new(),
        is_live: true,
        live_room_id: room_id,
        commerce: is_commerce(a),
        likes: a
            .pointer("/statistics/digg_count")
            .and_then(Value::as_i64)
            .unwrap_or(0),
        comments: a
            .pointer("/statistics/comment_count")
            .and_then(Value::as_i64)
            .unwrap_or(0),
        aweme_type: a.get("aweme_type").and_then(Value::as_i64).unwrap_or(0),
        follow_status: a
            .pointer("/author/follow_status")
            .and_then(Value::as_i64)
            .unwrap_or(0),
        liked: parse_liked(a),
        saved: parse_saved(a),
    }
}

/// 解析单条 aweme：直播卡片（`cell_room`）标记 `is_live`，视频条目解析清晰度档位、
/// 封面/头像/互动数与商单标记。`is_ads` 过滤由 `parse_feed` 负责。
pub fn parse_aweme(a: &Value) -> Option<FeedItem> {
    let id = a.get("aweme_id").and_then(Value::as_str)?;
    if a.get("cell_room").is_some() {
        return Some(parse_live_card(a, id));
    }
    let video = a.get("video")?;
    let play_addr = video.get("play_addr")?;
    let url_list = play_addr.get("url_list").and_then(Value::as_array)?;
    let (top_url, top_backups) = pick_play_urls(url_list)?;

    let qualities = parse_qualities(video);
    let smart = qualities
        .iter()
        .filter(|q| q.codec == VideoCodec::H264)
        .min_by_key(|q| q.size);
    let (play_url, backup_urls) = match smart {
        Some(q) => (q.url.clone(), q.backup_urls.clone()),
        None => (top_url, top_backups),
    };

    Some(FeedItem {
        id: id.to_string(),
        desc: a
            .get("desc")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        author: a
            .pointer("/author/nickname")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        author_avatar: first_url(a.pointer("/author/avatar_thumb")),
        author_uid: string_or_number(a.pointer("/author/uid")),
        author_sec_uid: a
            .pointer("/author/sec_uid")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        cover: first_url(video.get("cover")),
        play_url,
        backup_urls,
        duration_ms: video.get("duration").and_then(Value::as_i64).unwrap_or(0),
        width: play_addr.get("width").and_then(Value::as_u64).unwrap_or(0) as u32,
        height: play_addr.get("height").and_then(Value::as_u64).unwrap_or(0) as u32,
        qualities,
        is_live: false,
        live_room_id: None,
        commerce: is_commerce(a),
        likes: a
            .pointer("/statistics/digg_count")
            .and_then(Value::as_i64)
            .unwrap_or(0),
        comments: a
            .pointer("/statistics/comment_count")
            .and_then(Value::as_i64)
            .unwrap_or(0),
        aweme_type: a.get("aweme_type").and_then(Value::as_i64).unwrap_or(0),
        follow_status: a
            .pointer("/author/follow_status")
            .and_then(Value::as_i64)
            .unwrap_or(0),
        liked: parse_liked(a),
        saved: parse_saved(a),
    })
}

pub fn parse_feed(body: &[u8]) -> Result<Vec<FeedItem>, ApiError> {
    let root: Value = serde_json::from_slice(body)?;
    let code = root.get("status_code").and_then(Value::as_i64).unwrap_or(0);
    if code != 0 {
        return Err(ApiError::StatusCode {
            path: FEED_PATH.into(),
            code,
        });
    }
    let Some(list) = root.get("aweme_list").and_then(Value::as_array) else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    for a in list {
        if a.get("is_ads").and_then(Value::as_bool).unwrap_or(false) {
            continue;
        }
        if let Some(item) = parse_aweme(a) {
            out.push(item);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const SAMPLE: &str = r#"{
      "status_code": 0,
      "aweme_list": [
        {
          "aweme_id": "7372484719365098803",
          "desc": "普通视频 😀",
          "is_ads": false,
          "author": {"nickname": "作者A"},
          "video": {
            "duration": 15000,
            "play_addr": {
              "width": 1080,
              "height": 1920,
              "url_list": [
                "https://up.example/backup-1.mp4",
                "https://v3-dy.example/aweme/v1/play/?video_id=1",
                "https://up.example/backup-2.mp4"
              ]
            }
          }
        },
        {
          "aweme_id": "999",
          "desc": "广告",
          "is_ads": true,
          "video": {"play_addr": {"url_list": ["https://v3-dy.example/aweme/v1/play/?video_id=ad"]}}
        }
      ]
    }"#;

    #[test]
    fn filters_ads_and_picks_primary_play_url() {
        let items = parse_feed(SAMPLE.as_bytes()).unwrap();
        assert_eq!(items.len(), 1);
        let it = &items[0];
        assert_eq!(it.id, "7372484719365098803");
        assert_eq!(it.author, "作者A");
        assert_eq!(it.duration_ms, 15000);
        assert_eq!(it.width, 1080);
        assert_eq!(it.height, 1920);
        assert!(it.play_url.contains("aweme/v1/play"));
        assert_eq!(
            it.backup_urls,
            vec![
                "https://up.example/backup-1.mp4".to_string(),
                "https://up.example/backup-2.mp4".to_string()
            ]
        );
        assert!(it.qualities.is_empty());
        assert!(!it.is_live);
        assert!(!it.commerce);
    }

    #[test]
    fn falls_back_to_first_url_when_no_play_marker() {
        let urls = vec![
            Value::String("https://a.example/1.mp4".into()),
            Value::String("https://b.example/2.mp4".into()),
        ];
        let (main, backups) = pick_play_urls(&urls).unwrap();
        assert_eq!(main, "https://a.example/1.mp4");
        assert_eq!(backups, vec!["https://b.example/2.mp4".to_string()]);
    }

    #[test]
    fn rejects_nonzero_status() {
        let err = parse_feed(br#"{"status_code":8,"aweme_list":[]}"#).unwrap_err();
        assert!(matches!(err, ApiError::StatusCode { code: 8, .. }));
    }

    #[test]
    fn matches_quality_classes() {
        assert_eq!(match_quality_class(1920, 1080), Some("1080P"));
        assert_eq!(match_quality_class(1080, 1920), Some("1080P"));
        assert_eq!(match_quality_class(720, 1280), Some("720P"));
        assert_eq!(match_quality_class(1440, 2560), Some("2K"));
        assert_eq!(match_quality_class(3840, 2160), Some("4K"));
        assert_eq!(match_quality_class(360, 640), None);
    }

    fn gear(name: &str, h265: i64, format: &str, w: u32, h: u32, size: i64) -> Value {
        json!({
            "gear_name": name,
            "is_h265": h265,
            "format": format,
            "play_addr": {
                "width": w,
                "height": h,
                "data_size": size,
                "url_list": [
                    format!("https://up.example/{name}.mp4"),
                    format!("https://v3-dy.example/aweme/v1/play/?gear={name}"),
                ],
            }
        })
    }

    fn aweme_with_gears(gears: Vec<Value>) -> Value {
        json!({
            "aweme_id": "111",
            "desc": "清晰度测试",
            "author": {
                "nickname": "作者B",
                "avatar_thumb": {"url_list": ["https://p.example/avatar.jpg"]}
            },
            "statistics": {"digg_count": 12, "comment_count": 3},
            "video": {
                "duration": 20000,
                "cover": {"url_list": ["https://p.example/cover.jpg"]},
                "play_addr": {
                    "width": 1280,
                    "height": 720,
                    "url_list": ["https://v3-dy.example/aweme/v1/play/?top=1"]
                },
                "bit_rate": gears
            }
        })
    }

    #[test]
    fn selects_smart_smallest_h264_at_least_540p() {
        let a = aweme_with_gears(vec![
            gear("normal_1080_0", 0, "mp4", 1920, 1080, 100),
            gear("normal_720_0", 0, "mp4", 1280, 720, 30),
            gear("normal_540_0", 0, "mp4", 960, 540, 10),
            gear("normal_1440_1", 1, "mp4", 2560, 1440, 50),
        ]);
        let it = parse_aweme(&a).unwrap();
        assert_eq!(it.likes, 12);
        assert_eq!(it.comments, 3);
        assert_eq!(it.cover, "https://p.example/cover.jpg");
        assert_eq!(it.author_avatar, "https://p.example/avatar.jpg");
        assert_eq!(
            it.qualities
                .iter()
                .map(|q| (q.name.as_str(), q.codec))
                .collect::<Vec<_>>(),
            vec![
                ("2K", VideoCodec::Hevc),
                ("1080P", VideoCodec::H264),
                ("720P", VideoCodec::H264),
                ("540P", VideoCodec::H264),
            ]
        );
        let q540 = it.qualities.iter().find(|q| q.name == "540P").unwrap();
        assert_eq!(q540.size, 10);
        assert_eq!(q540.width, 960);
        assert_eq!(q540.height, 540);
        assert!(q540.url.contains("aweme/v1/play"));
        assert_eq!(q540.backup_urls.len(), 1);

        // 智能：最小体积的 H.264 档（540P，size=10）
        assert_eq!(it.play_url, q540.url);
        assert_eq!(it.backup_urls, q540.backup_urls);
        let (url, backups, name) = it.select("智能", false).unwrap();
        assert_eq!(url, q540.url);
        assert_eq!(backups, q540.backup_urls);
        assert_eq!(name, "540P");

        // 指定 720P
        let q720 = it.qualities.iter().find(|q| q.name == "720P").unwrap();
        let (url, _, name) = it.select("720P", false).unwrap();
        assert_eq!(url, q720.url);
        assert_eq!(name, "720P");

        // 指定 2K（HEVC）：设备不支持时回退智能
        let q2k = it.qualities.iter().find(|q| q.name == "2K").unwrap();
        let (url, _, name) = it.select("2K", false).unwrap();
        assert_eq!(url, q540.url);
        assert_eq!(name, "540P");
        // 设备支持 HEVC 时可选 2K
        let (url, _, name) = it.select("2K", true).unwrap();
        assert_eq!(url, q2k.url);
        assert_eq!(name, "2K");
    }

    #[test]
    fn skips_dash_and_adapt_gears() {
        let dash = gear("normal_1080_dash", 0, "dash", 1920, 1080, 999);
        let adapt = gear("adapt_540_0", 0, "mp4", 960, 540, 888);
        let mut no_play_gear = gear("normal_480_0", 0, "mp4", 854, 480, 5);
        no_play_gear["play_addr"]["url_list"] = json!(["https://cdn.example/no-marker.mp4"]);
        let valid = gear("normal_720_0", 0, "mp4", 1280, 720, 20);

        let a = aweme_with_gears(vec![dash, adapt, no_play_gear, valid]);
        let it = parse_aweme(&a).unwrap();
        assert_eq!(
            it.qualities
                .iter()
                .map(|q| q.name.as_str())
                .collect::<Vec<_>>(),
            vec!["720P"]
        );

        // 没有任何可用档位：qualities 为空，回退顶层 play_addr
        let a = aweme_with_gears(vec![
            gear("normal_1080_dash", 0, "dash", 1920, 1080, 999),
            gear("adapt_540_0", 0, "mp4", 960, 540, 888),
        ]);
        let it = parse_aweme(&a).unwrap();
        assert!(it.qualities.is_empty());
        assert_eq!(it.play_url, "https://v3-dy.example/aweme/v1/play/?top=1");
        assert_eq!(it.width, 1280);
        assert_eq!(it.height, 720);
        let (url, _, name) = it.select("智能", false).unwrap();
        assert_eq!(url, "https://v3-dy.example/aweme/v1/play/?top=1");
        assert_eq!(name, "智能");
    }

    #[test]
    fn commerce_detection_marks() {
        assert!(is_commerce(&json!({"anchor_info": [{"type": 33}]})));
        assert!(!is_commerce(&json!({"anchor_info": [{"type": 5}]})));
        assert!(is_commerce(
            &json!({"anchor_info": [{"type": 5, "extra": "{\"ec_goods_id\": 1}"}]})
        ));
        assert!(is_commerce(&json!({"simple_promotions": "[{\"id\":1}]"})));
        assert!(!is_commerce(
            &json!({"commerce_info": {"is_x": false, "has_y": false}})
        ));
        assert!(is_commerce(&json!({"commerce_info": {"is_x": true}})));
        assert!(is_commerce(&json!({"is_star_atlas": true})));
        assert!(!is_commerce(&json!({"desc": "普通视频"})));
    }

    #[test]
    fn parses_interaction_fields() {
        // 真实 feed/detail 字段名：user_digged / collect_stat。
        let a = json!({
            "aweme_id": "7372484719365098803",
            "aweme_type": 68,
            "desc": "图文互动字段",
            "user_digged": 1,
            "collect_stat": 1,
            "author": {
                "nickname": "作者C",
                "uid": "1234567890",
                "sec_uid": "MS4wLjABAAAAsecuid",
                "follow_status": 2
            },
            "statistics": {"digg_count": 321, "comment_count": 7},
            "video": {
                "duration": 0,
                "play_addr": {
                    "width": 1080,
                    "height": 1440,
                    "url_list": ["https://v3-dy.example/aweme/v1/play/?video_id=68"]
                }
            }
        });
        let it = parse_aweme(&a).unwrap();
        assert_eq!(it.aweme_type, 68);
        assert_eq!(it.author_uid, "1234567890");
        assert_eq!(it.author_sec_uid, "MS4wLjABAAAAsecuid");
        assert_eq!(it.follow_status, 2);
        assert!(it.liked);
        assert!(it.saved);
        assert_eq!(it.likes, 321);
        assert_eq!(it.comments, 7);

        // author.uid 为数字时转字符串；user_digged/collect_stat 非 1 视为未点赞/未收藏。
        let b = json!({
            "aweme_id": "2",
            "aweme_type": 0,
            "user_digged": 0,
            "collect_stat": 2,
            "author": {"nickname": "作者D", "uid": 987654321i64, "follow_status": 1},
            "video": {
                "play_addr": {"url_list": ["https://v3-dy.example/aweme/v1/play/?video_id=2"]}
            }
        });
        let it = parse_aweme(&b).unwrap();
        assert_eq!(it.author_uid, "987654321");
        assert_eq!(it.author_sec_uid, "");
        assert_eq!(it.follow_status, 1);
        assert!(!it.liked);
        assert!(!it.saved);

        // 缺失互动/作者字段：false/0/空串。
        let c = json!({
            "aweme_id": "3",
            "video": {
                "play_addr": {"url_list": ["https://v3-dy.example/aweme/v1/play/?video_id=3"]}
            }
        });
        let it = parse_aweme(&c).unwrap();
        assert_eq!(it.aweme_type, 0);
        assert_eq!(it.author_uid, "");
        assert_eq!(it.author_sec_uid, "");
        assert_eq!(it.follow_status, 0);
        assert!(!it.liked);
        assert!(!it.saved);

        // 真实字段缺失时回退旧字段 digged/saved（向后兼容）。
        let d = json!({
            "aweme_id": "4",
            "digged": 1,
            "saved": 1,
            "video": {
                "play_addr": {"url_list": ["https://v3-dy.example/aweme/v1/play/?video_id=4"]}
            }
        });
        let it = parse_aweme(&d).unwrap();
        assert!(it.liked);
        assert!(it.saved);

        // 真实字段存在时优先于旧字段；接受 bool / 数字字符串形式的真值。
        let e = json!({
            "aweme_id": "5",
            "user_digged": 0,
            "digged": 1,
            "collect_stat": "1",
            "saved": 0,
            "video": {
                "play_addr": {"url_list": ["https://v3-dy.example/aweme/v1/play/?video_id=5"]}
            }
        });
        let it = parse_aweme(&e).unwrap();
        assert!(!it.liked);
        assert!(it.saved);

        let f = json!({
            "aweme_id": "6",
            "user_digged": true,
            "collect_stat": false,
            "video": {
                "play_addr": {"url_list": ["https://v3-dy.example/aweme/v1/play/?video_id=6"]}
            }
        });
        let it = parse_aweme(&f).unwrap();
        assert!(it.liked);
        assert!(!it.saved);
    }

    #[test]
    fn live_card_is_marked_without_video() {
        let raw = json!({
            "id_str": "42",
            "title": "直播标题",
            "owner": {
                "nickname": "主播A",
                "avatar_thumb": {"url_list": ["https://p.example/live-avatar.jpg"]}
            },
            "cover": {"url_list": ["https://p.example/live-cover.jpg"]}
        });
        let live = json!({
            "aweme_id": "live-1",
            "desc": "外层 desc",
            "author": {"nickname": "外层作者"},
            "cell_room": {"rawdata": raw.to_string()}
        });
        let it = parse_aweme(&live).unwrap();
        assert!(it.is_live);
        assert_eq!(it.live_room_id.as_deref(), Some("42"));
        assert_eq!(it.desc, "直播标题");
        assert_eq!(it.author, "主播A");
        assert_eq!(it.cover, "https://p.example/live-cover.jpg");
        assert_eq!(it.author_avatar, "https://p.example/live-avatar.jpg");
        assert!(it.play_url.is_empty());
        assert!(it.backup_urls.is_empty());
        assert!(it.qualities.is_empty());
        assert!(it.select("智能", true).is_none());

        // 推荐流保留直播卡片，但 is_ads 仍被丢弃
        let body = json!({
            "status_code": 0,
            "aweme_list": [
                live,
                {
                    "aweme_id": "live-ad",
                    "is_ads": true,
                    "cell_room": {"rawdata": "{\"id_str\":\"7\"}"}
                }
            ]
        });
        let items = parse_feed(body.to_string().as_bytes()).unwrap();
        assert_eq!(items.len(), 1);
        assert!(items[0].is_live);
    }
}
