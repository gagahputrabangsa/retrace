use std::fs;
use std::path::Path;
use std::str::FromStr;

use rusqlite::{Connection, OptionalExtension, params};

use crate::error::{Result, RetraceError};

const PRAGMAS_SQL: &str = r#"
PRAGMA journal_mode = WAL;
PRAGMA foreign_keys = ON;
PRAGMA busy_timeout = 5000;
"#;

const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS sessions (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    command     TEXT NOT NULL,
    started_at  INTEGER NOT NULL, -- Unix timestamp in milliseconds
    ended_at    INTEGER,
    exit_code   INTEGER
);

CREATE TABLE IF NOT EXISTS checkpoints (
    id             INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id     INTEGER REFERENCES sessions(id) ON DELETE SET NULL,
    parent_id      INTEGER REFERENCES checkpoints(id) ON DELETE SET NULL,
    kind           TEXT NOT NULL CHECK (kind IN ('pre-run', 'auto-burst', 'manual', 'pre-rollback', 'post-run')),
    message        TEXT,
    created_at     INTEGER NOT NULL, -- Unix timestamp in milliseconds
    files_added    INTEGER NOT NULL DEFAULT 0,
    files_modified INTEGER NOT NULL DEFAULT 0,
    files_deleted  INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS blobs (
    blake3_hash    TEXT PRIMARY KEY,
    size           INTEGER NOT NULL,
    storage_kind   TEXT NOT NULL CHECK (storage_kind IN ('cow', 'cas')),
    rel_store_path TEXT NOT NULL,
    created_at     INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS file_entries (
    checkpoint_id INTEGER NOT NULL REFERENCES checkpoints(id) ON DELETE CASCADE,
    rel_path      TEXT NOT NULL,     -- Forward-slash normalized relative path
    blake3_hash   TEXT REFERENCES blobs(blake3_hash) ON DELETE RESTRICT,
    size          INTEGER NOT NULL DEFAULT 0,
    mtime_ns      INTEGER NOT NULL DEFAULT 0,
    unix_mode     INTEGER NOT NULL DEFAULT 420, -- 0644 octal
    is_binary     INTEGER NOT NULL DEFAULT 0,   -- 0 or 1
    is_deleted    INTEGER NOT NULL DEFAULT 0,   -- 0 or 1
    PRIMARY KEY (checkpoint_id, rel_path)
);

CREATE INDEX IF NOT EXISTS idx_checkpoints_created_at ON checkpoints(created_at DESC);
CREATE INDEX IF NOT EXISTS idx_file_entries_hash ON file_entries(blake3_hash);
"#;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckpointKind {
    PreRun,
    AutoBurst,
    Manual,
    PreRollback,
    PostRun,
}

impl CheckpointKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PreRun => "pre-run",
            Self::AutoBurst => "auto-burst",
            Self::Manual => "manual",
            Self::PreRollback => "pre-rollback",
            Self::PostRun => "post-run",
        }
    }
}

impl FromStr for CheckpointKind {
    type Err = RetraceError;

    fn from_str(s: &str) -> Result<Self> {
        match s {
            "pre-run" => Ok(Self::PreRun),
            "auto-burst" => Ok(Self::AutoBurst),
            "manual" => Ok(Self::Manual),
            "pre-rollback" => Ok(Self::PreRollback),
            "post-run" => Ok(Self::PostRun),
            other => Err(RetraceError::InvalidCheckpointKind(other.to_string())),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StorageKind {
    Cow,
    Cas,
}

impl StorageKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Cow => "cow",
            Self::Cas => "cas",
        }
    }
}

impl FromStr for StorageKind {
    type Err = RetraceError;

