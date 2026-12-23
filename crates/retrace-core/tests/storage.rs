use std::fs;
use std::path::Path;

use retrace_core::{Config, Database, HybridStore, RetraceError, StorageKind};
use tempfile::TempDir;

fn deterministic_random_bytes(len: usize, seed: u64) -> Vec<u8> {
    let mut state = seed;
    let mut out = Vec::with_capacity(len);
    for _ in 0..len {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        out.push((state >> 33) as u8);
    }
    // Guarantee a null byte in the first 8 KB for binary detection.
    if len > 100 {
        out[42] = 0;
    }
    out
}

fn blake3_hex(path: &Path) -> String {
    let data = fs::read(path).expect("read file for hash check");
    blake3::hash(&data).to_hex().to_string()
}

fn run_store_and_restore_roundtrip(force_fallback: bool) {
    let workspace = TempDir::new().expect("workspace tempdir");
    let storage_dir = TempDir::new().expect("storage tempdir");
    let config = Config::default();

    let db = Database::open(&storage_dir.path().join("meta.db")).expect("open db");
    let store = HybridStore::with_force_fallback(storage_dir.path(), &config, force_fallback)
        .expect("init store");

    // Text file
    let text_src = workspace.path().join("scripts/hello.sh");
    fs::create_dir_all(text_src.parent().expect("parent")).expect("mkdir");
    fs::write(&text_src, "#!/bin/sh\necho hello retrace\n").expect("write text");

    // 5 MB binary file
    let bin_src = workspace.path().join("data/payload.bin");
    fs::create_dir_all(bin_src.parent().expect("parent")).expect("mkdir");
    let bin_bytes = deterministic_random_bytes(5 * 1024 * 1024, 0xDEAD_BEEF_CAFE_BABEu64);
    fs::write(&bin_src, &bin_bytes).expect("write bin");

    let text_hash = blake3_hex(&text_src);
    let bin_hash = blake3_hex(&bin_src);

    let stored_text = store.store_file(&db, &text_src).expect("store text");
    let stored_bin = store.store_file(&db, &bin_src).expect("store bin");

    assert!(!stored_text.is_binary);
    assert!(!stored_text.deduplicated);
    assert_eq!(stored_text.blob.blake3_hash, text_hash);

    assert!(stored_bin.is_binary);
    assert!(!stored_bin.deduplicated);
    assert_eq!(stored_bin.blob.blake3_hash, bin_hash);
    assert_eq!(stored_bin.blob.size, (5 * 1024 * 1024) as i64);

    if force_fallback {
        assert_eq!(stored_text.blob.storage_kind, StorageKind::Cas);
        assert_eq!(stored_bin.blob.storage_kind, StorageKind::Cas);
        assert!(stored_text.blob.rel_store_path.ends_with(".zst"));
        assert!(stored_bin.blob.rel_store_path.ends_with(".zst"));
    } else {
        #[cfg(target_os = "macos")]
        {
            assert_eq!(stored_text.blob.storage_kind, StorageKind::Cow);
            assert_eq!(stored_bin.blob.storage_kind, StorageKind::Cow);
            assert!(!stored_text.blob.rel_store_path.ends_with(".zst"));
            assert!(!stored_bin.blob.rel_store_path.ends_with(".zst"));
        }
    }

    // Remove originals and restore them into a fresh workspace directory
    let restore_ws = TempDir::new().expect("restore workspace");
    let restored_text = store
        .restore_blob(
            &stored_text.blob,
            restore_ws.path(),
            "scripts/hello.sh",
            0o755,
        )
        .expect("restore text");
    let restored_bin = store
        .restore_blob(
            &stored_bin.blob,
            restore_ws.path(),
            "data/payload.bin",
            0o640,
        )
        .expect("restore bin");

    assert_eq!(blake3_hex(&restored_text), text_hash);
    assert_eq!(blake3_hex(&restored_bin), bin_hash);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let text_mode = fs::metadata(&restored_text)
            .expect("text meta")
            .permissions()
            .mode()
            & 0o777;
        let bin_mode = fs::metadata(&restored_bin)
            .expect("bin meta")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(text_mode, 0o755);
        assert_eq!(bin_mode, 0o640);
    }
}

#[test]
fn store_and_restore_normal_mode() {
    run_store_and_restore_roundtrip(false);
}

#[test]
fn store_and_restore_force_fallback_cas_mode() {
    run_store_and_restore_roundtrip(true);
}

