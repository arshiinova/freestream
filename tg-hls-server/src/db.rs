use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Syncable movie record stored in every node's SQLite replica.
/// Contains zero bot tokens (only safe metadata + Telegram file_ids/message_ids).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct VideoRecord {
    pub id: String,
    pub title: String,
    pub duration_secs: f64,
    pub qualities: Vec<String>,
    pub languages: Vec<String>,
    pub manifest_json: String,
    pub updated_at_ms: i64,
    pub origin_node: String,
    pub deleted: bool,
    #[serde(default)]
    pub sync_seq: i64,
}

pub struct NodeDb {
    conn: Mutex<Connection>,
}

impl NodeDb {
    pub fn open(path: &Path) -> Result<Self, String> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                let _ = std::fs::create_dir_all(parent);
            }
        }
        let conn = Connection::open(path)
            .map_err(|e| format!("Failed to open SQLite DB {}: {e}", path.display()))?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             CREATE TABLE IF NOT EXISTS videos (
               id            TEXT PRIMARY KEY,
               title         TEXT NOT NULL,
               duration_secs REAL NOT NULL,
               qualities     TEXT NOT NULL,
               languages     TEXT NOT NULL,
               manifest_json TEXT NOT NULL,
               updated_at_ms INTEGER NOT NULL,
               origin_node   TEXT NOT NULL,
               deleted       INTEGER NOT NULL DEFAULT 0,
               sync_seq      INTEGER NOT NULL
             );
             CREATE INDEX IF NOT EXISTS idx_videos_seq ON videos(sync_seq);
             CREATE TABLE IF NOT EXISTS sync_state (
               peer_url   TEXT PRIMARY KEY,
               last_seq   INTEGER NOT NULL DEFAULT 0,
               last_ok_ms INTEGER NOT NULL DEFAULT 0
             );
             CREATE TABLE IF NOT EXISTS meta (
               key   TEXT PRIMARY KEY,
               value TEXT NOT NULL
             );",
        )
        .map_err(|e| format!("Failed to initialize SQLite schema: {e}"))?;

        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    pub fn open_in_memory() -> Result<Self, String> {
        let conn = Connection::open_in_memory()
            .map_err(|e| format!("Failed to open in-memory SQLite DB: {e}"))?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS videos (
               id            TEXT PRIMARY KEY,
               title         TEXT NOT NULL,
               duration_secs REAL NOT NULL,
               qualities     TEXT NOT NULL,
               languages     TEXT NOT NULL,
               manifest_json TEXT NOT NULL,
               updated_at_ms INTEGER NOT NULL,
               origin_node   TEXT NOT NULL,
               deleted       INTEGER NOT NULL DEFAULT 0,
               sync_seq      INTEGER NOT NULL
             );
             CREATE INDEX IF NOT EXISTS idx_videos_seq ON videos(sync_seq);
             CREATE TABLE IF NOT EXISTS sync_state (
               peer_url   TEXT PRIMARY KEY,
               last_seq   INTEGER NOT NULL DEFAULT 0,
               last_ok_ms INTEGER NOT NULL DEFAULT 0
             );
             CREATE TABLE IF NOT EXISTS meta (
               key   TEXT PRIMARY KEY,
               value TEXT NOT NULL
             );",
        )
        .map_err(|e| format!("Failed to initialize in-memory schema: {e}"))?;

        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    fn next_seq_locked(conn: &Connection) -> Result<i64, String> {
        let cur: i64 = conn
            .query_row(
                "SELECT value FROM meta WHERE key = 'local_seq'",
                [],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(|e| e.to_string())?
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        let next = cur + 1;
        conn.execute(
            "INSERT INTO meta (key, value) VALUES ('local_seq', ?1)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![next.to_string()],
        )
        .map_err(|e| e.to_string())?;
        Ok(next)
    }

    /// Last-Write-Wins (LWW) upsert. Returns Some(updated_record_with_local_seq) if applied,
    /// or None if an equal/newer local record already exists.
    pub fn upsert_lww(&self, rec: &VideoRecord) -> Result<Option<VideoRecord>, String> {
        let conn = self.conn.lock().map_err(|_| "DB lock poisoned".to_string())?;

        let existing: Option<(i64, String)> = conn
            .query_row(
                "SELECT updated_at_ms, origin_node FROM videos WHERE id = ?1",
                params![rec.id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(|e| e.to_string())?;

        if let Some((local_ts, local_origin)) = existing {
            let incoming_wins = rec.updated_at_ms > local_ts
                || (rec.updated_at_ms == local_ts && rec.origin_node > local_origin);
            if !incoming_wins {
                return Ok(None);
            }
        }

        let seq = Self::next_seq_locked(&conn)?;
        let q_json = serde_json::to_string(&rec.qualities).map_err(|e| e.to_string())?;
        let l_json = serde_json::to_string(&rec.languages).map_err(|e| e.to_string())?;

        conn.execute(
            "INSERT INTO videos
               (id, title, duration_secs, qualities, languages, manifest_json, updated_at_ms, origin_node, deleted, sync_seq)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
             ON CONFLICT(id) DO UPDATE SET
               title = excluded.title,
               duration_secs = excluded.duration_secs,
               qualities = excluded.qualities,
               languages = excluded.languages,
               manifest_json = excluded.manifest_json,
               updated_at_ms = excluded.updated_at_ms,
               origin_node = excluded.origin_node,
               deleted = excluded.deleted,
               sync_seq = excluded.sync_seq",
            params![
                rec.id,
                rec.title,
                rec.duration_secs,
                q_json,
                l_json,
                rec.manifest_json,
                rec.updated_at_ms,
                rec.origin_node,
                if rec.deleted { 1 } else { 0 },
                seq
            ],
        )
        .map_err(|e| format!("Failed to upsert video {}: {e}", rec.id))?;

        let mut stored = rec.clone();
        stored.sync_seq = seq;
        Ok(Some(stored))
    }

    pub fn mark_deleted(&self, id: &str, origin_node: &str) -> Result<Option<VideoRecord>, String> {
        let now = now_ms();
        let existing = self.get_record(id)?;
        let Some(mut rec) = existing else {
            return Ok(None);
        };
        rec.deleted = true;
        rec.updated_at_ms = now.max(rec.updated_at_ms + 1);
        rec.origin_node = origin_node.to_string();
        self.upsert_lww(&rec)
    }

    pub fn get_record(&self, id: &str) -> Result<Option<VideoRecord>, String> {
        let conn = self.conn.lock().map_err(|_| "DB lock poisoned".to_string())?;
        conn.query_row(
            "SELECT id, title, duration_secs, qualities, languages, manifest_json, updated_at_ms, origin_node, deleted, sync_seq
             FROM videos WHERE id = ?1",
            params![id],
            row_to_record,
        )
        .optional()
        .map_err(|e| e.to_string())
    }

    pub fn list_active(&self) -> Result<Vec<VideoRecord>, String> {
        let conn = self.conn.lock().map_err(|_| "DB lock poisoned".to_string())?;
        let mut stmt = conn
            .prepare(
                "SELECT id, title, duration_secs, qualities, languages, manifest_json, updated_at_ms, origin_node, deleted, sync_seq
                 FROM videos WHERE deleted = 0 ORDER BY title ASC",
            )
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([], row_to_record)
            .map_err(|e| e.to_string())?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(|e| e.to_string())?);
        }
        Ok(out)
    }

    /// Returns all records (including tombstones) changed strictly after `since_seq`, ordered by `sync_seq`.
    pub fn changes_since(&self, since_seq: i64, limit: usize) -> Result<Vec<VideoRecord>, String> {
        let conn = self.conn.lock().map_err(|_| "DB lock poisoned".to_string())?;
        let mut stmt = conn
            .prepare(
                "SELECT id, title, duration_secs, qualities, languages, manifest_json, updated_at_ms, origin_node, deleted, sync_seq
                 FROM videos WHERE sync_seq > ?1 ORDER BY sync_seq ASC LIMIT ?2",
            )
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map(params![since_seq, limit as i64], row_to_record)
            .map_err(|e| e.to_string())?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(|e| e.to_string())?);
        }
        Ok(out)
    }

    pub fn current_seq(&self) -> Result<i64, String> {
        let conn = self.conn.lock().map_err(|_| "DB lock poisoned".to_string())?;
        Ok(conn
            .query_row(
                "SELECT value FROM meta WHERE key = 'local_seq'",
                [],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(|e| e.to_string())?
            .and_then(|s| s.parse().ok())
            .unwrap_or(0))
    }

    pub fn active_count(&self) -> Result<usize, String> {
        let conn = self.conn.lock().map_err(|_| "DB lock poisoned".to_string())?;
        let n: i64 = conn
            .query_row("SELECT COUNT(*) FROM videos WHERE deleted = 0", [], |r| r.get(0))
            .map_err(|e| e.to_string())?;
        Ok(n as usize)
    }

    pub fn peer_last_seq(&self, peer_url: &str) -> Result<i64, String> {
        let conn = self.conn.lock().map_err(|_| "DB lock poisoned".to_string())?;
        Ok(conn
            .query_row(
                "SELECT last_seq FROM sync_state WHERE peer_url = ?1",
                params![peer_url],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| e.to_string())?
            .unwrap_or(0))
    }

    pub fn set_peer_last_seq(&self, peer_url: &str, last_seq: i64) -> Result<(), String> {
        let conn = self.conn.lock().map_err(|_| "DB lock poisoned".to_string())?;
        conn.execute(
            "INSERT INTO sync_state (peer_url, last_seq, last_ok_ms)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(peer_url) DO UPDATE SET
               last_seq = excluded.last_seq,
               last_ok_ms = excluded.last_ok_ms",
            params![peer_url, last_seq, now_ms()],
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    }
}

fn row_to_record(row: &rusqlite::Row<'_>) -> rusqlite::Result<VideoRecord> {
    let q_str: String = row.get(3)?;
    let l_str: String = row.get(4)?;
    let deleted_int: i64 = row.get(8)?;
    Ok(VideoRecord {
        id: row.get(0)?,
        title: row.get(1)?,
        duration_secs: row.get(2)?,
        qualities: serde_json::from_str(&q_str).unwrap_or_default(),
        languages: serde_json::from_str(&l_str).unwrap_or_default(),
        manifest_json: row.get(5)?,
        updated_at_ms: row.get(6)?,
        origin_node: row.get(7)?,
        deleted: deleted_int != 0,
        sync_seq: row.get(9)?,
    })
}

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_millis() as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_rec(id: &str, title: &str, ts: i64, origin: &str) -> VideoRecord {
        VideoRecord {
            id: id.into(),
            title: title.into(),
            duration_secs: 60.0,
            qualities: vec!["720p".into()],
            languages: vec!["hin".into()],
            manifest_json: r#"{"id":"m1","title":"T","duration_secs":60,"segment_secs":10,"video":[],"audio":[],"subs":[]}"#.into(),
            updated_at_ms: ts,
            origin_node: origin.into(),
            deleted: false,
            sync_seq: 0,
        }
    }

    #[test]
    fn lww_ignores_older_and_applies_newer_records() {
        let db = NodeDb::open_in_memory().unwrap();
        let a = db.upsert_lww(&mk_rec("m1", "Old Title", 100, "node1")).unwrap();
        assert!(a.is_some());
        assert_eq!(a.unwrap().sync_seq, 1);

        // Older update must be rejected.
        let older = db.upsert_lww(&mk_rec("m1", "Stale Title", 50, "node2")).unwrap();
        assert!(older.is_none());
        assert_eq!(db.get_record("m1").unwrap().unwrap().title, "Old Title");

        // Newer update wins and bumps local seq.
        let newer = db.upsert_lww(&mk_rec("m1", "New Title", 200, "node2")).unwrap();
        assert_eq!(newer.unwrap().sync_seq, 2);
        assert_eq!(db.get_record("m1").unwrap().unwrap().title, "New Title");
    }

    #[test]
    fn delta_query_returns_tombstones_after_seq() {
        let db = NodeDb::open_in_memory().unwrap();
        db.upsert_lww(&mk_rec("m1", "Movie 1", 100, "n1")).unwrap();
        db.upsert_lww(&mk_rec("m2", "Movie 2", 110, "n1")).unwrap();
        db.mark_deleted("m1", "n1").unwrap();

        let active = db.list_active().unwrap();
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].id, "m2");

        let changes = db.changes_since(2, 100).unwrap();
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].id, "m1");
        assert!(changes[0].deleted);
    }
}
