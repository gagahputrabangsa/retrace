use std::path::PathBuf;
use thiserror::Error;

pub type Result<T> = std::result::Result<T, RetraceError>;

#[derive(Debug, Error)]
pub enum RetraceError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("failed to parse config TOML at {path}: {source}")]
    ConfigParse {
        path: PathBuf,
        source: toml::de::Error,
    },

    #[error("invalid glob pattern '{pattern}': {source}")]
    InvalidGlob {
        pattern: String,
        source: globset::Error,
    },

    #[error("failed to build glob set: {0}")]
    GlobSet(#[from] globset::Error),

    #[error("ignore/walk error: {0}")]
    Ignore(#[from] ignore::Error),

    #[error("database error: {0}")]
    Database(#[from] rusqlite::Error),

    #[error("invalid checkpoint kind: '{0}'")]
    InvalidCheckpointKind(String),

    #[error("invalid storage kind: '{0}'")]
    InvalidStorageKind(String),

    #[error("could not determine external storage directory for retrace")]
    NoStorageDir,

    #[error("path is outside workspace root: {0}")]
    PathOutsideWorkspace(PathBuf),

    #[error("invalid relative path: '{0}'")]
    InvalidRelativePath(String),

    #[error("file exceeds max_file_size_mb ({max_bytes} bytes): {path} ({size} bytes)")]
    FileTooLarge {
        path: PathBuf,
        size: u64,
        max_bytes: u64,
    },

    #[error("blob '{hash}' not found on disk at {path}")]
    BlobMissing { hash: String, path: PathBuf },

    #[error("no checkpoints exist yet")]
    NoCheckpoints,

    #[error("checkpoint #{0} not found")]
    CheckpointNotFound(i64),

    #[error("nothing to undo: working tree already matches the initial checkpoint")]
    NothingToUndo,

    #[error("filesystem watcher error: {0}")]
    Watcher(#[from] notify::Error),

    #[error("storage is busy: another retrace operation is currently in progress")]
    StorageBusy,
}
