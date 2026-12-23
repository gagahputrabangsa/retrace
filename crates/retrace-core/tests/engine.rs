use std::fs;
use std::path::Path;

use retrace_core::{CheckpointKind, DiffStatus, RetraceEngine, RetraceError};
use tempfile::TempDir;

fn write_file(root: &Path, rel: &str, bytes: impl AsRef<[u8]>) {
    let path = root.join(rel);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create parent dirs");
    }
    fs::write(path, bytes).expect("write file");
}

fn read_text(root: &Path, rel: &str) -> String {
    fs::read_to_string(root.join(rel)).expect("read text")
}

fn setup_engine(force_fallback: bool) -> (TempDir, TempDir, RetraceEngine) {
    let workspace = TempDir::new().expect("workspace tempdir");
    let storage = TempDir::new().expect("storage tempdir");
    let engine =
        RetraceEngine::open_with_storage_dir(workspace.path(), storage.path(), force_fallback)
            .expect("open engine");
    (workspace, storage, engine)
}

#[test]
fn end_to_end_snapshot_diff_restore_and_undo_lifecycle() {
    let (workspace, _storage, mut engine) = setup_engine(false);
    let root = workspace.path();

    // .gitignore ignores .env and dev.db, yet always_track must capture both.
    write_file(root, ".gitignore", ".env\n*.db\n");
    write_file(root, ".env", "API_KEY=original\n");
    write_file(root, "dev.db", b"SQLite\x00original-binary-payload");
    write_file(
        root,
        "src/lib.rs",
        "pub fn greet() -> &'static str { \"hi\" }\n",
    );
    write_file(root, "src/keep.rs", "pub const VERSION: u32 = 1;\n");

    // Checkpoint #1
    let cp1 = engine
        .create_checkpoint(CheckpointKind::Manual, Some("initial"), None, false)
        .expect("create cp1")
        .expect("cp1 exists");
    assert_eq!(cp1.id, 1);

    // Unchanged snapshot with skip_if_unchanged = true returns None.
    let skipped = engine
        .create_checkpoint(CheckpointKind::AutoBurst, None, None, true)
        .expect("skip unchanged");
    assert!(skipped.is_none());

    // Mutate workspace: delete src/lib.rs, corrupt .env, overwrite binary dev.db, add nested junk.rs
    fs::remove_file(root.join("src/lib.rs")).expect("delete src/lib.rs");
    write_file(root, ".env", "API_KEY=CORRUPTED\n");
    write_file(root, "dev.db", b"SQLite\x00CORRUPTED-binary-payload");
    write_file(root, "src/exp/nested/junk.rs", "pub fn junk() {}\n");

    // Checkpoint #2
    let cp2 = engine
        .create_checkpoint(CheckpointKind::Manual, Some("after edits"), None, false)
        .expect("create cp2")
        .expect("cp2 exists");
    assert_eq!(cp2.id, 2);
    assert_eq!(cp2.parent_id, Some(cp1.id));
    assert_eq!(cp2.files_added, 1);
    assert_eq!(cp2.files_modified, 2);
    assert_eq!(cp2.files_deleted, 1);

    // Diff between cp1 and cp2 renders text diffs and flags dev.db as binary.
    let diffs = engine
        .diff_checkpoints(cp1.id, cp2.id, &[])
        .expect("diff cp1 -> cp2");
    assert_eq!(diffs.len(), 4);

    let env_diff = diffs
        .iter()
        .find(|d| d.rel_path == ".env")
        .expect(".env diff");
    assert_eq!(env_diff.status, DiffStatus::Modified);
    assert!(!env_diff.is_binary);
    assert!(env_diff.unified_diff.contains("-API_KEY=original"));
    assert!(env_diff.unified_diff.contains("+API_KEY=CORRUPTED"));

    let db_diff = diffs
        .iter()
        .find(|d| d.rel_path == "dev.db")
        .expect("dev.db diff");
    assert_eq!(db_diff.status, DiffStatus::Modified);
    assert!(db_diff.is_binary);

    let lib_diff = diffs
        .iter()
        .find(|d| d.rel_path == "src/lib.rs")
        .expect("src/lib.rs diff");
    assert_eq!(lib_diff.status, DiffStatus::Deleted);

    let junk_diff = diffs
        .iter()
        .find(|d| d.rel_path == "src/exp/nested/junk.rs")
        .expect("junk.rs diff");
    assert_eq!(junk_diff.status, DiffStatus::Added);

    // Dry-run restore #1 changes neither disk nor checkpoint count.
    let count_before = engine.db().list_checkpoints(100).expect("list").len();
    let dry_plan = engine.restore(cp1.id, &[], true).expect("dry-run restore");
    assert!(dry_plan.safety_checkpoint_id.is_none());
    assert_eq!(
        engine.db().list_checkpoints(100).expect("list").len(),
        count_before
    );
    assert_eq!(read_text(root, ".env"), "API_KEY=CORRUPTED\n");
    assert!(!root.join("src/lib.rs").exists());
    assert!(root.join("src/exp/nested/junk.rs").exists());

    // Surgical restore #1 --only dev.db --only .env restores only those two and creates pre-rollback.
    let only = vec!["dev.db".to_string(), ".env".to_string()];
    let surgical = engine
        .restore(cp1.id, &only, false)
        .expect("surgical restore");
    assert!(surgical.safety_checkpoint_id.is_some());
    assert_eq!(read_text(root, ".env"), "API_KEY=original\n");
    assert_eq!(
        fs::read(root.join("dev.db")).expect("read dev.db"),
        b"SQLite\x00original-binary-payload"
    );
    // Untouched files stay in cp2 state.
    assert!(!root.join("src/lib.rs").exists());
    assert!(root.join("src/exp/nested/junk.rs").exists());

    let safety_cp = engine
        .db()
        .get_checkpoint(surgical.safety_checkpoint_id.expect("safety id"))
        .expect("get safety")
        .expect("exists");
    assert_eq!(safety_cp.kind, CheckpointKind::PreRollback);

    // Full restore #1 restores deleted src/lib.rs and removes junk.rs + emptied src/exp/nested and src/exp.
    let full = engine.restore(cp1.id, &[], false).expect("full restore");
    assert!(full.safety_checkpoint_id.is_some());
    assert!(root.join("src/lib.rs").exists());
    assert_eq!(
        read_text(root, "src/lib.rs"),
        "pub fn greet() -> &'static str { \"hi\" }\n"
    );
    assert!(!root.join("src/exp/nested/junk.rs").exists());
    assert!(!root.join("src/exp/nested").exists());
    assert!(!root.join("src/exp").exists());
    assert!(root.join("src/keep.rs").exists());
}

