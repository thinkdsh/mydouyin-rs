//! 观看历史（SQLite）：记录进度与续播位置。

use std::path::Path;

use rusqlite::{params, Connection, OptionalExtension};

pub const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS watch_history (
    aweme_id TEXT PRIMARY KEY,
    title TEXT NOT NULL DEFAULT '',
    author TEXT NOT NULL DEFAULT '',
    cover TEXT NOT NULL DEFAULT '',
    position_ms INTEGER NOT NULL DEFAULT 0,
    duration_ms INTEGER NOT NULL DEFAULT 0,
    watched_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_watch_history_watched_at ON watch_history(watched_at DESC);
"#;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryEntry {
    pub aweme_id: String,
    pub title: String,
    pub author: String,
    pub cover: String,
    pub position_ms: i64,
    pub duration_ms: i64,
    pub watched_at: i64,
}

#[derive(Debug)]
pub enum HistoryError {
    Sqlite(rusqlite::Error),
    Io(std::io::Error),
}

impl std::fmt::Display for HistoryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            HistoryError::Sqlite(e) => write!(f, "sqlite: {e}"),
            HistoryError::Io(e) => write!(f, "io: {e}"),
        }
    }
}
impl std::error::Error for HistoryError {}
impl From<rusqlite::Error> for HistoryError {
    fn from(e: rusqlite::Error) -> Self {
        HistoryError::Sqlite(e)
    }
}
impl From<std::io::Error> for HistoryError {
    fn from(e: std::io::Error) -> Self {
        HistoryError::Io(e)
    }
}

pub struct HistoryStore {
    conn: Connection,
}

impl HistoryStore {
    pub fn open(path: &Path) -> Result<Self, HistoryError> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let conn = Connection::open(path)?;
        conn.execute_batch(SCHEMA)?;
        Ok(Self { conn })
    }

    pub fn open_in_memory() -> Result<Self, HistoryError> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch(SCHEMA)?;
        Ok(Self { conn })
    }

    pub fn upsert_progress(&self, e: &HistoryEntry) -> Result<(), HistoryError> {
        self.conn.execute(
            "INSERT INTO watch_history (aweme_id, title, author, cover, position_ms, duration_ms, watched_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(aweme_id) DO UPDATE SET
                 title=excluded.title,
                 author=excluded.author,
                 cover=excluded.cover,
                 position_ms=excluded.position_ms,
                 duration_ms=excluded.duration_ms,
                 watched_at=excluded.watched_at",
            params![
                e.aweme_id,
                e.title,
                e.author,
                e.cover,
                e.position_ms,
                e.duration_ms,
                e.watched_at,
            ],
        )?;
        Ok(())
    }

    pub fn get(&self, aweme_id: &str) -> Result<Option<HistoryEntry>, HistoryError> {
        let entry = self
            .conn
            .query_row(
                "SELECT aweme_id, title, author, cover, position_ms, duration_ms, watched_at
                 FROM watch_history WHERE aweme_id = ?1",
                params![aweme_id],
                row_to_entry,
            )
            .optional()?;
        Ok(entry)
    }

    pub fn recent(&self, limit: u32) -> Result<Vec<HistoryEntry>, HistoryError> {
        let mut stmt = self.conn.prepare(
            "SELECT aweme_id, title, author, cover, position_ms, duration_ms, watched_at
             FROM watch_history ORDER BY watched_at DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit as i64], row_to_entry)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn remove(&self, aweme_id: &str) -> Result<(), HistoryError> {
        self.conn.execute(
            "DELETE FROM watch_history WHERE aweme_id = ?1",
            params![aweme_id],
        )?;
        Ok(())
    }

    pub fn clear(&self) -> Result<(), HistoryError> {
        self.conn.execute("DELETE FROM watch_history", [])?;
        Ok(())
    }
}

fn row_to_entry(row: &rusqlite::Row<'_>) -> rusqlite::Result<HistoryEntry> {
    Ok(HistoryEntry {
        aweme_id: row.get(0)?,
        title: row.get(1)?,
        author: row.get(2)?,
        cover: row.get(3)?,
        position_ms: row.get(4)?,
        duration_ms: row.get(5)?,
        watched_at: row.get(6)?,
    })
}

