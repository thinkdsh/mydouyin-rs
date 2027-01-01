use serde_json::Value;

use crate::http::ApiError;

pub const FEED_PATH: &str = "/aweme/v1/web/tab/feed/";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeedItem {
    pub id: String,
    pub desc: String,
    pub author: String,
    pub play_url: String,
    pub backup_urls: Vec<String>,
    pub duration_ms: i64,
    pub width: u32,
    pub height: u32,
}

/// "智能" 初版：在 `play_addr.url_list` 中优先取含 `aweme/v1/play` 的地址为主地址，其余为备份。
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
        let Some(id) = a.get("aweme_id").and_then(Value::as_str) else {
            continue;
        };
        let Some(video) = a.get("video") else {
            continue;
        };
        let Some(play_addr) = video.get("play_addr") else {
            continue;
        };
        let Some(url_list) = play_addr.get("url_list").and_then(Value::as_array) else {
            continue;
        };
        let Some((play_url, backup_urls)) = pick_play_urls(url_list) else {
            continue;
        };
        let author = a
            .pointer("/author/nickname")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        out.push(FeedItem {
            id: id.to_string(),
            desc: a
                .get("desc")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            author,
            play_url,
            backup_urls,
            duration_ms: video.get("duration").and_then(Value::as_i64).unwrap_or(0),
            width: play_addr.get("width").and_then(Value::as_u64).unwrap_or(0) as u32,
            height: play_addr.get("height").and_then(Value::as_u64).unwrap_or(0) as u32,
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
