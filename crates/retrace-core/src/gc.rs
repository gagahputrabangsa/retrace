use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::engine::RetraceEngine;
use crate::error::Result;

/// Default grace window for sweeping unreferenced stray files inside `objects/cow/` and `objects/cas/`.
/// Prevents GC from deleting in-flight temp or blob files written by concurrent runs.
pub const DEFAULT_ORPHAN_GRACE: Duration = Duration::from_secs(3600);

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GcReport {
    pub checkpoints_removed: usize,
    pub blobs_removed: usize,
    pub orphan_files_removed: usize,
    pub bytes_reclaimed: u64,
}

impl RetraceEngine {
    /// Prune checkpoints older than the `keep` most recent entries using `DEFAULT_ORPHAN_GRACE`.
    pub fn gc(&mut self, keep: usize, dry_run: bool) -> Result<GcReport> {
        self.gc_with_grace(keep, dry_run, DEFAULT_ORPHAN_GRACE)
    }

    /// Prune checkpoints older than the `keep` most recent entries, delete unreferenced blobs,
    /// sweep stray orphan files older than `orphan_grace` inside `objects/cow/` and `objects/cas/`,
    /// and `VACUUM` the DB.
    ///
    /// Acquires the storage advisory lock with `try_lock()` when `!dry_run`, returning
    /// `RetraceError::StorageBusy` if another mutation is currently active.
    pub fn gc_with_grace(
        &mut self,
        keep: usize,
        dry_run: bool,
        orphan_grace: Duration,
    ) -> Result<GcReport> {
        let mut report = GcReport::default();

        if dry_run {
            let to_remove_ids = self.checkpoint_ids_to_prune(keep)?;
            report.checkpoints_removed = to_remove_ids.len();

            if !to_remove_ids.is_empty() {
                let unreferenced = self.preview_unreferenced_blobs(&to_remove_ids)?;
                report.blobs_removed = unreferenced.len();
                for (rel_path, db_size) in unreferenced {
                    let abs_path = self.store.store_root().join(&rel_path);
                    report.bytes_reclaimed = report
                        .bytes_reclaimed
                        .saturating_add(file_size_or_fallback(&abs_path, db_size));
                }
            }

            let known_paths = self.all_blob_rel_paths()?;
            let orphans =
                find_orphan_object_files(self.store.store_root(), &known_paths, orphan_grace)?;
            report.orphan_files_removed = orphans.len();
            for (_rel, _abs, len) in orphans {
                report.bytes_reclaimed = report.bytes_reclaimed.saturating_add(len);
            }

            return Ok(report);
        }

        let _lock = self.try_acquire_exclusive_lock()?;
        let to_remove_ids = self.checkpoint_ids_to_prune(keep)?;

        // Phase A: Single SQLite transaction deleting old checkpoints and unreferenced blob rows.
        // Physical files are ONLY deleted AFTER this transaction commits successfully.
        let blobs_to_delete: Vec<(String, i64)> = if !to_remove_ids.is_empty() {
            let tx = self.db.connection_mut().transaction()?;
            {
                let mut del_cp = tx.prepare("DELETE FROM checkpoints WHERE id = ?1")?;
                for id in &to_remove_ids {
                    del_cp.execute([id])?;
                }
            }

            let unreferenced = {
                let mut stmt = tx.prepare(
                    "SELECT rel_store_path, size
                     FROM blobs
                     WHERE blake3_hash NOT IN (
                         SELECT blake3_hash
                         FROM file_entries
                         WHERE blake3_hash IS NOT NULL
                     )",
                )?;
                let rows = stmt.query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
                })?;
                let mut out = Vec::new();
                for row in rows {
                    out.push(row?);
                }
                out
            };

            tx.execute(
                "DELETE FROM blobs
                 WHERE blake3_hash NOT IN (
                     SELECT blake3_hash
                     FROM file_entries
                     WHERE blake3_hash IS NOT NULL
                 )",
                [],
            )?;

