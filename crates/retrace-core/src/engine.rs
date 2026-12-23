use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use rayon::prelude::*;
use rusqlite::params;

use crate::config::Config;
use crate::db::{Checkpoint, CheckpointKind, Database, FileEntry};
use crate::error::{Result, RetraceError};
use crate::filter::SmartFilter;
use crate::storage::HybridStore;

const META_DB_FILE: &str = "meta.db";
const LOCK_FILE_NAME: &str = ".retrace.lock";
const ENV_STORAGE_DIR: &str = "RETRACE_STORAGE_DIR";

#[derive(Debug, Clone)]
pub(crate) struct FileStat {
    pub size: u64,
    pub mtime_ns: i64,
    pub unix_mode: i64,
}

#[derive(Debug, Clone)]
struct ScannedFile {
    rel_path: String,
    abs_path: PathBuf,
    size: u64,
    mtime_ns: i64,
    unix_mode: i64,
    blake3_hash: String,
    is_binary: bool,
    needs_store: bool,
}

/// High-level synchronous facade tying together config, smart filter, SQLite DB, and hybrid storage.
pub struct RetraceEngine {
    pub(crate) workspace_root: PathBuf,
    pub(crate) config: Config,
    pub(crate) filter: SmartFilter,
    pub(crate) db: Database,
    pub(crate) store: HybridStore,
}

impl RetraceEngine {
    /// Open a `RetraceEngine` using the default external storage directory for `workspace_root`.
    /// Respects the optional `RETRACE_STORAGE_DIR` override (primarily for isolated CLI testing/CI).
    pub fn open(workspace_root: impl AsRef<Path>) -> Result<Self> {
        let workspace_root = fs::canonicalize(workspace_root.as_ref())?;
        let config = Config::load_from_workspace(&workspace_root)?;
        let storage_dir = match std::env::var_os(ENV_STORAGE_DIR) {
            Some(dir) if !dir.is_empty() => PathBuf::from(dir),
            _ => Config::workspace_storage_dir(&workspace_root)?,
        };
        let filter = SmartFilter::new(&config.filter)?;
        let db = Database::open(&storage_dir.join(META_DB_FILE))?;
        let store = HybridStore::new(storage_dir, &config)?;
        Ok(Self {
            workspace_root,
            config,
            filter,
            db,
            store,
        })
    }

    /// Open a `RetraceEngine` backed by an explicit storage directory (ideal for isolated tests).
    pub fn open_with_storage_dir(
        workspace_root: impl AsRef<Path>,
        storage_dir: impl AsRef<Path>,
        force_fallback: bool,
    ) -> Result<Self> {
        let workspace_root = fs::canonicalize(workspace_root.as_ref())?;
        let storage_dir = storage_dir.as_ref().to_path_buf();
        let config = Config::load_from_workspace(&workspace_root)?;
        let filter = SmartFilter::new(&config.filter)?;
        let db = Database::open(&storage_dir.join(META_DB_FILE))?;
        let store = HybridStore::with_force_fallback(storage_dir, &config, force_fallback)?;
        Ok(Self {
            workspace_root,
            config,
            filter,
            db,
            store,
        })
    }

