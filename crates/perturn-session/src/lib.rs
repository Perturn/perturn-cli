//! SQLite-backed session persistence (WAL mode), branching conversation tree,
//! cursor pagination, compaction checkpoints, and read-only legacy `pi` JSONL import.

pub mod legacy;

use std::fs;
use std::path::Path;
use std::sync::Mutex;

use chrono::Utc;
use perturn_protocol::{Message, TokenUsage};
use rusqlite::{Connection, OptionalExtension as _, params};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

/// Summary metadata for listing and resuming sessions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSummary {
    pub id: Uuid,
    pub workspace_path: String,
    pub title: String,
    pub model: String,
    pub is_subagent: bool,
    pub parent_session_id: Option<Uuid>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

/// One persisted entry in a session's conversation tree.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionEntry {
    pub id: Uuid,
    pub session_id: Uuid,
    pub parent_entry_id: Option<Uuid>,
    pub seq: i64,
    pub message: Message,
    pub usage: Option<TokenUsage>,
    pub created_at_ms: i64,
}

/// Persisted compaction checkpoint recorded when older history is summarized.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompactionRecord {
    pub id: Uuid,
    pub session_id: Uuid,
    pub up_to_seq: i64,
    pub summary: String,
    pub bytes_saved: usize,
    pub created_at_ms: i64,
}