fn run_dedup_test(force_fallback: bool) {
    let workspace = TempDir::new().expect("workspace");
    let storage_dir = TempDir::new().expect("storage");
    let config = Config::default();

    let db = Database::open(&storage_dir.path().join("meta.db")).expect("open db");
    let store = HybridStore::with_force_fallback(storage_dir.path(), &config, force_fallback)
        .expect("store");

    let file_a = workspace.path().join("a.txt");
    let file_b = workspace.path().join("b.txt");
    fs::write(&file_a, "identical content for dedup").expect("write a");
    fs::write(&file_b, "identical content for dedup").expect("write b");

    let stored_a = store.store_file(&db, &file_a).expect("store a");
    let stored_b = store.store_file(&db, &file_b).expect("store b");

    assert!(!stored_a.deduplicated);
    assert!(stored_b.deduplicated);
    assert_eq!(stored_a.blob.blake3_hash, stored_b.blob.blake3_hash);
    assert_eq!(stored_a.blob.rel_store_path, stored_b.blob.rel_store_path);

    let blob_count: i64 = db
        .connection()
        .query_row("SELECT COUNT(*) FROM blobs", [], |r| r.get(0))
        .expect("count blobs");
    assert_eq!(blob_count, 1);
}

#[test]
fn deduplicates_identical_files_normal_mode() {
    run_dedup_test(false);
}

#[test]
fn deduplicates_identical_files_cas_mode() {
    run_dedup_test(true);
}

#[test]
fn rejects_path_traversal_and_external_symlink() {
    let workspace = TempDir::new().expect("workspace");
    let outside = TempDir::new().expect("outside");
    let storage_dir = TempDir::new().expect("storage");
    let config = Config::default();

    let db = Database::open(&storage_dir.path().join("meta.db")).expect("open db");
    let store = HybridStore::with_force_fallback(storage_dir.path(), &config, true).expect("store");

    let src = workspace.path().join("safe.txt");
    fs::write(&src, "safe content").expect("write safe");
    let stored = store.store_file(&db, &src).expect("store safe");

    let traversal_err = store
        .restore_blob(&stored.blob, workspace.path(), "../escape.txt", 0o644)
        .expect_err("must reject traversal");
    assert!(matches!(
        traversal_err,
        RetraceError::PathOutsideWorkspace(_)
    ));

    let git_err = store
        .restore_blob(&stored.blob, workspace.path(), ".git/config", 0o644)
        .expect_err("must reject .git");
    assert!(matches!(git_err, RetraceError::PathOutsideWorkspace(_)));

    #[cfg(unix)]
    {
        let external_dir = outside.path().join("target_dir");
        fs::create_dir_all(&external_dir).expect("mkdir outside");
        let link_path = workspace.path().join("evil_link");
        std::os::unix::fs::symlink(&external_dir, &link_path).expect("create symlink");

        let symlink_err = store
            .restore_blob(
                &stored.blob,
                workspace.path(),
                "evil_link/escaped.txt",
                0o644,
            )
            .expect_err("must reject external symlink");
        assert!(matches!(symlink_err, RetraceError::PathOutsideWorkspace(_)));

        let outside_file = outside.path().join("target.txt");
        fs::write(&outside_file, "do not touch").expect("write outside target");
        let evil_file_link = workspace.path().join("evil_file");
        std::os::unix::fs::symlink(&outside_file, &evil_file_link).expect("create file symlink");

        let file_symlink_err = store
            .restore_blob(&stored.blob, workspace.path(), "evil_file", 0o644)
            .expect_err("must reject final-target external symlink");
        assert!(matches!(
            file_symlink_err,
            RetraceError::PathOutsideWorkspace(_)
        ));
        assert_eq!(
            fs::read_to_string(&outside_file).expect("read outside target"),
            "do not touch"
        );
    }
}

#[test]
fn rejects_file_exceeding_max_file_size_mb() {
    let workspace = TempDir::new().expect("workspace");
    let storage_dir = TempDir::new().expect("storage");
    let config = Config {
        max_file_size_mb: 1,
        ..Config::default()
    };

    let db = Database::open(&storage_dir.path().join("meta.db")).expect("open db");
    let store = HybridStore::with_force_fallback(storage_dir.path(), &config, true).expect("store");

    let big_file = workspace.path().join("too_big.bin");
    fs::write(&big_file, vec![1u8; 1024 * 1024 + 1]).expect("write big file");

    let err = store
        .store_file(&db, &big_file)
        .expect_err("must reject oversized file");
    assert!(matches!(err, RetraceError::FileTooLarge { .. }));
}
