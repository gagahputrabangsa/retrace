use std::fs;
use std::path::Path;

use crate::db::CheckpointKind;
use crate::engine::{RetraceEngine, path_matches_filters, stat_regular_file};
use crate::error::{Result, RetraceError};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestorePlan {
    pub target_checkpoint_id: i64,
    pub to_restore: Vec<String>,
    pub to_delete: Vec<String>,
    pub safety_checkpoint_id: Option<i64>,
}

impl RetraceEngine {
    /// Compute what restoring to `checkpoint_id` (optionally filtered by `only_filters`)
    /// would change on disk without mutating anything.
    pub fn plan_restore(&self, checkpoint_id: i64, only_filters: &[String]) -> Result<RestorePlan> {
        self.db
            .get_checkpoint(checkpoint_id)?
            .ok_or(RetraceError::CheckpointNotFound(checkpoint_id))?;

        let target_entries = self.active_entries_map(checkpoint_id)?;
        let current_tracked = self.filter.walk_tracked(&self.workspace_root)?;

        let mut to_restore = Vec::new();
        for (rel_path, entry) in &target_entries {
            if !path_matches_filters(rel_path, only_filters) {
                continue;
            }
            let abs_path = self.workspace_root.join(rel_path);
            let Some(stat) = stat_regular_file(&abs_path) else {
                to_restore.push(rel_path.clone());
                continue;
            };
            if stat.unix_mode != entry.unix_mode {
                to_restore.push(rel_path.clone());
                continue;
            }
            if stat.size as i64 == entry.size && stat.mtime_ns == entry.mtime_ns {
                continue;
            }
            match self.store.hash_and_inspect_file(&abs_path) {
                Ok(digest) => {
                    if entry.blake3_hash.as_deref() != Some(digest.blake3_hash.as_str()) {
                        to_restore.push(rel_path.clone());
                    }
                }
                Err(_) => to_restore.push(rel_path.clone()),
            }
        }

        let mut to_delete = Vec::new();
        for rel_path in current_tracked {
            if !path_matches_filters(&rel_path, only_filters) {
                continue;
            }
            if !target_entries.contains_key(&rel_path) {
                to_delete.push(rel_path);
            }
        }

        to_restore.sort();
        to_delete.sort();

        Ok(RestorePlan {
            target_checkpoint_id: checkpoint_id,
            to_restore,
            to_delete,
            safety_checkpoint_id: None,
        })
    }

    /// Restore the workspace (full or surgical via `only_filters`) to `checkpoint_id`.
    /// When `dry_run` is false, unconditionally captures a `pre-rollback` checkpoint first.
    pub fn restore(
        &mut self,
        checkpoint_id: i64,
        only_filters: &[String],
        dry_run: bool,
    ) -> Result<RestorePlan> {
        let mut plan = self.plan_restore(checkpoint_id, only_filters)?;
        if dry_run {
            return Ok(plan);
        }

        let _lock = self.acquire_exclusive_lock()?;
        let safety_cp = self.create_checkpoint_unlocked(
            CheckpointKind::PreRollback,
            Some(&format!("pre-rollback before restoring #{checkpoint_id}")),
            None,
            false,
        )?;
        plan.safety_checkpoint_id = safety_cp.map(|c| c.id);

        let target_entries = self.active_entries_map(checkpoint_id)?;
        for rel_path in &plan.to_restore {
            let Some(entry) = target_entries.get(rel_path) else {
                continue;
            };
            let Some(ref hash) = entry.blake3_hash else {
                continue;
            };
            let Some(blob) = self.db.get_blob(hash)? else {
                return Err(RetraceError::BlobMissing {
                    hash: hash.clone(),
                    path: self.store.store_root().join(hash),
                });
            };
            self.store.restore_blob(
                &blob,
                &self.workspace_root,
                rel_path,
                entry.unix_mode as u32,
            )?;
        }

        let canonical_root = fs::canonicalize(&self.workspace_root)?;
        for rel_path in &plan.to_delete {
            let target = self
                .store
                .validate_workspace_path(&self.workspace_root, rel_path)?;
            let meta = match fs::symlink_metadata(&target) {
                Ok(m) => m,
                Err(_) => continue,
            };
            if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                continue;
            }
            fs::remove_file(&target)?;
            if let Some(parent) = target.parent() {
                prune_empty_parents(parent, &canonical_root);
            }
        }

        Ok(plan)
    }

    /// Undo working tree changes:
    /// - If no checkpoints exist, returns `RetraceError::NoCheckpoints`.
    /// - If the working tree differs from the latest checkpoint, restores to latest.
    /// - If the working tree matches the latest checkpoint, restores to `parent_id`
    ///   (or returns `RetraceError::NothingToUndo` if `parent_id` is `None`).
    pub fn undo(&mut self, dry_run: bool) -> Result<RestorePlan> {
        let latest = self
            .db
            .get_latest_checkpoint()?
            .ok_or(RetraceError::NoCheckpoints)?;

        let vs_latest = self.plan_restore(latest.id, &[])?;
        let target_id = if !vs_latest.to_restore.is_empty() || !vs_latest.to_delete.is_empty() {
            latest.id
        } else {
            latest.parent_id.ok_or(RetraceError::NothingToUndo)?
        };

        self.restore(target_id, &[], dry_run)
    }
}

fn prune_empty_parents(start: &Path, canonical_root: &Path) {
    let mut current = start;
    while current != canonical_root && current.starts_with(canonical_root) {
        if fs::remove_dir(current).is_err() {
            break;
        }
        match current.parent() {
            Some(parent) => current = parent,
            None => break,
        }
    }
}
