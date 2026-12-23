use std::fs;
use std::path::Path;
use std::time::Duration;

use retrace_core::{CheckpointKind, FilterConfig, RetraceEngine, SmartFilter, WorkspaceWatcher};
use tempfile::TempDir;

fn write_file(root: &Path, rel: &str, contents: impl AsRef<[u8]>) {
    let path = root.join(rel);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create parent dirs");
    }
    fs::write(path, contents).expect("write file");
}

#[test]
fn watcher_ignores_git_and_node_modules_but_emits_for_tracked_and_always_track() {
    let workspace = TempDir::new().expect("workspace tempdir");
    let root = workspace.path();

    // Setup .gitignore ignoring .env and *.db, plus pre-create ignored dirs.
    write_file(root, ".gitignore", ".env\n*.db\nnode_modules/\n");
    fs::create_dir_all(root.join(".git")).expect("mkdir .git");
    fs::create_dir_all(root.join("node_modules/pkg")).expect("mkdir node_modules");

    let filter = SmartFilter::new(&FilterConfig::default()).expect("build filter");
    let watcher = WorkspaceWatcher::start(root, filter, 150).expect("start watcher");

    // Writes to ignored paths must NOT emit a burst event.
    write_file(root, ".git/foo", "internal git data");
    write_file(root, "node_modules/pkg/index.js", "module.exports = {};");
    assert!(
        watcher
            .receiver()
            .recv_timeout(Duration::from_millis(600))
            .is_err(),
        "ignored writes must not emit FsBurst"
    );

    // Write to .gitignore-overridden .env MUST emit a burst.
    write_file(root, ".env", "SECRET=1\n");
    let burst_env = watcher
        .receiver()
        .recv_timeout(Duration::from_secs(3))
        .expect("expected FsBurst for .env");
    assert!(burst_env.changed_count >= 1);

    // Write to .gitignore-overridden dev.db MUST emit a burst.
    write_file(root, "dev.db", b"SQLite\x00bytes");
    let burst_db = watcher
        .receiver()
        .recv_timeout(Duration::from_secs(3))
        .expect("expected FsBurst for dev.db");
    assert!(burst_db.changed_count >= 1);
}

#[test]
fn two_edit_waves_produce_two_distinct_auto_burst_checkpoints() {
    let workspace = TempDir::new().expect("workspace tempdir");
    let storage = TempDir::new().expect("storage tempdir");
    let root = workspace.path();

    write_file(root, ".retrace.toml", "debounce_ms = 200\n");
    write_file(root, "app.txt", "baseline\n");

    let mut engine =
        RetraceEngine::open_with_storage_dir(root, storage.path(), true).expect("open engine");
    let session_id = engine.start_session("mock-waves").expect("start session");
    let _pre = engine
        .create_checkpoint(
            CheckpointKind::PreRun,
            Some("baseline"),
            Some(session_id),
            false,
        )
        .expect("pre-run")
        .expect("some");

    let watcher =
        WorkspaceWatcher::start(root, engine.filter().clone(), engine.config().debounce_ms)
            .expect("start watcher");

    // Wave 1
    write_file(root, "app.txt", "wave-1\n");
    let _ = watcher
        .receiver()
        .recv_timeout(Duration::from_secs(3))
        .expect("wave 1 burst");
    let cp_wave1 = engine
        .create_checkpoint(CheckpointKind::AutoBurst, None, Some(session_id), true)
        .expect("wave 1 cp")
        .expect("wave 1 changed");
    assert_eq!(cp_wave1.kind, CheckpointKind::AutoBurst);

    // Sleep past debounce window before wave 2.
    std::thread::sleep(Duration::from_millis(500));

    // Wave 2
    write_file(root, "app.txt", "wave-2\n");
    let _ = watcher
        .receiver()
        .recv_timeout(Duration::from_secs(3))
        .expect("wave 2 burst");
    let cp_wave2 = engine
        .create_checkpoint(CheckpointKind::AutoBurst, None, Some(session_id), true)
        .expect("wave 2 cp")
        .expect("wave 2 changed");
    assert_eq!(cp_wave2.kind, CheckpointKind::AutoBurst);
    assert_ne!(cp_wave1.id, cp_wave2.id);

    engine
        .finish_session(session_id, 0)
        .expect("finish session");
    let session = engine
        .db()
        .get_session(session_id)
        .expect("get session")
        .expect("exists");
    assert_eq!(session.exit_code, Some(0));
    assert!(session.ended_at.is_some());
}