/// 续播位置：有记录且 5s < position < duration-5s 时返回 position，否则 0。
/// `duration_ms <= 0`（时长未知）时只要 position > 5s 即返回 position。
pub fn resume_position_ms(entry: Option<&HistoryEntry>) -> i64 {
    let Some(e) = entry else { return 0 };
    if e.position_ms > 5_000 && (e.duration_ms <= 0 || e.position_ms < e.duration_ms - 5_000) {
        e.position_ms
    } else {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn entry(id: &str, pos: i64, dur: i64, at: i64) -> HistoryEntry {
        HistoryEntry {
            aweme_id: id.into(),
            title: format!("标题-{id}"),
            author: "作者".into(),
            cover: format!("https://p.example/{id}.jpg"),
            position_ms: pos,
            duration_ms: dur,
            watched_at: at,
        }
    }

    fn temp_db(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "mydouyin-history-test-{}-{}",
            std::process::id(),
            name
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir.join("history.db")
    }

    #[test]
    fn upsert_updates_existing_row() {
        let store = HistoryStore::open_in_memory().unwrap();
        store
            .upsert_progress(&entry("a1", 1000, 10000, 10))
            .unwrap();
        let got = store.get("a1").unwrap().unwrap();
        assert_eq!(got.position_ms, 1000);
        assert_eq!(got.watched_at, 10);

        let mut updated = entry("a1", 6000, 10000, 20);
        updated.title = "新标题".into();
        store.upsert_progress(&updated).unwrap();
        let got = store.get("a1").unwrap().unwrap();
        assert_eq!(got, updated);
        assert_eq!(store.recent(10).unwrap().len(), 1);
    }

    #[test]
    fn recent_orders_by_time_and_respects_limit() {
        let store = HistoryStore::open_in_memory().unwrap();
        store.upsert_progress(&entry("a", 1, 10000, 100)).unwrap();
        store.upsert_progress(&entry("b", 1, 10000, 300)).unwrap();
        store.upsert_progress(&entry("c", 1, 10000, 200)).unwrap();
        let all = store.recent(10).unwrap();
        assert_eq!(
            all.iter().map(|e| e.aweme_id.as_str()).collect::<Vec<_>>(),
            vec!["b", "c", "a"]
        );
        let top2 = store.recent(2).unwrap();
        assert_eq!(
            top2.iter().map(|e| e.aweme_id.as_str()).collect::<Vec<_>>(),
            vec!["b", "c"]
        );
        assert!(store.recent(0).unwrap().is_empty());
    }

    #[test]
    fn remove_and_clear() {
        let store = HistoryStore::open_in_memory().unwrap();
        store.upsert_progress(&entry("a", 1, 10000, 100)).unwrap();
        store.upsert_progress(&entry("b", 1, 10000, 200)).unwrap();
        store.remove("a").unwrap();
        assert!(store.get("a").unwrap().is_none());
        assert!(store.get("b").unwrap().is_some());
        store.remove("missing").unwrap();
        store.clear().unwrap();
        assert!(store.recent(10).unwrap().is_empty());
    }

    #[test]
    fn file_store_persists_across_reopen() {
        let path = temp_db("persist");
        {
            let store = HistoryStore::open(&path).unwrap();
            store
                .upsert_progress(&entry("a1", 12345, 60000, 777))
                .unwrap();
        }
        let store = HistoryStore::open(&path).unwrap();
        let got = store.get("a1").unwrap().unwrap();
        assert_eq!(got.position_ms, 12345);
        assert_eq!(got.duration_ms, 60000);
        assert_eq!(got.watched_at, 777);
        assert_eq!(got.title, "标题-a1");
        drop(store);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn resume_position_boundaries() {
        assert_eq!(resume_position_ms(None), 0);
        // <= 5s 不续播
        assert_eq!(resume_position_ms(Some(&entry("x", 5000, 10000, 0))), 0);
        assert_eq!(resume_position_ms(Some(&entry("x", 0, 10000, 0))), 0);
        // 中间位置续播
        assert_eq!(resume_position_ms(Some(&entry("x", 5001, 20000, 0))), 5001);
        // 末尾 5s 内不续播
        assert_eq!(resume_position_ms(Some(&entry("x", 15000, 20000, 0))), 0);
        assert_eq!(resume_position_ms(Some(&entry("x", 19999, 20000, 0))), 0);
        assert_eq!(
            resume_position_ms(Some(&entry("x", 14999, 20000, 0))),
            14999
        );
        // 时长未知：position > 5s 即续播
        assert_eq!(resume_position_ms(Some(&entry("x", 9000, 0, 0))), 9000);
        assert_eq!(resume_position_ms(Some(&entry("x", 4000, 0, 0))), 0);
    }
}
