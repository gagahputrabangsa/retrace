use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::time::Duration;

use crossbeam_channel::{Receiver, Sender};
use notify::{EventKind, RecommendedWatcher, RecursiveMode};
use notify_debouncer_full::{DebounceEventResult, Debouncer, FileIdMap, new_debouncer};

use crate::error::Result;
use crate::filter::{SmartFilter, normalize_rel_path};

/// Emitted when a debounced burst of relevant (tracked) filesystem changes occurs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FsBurst {
    pub changed_count: usize,
}

/// Synchronous debounced recursive filesystem watcher filtered through `SmartFilter`.
///
/// Dropping this handle stops the underlying watcher promptly.
pub struct WorkspaceWatcher {
    _debouncer: Debouncer<RecommendedWatcher, FileIdMap>,
    rx: Receiver<FsBurst>,
}

impl WorkspaceWatcher {
    /// Start watching `workspace_root` recursively with the given debounce window.
    ///
    /// Events for paths ignored by `SmartFilter` (such as `.git/` or `node_modules/`)
    /// and pure `Access` events never emit a `FsBurst`.
    pub fn start(workspace_root: &Path, filter: SmartFilter, debounce_ms: u64) -> Result<Self> {
        let canonical_root = fs::canonicalize(workspace_root)?;
        let (tx, rx): (Sender<FsBurst>, Receiver<FsBurst>) = crossbeam_channel::unbounded();

        let handler_root = canonical_root.clone();
        let mut debouncer = new_debouncer(
            Duration::from_millis(debounce_ms),
            None,
            move |result: DebounceEventResult| {
                let events = match result {
                    Ok(ev) => ev,
                    Err(_) => return,
                };

                let mut relevant = BTreeSet::new();
                for debounced in events {
                    if matches!(debounced.event.kind, EventKind::Access(_)) {
                        continue;
                    }
                    for path in &debounced.event.paths {
                        let Ok(rel) = path.strip_prefix(&handler_root) else {
                            continue;
                        };
                        if rel.as_os_str().is_empty() {
                            continue;
                        }
                        if matches!(filter.should_track(&handler_root, rel), Ok(true)) {
                            relevant.insert(normalize_rel_path(rel));
                        }
                    }
                }

                if !relevant.is_empty() {
                    let _ = tx.send(FsBurst {
                        changed_count: relevant.len(),
                    });
                }
            },
        )?;

        debouncer.watch(&canonical_root, RecursiveMode::Recursive)?;

        Ok(Self {
            _debouncer: debouncer,
            rx,
        })
    }

    /// Channel receiver yielding debounced `FsBurst` notifications.
    pub fn receiver(&self) -> &Receiver<FsBurst> {
        &self.rx
    }
}
