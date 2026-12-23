use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{Result, RetraceError};

pub const CONFIG_FILE_NAME: &str = ".retrace.toml";
pub const DEFAULT_DEBOUNCE_MS: u64 = 1500;
pub const DEFAULT_MAX_FILE_SIZE_MB: u64 = 250;

pub const DEFAULT_IGNORE_PATTERNS: &[&str] = &[
    "node_modules/",
    "target/",
    ".next/",
    "dist/",
    "build/",
    ".git/",
];

pub const DEFAULT_ALWAYS_TRACK_PATTERNS: &[&str] = &[".env*", "**/*.db", "**/*.sqlite*"];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub debounce_ms: u64,
    pub max_file_size_mb: u64,
    pub filter: FilterConfig,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            debounce_ms: DEFAULT_DEBOUNCE_MS,
            max_file_size_mb: DEFAULT_MAX_FILE_SIZE_MB,
            filter: FilterConfig::default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FilterConfig {
    pub ignore: Vec<String>,
    pub always_track: Vec<String>,
}

impl Default for FilterConfig {
    fn default() -> Self {
        Self {
            ignore: DEFAULT_IGNORE_PATTERNS
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
            always_track: DEFAULT_ALWAYS_TRACK_PATTERNS
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
        }
    }
}

impl Config {
    /// Load `.retrace.toml` from `workspace_root`, or return default settings if absent.
    pub fn load_from_workspace(workspace_root: &Path) -> Result<Self> {
        let path = workspace_root.join(CONFIG_FILE_NAME);
        if !path.exists() {
            return Ok(Self::default());
        }
        Self::load_from_path(&path)
    }

    /// Load configuration from a specific TOML file path.
    pub fn load_from_path(path: &Path) -> Result<Self> {
        let raw = fs::read_to_string(path)?;
        toml::from_str(&raw).map_err(|source| RetraceError::ConfigParse {
            path: path.to_path_buf(),
            source,
        })
    }

    /// Compute the external storage directory for a workspace root:
    /// `<ProjectDirs::data_dir()>/<blake3_of_canonical_workspace_path>/`
    pub fn workspace_storage_dir(workspace_root: &Path) -> Result<PathBuf> {
        let project_dirs =
            directories::ProjectDirs::from("", "", "retrace").ok_or(RetraceError::NoStorageDir)?;
        let canonical = fs::canonicalize(workspace_root)?;
        let hash = blake3::hash(canonical.to_string_lossy().as_bytes());
        Ok(project_dirs.data_dir().join(hash.to_hex().as_str()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn missing_config_uses_defaults() {
        let dir = TempDir::new().expect("tempdir");
        let cfg = Config::load_from_workspace(dir.path()).expect("load config");

        assert_eq!(cfg.debounce_ms, 1500);
        assert_eq!(cfg.max_file_size_mb, 250);
        assert_eq!(
            cfg.filter.ignore,
            vec![
                "node_modules/",
                "target/",
                ".next/",
                "dist/",
                "build/",
                ".git/"
            ]
        );
        assert_eq!(
            cfg.filter.always_track,
            vec![".env*", "**/*.db", "**/*.sqlite*"]
        );
    }

    #[test]
    fn partial_config_merges_with_defaults() {
        let dir = TempDir::new().expect("tempdir");
        fs::write(
            dir.path().join(CONFIG_FILE_NAME),
            r#"
debounce_ms = 500

[filter]
always_track = [".env*", "**/*.db"]
"#,
        )
        .expect("write config");

        let cfg = Config::load_from_workspace(dir.path()).expect("load config");
        assert_eq!(cfg.debounce_ms, 500);
        assert_eq!(cfg.max_file_size_mb, 250);
        assert_eq!(cfg.filter.ignore, FilterConfig::default().ignore);
        assert_eq!(cfg.filter.always_track, vec![".env*", "**/*.db"]);
    }

    #[test]
    fn invalid_toml_returns_error() {
        let dir = TempDir::new().expect("tempdir");
        fs::write(dir.path().join(CONFIG_FILE_NAME), "debounce_ms = [broken")
            .expect("write bad config");

        let err = Config::load_from_workspace(dir.path()).expect_err("should fail");
        assert!(matches!(err, RetraceError::ConfigParse { .. }));
    }

    #[test]
    fn workspace_storage_dir_is_external_and_deterministic() {
        let dir = TempDir::new().expect("tempdir");
        let a = Config::workspace_storage_dir(dir.path()).expect("storage dir a");
        let b = Config::workspace_storage_dir(dir.path()).expect("storage dir b");
        assert_eq!(a, b);
        assert!(!a.starts_with(dir.path()));
    }
}