    fn from_str(s: &str) -> Result<Self> {
        match s {
            "cow" => Ok(Self::Cow),
            "cas" => Ok(Self::Cas),
            other => Err(RetraceError::InvalidStorageKind(other.to_string())),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Session {
    pub id: i64,
    pub command: String,
    pub started_at: i64,
    pub ended_at: Option<i64>,
    pub exit_code: Option<i32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Checkpoint {
    pub id: i64,
    pub session_id: Option<i64>,
    pub parent_id: Option<i64>,
    pub kind: CheckpointKind,
    pub message: Option<String>,
    pub created_at: i64,
    pub files_added: i64,
    pub files_modified: i64,
    pub files_deleted: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Blob {
    pub blake3_hash: String,
    pub size: i64,
    pub storage_kind: StorageKind,
    pub rel_store_path: String,
    pub created_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileEntry {
    pub checkpoint_id: i64,
    pub rel_path: String,
    pub blake3_hash: Option<String>,
    pub size: i64,
    pub mtime_ns: i64,
    pub unix_mode: i64,
    pub is_binary: bool,
    pub is_deleted: bool,
}

pub struct Database {
    conn: Connection,
}

impl Database {
    /// Open or create the SQLite metadata database at `path`, applying required pragmas and schema.
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path)?;
        Self::init(conn)
    }

    /// Open an in-memory SQLite database (useful for tests).
    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        Self::init(conn)
    }

    fn init(conn: Connection) -> Result<Self> {
        conn.execute_batch(PRAGMAS_SQL)?;
        conn.execute_batch(SCHEMA_SQL)?;
        Ok(Self { conn })
    }

    pub fn connection(&self) -> &Connection {
        &self.conn
    }

    pub fn connection_mut(&mut self) -> &mut Connection {
        &mut self.conn
    }

    // --- Sessions ---

    pub fn create_session(&self, command: &str, started_at: i64) -> Result<i64> {
        self.conn.execute(
            "INSERT INTO sessions (command, started_at) VALUES (?1, ?2)",
            params![command, started_at],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn finish_session(&self, id: i64, ended_at: i64, exit_code: i32) -> Result<()> {
        self.conn.execute(
            "UPDATE sessions SET ended_at = ?1, exit_code = ?2 WHERE id = ?3",
            params![ended_at, exit_code, id],
        )?;
        Ok(())
    }

    pub fn get_session(&self, id: i64) -> Result<Option<Session>> {
        let session = self
            .conn
            .query_row(
                "SELECT id, command, started_at, ended_at, exit_code FROM sessions WHERE id = ?1",
                params![id],
                |row| {
                    Ok(Session {
                        id: row.get(0)?,
                        command: row.get(1)?,
                        started_at: row.get(2)?,
                        ended_at: row.get(3)?,
                        exit_code: row.get(4)?,
                    })
                },
            )
            .optional()?;
        Ok(session)
    }

    // --- Checkpoints ---

    pub fn create_checkpoint(
        &self,
        session_id: Option<i64>,
        parent_id: Option<i64>,
        kind: CheckpointKind,
        message: Option<&str>,
        created_at: i64,
    ) -> Result<i64> {
        self.conn.execute(
            "INSERT INTO checkpoints (session_id, parent_id, kind, message, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![session_id, parent_id, kind.as_str(), message, created_at],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn update_checkpoint_counts(
        &self,
        id: i64,
        files_added: i64,
        files_modified: i64,
        files_deleted: i64,
    ) -> Result<()> {
        self.conn.execute(
            "UPDATE checkpoints
             SET files_added = ?1, files_modified = ?2, files_deleted = ?3
             WHERE id = ?4",
            params![files_added, files_modified, files_deleted, id],
        )?;
        Ok(())
    }

    pub fn get_checkpoint(&self, id: i64) -> Result<Option<Checkpoint>> {
        let row = self
            .conn
            .query_row(
                "SELECT id, session_id, parent_id, kind, message, created_at,
                        files_added, files_modified, files_deleted
                 FROM checkpoints
                 WHERE id = ?1",
                params![id],
                map_checkpoint_row,
            )
            .optional()?;
        match row {
            Some(parsed) => Ok(Some(parsed?)),
            None => Ok(None),
        }
    }

    pub fn get_latest_checkpoint(&self) -> Result<Option<Checkpoint>> {
        let row = self
            .conn
            .query_row(
                "SELECT id, session_id, parent_id, kind, message, created_at,
                        files_added, files_modified, files_deleted
                 FROM checkpoints
                 ORDER BY id DESC
                 LIMIT 1",
                [],
                map_checkpoint_row,
            )
            .optional()?;
        match row {
            Some(parsed) => Ok(Some(parsed?)),
            None => Ok(None),
        }
    }

    pub fn list_checkpoints(&self, limit: usize) -> Result<Vec<Checkpoint>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, session_id, parent_id, kind, message, created_at,
                    files_added, files_modified, files_deleted
             FROM checkpoints
             ORDER BY created_at DESC, id DESC
             LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit as i64], map_checkpoint_row)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row??);
        }
        Ok(out)
    }

    pub fn delete_checkpoint(&self, id: i64) -> Result<bool> {
        let affected = self
            .conn
            .execute("DELETE FROM checkpoints WHERE id = ?1", params![id])?;
        Ok(affected > 0)
    }

    // --- Blobs ---

    pub fn insert_blob(&self, blob: &Blob) -> Result<()> {
        self.conn.execute(
            "INSERT OR IGNORE INTO blobs (blake3_hash, size, storage_kind, rel_store_path, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                blob.blake3_hash,
                blob.size,
                blob.storage_kind.as_str(),
                blob.rel_store_path,
                blob.created_at
            ],
        )?;
        Ok(())
    }

