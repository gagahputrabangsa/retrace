use std::collections::{BTreeSet, HashMap};
use std::fs::File;
use std::io::{BufReader, Read};
use std::path::Path;

use similar::TextDiff;

use crate::db::FileEntry;
use crate::engine::{RetraceEngine, path_matches_filters, stat_regular_file};
use crate::error::{Result, RetraceError};
use crate::storage::BlobRead;

pub const MAX_DIFF_BYTES: usize = 10 * 1024 * 1024;
const BINARY_DETECT_BYTES: usize = 8 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffStatus {
    Added,
    Modified,
    Deleted,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileDiff {
    pub rel_path: String,
    pub status: DiffStatus,
    pub is_binary: bool,
    pub too_large: bool,
    pub unified_diff: String,
}

impl RetraceEngine {
    /// Compute unified diffs between a checkpoint (default: latest) and the current working tree.
    pub fn diff_to_working_tree(
        &self,
        checkpoint_id: Option<i64>,
        path_filters: &[String],
    ) -> Result<Vec<FileDiff>> {
        let cp = match checkpoint_id {
            Some(id) => self
                .db
                .get_checkpoint(id)?
                .ok_or(RetraceError::CheckpointNotFound(id))?,
            None => self
                .db
                .get_latest_checkpoint()?
                .ok_or(RetraceError::NoCheckpoints)?,
        };

        let cp_entries = self.active_entries_map(cp.id)?;
        let wt_paths = self.filter.walk_tracked(&self.workspace_root)?;

        let mut all_paths = BTreeSet::new();
        for p in cp_entries.keys() {
            if path_matches_filters(p, path_filters) {
                all_paths.insert(p.clone());
            }
        }
        for p in wt_paths {
            if path_matches_filters(&p, path_filters) {
                all_paths.insert(p);
            }
        }

        let mut diffs = Vec::new();
        for rel_path in all_paths {
            let abs_path = self.workspace_root.join(&rel_path);
            let wt_stat = stat_regular_file(&abs_path);
            let cp_entry = cp_entries.get(&rel_path);

            match (cp_entry, wt_stat) {
                (Some(entry), Some(stat)) => {
                    // Fast path: unchanged size & mtime & mode
                    if entry.size == stat.size as i64
                        && entry.mtime_ns == stat.mtime_ns
                        && entry.unix_mode == stat.unix_mode
                    {
                        continue;
                    }

                    let wt_digest = match self.store.hash_and_inspect_file(&abs_path) {
                        Ok(d) => d,
                        Err(RetraceError::FileTooLarge { .. }) => {
                            diffs.push(FileDiff {
                                rel_path,
                                status: DiffStatus::Modified,
                                is_binary: false,
                                too_large: true,
                                unified_diff: String::new(),
                            });
                            continue;
                        }
                        Err(e) => return Err(e),
                    };

                    if entry.blake3_hash.as_deref() == Some(wt_digest.blake3_hash.as_str()) {
                        continue;
                    }

                    if entry.is_binary || wt_digest.is_binary {
                        diffs.push(FileDiff {
                            rel_path,
                            status: DiffStatus::Modified,
                            is_binary: true,
                            too_large: false,
                            unified_diff: String::new(),
                        });
                        continue;
                    }

                    let old_bytes = self.read_entry_bounded(entry)?;
                    let new_bytes = read_file_bounded(&abs_path, MAX_DIFF_BYTES)?;
                    diffs.push(build_file_diff(
                        rel_path,
                        DiffStatus::Modified,
                        old_bytes,
                        new_bytes,
                    ));
                }
                (Some(entry), None) => {
                    if entry.is_binary {
                        diffs.push(FileDiff {
                            rel_path,
                            status: DiffStatus::Deleted,
                            is_binary: true,
                            too_large: false,
                            unified_diff: String::new(),
                        });
                        continue;
                    }
                    let old_bytes = self.read_entry_bounded(entry)?;
                    diffs.push(build_file_diff(
                        rel_path,
                        DiffStatus::Deleted,
                        old_bytes,
                        BlobRead::Content(Vec::new()),
                    ));
                }
                (None, Some(_)) => {
                    let new_bytes = read_file_bounded(&abs_path, MAX_DIFF_BYTES)?;
                    let is_binary = match &new_bytes {
                        BlobRead::Content(bytes) => contains_null_in_prefix(bytes),
                        BlobRead::TooLarge => false,
                    };
                    if is_binary {
                        diffs.push(FileDiff {
                            rel_path,
                            status: DiffStatus::Added,
                            is_binary: true,
                            too_large: false,
                            unified_diff: String::new(),
                        });
                        continue;
                    }
                    diffs.push(build_file_diff(
                        rel_path,
                        DiffStatus::Added,
                        BlobRead::Content(Vec::new()),
                        new_bytes,
                    ));
                }
                (None, None) => {}
            }
        }

        Ok(diffs)
    }

    /// Compute unified diffs between two checkpoints (`from_id` -> `to_id`).
    pub fn diff_checkpoints(
        &self,
        from_id: i64,
        to_id: i64,
        path_filters: &[String],
    ) -> Result<Vec<FileDiff>> {
        self.db
            .get_checkpoint(from_id)?
            .ok_or(RetraceError::CheckpointNotFound(from_id))?;
        self.db
            .get_checkpoint(to_id)?
            .ok_or(RetraceError::CheckpointNotFound(to_id))?;

        let from_map = self.active_entries_map(from_id)?;
        let to_map = self.active_entries_map(to_id)?;

        let mut all_paths = BTreeSet::new();
        for p in from_map.keys().chain(to_map.keys()) {
            if path_matches_filters(p, path_filters) {
                all_paths.insert(p.clone());
            }
        }

        let mut diffs = Vec::new();
        for rel_path in all_paths {
            match (from_map.get(&rel_path), to_map.get(&rel_path)) {
                (Some(a), Some(b)) => {
                    if a.blake3_hash == b.blake3_hash {
                        continue;
                    }
                    if a.is_binary || b.is_binary {
                        diffs.push(FileDiff {
                            rel_path,
                            status: DiffStatus::Modified,
                            is_binary: true,
                            too_large: false,
                            unified_diff: String::new(),
                        });
                        continue;
                    }
                    let old_bytes = self.read_entry_bounded(a)?;
                    let new_bytes = self.read_entry_bounded(b)?;
                    diffs.push(build_file_diff(
                        rel_path,
                        DiffStatus::Modified,
                        old_bytes,
                        new_bytes,
                    ));
                }
                (Some(a), None) => {
                    if a.is_binary {
                        diffs.push(FileDiff {
                            rel_path,
                            status: DiffStatus::Deleted,
                            is_binary: true,
                            too_large: false,
                            unified_diff: String::new(),
                        });
                        continue;
                    }
                    let old_bytes = self.read_entry_bounded(a)?;
                    diffs.push(build_file_diff(
                        rel_path,
                        DiffStatus::Deleted,
                        old_bytes,
                        BlobRead::Content(Vec::new()),
                    ));
                }
                (None, Some(b)) => {
                    if b.is_binary {
                        diffs.push(FileDiff {
                            rel_path,
                            status: DiffStatus::Added,
                            is_binary: true,
                            too_large: false,
                            unified_diff: String::new(),
                        });
                        continue;
                    }
                    let new_bytes = self.read_entry_bounded(b)?;
                    diffs.push(build_file_diff(
                        rel_path,
                        DiffStatus::Added,
                        BlobRead::Content(Vec::new()),
                        new_bytes,
                    ));
                }
                (None, None) => {}
            }
        }

        Ok(diffs)
    }

    pub(crate) fn active_entries_map(
        &self,
        checkpoint_id: i64,
    ) -> Result<HashMap<String, FileEntry>> {
        let mut map = HashMap::new();
        for entry in self.db.get_file_entries(checkpoint_id)? {
            if !entry.is_deleted {
                map.insert(entry.rel_path.clone(), entry);
            }
        }
        Ok(map)
    }

    fn read_entry_bounded(&self, entry: &FileEntry) -> Result<BlobRead> {
        let Some(ref hash) = entry.blake3_hash else {
            return Ok(BlobRead::Content(Vec::new()));
        };
        let Some(blob) = self.db.get_blob(hash)? else {
            return Err(RetraceError::BlobMissing {
                hash: hash.clone(),
                path: self.store.store_root().join(hash),
            });
        };
        self.store.read_blob_bytes(&blob, MAX_DIFF_BYTES)
    }
}

fn read_file_bounded(path: &Path, max_bytes: usize) -> Result<BlobRead> {
    let file = File::open(path)?;
    let reader = BufReader::new(file);
    let mut buf = Vec::new();
    let limit = (max_bytes as u64).saturating_add(1);
    reader.take(limit).read_to_end(&mut buf)?;
    if buf.len() > max_bytes {
        Ok(BlobRead::TooLarge)
    } else {
        Ok(BlobRead::Content(buf))
    }
}

fn contains_null_in_prefix(bytes: &[u8]) -> bool {
    let check_len = bytes.len().min(BINARY_DETECT_BYTES);
    bytes[..check_len].contains(&0)
}

fn build_file_diff(
    rel_path: String,
    status: DiffStatus,
    old_read: BlobRead,
    new_read: BlobRead,
) -> FileDiff {
    let (old_bytes, new_bytes) = match (old_read, new_read) {
        (BlobRead::Content(o), BlobRead::Content(n)) => (o, n),
        _ => {
            return FileDiff {
                rel_path,
                status,
                is_binary: false,
                too_large: true,
                unified_diff: String::new(),
            };
        }
    };

    let old_text = String::from_utf8_lossy(&old_bytes);
    let new_text = String::from_utf8_lossy(&new_bytes);

    let (old_header, new_header) = match status {
        DiffStatus::Added => ("/dev/null".to_string(), format!("b/{rel_path}")),
        DiffStatus::Deleted => (format!("a/{rel_path}"), "/dev/null".to_string()),
        DiffStatus::Modified => (format!("a/{rel_path}"), format!("b/{rel_path}")),
    };

    let unified_diff = TextDiff::from_lines(old_text.as_ref(), new_text.as_ref())
        .unified_diff()
        .context_radius(3)
        .header(&old_header, &new_header)
        .to_string();

    FileDiff {
        rel_path,
        status,
        is_binary: false,
        too_large: false,
        unified_diff,
    }
}
