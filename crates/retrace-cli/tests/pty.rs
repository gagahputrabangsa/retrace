use std::fs;
use std::process::Command;

use retrace_core::{CheckpointKind, RetraceEngine};
use tempfile::TempDir;

#[test]
fn rtr_pty_preserves_exit_code_captures_bursts_and_undo_restores() {
    let workspace = TempDir::new().expect("workspace tempdir");
    let storage = TempDir::new().expect("storage tempdir");
    let root = workspace.path();

    fs::write(root.join(".retrace.toml"), "debounce_ms = 200\n").expect("write config");
    fs::write(root.join(".gitignore"), ".env\n").expect("write gitignore");
    fs::write(root.join(".env"), "API_KEY=initial\n").expect("write .env");
    fs::write(root.join("keep.rs"), "pub fn original() {}\n").expect("write keep.rs");

    let rtr_bin = env!("CARGO_BIN_EXE_rtr");

    // Two edit waves separated by > debounce_ms, modifying .env and deleting keep.rs, exiting 42.
    let script = r#"
printf "API_KEY=wave1\n" > .env
sleep 0.9
rm -f keep.rs
printf "API_KEY=wave2\n" > .env
sleep 0.9
exit 42
"#;

    let output = Command::new(rtr_bin)
        .current_dir(root)
        .env("RETRACE_STORAGE_DIR", storage.path())
        .args(["--", "sh", "-c", script])
        .output()
        .expect("run rtr -- sh -c ...");

    assert_eq!(
        output.status.code(),
        Some(42),
        "expected exit 42; stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );

    let engine =
        RetraceEngine::open_with_storage_dir(root, storage.path(), false).expect("reopen engine");
    let checkpoints = engine.db().list_checkpoints(50).expect("list checkpoints");

    assert!(
        checkpoints.iter().any(|c| c.kind == CheckpointKind::PreRun),
        "missing pre-run checkpoint: {checkpoints:?}"
    );
    let auto_bursts = checkpoints
        .iter()
        .filter(|c| c.kind == CheckpointKind::AutoBurst)
        .count();
    assert!(
        auto_bursts >= 1,
        "expected at least 1 auto-burst checkpoint, got {auto_bursts}: {checkpoints:?}"
    );

    // Undo back to pre-run (checkpoint #1) restores .env and keep.rs.
    let restore_status = Command::new(rtr_bin)
        .current_dir(root)
        .env("RETRACE_STORAGE_DIR", storage.path())
        .args(["restore", "1"])
        .status()
        .expect("run rtr restore 1");
    assert!(restore_status.success());
    assert_eq!(
        fs::read_to_string(root.join(".env")).expect("read .env"),
        "API_KEY=initial\n"
    );
    assert_eq!(
        fs::read_to_string(root.join("keep.rs")).expect("read keep.rs"),
        "pub fn original() {}\n"
    );

    // Also verify `rtr undo` toggles back to the pre-rollback state (wave2, keep.rs deleted).
    let undo_status = Command::new(rtr_bin)
        .current_dir(root)
        .env("RETRACE_STORAGE_DIR", storage.path())
        .arg("undo")
        .status()
        .expect("run rtr undo");
    assert!(undo_status.success());
    assert_eq!(
        fs::read_to_string(root.join(".env")).expect("read .env after undo"),
        "API_KEY=wave2\n"
    );
    assert!(!root.join("keep.rs").exists());
}

#[test]
fn rtr_passes_through_flags_resembling_rtr_flags_and_rejects_empty_command() {
    let workspace = TempDir::new().expect("workspace tempdir");
    let storage = TempDir::new().expect("storage tempdir");
    let rtr_bin = env!("CARGO_BIN_EXE_rtr");

    let output = Command::new(rtr_bin)
        .current_dir(workspace.path())
        .env("RETRACE_STORAGE_DIR", storage.path())
        .stdin(std::process::Stdio::null())
        .args([
            "--",
            "printf",
            "%s\n",
            "--model",
            "sonnet",
            "-v",
            "--dry-run",
        ])
        .output()
        .expect("run rtr -- printf ...");

    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout).replace("\r\n", "\n");
    assert!(
        stdout.ends_with("--model\nsonnet\n-v\n--dry-run\n"),
        "unexpected stdout: {stdout:?}"
    );

    let empty = Command::new(rtr_bin)
        .current_dir(workspace.path())
        .env("RETRACE_STORAGE_DIR", storage.path())
        .arg("--")
        .output()
        .expect("run rtr --");
    assert!(!empty.status.success());
}
