use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{Context, Result};
use rusqlite::{params, Connection, OptionalExtension};
use screen_spy_proto::SegmentInfo;

use crate::util::{set_private_dir, set_private_file};

/// Local segment index and retention policy. One SQLite file beside the
/// segments; the media itself stays plain files for easy export.
pub struct Store {
    segments_dir: PathBuf,
    conn: Mutex<Connection>,
}

impl Store {
    pub fn open(root: &Path) -> Result<Self> {
        let segments_dir = root.join("segments");
        std::fs::create_dir_all(&segments_dir)
            .with_context(|| format!("creating {}", segments_dir.display()))?;
        set_private_dir(root)?;
        set_private_dir(&segments_dir)?;

        let db_path = root.join("index.sqlite");
        let conn =
            Connection::open(&db_path).with_context(|| format!("opening {}", db_path.display()))?;
        conn.execute_batch(
            r#"
            PRAGMA journal_mode = WAL;
            PRAGMA synchronous = NORMAL;
            CREATE TABLE IF NOT EXISTS segments (
                name        TEXT PRIMARY KEY,
                path        TEXT NOT NULL,
                started_ms  INTEGER NOT NULL,
                ended_ms    INTEGER NOT NULL,
                bytes       INTEGER NOT NULL,
                duration_ms INTEGER NOT NULL,
                width       INTEGER NOT NULL,
                height      INTEGER NOT NULL,
                fps         REAL NOT NULL,
                has_audio   INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS segments_started ON segments(started_ms DESC);
            CREATE TABLE IF NOT EXISTS events (
                id      INTEGER PRIMARY KEY AUTOINCREMENT,
                ts_ms   INTEGER NOT NULL,
                level   TEXT NOT NULL,
                message TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS events_ts ON events(ts_ms DESC);
            "#,
        )?;
        let store = Self {
            segments_dir,
            conn: Mutex::new(conn),
        };
        // SQLite creates -wal/-shm beside the database.
        for name in ["index.sqlite", "index.sqlite-wal", "index.sqlite-shm"] {
            let p = root.join(name);
            if p.exists() {
                let _ = set_private_file(&p);
            }
        }
        Ok(store)
    }

    pub fn segments_dir(&self) -> &Path {
        &self.segments_dir
    }

    pub fn insert_segment(&self, info: &SegmentInfo) -> Result<()> {
        let path = self.segments_dir.join(&info.name);
        let conn = self.conn.lock().unwrap();
        conn.execute(
            r#"
            INSERT INTO segments
                (name, path, started_ms, ended_ms, bytes, duration_ms, width, height, fps, has_audio)
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
            ON CONFLICT(name) DO UPDATE SET
                path = excluded.path,
                ended_ms = excluded.ended_ms,
                bytes = excluded.bytes,
                duration_ms = excluded.duration_ms,
                has_audio = excluded.has_audio
            "#,
            params![
                info.name,
                path.to_string_lossy(),
                info.started_ms as i64,
                info.ended_ms as i64,
                info.bytes as i64,
                info.duration_ms as i64,
                info.width as i64,
                info.height as i64,
                info.fps as f64,
                i64::from(info.has_audio),
            ],
        )?;
        Ok(())
    }

    pub fn list_segments(&self, limit: usize) -> Result<Vec<SegmentInfo>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            r#"
            SELECT name, started_ms, ended_ms, bytes, duration_ms, width, height, fps, has_audio
            FROM segments ORDER BY started_ms DESC LIMIT ?1
            "#,
        )?;
        let rows = stmt.query_map(params![limit as i64], |row| {
            Ok(SegmentInfo {
                name: row.get(0)?,
                started_ms: row.get::<_, i64>(1)? as u64,
                ended_ms: row.get::<_, i64>(2)? as u64,
                bytes: row.get::<_, i64>(3)? as u64,
                duration_ms: row.get::<_, i64>(4)? as u64,
                width: row.get::<_, i64>(5)? as u32,
                height: row.get::<_, i64>(6)? as u32,
                fps: row.get::<_, f64>(7)? as f32,
                has_audio: row.get::<_, i64>(8)? != 0,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Resolve a segment name to its file, refusing anything that is not a
    /// plain file directly inside the segments directory.
    pub fn find_segment(&self, name: &str) -> Result<Option<(PathBuf, u64)>> {
        if !screen_spy_proto::valid_segment_name(name) {
            return Ok(None);
        }
        let conn = self.conn.lock().unwrap();
        let row: Option<(String, i64)> = conn
            .query_row(
                "SELECT path, bytes FROM segments WHERE name = ?1",
                params![name],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        drop(conn);
        let Some((path, bytes)) = row else {
            return Ok(None);
        };
        let path = PathBuf::from(path);
        if path.parent() != Some(self.segments_dir.as_path()) {
            return Ok(None);
        }
        if !path.is_file() {
            return Ok(None);
        }
        Ok(Some((path, bytes.max(0) as u64)))
    }

    pub fn stats(&self) -> Result<(u64, u64)> {
        let conn = self.conn.lock().unwrap();
        let count: i64 = conn.query_row("SELECT COUNT(*) FROM segments", [], |r| r.get(0))?;
        let bytes: i64 =
            conn.query_row("SELECT COALESCE(SUM(bytes), 0) FROM segments", [], |r| {
                r.get(0)
            })?;
        Ok((count as u64, bytes.max(0) as u64))
    }

    pub fn add_event(&self, ts_ms: u64, level: &str, message: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO events (ts_ms, level, message) VALUES (?1, ?2, ?3)",
            params![ts_ms as i64, level, message],
        )?;
        Ok(())
    }

    #[allow(dead_code)]
    pub fn recent_events(&self, limit: usize) -> Result<Vec<(u64, String, String)>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt =
            conn.prepare("SELECT ts_ms, level, message FROM events ORDER BY ts_ms DESC LIMIT ?1")?;
        let rows = stmt.query_map(params![limit as i64], |row| {
            Ok((
                row.get::<_, i64>(0)? as u64,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Delete segments past the age limit and, if still over budget, oldest
    /// first until the total fits. Returns removed segment names.
    pub fn sweep(&self, retention_days: u32, max_bytes: u64, now_ms: u64) -> Result<Vec<String>> {
        let cutoff = now_ms.saturating_sub(u64::from(retention_days) * 86_400_000);
        let rows: Vec<(String, String, u64, u64)> = {
            let conn = self.conn.lock().unwrap();
            let mut stmt = conn.prepare(
                "SELECT name, path, started_ms, bytes FROM segments ORDER BY started_ms ASC",
            )?;
            let mapped = stmt.query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)? as u64,
                    row.get::<_, i64>(3)? as u64,
                ))
            })?;
            mapped.collect::<Result<Vec<_>, _>>()?
        };

        let mut total: u64 = rows.iter().map(|(_, _, _, b)| *b).sum();
        let mut removed = Vec::new();
        for (name, path, started_ms, bytes) in rows {
            let too_old = started_ms < cutoff;
            let over_budget = total > max_bytes;
            if !too_old && !over_budget {
                continue;
            }
            if let Err(err) = std::fs::remove_file(&path) {
                tracing::warn!(segment = %name, error = %err, "retention: could not delete file");
                continue;
            }
            let conn = self.conn.lock().unwrap();
            conn.execute("DELETE FROM segments WHERE name = ?1", params![name])?;
            drop(conn);
            total = total.saturating_sub(bytes);
            removed.push(name);
        }

        // Keep the event table from growing without bound.
        {
            let conn = self.conn.lock().unwrap();
            conn.execute(
                "DELETE FROM events WHERE id NOT IN (SELECT id FROM events ORDER BY ts_ms DESC LIMIT 10000)",
                [],
            )?;
        }
        Ok(removed)
    }
}

#[cfg(any(test, feature = "test-support"))]
pub(crate) mod tests {
    use super::*;

    struct TempDir(std::path::PathBuf);

    impl TempDir {
        fn new() -> Self {
            static SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "screen-spy-store-test-{}-{}",
                std::process::id(),
                SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &std::path::Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn sample(name: &str, started_ms: u64, bytes: u64) -> SegmentInfo {
        SegmentInfo {
            name: name.into(),
            started_ms,
            ended_ms: started_ms + 60_000,
            bytes,
            duration_ms: 60_000,
            width: 1280,
            height: 720,
            fps: 1.0,
            has_audio: true,
        }
    }

    #[cfg_attr(test, test)]
    fn insert_list_find_and_sweep() {
        let tmp = TempDir::new();
        let store = Store::open(tmp.path()).unwrap();

        for (i, name) in ["a.webm", "b.webm", "c.webm"].iter().enumerate() {
            let info = sample(name, 1_000 + i as u64 * 1_000, 100);
            let file = store.segments_dir().join(name);
            std::fs::write(&file, vec![0u8; 100]).unwrap();
            store.insert_segment(&info).unwrap();
        }
        assert_eq!(store.list_segments(10).unwrap().len(), 3);
        assert_eq!(store.stats().unwrap(), (3, 300));
        let (path, bytes) = store.find_segment("b.webm").unwrap().unwrap();
        assert!(path.ends_with("b.webm"));
        assert_eq!(bytes, 100);
        assert!(store.find_segment("../b.webm").unwrap().is_none());
        assert!(store.find_segment("nope.webm").unwrap().is_none());

        // Age sweep: keep 1 day; all three are ancient relative to `now`.
        let removed = store.sweep(1, u64::MAX, 10_000_000_000).unwrap();
        assert_eq!(removed.len(), 3);
        assert_eq!(store.stats().unwrap(), (0, 0));
    }

    #[cfg_attr(test, test)]
    fn budget_sweep_drops_oldest_first() {
        let tmp = TempDir::new();
        let store = Store::open(tmp.path()).unwrap();
        for (i, name) in ["old.webm", "mid.webm", "new.webm"].iter().enumerate() {
            let info = sample(name, 1_000 + i as u64 * 1_000, 100);
            std::fs::write(store.segments_dir().join(name), vec![0u8; 100]).unwrap();
            store.insert_segment(&info).unwrap();
        }
        let removed = store.sweep(365, 250, 100_000).unwrap();
        assert_eq!(removed, vec!["old.webm"]);
        assert_eq!(store.stats().unwrap(), (2, 200));
    }

    #[cfg_attr(test, test)]
    fn events_are_recorded() {
        let tmp = TempDir::new();
        let store = Store::open(tmp.path()).unwrap();
        store.add_event(5, "info", "hello").unwrap();
        let events = store.recent_events(10).unwrap();
        assert_eq!(events[0], (5, "info".to_string(), "hello".to_string()));
    }

    #[cfg(feature = "test-support")]
    pub(crate) fn cases() -> Vec<(&'static str, fn())> {
        vec![
            ("insert_list_find_and_sweep", insert_list_find_and_sweep),
            (
                "budget_sweep_drops_oldest_first",
                budget_sweep_drops_oldest_first,
            ),
            ("events_are_recorded", events_are_recorded),
        ]
    }
}
