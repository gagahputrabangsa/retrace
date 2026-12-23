use std::fs::{self, OpenOptions};
use std::path::Path;
use std::time::Duration;

use retrace_core::{CheckpointKind, RetraceEngine, RetraceError};
use tempfile::TempDir;

fn write_file(root: &Path, rel: &str, contents: impl AsRef<[u8]>) {
    let path = root.join(rel);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create parent dirs");
    }
    fs::write(path, contents).expect("write file");
}

fn run_gc_roundtrip(force_fallback: bool) {
    let workspace = TempDir::new().expect("workspace tempdir");
    let storage = TempDir::new().expect("storage tempdir");
    let root = workspace.path();

    let mut engine = RetraceEngine::open_with_storage_dir(root, storage.path(), force_fallback)
        .expect("open engine");

    // Shared file never changes across all 5 checkpoints.
    write_file(root, "shared.txt", "shared-across-all-checkpoints\n");
    write_file(root, "evolving.txt", "version-1-unique-old-blob\n");
    let _cp1 = engine
        .create_checkpoint(CheckpointKind::Manual, Some("cp1"), None, false)
        .expect("cp1")
        .expect("some");

    write_file(root, "evolving.txt", "version-2-unique-old-blob\n");
    let _cp2 = engine
        .create_checkpoint(CheckpointKind::Manual, Some("cp2"), None, false)
        .expect("cp2")
        .expect("some");

    write_file(root, "evolving.txt", "version-3-unique-old-blob\n");
    let _cp3 = engine
        .create_checkpoint(CheckpointKind::Manual, Some("cp3"), None, false)
        .expect("cp3")
        .expect("some");

    write_file(root, "evolving.txt", "version-4-retained\n");
    let cp4 = engine
        .create_checkpoint(CheckpointKind::Manual, Some("cp4"), None, false)
        .expect("cp4")
        .expect("some");

    write_file(root, "evolving.txt", "version-5-retained\n");
    let _cp5 = engine
        .create_checkpoint(CheckpointKind::Manual, Some("cp5"), None, false)
        .expect("cp5")
        .expect("some");

    // Place a stray unreferenced orphan file in objects/cas/.
    let orphan_path = storage.path().join("objects/cas/stray-orphan.zst");
    fs::write(&orphan_path, b"orphan-garbage-bytes").expect("write orphan");

    // Dry run must NOT mutate DB or disk (Duration::ZERO sweeps stray orphan in preview).
    let dry = engine
        .gc_with_grace(2, true, Duration::ZERO)
        .expect("gc dry run");
    assert_eq!(dry.checkpoints_removed, 3);
    assert_eq!(dry.blobs_removed, 3);
    assert_eq!(dry.orphan_files_removed, 1);
    assert!(dry.bytes_reclaimed > 0);
    assert_eq!(engine.db().list_checkpoints(10).expect("list").len(), 5);
    assert!(orphan_path.exists());

    // Actual GC keeping the 2 most recent checkpoints (#4 and #5) with zero grace.
    let report = engine
        .gc_with_grace(2, false, Duration::ZERO)
        .expect("gc live");
    assert_eq!(report.checkpoints_removed, 3);
    assert_eq!(report.blobs_removed, 3);
    assert_eq!(report.orphan_files_removed, 1);
    assert!(report.bytes_reclaimed > 0);
    assert!(!orphan_path.exists());

    let remaining = engine.db().list_checkpoints(10).expect("list remaining");
    assert_eq!(remaining.len(), 2);
    assert_eq!(remaining[0].id, 5);
    assert_eq!(remaining[1].id, 4);
    // Retained checkpoint #4 had parent #3 deleted; FK ON DELETE SET NULL must set parent_id = NULL.
    assert_eq!(remaining[1].parent_id, None);

    // Retained checkpoint #4 and shared.txt must still be fully restorable.
    let _ = engine.restore(cp4.id, &[], false).expect("restore cp4");
    assert_eq!(
        fs::read_to_string(root.join("evolving.txt")).expect("read evolving"),
        "version-4-retained\n"
    );
    assert_eq!(
        fs::read_to_string(root.join("shared.txt")).expect("read shared"),
        "shared-across-all-checkpoints\n"
    );

    // Running GC with keep >= current count is a safe no-op.
    let noop = engine.gc(50, false).expect("gc noop");
    assert_eq!(noop.checkpoints_removed, 0);
    assert_eq!(noop.blobs_removed, 0);
    assert_eq!(noop.orphan_files_removed, 0);
}

#[test]
fn gc_cow_mode_prunes_old_and_preserves_shared_blobs() {
    run_gc_roundtrip(false);
}

#[test]
fn gc_cas_mode_prunes_old_and_preserves_shared_blobs() {
    run_gc_roundtrip(true);
}

#[test]
fn gc_on_empty_db_succeeds_cleanly() {
    let workspace = TempDir::new().expect("workspace tempdir");
    let storage = TempDir::new().expect("storage tempdir");
    let mut engine = RetraceEngine::open_with_storage_dir(workspace.path(), storage.path(), true)
        .expect("open engine");

    let report = engine.gc(50, false).expect("gc empty");
    assert_eq!(report.checkpoints_removed, 0);
    assert_eq!(report.blobs_removed, 0);
    assert_eq!(report.orphan_files_removed, 0);
    assert_eq!(report.bytes_reclaimed, 0);
}

#[test]
fn gc_preserves_fresh_orphan_file_under_default_grace_window() {
    let workspace = TempDir::new().expect("workspace tempdir");
    let storage = TempDir::new().expect("storage tempdir");
    let mut engine = RetraceEngine::open_with_storage_dir(workspace.path(), storage.path(), true)
        .expect("open engine");

    let fresh_orphan = storage.path().join("objects/cas/in-flight.tmp");
    fs::write(&fresh_orphan, b"in-flight-write").expect("write fresh orphan");

    let report = engine.gc(50, false).expect("gc default grace");
    assert_eq!(report.orphan_files_removed, 0);
    assert!(fresh_orphan.exists());
}

#[test]
fn gc_returns_storage_busy_when_lock_is_held() {
    let workspace = TempDir::new().expect("workspace tempdir");
    let storage = TempDir::new().expect("storage tempdir");
    let mut engine = RetraceEngine::open_with_storage_dir(workspace.path(), storage.path(), true)
        .expect("open engine");

    let lock_path = storage.path().join(".retrace.lock");
    let lock_file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .expect("open lockfile");
    lock_file.lock().expect("acquire exclusive lock");

    let err = engine
        .gc(50, false)
        .expect_err("gc should report StorageBusy");
    assert!(matches!(err, RetraceError::StorageBusy));

    drop(lock_file);
    assert!(engine.gc(50, false).is_ok());
}