#[test]
fn undo_dirty_clean_and_double_undo_toggle() {
    let (workspace, _storage, mut engine) = setup_engine(true);
    let root = workspace.path();

    write_file(root, "notes.txt", "v1\n");
    let cp1 = engine
        .create_checkpoint(CheckpointKind::Manual, Some("v1"), None, false)
        .expect("cp1")
        .expect("some");

    write_file(root, "notes.txt", "v2\n");
    let _cp2 = engine
        .create_checkpoint(CheckpointKind::Manual, Some("v2"), None, false)
        .expect("cp2")
        .expect("some");

    // Make working tree dirty relative to cp2.
    write_file(root, "notes.txt", "dirty\n");
    let undo_dirty = engine.undo(false).expect("undo dirty");
    assert_eq!(undo_dirty.target_checkpoint_id, 2);
    assert_eq!(read_text(root, "notes.txt"), "v2\n");

    // Now the latest checkpoint is pre-rollback (which captured "dirty\n").
    // Since working tree is "v2\n", undo restores back to "dirty\n" (undo-the-undo toggle).
    let undo_toggle = engine.undo(false).expect("undo toggle");
    assert_eq!(read_text(root, "notes.txt"), "dirty\n");
    assert!(undo_toggle.safety_checkpoint_id.is_some());

    // Explicitly restore to cp1 and verify we can also toggle cleanly.
    let _ = engine.restore(cp1.id, &[], false).expect("restore cp1");
    assert_eq!(read_text(root, "notes.txt"), "v1\n");
}

#[test]
fn undo_errors_cleanly_with_zero_or_single_clean_checkpoint() {
    let (workspace, _storage, mut engine) = setup_engine(true);
    let root = workspace.path();

    let err_empty = engine
        .undo(false)
        .expect_err("must error with 0 checkpoints");
    assert!(matches!(err_empty, RetraceError::NoCheckpoints));

    write_file(root, "a.txt", "hello\n");
    let _cp1 = engine
        .create_checkpoint(CheckpointKind::Manual, Some("only"), None, false)
        .expect("cp1")
        .expect("some");

    let err_single = engine
        .undo(false)
        .expect_err("must error with single clean checkpoint");
    assert!(matches!(err_single, RetraceError::NothingToUndo));
}