    pub fn workspace_root(&self) -> &Path {
        &self.workspace_root
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    pub fn filter(&self) -> &SmartFilter {
        &self.filter
    }

    pub fn db(&self) -> &Database {
        &self.db
    }

    pub fn db_mut(&mut self) -> &mut Database {
        &mut self.db
    }

    pub fn store(&self) -> &HybridStore {
        &self.store
    }

    /// Record the start of a watched command session.
    pub fn start_session(&self, command: &str) -> Result<i64> {
        self.db.create_session(command, now_unix_ms())
    }

    /// Record completion of a watched command session.
    pub fn finish_session(&self, session_id: i64, exit_code: i32) -> Result<()> {
        self.db.finish_session(session_id, now_unix_ms(), exit_code)
    }

    fn open_lock_file(&self) -> Result<File> {
        let store_root = self.store.store_root();
        fs::create_dir_all(store_root)?;
        let lock_path = store_root.join(LOCK_FILE_NAME);
        Ok(OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(lock_path)?)
    }

    /// Acquire a blocking exclusive advisory lock on `<storage_dir>/.retrace.lock`.
    pub(crate) fn acquire_exclusive_lock(&self) -> Result<File> {
        let file = self.open_lock_file()?;
        file.lock()?;
        Ok(file)
    }

    /// Attempt to acquire an exclusive advisory lock on `<storage_dir>/.retrace.lock`
    /// without blocking, returning `RetraceError::StorageBusy` if contended.
    pub(crate) fn try_acquire_exclusive_lock(&self) -> Result<File> {
        let file = self.open_lock_file()?;
        match file.try_lock() {
            Ok(()) => Ok(file),
            Err(TryLockError::WouldBlock) => Err(RetraceError::StorageBusy),
            Err(TryLockError::Error(err)) => Err(RetraceError::Io(err)),
        }
    }

    /// Capture an incremental full-manifest checkpoint of the current working tree.
    ///
    /// Acquires an exclusive advisory lock only around the snapshot/blob/DB mutation.
    /// Returns `Ok(None)` when `skip_if_unchanged` is true, a parent checkpoint exists,
    /// and there are zero added, modified, or deleted files.
    pub fn create_checkpoint(
        &mut self,
        kind: CheckpointKind,
        message: Option<&str>,
        session_id: Option<i64>,
        skip_if_unchanged: bool,
    ) -> Result<Option<Checkpoint>> {
        let _lock = self.acquire_exclusive_lock()?;
        self.create_checkpoint_unlocked(kind, message, session_id, skip_if_unchanged)
    }

    /// Unlocked inner implementation used by callers that already hold the storage lock.
    pub(crate) fn create_checkpoint_unlocked(
        &mut self,
        kind: CheckpointKind,
        message: Option<&str>,
        session_id: Option<i64>,
        skip_if_unchanged: bool,
    ) -> Result<Option<Checkpoint>> {
        let tracked_paths = self.filter.walk_tracked(&self.workspace_root)?;
        let parent = self.db.get_latest_checkpoint()?;
        let parent_id = parent.as_ref().map(|c| c.id);

        let mut parent_active: HashMap<String, FileEntry> = HashMap::new();
        let mut verified_parent_hashes: HashSet<String> = HashSet::new();

        if let Some(pid) = parent_id {
            for entry in self.db.get_file_entries(pid)? {
                if !entry.is_deleted {
                    if let Some(ref hash) = entry.blake3_hash
                        && !verified_parent_hashes.contains(hash)
                        && self.db.blob_exists(hash)?
                    {
                        verified_parent_hashes.insert(hash.clone());
                    }
                    parent_active.insert(entry.rel_path.clone(), entry);
                }
            }
        }

        let workspace_root = &self.workspace_root;
        let store = &self.store;

        let scan_results: Vec<Result<Option<ScannedFile>>> = tracked_paths
            .par_iter()
            .map(|rel_path| {
                let abs_path = workspace_root.join(rel_path);
                let Some(stat) = stat_regular_file(&abs_path) else {
                    return Ok(None);
                };

                if let Some(prev) = parent_active.get(rel_path)
                    && prev.size == stat.size as i64
                    && prev.mtime_ns == stat.mtime_ns
                    && let Some(ref prev_hash) = prev.blake3_hash
                    && verified_parent_hashes.contains(prev_hash)
                {
                    return Ok(Some(ScannedFile {
                        rel_path: rel_path.clone(),
                        abs_path,
                        size: stat.size,
                        mtime_ns: stat.mtime_ns,
                        unix_mode: stat.unix_mode,
                        blake3_hash: prev_hash.clone(),
                        is_binary: prev.is_binary,
                        needs_store: false,
                    }));
                }

                match store.hash_and_inspect_file(&abs_path) {
                    Ok(digest) => Ok(Some(ScannedFile {
                        rel_path: rel_path.clone(),
                        abs_path,
                        size: digest.size,
                        mtime_ns: stat.mtime_ns,
                        unix_mode: stat.unix_mode,
                        blake3_hash: digest.blake3_hash,
                        is_binary: digest.is_binary,
                        needs_store: true,
                    })),
                    Err(RetraceError::FileTooLarge { .. }) => Ok(None),
                    Err(RetraceError::Io(e)) if e.kind() == ErrorKind::NotFound => Ok(None),
                    Err(e) => Err(e),
                }
            })
            .collect();

        let mut scanned: Vec<ScannedFile> = Vec::with_capacity(scan_results.len());
        for res in scan_results {
            if let Some(file) = res? {
                scanned.push(file);
            }
        }
        scanned.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));

        // Fast-check unchanged before writing any blobs or starting a transaction.
        if skip_if_unchanged && parent_id.is_some() {
            let (added, modified, deleted) = compute_counts(&scanned, &parent_active);
            if added == 0 && modified == 0 && deleted == 0 {
                return Ok(None);
            }
        }

        // Persist any new blobs on the main thread before opening the checkpoint transaction.
        let mut final_active: Vec<ScannedFile> = Vec::with_capacity(scanned.len());
        for file in scanned {
            if file.needs_store {
                match self.store.store_file(&self.db, &file.abs_path) {
                    Ok(stored) => {
                        final_active.push(ScannedFile {
                            blake3_hash: stored.blob.blake3_hash,
                            is_binary: stored.is_binary,
                            size: stored.blob.size as u64,
                            needs_store: false,
                            ..file
                        });
                    }
                    Err(RetraceError::FileTooLarge { .. }) => continue,
                    Err(RetraceError::Io(e)) if e.kind() == ErrorKind::NotFound => continue,
                    Err(e) => return Err(e),
                }
            } else {
                final_active.push(file);
            }
        }