            tx.commit()?;
            unreferenced
        } else {
            Vec::new()
        };

        report.checkpoints_removed = to_remove_ids.len();
        report.blobs_removed = blobs_to_delete.len();

        // Phase B: Remove SQLite-confirmed unreferenced blob files now that the DB commit succeeded.
        for (rel_path, db_size) in &blobs_to_delete {
            let abs_path = self.store.store_root().join(rel_path);
            let on_disk_len = file_size_or_fallback(&abs_path, *db_size);
            if abs_path.is_file() && fs::remove_file(&abs_path).is_ok() {
                report.bytes_reclaimed = report.bytes_reclaimed.saturating_add(on_disk_len);
            }
        }

        // Phase C: Sweep any truly orphaned files older than `orphan_grace`.
        let known_paths = self.all_blob_rel_paths()?;
        let orphans =
            find_orphan_object_files(self.store.store_root(), &known_paths, orphan_grace)?;
        for (_rel, abs_path, len) in orphans {
            if fs::remove_file(&abs_path).is_ok() {
                report.orphan_files_removed += 1;
                report.bytes_reclaimed = report.bytes_reclaimed.saturating_add(len);
            }
        }

        // Phase D: VACUUM outside any transaction when DB rows were actually removed.
        if report.checkpoints_removed > 0 || report.blobs_removed > 0 {
            self.db.connection().execute_batch("VACUUM;")?;
        }

        Ok(report)
    }

    fn checkpoint_ids_to_prune(&self, keep: usize) -> Result<Vec<i64>> {
        let mut stmt = self
            .db
            .connection()
            .prepare("SELECT id FROM checkpoints ORDER BY id DESC")?;
        let rows = stmt.query_map([], |row| row.get::<_, i64>(0))?;
        let mut ids = Vec::new();
        for row in rows {
            ids.push(row?);
        }
        if ids.len() <= keep {
            return Ok(Vec::new());
        }
        Ok(ids.split_off(keep))
    }

    fn preview_unreferenced_blobs(&self, pruned_ids: &[i64]) -> Result<Vec<(String, i64)>> {
        if pruned_ids.is_empty() {
            return Ok(Vec::new());
        }
        let placeholders = std::iter::repeat_n("?", pruned_ids.len())
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "SELECT rel_store_path, size
             FROM blobs
             WHERE blake3_hash NOT IN (
                 SELECT blake3_hash
                 FROM file_entries
                 WHERE blake3_hash IS NOT NULL
                   AND checkpoint_id NOT IN ({placeholders})
             )"
        );
        let mut stmt = self.db.connection().prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(pruned_ids.iter()), |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    fn all_blob_rel_paths(&self) -> Result<HashSet<String>> {
        let mut stmt = self
            .db
            .connection()
            .prepare("SELECT rel_store_path FROM blobs")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut set = HashSet::new();
        for row in rows {
            set.insert(row?);
        }
        Ok(set)
    }
}

fn find_orphan_object_files(
    store_root: &Path,
    known_rel_paths: &HashSet<String>,
    orphan_grace: Duration,
) -> Result<Vec<(String, PathBuf, u64)>> {
    let now = SystemTime::now();
    let mut orphans = Vec::new();
    for subdir in ["objects/cow", "objects/cas"] {
        let dir = store_root.join(subdir);
        if !dir.is_dir() {
            continue;
        }
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let meta = match entry.metadata() {
                Ok(m) => m,
                Err(_) => continue,
            };
            if !meta.is_file() {
                continue;
            }
            let file_name = entry.file_name().to_string_lossy().to_string();
            let rel_path = format!("{subdir}/{file_name}");
            if known_rel_paths.contains(&rel_path) {
                continue;
            }
            if !orphan_grace.is_zero()
                && let Ok(modified) = meta.modified()
                && let Ok(age) = now.duration_since(modified)
                && age < orphan_grace
            {
                continue;
            }
            orphans.push((rel_path, entry.path(), meta.len()));
        }
    }
    orphans.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(orphans)
}

fn file_size_or_fallback(path: &Path, fallback: i64) -> u64 {
    fs::metadata(path)
        .map(|m| m.len())
        .unwrap_or_else(|_| fallback.max(0) as u64)
}