#[derive(Debug, Error)]
pub enum SessionError {
    #[error("session not found: {0}")]
    NotFound(Uuid),
    #[error("SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("serialization error: {0}")]
    Serde(#[from] serde_json::Error),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("storage lock poisoned")]
    LockPoisoned,
}

/// Thread-safe SQLite session store (`~/.perturn/sessions.db`).
pub struct SqliteSessionStore {
    conn: Mutex<Connection>,
}

impl SqliteSessionStore {
    /// Opens or creates a SQLite database at `path` with WAL mode and runs schema migrations.
    pub fn open(path: &Path) -> Result<Self, SessionError> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
            }
        }
        let conn = Connection::open(path)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.pragma_update(None, "busy_timeout", 5_000i64)?;
        Self::migrate(&conn)?;
        #[cfg(unix)]
        enforce_db_file_permissions(path);
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    /// Creates an in-memory SQLite store for tests.
    pub fn open_in_memory() -> Result<Self, SessionError> {
        let conn = Connection::open_in_memory()?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        Self::migrate(&conn)?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    fn migrate(conn: &Connection) -> Result<(), SessionError> {
        conn.execute_batch(
            r"
            CREATE TABLE IF NOT EXISTS sessions (
                id TEXT PRIMARY KEY,
                workspace_path TEXT NOT NULL,
                title TEXT NOT NULL,
                model TEXT NOT NULL,
                is_subagent INTEGER NOT NULL DEFAULT 0,
                parent_session_id TEXT,
                created_at_ms INTEGER NOT NULL,
                updated_at_ms INTEGER NOT NULL
            );

            CREATE INDEX IF NOT EXISTS idx_sessions_workspace_updated
                ON sessions (workspace_path, updated_at_ms DESC);

            CREATE TABLE IF NOT EXISTS entries (
                id TEXT PRIMARY KEY,
                session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
                parent_entry_id TEXT,
                seq INTEGER NOT NULL,
                message_json TEXT NOT NULL,
                usage_json TEXT,
                created_at_ms INTEGER NOT NULL
            );

            CREATE INDEX IF NOT EXISTS idx_entries_session_seq
                ON entries (session_id, seq ASC);

            CREATE TABLE IF NOT EXISTS compactions (
                id TEXT PRIMARY KEY,
                session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
                up_to_seq INTEGER NOT NULL,
                summary TEXT NOT NULL,
                bytes_saved INTEGER NOT NULL DEFAULT 0,
                created_at_ms INTEGER NOT NULL
            );
            ",
        )?;
        Ok(())
    }

    /// Creates a new session row and returns its summary.
    pub fn create_session(
        &self,
        workspace_path: &str,
        title: &str,
        model: &str,
        parent_session_id: Option<Uuid>,
    ) -> Result<SessionSummary, SessionError> {
        let id = Uuid::now_v7();
        let now_ms = Utc::now().timestamp_millis();
        let is_subagent = parent_session_id.is_some();
        let conn = self.conn.lock().map_err(|_| SessionError::LockPoisoned)?;
        conn.execute(
            "INSERT INTO sessions (id, workspace_path, title, model, is_subagent, parent_session_id, created_at_ms, updated_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                id.to_string(),
                workspace_path,
                title,
                model,
                i32::from(is_subagent),
                parent_session_id.map(|u| u.to_string()),
                now_ms,
                now_ms,
            ],
        )?;
        Ok(SessionSummary {
            id,
            workspace_path: workspace_path.to_string(),
            title: title.to_string(),
            model: model.to_string(),
            is_subagent,
            parent_session_id,
            created_at_ms: now_ms,
            updated_at_ms: now_ms,
        })
    }

    /// Fetches one session summary by ID.
    pub fn get_session(&self, id: Uuid) -> Result<Option<SessionSummary>, SessionError> {
        let conn = self.conn.lock().map_err(|_| SessionError::LockPoisoned)?;
        let row = conn
            .query_row(
                "SELECT id, workspace_path, title, model, is_subagent, parent_session_id, created_at_ms, updated_at_ms
                 FROM sessions WHERE id = ?1",
                params![id.to_string()],
                row_to_summary,
            )
            .optional()?;
        Ok(row)
    }

    /// Lists recent non-subagent sessions (optionally filtered to one workspace).
    pub fn list_sessions(
        &self,
        workspace_path: Option<&str>,
        limit: usize,
    ) -> Result<Vec<SessionSummary>, SessionError> {
        let conn = self.conn.lock().map_err(|_| SessionError::LockPoisoned)?;
        let lim = i64::try_from(limit).unwrap_or(50);
        let mut out = Vec::new();
        if let Some(ws) = workspace_path {
            let mut stmt = conn.prepare(
                "SELECT id, workspace_path, title, model, is_subagent, parent_session_id, created_at_ms, updated_at_ms
                 FROM sessions WHERE workspace_path = ?1 AND is_subagent = 0
                 ORDER BY updated_at_ms DESC LIMIT ?2",
            )?;
            let rows = stmt.query_map(params![ws, lim], row_to_summary)?;
            for r in rows {
                out.push(r?);
            }
        } else {
            let mut stmt = conn.prepare(
                "SELECT id, workspace_path, title, model, is_subagent, parent_session_id, created_at_ms, updated_at_ms
                 FROM sessions WHERE is_subagent = 0
                 ORDER BY updated_at_ms DESC LIMIT ?1",
            )?;
            let rows = stmt.query_map(params![lim], row_to_summary)?;
            for r in rows {
                out.push(r?);
            }
        }
        Ok(out)
    }

    /// Updates a session's title and bumps `updated_at_ms`.
    pub fn set_title(&self, session_id: Uuid, title: &str) -> Result<(), SessionError> {
        let now_ms = Utc::now().timestamp_millis();
        let conn = self.conn.lock().map_err(|_| SessionError::LockPoisoned)?;
        conn.execute(
            "UPDATE sessions SET title = ?1, updated_at_ms = ?2 WHERE id = ?3",
            params![title, now_ms, session_id.to_string()],
        )?;
        Ok(())
    }

    /// Appends one canonical message entry to `session_id` and returns the saved entry.
    pub fn append_message(
        &self,
        session_id: Uuid,
        message: &Message,
        usage: Option<&TokenUsage>,
    ) -> Result<SessionEntry, SessionError> {
        let now_ms = Utc::now().timestamp_millis();
        let id = Uuid::now_v7();
        let msg_json = serde_json::to_string(message)?;
        let usage_json = usage.map(serde_json::to_string).transpose()?;
        let conn = self.conn.lock().map_err(|_| SessionError::LockPoisoned)?;

        let prev: Option<(String, i64)> = conn
            .query_row(
                "SELECT id, seq FROM entries WHERE session_id = ?1 ORDER BY seq DESC LIMIT 1",
                params![session_id.to_string()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let (parent_entry_id, next_seq) = match prev {
            Some((pid, seq)) => (Uuid::parse_str(&pid).ok(), seq + 1),
            None => (None, 1),
        };

        conn.execute(
            "INSERT INTO entries (id, session_id, parent_entry_id, seq, message_json, usage_json, created_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                id.to_string(),
                session_id.to_string(),
                parent_entry_id.map(|u| u.to_string()),
                next_seq,
                msg_json,
                usage_json,
                now_ms,
            ],
        )?;
        conn.execute(
            "UPDATE sessions SET updated_at_ms = ?1 WHERE id = ?2",
            params![now_ms, session_id.to_string()],
        )?;

        Ok(SessionEntry {
            id,
            session_id,
            parent_entry_id,
            seq: next_seq,
            message: message.clone(),
            usage: usage.cloned(),
            created_at_ms: now_ms,
        })
    }

    /// Loads messages in sequence order with optional cursor pagination (`after_seq`, `limit`).
    pub fn list_entries(
        &self,
        session_id: Uuid,
        after_seq: Option<i64>,
        limit: Option<usize>,
    ) -> Result<Vec<SessionEntry>, SessionError> {
        let conn = self.conn.lock().map_err(|_| SessionError::LockPoisoned)?;
        let min_seq = after_seq.unwrap_or(0);
        let lim = limit.map_or(i64::MAX, |n| i64::try_from(n).unwrap_or(i64::MAX));
        let mut stmt = conn.prepare(
            "SELECT id, session_id, parent_entry_id, seq, message_json, usage_json, created_at_ms
             FROM entries WHERE session_id = ?1 AND seq > ?2
             ORDER BY seq ASC LIMIT ?3",
        )?;
        let rows = stmt.query_map(params![session_id.to_string(), min_seq, lim], |r| {
            let id_s: String = r.get(0)?;
            let sid_s: String = r.get(1)?;
            let parent_s: Option<String> = r.get(2)?;
            let seq: i64 = r.get(3)?;
            let msg_json: String = r.get(4)?;
            let usage_json: Option<String> = r.get(5)?;
            let created_at_ms: i64 = r.get(6)?;
            Ok((
                id_s,
                sid_s,
                parent_s,
                seq,
                msg_json,
                usage_json,
                created_at_ms,
            ))
        })?;

        let mut out = Vec::new();
        for row in rows {
            let (id_s, sid_s, parent_s, seq, msg_json, usage_json, created_at_ms) = row?;
            let message: Message = serde_json::from_str(&msg_json)?;
            let usage: Option<TokenUsage> = usage_json
                .as_deref()
                .map(serde_json::from_str)
                .transpose()?;
            out.push(SessionEntry {
                id: Uuid::parse_str(&id_s).unwrap_or_else(|_| Uuid::nil()),
                session_id: Uuid::parse_str(&sid_s).unwrap_or(session_id),
                parent_entry_id: parent_s.and_then(|p| Uuid::parse_str(&p).ok()),
                seq,
                message,
                usage,
                created_at_ms,
            });
        }
        Ok(out)
    }

    /// Forks an existing session up to `up_to_seq` into a brand-new independent session.
    pub fn fork_session(
        &self,
        source_id: Uuid,
        up_to_seq: Option<i64>,
        new_title: Option<&str>,
    ) -> Result<SessionSummary, SessionError> {
        let src = self
            .get_session(source_id)?
            .ok_or(SessionError::NotFound(source_id))?;
        let entries = self.list_entries(source_id, None, None)?;
        let title = new_title.map_or_else(|| format!("{} (fork)", src.title), ToString::to_string);
        let forked = self.create_session(&src.workspace_path, &title, &src.model, None)?;
        for entry in entries {
            if up_to_seq.is_some_and(|cap| entry.seq > cap) {
                break;
            }
            self.append_message(forked.id, &entry.message, entry.usage.as_ref())?;
        }
        Ok(forked)
    }

    /// Lists subagent child sessions spawned under `parent_session_id`.
    pub fn list_subagents(
        &self,
        parent_session_id: Uuid,
    ) -> Result<Vec<SessionSummary>, SessionError> {
        let conn = self.conn.lock().map_err(|_| SessionError::LockPoisoned)?;
        let mut stmt = conn.prepare(
            "SELECT id, workspace_path, title, model, is_subagent, parent_session_id, created_at_ms, updated_at_ms
             FROM sessions WHERE parent_session_id = ?1
             ORDER BY created_at_ms ASC",
        )?;
        let rows = stmt.query_map(params![parent_session_id.to_string()], row_to_summary)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Records a compaction checkpoint for `session_id` in the `compactions` table.
    pub fn record_compaction(
        &self,
        session_id: Uuid,
        up_to_seq: i64,
        summary: &str,
        bytes_saved: usize,
    ) -> Result<CompactionRecord, SessionError> {
        let id = Uuid::now_v7();
        let now_ms = Utc::now().timestamp_millis();
        let saved_i64 = i64::try_from(bytes_saved).unwrap_or(i64::MAX);
        let conn = self.conn.lock().map_err(|_| SessionError::LockPoisoned)?;
        conn.execute(
            "INSERT INTO compactions (id, session_id, up_to_seq, summary, bytes_saved, created_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                id.to_string(),
                session_id.to_string(),
                up_to_seq,
                summary,
                saved_i64,
                now_ms,
            ],
        )?;
        Ok(CompactionRecord {
            id,
            session_id,
            up_to_seq,
            summary: summary.to_string(),
            bytes_saved,
            created_at_ms: now_ms,
        })
    }

    /// Lists recorded compaction checkpoints for `session_id` in chronological order.
    pub fn list_compactions(
        &self,
        session_id: Uuid,
    ) -> Result<Vec<CompactionRecord>, SessionError> {
        let conn = self.conn.lock().map_err(|_| SessionError::LockPoisoned)?;
        let mut stmt = conn.prepare(
            "SELECT id, session_id, up_to_seq, summary, bytes_saved, created_at_ms
             FROM compactions WHERE session_id = ?1
             ORDER BY created_at_ms ASC",
        )?;
        let rows = stmt.query_map(params![session_id.to_string()], |r| {
            let id_s: String = r.get(0)?;
            let sid_s: String = r.get(1)?;
            let up_to_seq: i64 = r.get(2)?;
            let summary: String = r.get(3)?;
            let bytes_saved: i64 = r.get(4)?;
            let created_at_ms: i64 = r.get(5)?;
            Ok(CompactionRecord {
                id: Uuid::parse_str(&id_s).unwrap_or_else(|_| Uuid::nil()),
                session_id: Uuid::parse_str(&sid_s).unwrap_or(session_id),
                up_to_seq,
                summary,
                bytes_saved: usize::try_from(bytes_saved).unwrap_or(0),
                created_at_ms,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Deletes a session and cascades all entries and compactions.
    pub fn delete_session(&self, session_id: Uuid) -> Result<bool, SessionError> {
        let conn = self.conn.lock().map_err(|_| SessionError::LockPoisoned)?;
        let n = conn.execute(
            "DELETE FROM sessions WHERE id = ?1",
            params![session_id.to_string()],
        )?;
        Ok(n > 0)
    }
}

#[cfg(unix)]
fn enforce_db_file_permissions(db_path: &Path) {
    use std::ffi::OsString;
    use std::os::unix::fs::PermissionsExt as _;

    let mode = fs::Permissions::from_mode(0o600);
    let _ = fs::set_permissions(db_path, mode.clone());
    for suffix in ["-wal", "-shm"] {
        let mut raw = OsString::from(db_path.as_os_str());
        raw.push(suffix);
        let sidecar = std::path::PathBuf::from(raw);
        if sidecar.exists() {
            let _ = fs::set_permissions(&sidecar, mode.clone());
        }
    }
}

fn row_to_summary(r: &rusqlite::Row<'_>) -> rusqlite::Result<SessionSummary> {
    let id_s: String = r.get(0)?;
    let workspace_path: String = r.get(1)?;
    let title: String = r.get(2)?;
    let model: String = r.get(3)?;
    let is_sub: i32 = r.get(4)?;
    let parent_s: Option<String> = r.get(5)?;
    let created_at_ms: i64 = r.get(6)?;
    let updated_at_ms: i64 = r.get(7)?;
    Ok(SessionSummary {
        id: Uuid::parse_str(&id_s).unwrap_or_else(|_| Uuid::nil()),
        workspace_path,
        title,
        model,
        is_subagent: is_sub != 0,
        parent_session_id: parent_s.and_then(|s| Uuid::parse_str(&s).ok()),
        created_at_ms,
        updated_at_ms,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn sqlite_store_persists_paginates_and_forks_sessions() {
        let dir = tempdir().expect("tempdir");
        let db = dir.path().join("sessions.db");
        let store = SqliteSessionStore::open(&db).expect("open db");

        let s = store
            .create_session("/repo", "Initial task", "perturn/auto", None)
            .expect("create session");
        store
            .append_message(s.id, &Message::user_text("hello"), None)
            .expect("append 1");
        store
            .append_message(s.id, &Message::assistant_text("hi there"), None)
            .expect("append 2");
        store
            .append_message(s.id, &Message::user_text("next"), None)
            .expect("append 3");

        let page1 = store.list_entries(s.id, None, Some(2)).expect("page 1");
        assert_eq!(page1.len(), 2);
        assert_eq!(page1[0].seq, 1);
        assert_eq!(page1[1].seq, 2);

        let page2 = store.list_entries(s.id, Some(2), Some(10)).expect("page 2");
        assert_eq!(page2.len(), 1);
        assert_eq!(page2[0].seq, 3);

        let forked = store
            .fork_session(s.id, Some(2), Some("Forked branch"))
            .expect("fork");
        let forked_entries = store.list_entries(forked.id, None, None).expect("forked");
        assert_eq!(forked_entries.len(), 2);

        let sessions = store.list_sessions(Some("/repo"), 10).expect("list");
        assert_eq!(sessions.len(), 2);
    }
}