        let (files_added, files_modified, files_deleted) =
            compute_counts(&final_active, &parent_active);
        if skip_if_unchanged
            && parent_id.is_some()
            && files_added == 0
            && files_modified == 0
            && files_deleted == 0
        {
            return Ok(None);
        }

        let active_paths: HashSet<&str> =
            final_active.iter().map(|f| f.rel_path.as_str()).collect();
        let mut deleted_paths: Vec<String> = parent_active
            .keys()
            .filter(|p| !active_paths.contains(p.as_str()))
            .cloned()
            .collect();
        deleted_paths.sort();

        let created_at = now_unix_ms();

        let checkpoint_id = {
            let tx = self.db.connection_mut().transaction()?;
            tx.execute(
                "INSERT INTO checkpoints (
                     session_id, parent_id, kind, message, created_at,
                     files_added, files_modified, files_deleted
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    session_id,
                    parent_id,
                    kind.as_str(),
                    message,
                    created_at,
                    files_added,
                    files_modified,
                    files_deleted
                ],
            )?;
            let cp_id = tx.last_insert_rowid();

            {
                let mut stmt = tx.prepare(
                    "INSERT INTO file_entries (
                         checkpoint_id, rel_path, blake3_hash, size, mtime_ns,
                         unix_mode, is_binary, is_deleted
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                )?;

                for f in &final_active {
                    stmt.execute(params![
                        cp_id,
                        f.rel_path,
                        f.blake3_hash,
                        f.size as i64,
                        f.mtime_ns,
                        f.unix_mode,
                        i64::from(f.is_binary),
                        0i64,
                    ])?;
                }

                for rel_path in &deleted_paths {
                    stmt.execute(params![
                        cp_id,
                        rel_path,
                        Option::<String>::None,
                        0i64,
                        0i64,
                        0o644i64,
                        0i64,
                        1i64,
                    ])?;
                }
            }

            tx.commit()?;
            cp_id
        };

        Ok(Some(Checkpoint {
            id: checkpoint_id,
            session_id,
            parent_id,
            kind,
            message: message.map(str::to_string),
            created_at,
            files_added,
            files_modified,
            files_deleted,
        }))
    }
}

fn compute_counts(
    current: &[ScannedFile],
    parent_active: &HashMap<String, FileEntry>,
) -> (i64, i64, i64) {
    let mut added: i64 = 0;
    let mut modified: i64 = 0;
    let mut seen: HashSet<&str> = HashSet::with_capacity(current.len());

    for f in current {
        seen.insert(f.rel_path.as_str());
        match parent_active.get(&f.rel_path) {
            None => added += 1,
            Some(prev) => {
                if prev.blake3_hash.as_deref() != Some(f.blake3_hash.as_str())
                    || prev.unix_mode != f.unix_mode
                {
                    modified += 1;
                }
            }
        }
    }

    let deleted = parent_active
        .keys()
        .filter(|p| !seen.contains(p.as_str()))
        .count() as i64;

    (added, modified, deleted)
}

/// Returns file metadata for regular files only.
/// Returns `None` for symlinks, directories, or missing files.
pub(crate) fn stat_regular_file(path: &Path) -> Option<FileStat> {
    let meta = fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return None;
    }

    #[cfg(unix)]
    let (mtime_ns, unix_mode) = {
        use std::os::unix::fs::MetadataExt;
        let ns = meta
            .mtime()
            .saturating_mul(1_000_000_000)
            .saturating_add(meta.mtime_nsec());
        let mode = i64::from(meta.mode() & 0o7777);
        (ns, mode)
    };

    #[cfg(not(unix))]
    let (mtime_ns, unix_mode) = {
        let ns = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_nanos() as i64)
            .unwrap_or(0);
        (ns, 0o644i64)
    };

    Some(FileStat {
        size: meta.len(),
        mtime_ns,
        unix_mode,
    })
}

pub(crate) fn path_matches_filters(rel_path: &str, filters: &[String]) -> bool {
    if filters.is_empty() {
        return true;
    }
    let rel_norm = rel_path.trim_start_matches("./");
    filters.iter().any(|raw| {
        let norm = raw
            .replace('\\', "/")
            .trim()
            .trim_start_matches("./")
            .trim_end_matches('/')
            .to_string();
        if norm.is_empty() {
            return true;
        }
        rel_norm == norm || rel_norm.starts_with(&format!("{norm}/"))
    })
}

fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}
