//! SQLite persistence of the queue, the states and the chunk progress.
//!
//! One connection behind a mutex. Every call is short, so the engine can call
//! it from async code without a thread hop.

use std::path::Path;
use std::sync::{Mutex, MutexGuard};

use rusqlite::{params, Connection, OptionalExtension};

use crate::error::Result;
use crate::model::{ChunkState, DownloadState, DownloadTask, UNKNOWN_END};
use crate::util::now_secs;

const SCHEMA: &str = r#"
PRAGMA journal_mode = WAL;
PRAGMA foreign_keys = ON;

CREATE TABLE IF NOT EXISTS downloads (
    id               TEXT PRIMARY KEY,
    url              TEXT NOT NULL,
    output_path      TEXT NOT NULL,
    file_name        TEXT NOT NULL,
    total_bytes      INTEGER,
    downloaded_bytes INTEGER NOT NULL DEFAULT 0,
    state            TEXT NOT NULL,
    error            TEXT,
    resumable        INTEGER NOT NULL DEFAULT 0,
    output_is_custom INTEGER NOT NULL DEFAULT 0,
    sha256_expected  TEXT,
    sha256_actual    TEXT,
    title            TEXT,
    thumbnail        TEXT,
    created_at       INTEGER NOT NULL,
    updated_at       INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS chunks (
    download_id TEXT NOT NULL,
    idx         INTEGER NOT NULL,
    start_byte  INTEGER NOT NULL,
    end_byte    INTEGER NOT NULL,
    downloaded  INTEGER NOT NULL,
    PRIMARY KEY (download_id, idx),
    FOREIGN KEY (download_id) REFERENCES downloads(id) ON DELETE CASCADE
);

CREATE INDEX IF NOT EXISTS idx_downloads_state ON downloads(state);
"#;

fn encode_end(end: u64) -> i64 {
    if end == UNKNOWN_END {
        -1
    } else {
        end as i64
    }
}

fn decode_end(value: i64) -> u64 {
    if value < 0 {
        UNKNOWN_END
    } else {
        value as u64
    }
}

/// The persistent queue.
pub struct Store {
    conn: Mutex<Connection>,
}

impl Store {
    /// Open or create the database file.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let conn = Connection::open(path)?;
        let store = Self {
            conn: Mutex::new(conn),
        };
        store.migrate()?;
        Ok(store)
    }

    /// In-memory database, for tests and for a stateless run.
    pub fn in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        let store = Self {
            conn: Mutex::new(conn),
        };
        store.migrate()?;
        Ok(store)
    }

    fn migrate(&self) -> Result<()> {
        self.conn().execute_batch(SCHEMA)?;
        Ok(())
    }

    fn conn(&self) -> MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(|poison| poison.into_inner())
    }

    /// Insert or replace a task and all of its chunk rows.
    pub fn upsert(&self, task: &DownloadTask) -> Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        tx.execute(
            "INSERT INTO downloads (
                id, url, output_path, file_name, total_bytes, downloaded_bytes, state, error,
                resumable, output_is_custom, sha256_expected, sha256_actual, title, thumbnail,
                created_at, updated_at
             ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16)
             ON CONFLICT(id) DO UPDATE SET
                url = excluded.url,
                output_path = excluded.output_path,
                file_name = excluded.file_name,
                total_bytes = excluded.total_bytes,
                downloaded_bytes = excluded.downloaded_bytes,
                state = excluded.state,
                error = excluded.error,
                resumable = excluded.resumable,
                output_is_custom = excluded.output_is_custom,
                sha256_expected = excluded.sha256_expected,
                sha256_actual = excluded.sha256_actual,
                title = excluded.title,
                thumbnail = excluded.thumbnail,
                updated_at = excluded.updated_at",
            params![
                task.id,
                task.url,
                task.output_path,
                task.file_name,
                task.total_bytes.map(|v| v as i64),
                task.downloaded_bytes as i64,
                task.state.as_str(),
                task.error,
                task.resumable as i64,
                task.output_is_custom as i64,
                task.sha256_expected,
                task.sha256_actual,
                task.title,
                task.thumbnail,
                task.created_at,
                task.updated_at,
            ],
        )?;
        tx.execute(
            "DELETE FROM chunks WHERE download_id = ?1",
            params![task.id],
        )?;
        {
            let mut stmt = tx.prepare(
                "INSERT INTO chunks (download_id, idx, start_byte, end_byte, downloaded)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
            )?;
            for chunk in &task.chunks {
                stmt.execute(params![
                    task.id,
                    chunk.index as i64,
                    chunk.start as i64,
                    encode_end(chunk.end),
                    chunk.downloaded as i64,
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Load one task.
    pub fn get(&self, id: &str) -> Result<Option<DownloadTask>> {
        let conn = self.conn();
        let task = conn
            .query_row(
                "SELECT id, url, output_path, file_name, total_bytes, downloaded_bytes, state,
                        error, resumable, output_is_custom, sha256_expected, sha256_actual,
                        title, thumbnail, created_at, updated_at
                 FROM downloads WHERE id = ?1",
                params![id],
                row_to_task,
            )
            .optional()?;
        let mut task = match task {
            Some(task) => task,
            None => return Ok(None),
        };
        task.chunks = load_chunks(&conn, &task.id)?;
        Ok(Some(task))
    }

    /// All tasks, newest first.
    pub fn list(&self) -> Result<Vec<DownloadTask>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT id, url, output_path, file_name, total_bytes, downloaded_bytes, state,
                    error, resumable, output_is_custom, sha256_expected, sha256_actual,
                    title, thumbnail, created_at, updated_at
             FROM downloads ORDER BY created_at DESC, id DESC",
        )?;
        let rows = stmt.query_map([], row_to_task)?;
        let mut tasks: Vec<DownloadTask> = rows.collect::<rusqlite::Result<Vec<_>>>()?;
        drop(stmt);
        for task in tasks.iter_mut() {
            task.chunks = load_chunks(&conn, &task.id)?;
        }
        Ok(tasks)
    }

    /// Tasks in one state.
    pub fn list_by_state(&self, state: DownloadState) -> Result<Vec<DownloadTask>> {
        Ok(self
            .list()?
            .into_iter()
            .filter(|t| t.state == state)
            .collect())
    }

    /// Set only the state and the error message.
    pub fn set_state(&self, id: &str, state: DownloadState, error: Option<&str>) -> Result<()> {
        self.conn().execute(
            "UPDATE downloads SET state = ?2, error = ?3, updated_at = ?4 WHERE id = ?1",
            params![id, state.as_str(), error, now_secs()],
        )?;
        Ok(())
    }

    /// Save progress counters without touching the chunk rows.
    pub fn update_progress(&self, id: &str, downloaded: u64, total: Option<u64>) -> Result<()> {
        self.conn().execute(
            "UPDATE downloads SET downloaded_bytes = ?2, total_bytes = ?3, updated_at = ?4
             WHERE id = ?1",
            params![id, downloaded as i64, total.map(|v| v as i64), now_secs()],
        )?;
        Ok(())
    }

    /// Save the chunk rows only.
    pub fn update_chunks(&self, id: &str, chunks: &[ChunkState]) -> Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        tx.execute("DELETE FROM chunks WHERE download_id = ?1", params![id])?;
        {
            let mut stmt = tx.prepare(
                "INSERT INTO chunks (download_id, idx, start_byte, end_byte, downloaded)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
            )?;
            for chunk in chunks {
                stmt.execute(params![
                    id,
                    chunk.index as i64,
                    chunk.start as i64,
                    encode_end(chunk.end),
                    chunk.downloaded as i64,
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Remove a task and its chunks.
    pub fn delete(&self, id: &str) -> Result<()> {
        let conn = self.conn();
        conn.execute("DELETE FROM chunks WHERE download_id = ?1", params![id])?;
        conn.execute("DELETE FROM downloads WHERE id = ?1", params![id])?;
        Ok(())
    }

    /// After a restart, nothing is running: mark the busy tasks as paused and
    /// return how many rows changed.
    pub fn recover_interrupted(&self) -> Result<usize> {
        let changed = self.conn().execute(
            "UPDATE downloads SET state = 'paused', updated_at = ?1
             WHERE state IN ('queued', 'fetching_metadata', 'downloading')",
            params![now_secs()],
        )?;
        Ok(changed)
    }
}

fn row_to_task(row: &rusqlite::Row<'_>) -> rusqlite::Result<DownloadTask> {
    let state_text: String = row.get(6)?;
    let state = DownloadState::parse(&state_text).unwrap_or(DownloadState::Failed);
    let total: Option<i64> = row.get(4)?;
    Ok(DownloadTask {
        id: row.get(0)?,
        url: row.get(1)?,
        output_path: row.get(2)?,
        file_name: row.get(3)?,
        total_bytes: total.map(|v| v as u64),
        downloaded_bytes: row.get::<_, i64>(5)? as u64,
        state,
        error: row.get(7)?,
        resumable: row.get::<_, i64>(8)? != 0,
        output_is_custom: row.get::<_, i64>(9)? != 0,
        sha256_expected: row.get(10)?,
        sha256_actual: row.get(11)?,
        title: row.get(12)?,
        thumbnail: row.get(13)?,
        created_at: row.get(14)?,
        updated_at: row.get(15)?,
        chunks: Vec::new(),
    })
}

fn load_chunks(conn: &Connection, id: &str) -> Result<Vec<ChunkState>> {
    let mut stmt = conn.prepare(
        "SELECT idx, start_byte, end_byte, downloaded FROM chunks
         WHERE download_id = ?1 ORDER BY idx ASC",
    )?;
    let rows = stmt.query_map(params![id], |row| {
        Ok(ChunkState {
            index: row.get::<_, i64>(0)? as u32,
            start: row.get::<_, i64>(1)? as u64,
            end: decode_end(row.get::<_, i64>(2)?),
            downloaded: row.get::<_, i64>(3)? as u64,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chunk::split_chunks;

    fn sample() -> DownloadTask {
        let mut task = DownloadTask::new("dl-1", "https://example.com/a.bin", "/tmp/a.bin");
        task.total_bytes = Some(300);
        task.chunks = split_chunks(300, 3);
        task
    }

    #[test]
    fn insert_and_read_back() {
        let store = Store::in_memory().unwrap();
        let task = sample();
        store.upsert(&task).unwrap();

        let loaded = store.get("dl-1").unwrap().unwrap();
        assert_eq!(loaded.url, task.url);
        assert_eq!(loaded.output_path, task.output_path);
        assert_eq!(loaded.file_name, "a.bin");
        assert_eq!(loaded.total_bytes, Some(300));
        assert_eq!(loaded.state, DownloadState::Queued);
        assert_eq!(loaded.chunks.len(), 3);
        assert_eq!(loaded.chunks[1].start, 100);
        assert_eq!(loaded.chunks[2].end, 299);
        assert!(store.get("missing").unwrap().is_none());
    }

    #[test]
    fn state_transitions_are_persisted() {
        let store = Store::in_memory().unwrap();
        let mut task = sample();
        store.upsert(&task).unwrap();

        for state in [
            DownloadState::FetchingMetadata,
            DownloadState::Downloading,
            DownloadState::Paused,
            DownloadState::Queued,
            DownloadState::Downloading,
            DownloadState::Completed,
        ] {
            assert!(
                task.state.can_transition_to(state),
                "{:?} -> {:?}",
                task.state,
                state
            );
            task.state = state;
            task.updated_at = now_secs();
            store.upsert(&task).unwrap();
            assert_eq!(store.get("dl-1").unwrap().unwrap().state, state);
        }
    }

    #[test]
    fn failed_keeps_reason_and_can_retry() {
        let store = Store::in_memory().unwrap();
        let mut task = sample();
        task.state = DownloadState::Downloading;
        store.upsert(&task).unwrap();
        store
            .set_state("dl-1", DownloadState::Failed, Some("connection reset"))
            .unwrap();
        let loaded = store.get("dl-1").unwrap().unwrap();
        assert_eq!(loaded.state, DownloadState::Failed);
        assert_eq!(loaded.error.as_deref(), Some("connection reset"));
        assert!(loaded.state.can_transition_to(DownloadState::Queued));
    }

    #[test]
    fn chunk_progress_survives_reload() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("queue.sqlite");
        {
            let store = Store::open(&db).unwrap();
            let mut task = sample();
            task.state = DownloadState::Downloading;
            task.chunks[0].downloaded = 100;
            task.chunks[1].downloaded = 40;
            task.downloaded_bytes = 140;
            store.upsert(&task).unwrap();
        }
        let store = Store::open(&db).unwrap();
        let loaded = store.get("dl-1").unwrap().unwrap();
        assert_eq!(loaded.downloaded_bytes, 140);
        assert_eq!(loaded.chunks[0].downloaded, 100);
        assert!(loaded.chunks[0].is_complete());
        assert_eq!(loaded.chunks[1].downloaded, 40);
        assert_eq!(loaded.chunks[2].downloaded, 0);
    }

    #[test]
    fn unbounded_chunk_roundtrip() {
        let store = Store::in_memory().unwrap();
        let mut task = sample();
        task.total_bytes = None;
        task.chunks = vec![ChunkState {
            index: 0,
            start: 0,
            end: UNKNOWN_END,
            downloaded: 10,
        }];
        store.upsert(&task).unwrap();
        let loaded = store.get("dl-1").unwrap().unwrap();
        assert!(loaded.chunks[0].is_unbounded());
        assert_eq!(loaded.total_bytes, None);
    }

    #[test]
    fn update_chunks_and_progress_keep_state() {
        let store = Store::in_memory().unwrap();
        let mut task = sample();
        task.state = DownloadState::Downloading;
        store.upsert(&task).unwrap();

        store.update_chunks("dl-1", &split_chunks(300, 2)).unwrap();
        store.update_progress("dl-1", 42, Some(300)).unwrap();

        let loaded = store.get("dl-1").unwrap().unwrap();
        assert_eq!(loaded.chunks.len(), 2);
        assert_eq!(loaded.downloaded_bytes, 42);
        assert_eq!(loaded.state, DownloadState::Downloading);
    }

    #[test]
    fn list_is_newest_first_and_delete_cleans_chunks() {
        let store = Store::in_memory().unwrap();
        let mut older = sample();
        older.id = "old".into();
        older.created_at = 1_000;
        let mut newer = sample();
        newer.id = "new".into();
        newer.created_at = 2_000;
        store.upsert(&older).unwrap();
        store.upsert(&newer).unwrap();

        let ids: Vec<String> = store.list().unwrap().into_iter().map(|t| t.id).collect();
        assert_eq!(ids, vec!["new".to_string(), "old".to_string()]);

        store.delete("new").unwrap();
        assert!(store.get("new").unwrap().is_none());
        assert_eq!(store.list().unwrap().len(), 1);
    }

    #[test]
    fn recover_marks_busy_tasks_as_paused() {
        let store = Store::in_memory().unwrap();
        let mut a = sample();
        a.id = "a".into();
        a.state = DownloadState::Downloading;
        let mut b = sample();
        b.id = "b".into();
        b.state = DownloadState::Completed;
        let mut c = sample();
        c.id = "c".into();
        c.state = DownloadState::FetchingMetadata;
        store.upsert(&a).unwrap();
        store.upsert(&b).unwrap();
        store.upsert(&c).unwrap();

        assert_eq!(store.recover_interrupted().unwrap(), 2);
        assert_eq!(
            store.get("a").unwrap().unwrap().state,
            DownloadState::Paused
        );
        assert_eq!(
            store.get("c").unwrap().unwrap().state,
            DownloadState::Paused
        );
        assert_eq!(
            store.get("b").unwrap().unwrap().state,
            DownloadState::Completed
        );
    }

    #[test]
    fn custom_output_flag_roundtrip() {
        let store = Store::in_memory().unwrap();
        let mut task = sample();
        task.output_is_custom = true;
        task.sha256_expected = Some("abc".into());
        task.title = Some("A title".into());
        task.thumbnail = Some("https://example.com/t.jpg".into());
        store.upsert(&task).unwrap();
        let loaded = store.get("dl-1").unwrap().unwrap();
        assert!(loaded.output_is_custom);
        assert_eq!(loaded.sha256_expected.as_deref(), Some("abc"));
        assert_eq!(loaded.title.as_deref(), Some("A title"));
        assert_eq!(
            loaded.thumbnail.as_deref(),
            Some("https://example.com/t.jpg")
        );
    }
}
