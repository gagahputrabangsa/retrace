use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::config::Config;
use crate::db::{Blob, Database, StorageKind};
use crate::error::{Result, RetraceError};

const STREAM_BUFFER_BYTES: usize = 64 * 1024;
const BINARY_DETECT_BYTES: usize = 8 * 1024;
const ZSTD_LEVEL: i32 = 3;
const ENV_FORCE_FALLBACK: &str = "RETRACE_FORCE_FALLBACK";
const COW_SUBDIR: &str = "objects/cow";
const CAS_SUBDIR: &str = "objects/cas";

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredFile {
    pub blob: Blob,
    pub is_binary: bool,
    pub deduplicated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileDigest {
    pub blake3_hash: String,
    pub size: u64,
    pub is_binary: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BlobRead {
    Content(Vec<u8>),
    TooLarge,
}

/// Hybrid content-addressed + Copy-on-Write blob store backed by SQLite metadata.
#[derive(Debug, Clone)]
pub struct HybridStore {
    store_root: PathBuf,
    max_file_size_bytes: u64,
    force_fallback: bool,
}

impl HybridStore {
    /// Create a `HybridStore` using `store_root` (the external per-workspace directory).
    /// Respects `RETRACE_FORCE_FALLBACK=1` from the environment.
    pub fn new(store_root: impl Into<PathBuf>, config: &Config) -> Result<Self> {
        let force_fallback = std::env::var(ENV_FORCE_FALLBACK)
            .map(|v| v == "1")
            .unwrap_or(false);
        Self::with_force_fallback(store_root, config, force_fallback)
    }

    /// Create a `HybridStore` with an explicit `force_fallback` setting.
    /// Useful for deterministic testing without mutating process-wide environment variables.
    pub fn with_force_fallback(
        store_root: impl Into<PathBuf>,
        config: &Config,
        force_fallback: bool,
    ) -> Result<Self> {
        let store_root = store_root.into();
        fs::create_dir_all(store_root.join(COW_SUBDIR))?;
        fs::create_dir_all(store_root.join(CAS_SUBDIR))?;
        let max_file_size_bytes = config.max_file_size_mb.saturating_mul(1024 * 1024);
        Ok(Self {
            store_root,
            max_file_size_bytes,
            force_fallback,
        })
    }

    pub fn store_root(&self) -> &Path {
        &self.store_root
    }

    pub fn cow_dir(&self) -> PathBuf {
        self.store_root.join(COW_SUBDIR)
    }

    pub fn cas_dir(&self) -> PathBuf {
        self.store_root.join(CAS_SUBDIR)
    }

    pub fn force_fallback(&self) -> bool {
        self.force_fallback
    }

    /// Compute the BLAKE3 hash, file size, and binary detection flag (`0x00` in first 8 KB)
    /// in a single buffered streaming pass, enforcing `max_file_size_mb`.
    pub fn hash_and_inspect_file(&self, path: &Path) -> Result<FileDigest> {
        let file = File::open(path)?;
        let mut reader = BufReader::with_capacity(STREAM_BUFFER_BYTES, file);
        let mut hasher = blake3::Hasher::new();
        let mut buf = [0u8; STREAM_BUFFER_BYTES];
        let mut total_size: u64 = 0;
        let mut sniffed: usize = 0;
        let mut is_binary = false;

        loop {
            let n = reader.read(&mut buf)?;
            if n == 0 {
                break;
            }
            total_size = total_size.saturating_add(n as u64);
            if total_size > self.max_file_size_bytes {
                return Err(RetraceError::FileTooLarge {
                    path: path.to_path_buf(),
                    size: total_size,
                    max_bytes: self.max_file_size_bytes,
                });
            }
            if !is_binary && sniffed < BINARY_DETECT_BYTES {
                let check_len = (BINARY_DETECT_BYTES - sniffed).min(n);
                if buf[..check_len].contains(&0) {
                    is_binary = true;
                }
                sniffed += check_len;
            }
            hasher.update(&buf[..n]);
        }

        Ok(FileDigest {
            blake3_hash: hasher.finalize().to_hex().to_string(),
            size: total_size,
            is_binary,
        })
    }

    /// Store a file into the hybrid store with deduplication and atomic temp-file rename.
    pub fn store_file(&self, db: &Database, src_path: &Path) -> Result<StoredFile> {
        let digest = self.hash_and_inspect_file(src_path)?;

        if let Some(existing) = db.get_blob(&digest.blake3_hash)? {
            let disk_path = self.store_root.join(&existing.rel_store_path);
            if disk_path.is_file() {
                return Ok(StoredFile {
                    blob: existing,
                    is_binary: digest.is_binary,
                    deduplicated: true,
                });
            }
        }

        let (storage_kind, rel_store_path) = if !self.force_fallback {
            match self.write_cow_blob(src_path, &digest.blake3_hash) {
                Ok(rel) => (StorageKind::Cow, rel),
                Err(_) => (
                    StorageKind::Cas,
                    self.write_cas_blob(src_path, &digest.blake3_hash)?,
                ),
            }
        } else {
            (
                StorageKind::Cas,
                self.write_cas_blob(src_path, &digest.blake3_hash)?,
            )
        };

        let blob = Blob {
            blake3_hash: digest.blake3_hash,
            size: digest.size as i64,
            storage_kind,
            rel_store_path,
            created_at: now_unix_ms(),
        };

        db.insert_blob(&blob)?;

        Ok(StoredFile {
            blob,
            is_binary: digest.is_binary,
            deduplicated: false,
        })
    }

    /// Atomically materialize a stored blob to `<workspace_root>/<rel_path>`.
    /// Validates that the target path stays strictly inside `workspace_root`,
    /// writes to a sibling temp file, sets Unix permissions, and atomically renames.
    pub fn restore_blob(
        &self,
        blob: &Blob,
        workspace_root: &Path,
        rel_path: &str,
        unix_mode: u32,
    ) -> Result<PathBuf> {
        let target_path = validate_target_path(workspace_root, rel_path)?;
        let blob_path = self.store_root.join(&blob.rel_store_path);
        if !blob_path.is_file() {
            return Err(RetraceError::BlobMissing {
                hash: blob.blake3_hash.clone(),
                path: blob_path,
            });
        }

        let parent = target_path
            .parent()
            .ok_or_else(|| RetraceError::InvalidRelativePath(rel_path.to_string()))?;
        fs::create_dir_all(parent)?;

        // Re-verify canonical parent stays strictly inside canonical workspace root.
        let canonical_root = fs::canonicalize(workspace_root)?;
        let canonical_parent = fs::canonicalize(parent)?;
        if !canonical_parent.starts_with(&canonical_root) {
            return Err(RetraceError::PathOutsideWorkspace(target_path));
        }

        let tmp_path = parent.join(unique_tmp_name());
        let mut guard = TempFileGuard::new(tmp_path.clone());

        match blob.storage_kind {
            StorageKind::Cow => {
                if reflink_copy::reflink(&blob_path, &tmp_path).is_err() {
                    let _ = fs::remove_file(&tmp_path);
                    copy_file_buffered(&blob_path, &tmp_path)?;
                }
            }
            StorageKind::Cas => {
                decompress_zstd_to_temp(&blob_path, &tmp_path)?;
            }
        }

        apply_unix_mode(&tmp_path, unix_mode)?;
        fs::rename(&tmp_path, &target_path)?;
        guard.disarm();

        Ok(target_path)
    }

    /// Read up to `max_bytes` from a stored blob using bounded streaming reads.
    /// Returns `BlobRead::TooLarge` if the decompressed content exceeds `max_bytes`.
    pub fn read_blob_bytes(&self, blob: &Blob, max_bytes: usize) -> Result<BlobRead> {
        let blob_path = self.store_root.join(&blob.rel_store_path);
        if !blob_path.is_file() {
            return Err(RetraceError::BlobMissing {
                hash: blob.blake3_hash.clone(),
                path: blob_path,
            });
        }

        let limit = (max_bytes as u64).saturating_add(1);
        let mut buf = Vec::new();
        let file = File::open(&blob_path)?;
        let reader = BufReader::with_capacity(STREAM_BUFFER_BYTES, file);

        match blob.storage_kind {
            StorageKind::Cow => {
                reader.take(limit).read_to_end(&mut buf)?;
            }
            StorageKind::Cas => {
                let decoder = zstd::stream::read::Decoder::new(reader)?;
                decoder.take(limit).read_to_end(&mut buf)?;
            }
        }

        if buf.len() > max_bytes {
            Ok(BlobRead::TooLarge)
        } else {
            Ok(BlobRead::Content(buf))
        }
    }

    /// Expose target path validation for safe deletion during restore.
    pub(crate) fn validate_workspace_path(
        &self,
        workspace_root: &Path,
        rel_path: &str,
    ) -> Result<PathBuf> {
        validate_target_path(workspace_root, rel_path)
    }

    fn write_cow_blob(&self, src_path: &Path, hash: &str) -> Result<String> {
        let dir = self.cow_dir();
        fs::create_dir_all(&dir)?;
        let tmp_path = dir.join(unique_tmp_name());
        let dest_path = dir.join(hash);
        let mut guard = TempFileGuard::new(tmp_path.clone());

        reflink_copy::reflink(src_path, &tmp_path)?;
        fs::rename(&tmp_path, &dest_path)?;
        guard.disarm();

        Ok(format!("{COW_SUBDIR}/{hash}"))
    }

    fn write_cas_blob(&self, src_path: &Path, hash: &str) -> Result<String> {
        let dir = self.cas_dir();
        fs::create_dir_all(&dir)?;
        let tmp_path = dir.join(unique_tmp_name());
        let dest_path = dir.join(format!("{hash}.zst"));
        let mut guard = TempFileGuard::new(tmp_path.clone());

        let src_file = File::open(src_path)?;
        let mut reader = BufReader::with_capacity(STREAM_BUFFER_BYTES, src_file);
        let tmp_file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)?;
        let mut writer = BufWriter::with_capacity(STREAM_BUFFER_BYTES, tmp_file);

        zstd::stream::copy_encode(&mut reader, &mut writer, ZSTD_LEVEL)?;
        writer.flush()?;
        drop(writer);

        fs::rename(&tmp_path, &dest_path)?;
        guard.disarm();

        Ok(format!("{CAS_SUBDIR}/{hash}.zst"))
    }
}

fn validate_target_path(workspace_root: &Path, rel_path: &str) -> Result<PathBuf> {
    if rel_path.is_empty() || rel_path.contains('\0') {
        return Err(RetraceError::InvalidRelativePath(rel_path.to_string()));
    }

    let rel = Path::new(rel_path);
    if rel.is_absolute() {
        return Err(RetraceError::InvalidRelativePath(rel_path.to_string()));
    }

    let mut clean_rel = PathBuf::new();
    for component in rel.components() {
        match component {
            Component::Normal(seg) => {
                if seg == ".git" {
                    return Err(RetraceError::PathOutsideWorkspace(workspace_root.join(rel)));
                }
                clean_rel.push(seg);
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(RetraceError::PathOutsideWorkspace(workspace_root.join(rel)));
            }
        }
    }

    if clean_rel.as_os_str().is_empty() {
        return Err(RetraceError::InvalidRelativePath(rel_path.to_string()));
    }

    let canonical_root = fs::canonicalize(workspace_root)?;
    let mut current = canonical_root.clone();
    for seg in clean_rel.components() {
        current.push(seg);
        if let Ok(meta) = fs::symlink_metadata(&current) {
            if meta.file_type().is_symlink() {
                let resolved = fs::canonicalize(&current).map_err(|_| {
                    RetraceError::PathOutsideWorkspace(workspace_root.join(&clean_rel))
                })?;
                if !resolved.starts_with(&canonical_root) {
                    return Err(RetraceError::PathOutsideWorkspace(resolved));
                }
            } else if current.is_dir() {
                let resolved = fs::canonicalize(&current)?;
                if !resolved.starts_with(&canonical_root) {
                    return Err(RetraceError::PathOutsideWorkspace(resolved));
                }
            }
        }
    }

    Ok(canonical_root.join(clean_rel))
}

fn copy_file_buffered(src: &Path, dst: &Path) -> io::Result<()> {
    let src_file = File::open(src)?;
    let mut reader = BufReader::with_capacity(STREAM_BUFFER_BYTES, src_file);
    let dst_file = OpenOptions::new().write(true).create_new(true).open(dst)?;
    let mut writer = BufWriter::with_capacity(STREAM_BUFFER_BYTES, dst_file);
    io::copy(&mut reader, &mut writer)?;
    writer.flush()?;
    Ok(())
}

fn decompress_zstd_to_temp(src: &Path, dst: &Path) -> io::Result<()> {
    let src_file = File::open(src)?;
    let mut reader = BufReader::with_capacity(STREAM_BUFFER_BYTES, src_file);
    let dst_file = OpenOptions::new().write(true).create_new(true).open(dst)?;
    let mut writer = BufWriter::with_capacity(STREAM_BUFFER_BYTES, dst_file);
    zstd::stream::copy_decode(&mut reader, &mut writer)?;
    writer.flush()?;
    Ok(())
}

#[cfg(unix)]
fn apply_unix_mode(path: &Path, mode: u32) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
}

#[cfg(not(unix))]
fn apply_unix_mode(_path: &Path, _mode: u32) -> io::Result<()> {
    Ok(())
}

fn unique_tmp_name() -> String {
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    format!(".retrace-tmp-{}-{nanos}-{seq}", std::process::id())
}

fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

struct TempFileGuard {
    path: PathBuf,
    armed: bool,
}

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_file(&self.path);
        }
    }
}