    pub fn get_blob(&self, blake3_hash: &str) -> Result<Option<Blob>> {
        let row = self
            .conn
            .query_row(
                "SELECT blake3_hash, size, storage_kind, rel_store_path, created_at
                 FROM blobs
                 WHERE blake3_hash = ?1",
                params![blake3_hash],
                |r| {
                    let kind_str: String = r.get(2)?;
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)?,
                        kind_str,
                        r.get::<_, String>(3)?,
                        r.get::<_, i64>(4)?,
                    ))
                },
            )
            .optional()?;
        match row {
            Some((blake3_hash, size, kind_str, rel_store_path, created_at)) => Ok(Some(Blob {
                blake3_hash,
                size,
                storage_kind: StorageKind::from_str(&kind_str)?,
                rel_store_path,
                created_at,
            })),
            None => Ok(None),
        }
    }

    pub fn blob_exists(&self, blake3_hash: &str) -> Result<bool> {
        let exists: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM blobs WHERE blake3_hash = ?1)",
            params![blake3_hash],
            |row| row.get(0),
        )?;
        Ok(exists)
    }

    pub fn delete_blob(&self, blake3_hash: &str) -> Result<bool> {
        let affected = self.conn.execute(
            "DELETE FROM blobs WHERE blake3_hash = ?1",
            params![blake3_hash],
        )?;
        Ok(affected > 0)
    }

    // --- File entries ---

    pub fn upsert_file_entry(&self, entry: &FileEntry) -> Result<()> {
        self.conn.execute(
            "INSERT INTO file_entries (
                 checkpoint_id, rel_path, blake3_hash, size, mtime_ns,
                 unix_mode, is_binary, is_deleted
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(checkpoint_id, rel_path) DO UPDATE SET
                 blake3_hash = excluded.blake3_hash,
                 size = excluded.size,
                 mtime_ns = excluded.mtime_ns,
                 unix_mode = excluded.unix_mode,
                 is_binary = excluded.is_binary,
                 is_deleted = excluded.is_deleted",
            params![
                entry.checkpoint_id,
                entry.rel_path,
                entry.blake3_hash,
                entry.size,
                entry.mtime_ns,
                entry.unix_mode,
                i64::from(entry.is_binary),
                i64::from(entry.is_deleted),
            ],
        )?;
        Ok(())
    }

    pub fn insert_file_entries(&mut self, entries: &[FileEntry]) -> Result<()> {
        let tx = self.conn.transaction()?;
        {
            let mut stmt = tx.prepare(
                "INSERT INTO file_entries (
                     checkpoint_id, rel_path, blake3_hash, size, mtime_ns,
                     unix_mode, is_binary, is_deleted
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                 ON CONFLICT(checkpoint_id, rel_path) DO UPDATE SET
                     blake3_hash = excluded.blake3_hash,
                     size = excluded.size,
                     mtime_ns = excluded.mtime_ns,
                     unix_mode = excluded.unix_mode,
                     is_binary = excluded.is_binary,
                     is_deleted = excluded.is_deleted",
            )?;
            for entry in entries {
                stmt.execute(params![
                    entry.checkpoint_id,
                    entry.rel_path,
                    entry.blake3_hash,
                    entry.size,
                    entry.mtime_ns,
                    entry.unix_mode,
                    i64::from(entry.is_binary),
                    i64::from(entry.is_deleted),
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn get_file_entry(&self, checkpoint_id: i64, rel_path: &str) -> Result<Option<FileEntry>> {
        let entry = self
            .conn
            .query_row(
                "SELECT checkpoint_id, rel_path, blake3_hash, size, mtime_ns,
                        unix_mode, is_binary, is_deleted
                 FROM file_entries
                 WHERE checkpoint_id = ?1 AND rel_path = ?2",
                params![checkpoint_id, rel_path],
                map_file_entry_row,
            )
            .optional()?;
        Ok(entry)
    }

    pub fn get_file_entries(&self, checkpoint_id: i64) -> Result<Vec<FileEntry>> {
        let mut stmt = self.conn.prepare(
            "SELECT checkpoint_id, rel_path, blake3_hash, size, mtime_ns,
                    unix_mode, is_binary, is_deleted
             FROM file_entries
             WHERE checkpoint_id = ?1
             ORDER BY rel_path ASC",
        )?;
        let rows = stmt.query_map(params![checkpoint_id], map_file_entry_row)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }
}

fn map_checkpoint_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Result<Checkpoint>> {
    let kind_str: String = row.get(3)?;
    let parsed_kind = CheckpointKind::from_str(&kind_str);
    let id = row.get(0)?;
    let session_id = row.get(1)?;
    let parent_id = row.get(2)?;
    let message = row.get(4)?;
    let created_at = row.get(5)?;
    let files_added = row.get(6)?;
    let files_modified = row.get(7)?;
    let files_deleted = row.get(8)?;

    Ok(parsed_kind.map(|kind| Checkpoint {
        id,
        session_id,
        parent_id,
        kind,
        message,
        created_at,
        files_added,
        files_modified,
        files_deleted,
    }))
}

fn map_file_entry_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<FileEntry> {
    let is_binary: i64 = row.get(6)?;
    let is_deleted: i64 = row.get(7)?;
    Ok(FileEntry {
        checkpoint_id: row.get(0)?,
        rel_path: row.get(1)?,
        blake3_hash: row.get(2)?,
        size: row.get(3)?,
        mtime_ns: row.get(4)?,
        unix_mode: row.get(5)?,
        is_binary: is_binary != 0,
        is_deleted: is_deleted != 0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn open_initializes_wal_foreign_keys_and_busy_timeout() {
        let dir = TempDir::new().expect("tempdir");
        let db = Database::open(&dir.path().join("meta.db")).expect("open db");

        let journal_mode: String = db
            .connection()
            .query_row("PRAGMA journal_mode;", [], |r| r.get(0))
            .expect("journal_mode");
        let foreign_keys: i64 = db
            .connection()
            .query_row("PRAGMA foreign_keys;", [], |r| r.get(0))
            .expect("foreign_keys");
        let busy_timeout: i64 = db
            .connection()
            .query_row("PRAGMA busy_timeout;", [], |r| r.get(0))
            .expect("busy_timeout");

        assert_eq!(journal_mode.to_lowercase(), "wal");
        assert_eq!(foreign_keys, 1);
        assert_eq!(busy_timeout, 5000);
    }

    #[test]
    fn full_crud_and_foreign_key_constraints() {
        let dir = TempDir::new().expect("tempdir");
        let mut db = Database::open(&dir.path().join("meta.db")).expect("open db");

        let session_id = db
            .create_session("cargo test", 1_000)
            .expect("create session");
        db.finish_session(session_id, 2_000, 0)
            .expect("finish session");
        let session = db
            .get_session(session_id)
            .expect("get session")
            .expect("exists");
        assert_eq!(session.command, "cargo test");
        assert_eq!(session.ended_at, Some(2_000));
        assert_eq!(session.exit_code, Some(0));

        let cp1 = db
            .create_checkpoint(
                Some(session_id),
                None,
                CheckpointKind::PreRun,
                Some("baseline"),
                1_100,
            )
            .expect("create cp1");
        let cp2 = db
            .create_checkpoint(
                Some(session_id),
                Some(cp1),
                CheckpointKind::Manual,
                Some("after edit"),
                1_500,
            )
            .expect("create cp2");
        db.update_checkpoint_counts(cp2, 1, 2, 0)
            .expect("update counts");

        let latest = db.get_latest_checkpoint().expect("latest").expect("exists");
        assert_eq!(latest.id, cp2);
        assert_eq!(latest.files_added, 1);
        assert_eq!(latest.files_modified, 2);
        assert_eq!(latest.files_deleted, 0);

        let listed = db.list_checkpoints(10).expect("list checkpoints");
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0].id, cp2);
        assert_eq!(listed[1].id, cp1);

        let blob = Blob {
            blake3_hash: "abc123".to_string(),
            size: 42,
            storage_kind: StorageKind::Cow,
            rel_store_path: "objects/cow/abc123".to_string(),
            created_at: 1_200,
        };
        db.insert_blob(&blob).expect("insert blob");
        assert!(db.blob_exists("abc123").expect("blob exists"));
        assert_eq!(db.get_blob("abc123").expect("get blob"), Some(blob));

        let entries = vec![
            FileEntry {
                checkpoint_id: cp1,
                rel_path: "src/main.rs".to_string(),
                blake3_hash: Some("abc123".to_string()),
                size: 42,
                mtime_ns: 999,
                unix_mode: 0o644,
                is_binary: false,
                is_deleted: false,
            },
            FileEntry {
                checkpoint_id: cp1,
                rel_path: "deleted.txt".to_string(),
                blake3_hash: None,
                size: 0,
                mtime_ns: 0,
                unix_mode: 0o644,
                is_binary: false,
                is_deleted: true,
            },
        ];
        db.insert_file_entries(&entries).expect("insert entries");

        let fetched = db.get_file_entries(cp1).expect("get entries");
        assert_eq!(fetched.len(), 2);
        assert_eq!(fetched[0].rel_path, "deleted.txt");
        assert!(fetched[0].is_deleted);
        assert_eq!(fetched[1].rel_path, "src/main.rs");

        // ON DELETE RESTRICT prevents deleting a blob still referenced by file_entries.
        assert!(db.delete_blob("abc123").is_err());

        // Deleting checkpoint cascades to file_entries.
        assert!(db.delete_checkpoint(cp1).expect("delete cp1"));
        assert!(
            db.get_file_entries(cp1)
                .expect("entries after cascade")
                .is_empty()
        );

        // Now blob can be deleted.
        assert!(db.delete_blob("abc123").expect("delete blob"));
        assert!(!db.blob_exists("abc123").expect("blob exists after delete"));
    }
}
