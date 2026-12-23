use std::path::{Component, Path, PathBuf};

use globset::{Glob, GlobSet, GlobSetBuilder};
use ignore::WalkBuilder;
use ignore::gitignore::{Gitignore, GitignoreBuilder};

use crate::config::FilterConfig;
use crate::error::{Result, RetraceError};

/// Normalizes a relative path to forward slashes without a leading `./`.
pub fn normalize_rel_path(path: &Path) -> String {
    let mut parts = Vec::new();
    for component in path.components() {
        if let Component::Normal(seg) = component {
            parts.push(seg.to_string_lossy());
        }
    }
    parts.join("/")
}

/// Returns true if any component of the path is `.git`.
fn contains_git_component(path: &Path) -> bool {
    path.components()
        .any(|c| matches!(c, Component::Normal(name) if name == ".git"))
}

fn compile_pattern(builder: &mut GlobSetBuilder, pattern: &str) -> Result<()> {
    let trimmed = pattern.trim();
    if trimmed.is_empty() {
        return Ok(());
    }

    let normalized = trimmed.replace('\\', "/");
    let has_slash = normalized.trim_end_matches('/').contains('/');
    let is_dir_pattern = normalized.ends_with('/');
    let base = normalized.trim_start_matches('/').trim_end_matches('/');

    if is_dir_pattern {
        let dir_glob = if has_slash {
            base.to_string()
        } else {
            format!("**/{base}")
        };
        let contents_glob = format!("{dir_glob}/**");
        builder.add(
            Glob::new(&dir_glob).map_err(|source| RetraceError::InvalidGlob {
                pattern: pattern.to_string(),
                source,
            })?,
        );
        builder.add(
            Glob::new(&contents_glob).map_err(|source| RetraceError::InvalidGlob {
                pattern: pattern.to_string(),
                source,
            })?,
        );
        if !has_slash {
            builder.add(Glob::new(base).map_err(|source| RetraceError::InvalidGlob {
                pattern: pattern.to_string(),
                source,
            })?);
            builder.add(Glob::new(&format!("{base}/**")).map_err(|source| {
                RetraceError::InvalidGlob {
                    pattern: pattern.to_string(),
                    source,
                }
            })?);
        }
    } else {
        let glob_str = if has_slash {
            base.to_string()
        } else {
            format!("**/{base}")
        };
        builder.add(
            Glob::new(&glob_str).map_err(|source| RetraceError::InvalidGlob {
                pattern: pattern.to_string(),
                source,
            })?,
        );
        if !has_slash {
            builder.add(Glob::new(base).map_err(|source| RetraceError::InvalidGlob {
                pattern: pattern.to_string(),
                source,
            })?);
        }
    }

    Ok(())
}

fn build_globset(patterns: &[String]) -> Result<GlobSet> {
    let mut builder = GlobSetBuilder::new();
    for pattern in patterns {
        compile_pattern(&mut builder, pattern)?;
    }
    Ok(builder.build()?)
}

/// Smart file filter that:
/// 1. Always excludes `.git/` (non-negotiable invariant).
/// 2. Always excludes paths matching `filter.ignore`.
/// 3. Always tracks files matching `filter.always_track`, even if ignored by `.gitignore`.
/// 4. Otherwise respects `.gitignore` rules (root and nested).
#[derive(Debug, Clone)]
pub struct SmartFilter {
    ignore_set: GlobSet,
    always_track_set: GlobSet,
}

impl SmartFilter {
    pub fn new(config: &FilterConfig) -> Result<Self> {
        let mut ignore_patterns = config.ignore.clone();
        if !ignore_patterns
            .iter()
            .any(|p| p.trim() == ".git/" || p.trim() == ".git")
        {
            ignore_patterns.push(".git/".to_string());
        }

        let ignore_set = build_globset(&ignore_patterns)?;
        let always_track_set = build_globset(&config.always_track)?;

        Ok(Self {
            ignore_set,
            always_track_set,
        })
    }

    /// Returns true if the relative path is explicitly hard-ignored (`.git/` or `filter.ignore`).
    pub fn is_hard_ignored(&self, rel_path: &Path) -> bool {
        if contains_git_component(rel_path) {
            return true;
        }
        let normalized = normalize_rel_path(rel_path);
        !normalized.is_empty() && self.ignore_set.is_match(&normalized)
    }

    /// Returns true if the relative path matches `filter.always_track`.
    pub fn is_always_tracked(&self, rel_path: &Path) -> bool {
        let normalized = normalize_rel_path(rel_path);
        !normalized.is_empty() && self.always_track_set.is_match(&normalized)
    }

    /// Check whether a single path inside `workspace_root` should be tracked.
    pub fn should_track(&self, workspace_root: &Path, path: &Path) -> Result<bool> {
        let rel = if path.is_absolute() {
            path.strip_prefix(workspace_root)
                .map_err(|_| RetraceError::PathOutsideWorkspace(path.to_path_buf()))?
        } else {
            path
        };

        if self.is_hard_ignored(rel) {
            return Ok(false);
        }

        if self.is_always_tracked(rel) {
            return Ok(true);
        }

        let is_dir = workspace_root.join(rel).is_dir();
        Ok(!is_ignored_by_gitignore_chain(workspace_root, rel, is_dir))
    }

    /// Walk `workspace_root` and return all tracked file paths as sorted,
    /// forward-slash normalized relative paths.
    pub fn walk_tracked(&self, workspace_root: &Path) -> Result<Vec<String>> {
        let root = workspace_root.to_path_buf();
        let ignore_set = self.ignore_set.clone();

        let mut builder = WalkBuilder::new(&root);
        builder
            .hidden(false)
            .ignore(false)
            .git_ignore(false)
            .git_global(false)
            .git_exclude(false)
            .parents(false)
            .follow_links(false)
            .filter_entry(move |entry| {
                let Ok(rel) = entry.path().strip_prefix(&root) else {
                    return true;
                };
                if rel.as_os_str().is_empty() {
                    return true;
                }
                if contains_git_component(rel) {
                    return false;
                }
                let normalized = normalize_rel_path(rel);
                !ignore_set.is_match(&normalized)
            });

        // Pre-load all reachable `.gitignore` files without descending into hard-ignored dirs.
        let gitignores = load_gitignores(workspace_root, &self.ignore_set)?;

        let mut tracked = Vec::new();
        for result in builder.build() {
            let entry = result?;
            if entry.file_type().is_some_and(|ft| ft.is_file()) {
                let rel = match entry.path().strip_prefix(workspace_root) {
                    Ok(r) => r,
                    Err(_) => continue,
                };
                if self.is_hard_ignored(rel) {
                    continue;
                }
                if !self.is_always_tracked(rel)
                    && is_ignored_by_loaded(&gitignores, workspace_root, rel, false)
                {
                    continue;
                }
                tracked.push(normalize_rel_path(rel));
            }
        }

        tracked.sort();
        Ok(tracked)
    }
}

fn load_gitignores(
    workspace_root: &Path,
    ignore_set: &GlobSet,
) -> Result<Vec<(PathBuf, Gitignore)>> {
    let root = workspace_root.to_path_buf();
    let ignore_set_clone = ignore_set.clone();

    let mut builder = WalkBuilder::new(&root);
    builder
        .hidden(false)
        .ignore(false)
        .git_ignore(false)
        .git_global(false)
        .git_exclude(false)
        .parents(false)
        .follow_links(false)
        .filter_entry(move |entry| {
            let Ok(rel) = entry.path().strip_prefix(&root) else {
                return true;
            };
            if rel.as_os_str().is_empty() {
                return true;
            }
            if contains_git_component(rel) {
                return false;
            }
            let normalized = normalize_rel_path(rel);
            !ignore_set_clone.is_match(&normalized)
        });

    let mut list = Vec::new();
    for result in builder.build() {
        let entry = result?;
        if entry.file_type().is_some_and(|ft| ft.is_file())
            && entry.file_name() == ".gitignore"
            && let Some(dir) = entry.path().parent()
        {
            let mut gi_builder = GitignoreBuilder::new(dir);
            let _ = gi_builder.add(entry.path());
            if let Ok(gi) = gi_builder.build() {
                list.push((dir.to_path_buf(), gi));
            }
        }
    }

    // Sort shallowest to deepest so deeper `.gitignore` files can override parent rules.
    list.sort_by_key(|(dir, _)| dir.components().count());
    Ok(list)
}

fn is_ignored_by_loaded(
    gitignores: &[(PathBuf, Gitignore)],
    workspace_root: &Path,
    rel_path: &Path,
    is_dir: bool,
) -> bool {
    let abs_path = workspace_root.join(rel_path);
    let mut ignored = false;

    for (dir, gi) in gitignores {
        if abs_path.starts_with(dir) {
            match gi.matched_path_or_any_parents(&abs_path, is_dir) {
                ignore::Match::Ignore(_) => ignored = true,
                ignore::Match::Whitelist(_) => ignored = false,
                ignore::Match::None => {}
            }
        }
    }

    ignored
}

fn is_ignored_by_gitignore_chain(workspace_root: &Path, rel_path: &Path, is_dir: bool) -> bool {
    let abs_path = workspace_root.join(rel_path);
    let mut dirs = Vec::new();

    if let Some(parent) = rel_path.parent() {
        let mut current = workspace_root.to_path_buf();
        dirs.push(current.clone());
        for component in parent.components() {
            if let Component::Normal(seg) = component {
                current.push(seg);
                dirs.push(current.clone());
            }
        }
    } else {
        dirs.push(workspace_root.to_path_buf());
    }

    let mut ignored = false;
    for dir in dirs {
        let gi_path = dir.join(".gitignore");
        if gi_path.is_file() {
            let mut builder = GitignoreBuilder::new(&dir);
            let _ = builder.add(&gi_path);
            if let Ok(gi) = builder.build() {
                match gi.matched_path_or_any_parents(&abs_path, is_dir) {
                    ignore::Match::Ignore(_) => ignored = true,
                    ignore::Match::Whitelist(_) => ignored = false,
                    ignore::Match::None => {}
                }
            }
        }
    }

    ignored
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::FilterConfig;
    use std::fs;
    use tempfile::TempDir;

    fn write_file(root: &Path, rel: &str, contents: &str) {
        let path = root.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create parent dirs");
        }
        fs::write(path, contents).expect("write file");
    }

    #[test]
    fn always_track_overrides_gitignore_while_git_and_node_modules_are_ignored() {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path();

        write_file(
            root,
            ".gitignore",
            ".env\n.env.*\n*.db\n*.sqlite*\nnode_modules/\nsecret.log\n",
        );

        // Files that MUST be tracked
        write_file(root, ".env", "API_KEY=123");
        write_file(root, ".env.local", "DEBUG=1");
        write_file(root, "dev.db", "sqlite-bytes");
        write_file(root, "data/app.sqlite3", "sqlite3-bytes");
        write_file(root, "src/main.rs", "fn main() {}");

        // Files that MUST be ignored
        write_file(root, "secret.log", "ignored log");
        write_file(root, "node_modules/pkg/index.js", "module.exports = {};");
        write_file(root, "node_modules/.env", "MUST_BE_IGNORED=1");
        write_file(root, ".git/config", "[core]");
        write_file(root, ".git/HEAD", "ref: refs/heads/main");
        write_file(root, ".git/dev.db", "MUST_BE_IGNORED=1");

        let filter = SmartFilter::new(&FilterConfig::default()).expect("build filter");
        let tracked = filter.walk_tracked(root).expect("walk tracked");

        assert!(tracked.contains(&".env".to_string()), "tracked={tracked:?}");
        assert!(
            tracked.contains(&".env.local".to_string()),
            "tracked={tracked:?}"
        );
        assert!(
            tracked.contains(&"dev.db".to_string()),
            "tracked={tracked:?}"
        );
        assert!(
            tracked.contains(&"data/app.sqlite3".to_string()),
            "tracked={tracked:?}"
        );
        assert!(
            tracked.contains(&"src/main.rs".to_string()),
            "tracked={tracked:?}"
        );

        assert!(!tracked.contains(&"secret.log".to_string()));
        assert!(!tracked.iter().any(|p| p.starts_with("node_modules/")));
        assert!(!tracked.iter().any(|p| p.starts_with(".git/")));

        // Also verify single-path `should_track`
        assert!(
            filter
                .should_track(root, &root.join(".env"))
                .expect("check")
        );
        assert!(
            filter
                .should_track(root, &root.join("dev.db"))
                .expect("check")
        );
        assert!(
            !filter
                .should_track(root, &root.join("secret.log"))
                .expect("check")
        );
        assert!(
            !filter
                .should_track(root, &root.join("node_modules/.env"))
                .expect("check")
        );
        assert!(
            !filter
                .should_track(root, &root.join(".git/dev.db"))
                .expect("check")
        );
    }

    #[test]
    fn git_dir_is_always_excluded_even_when_removed_from_config() {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path();

        write_file(root, ".git/config", "[core]");
        write_file(root, "ok.txt", "hello");

        let custom = FilterConfig {
            ignore: vec![],
            always_track: vec![".env*".to_string()],
        };
        let filter = SmartFilter::new(&custom).expect("build filter");
        let tracked = filter.walk_tracked(root).expect("walk tracked");

        assert_eq!(tracked, vec!["ok.txt"]);
        assert!(
            !filter
                .should_track(root, Path::new(".git/config"))
                .expect("check")
        );
    }

    #[test]
    fn nested_gitignore_is_respected_except_always_track() {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path();

        write_file(root, "sub/.gitignore", "*.tmp\n.env\n");
        write_file(root, "sub/cache.tmp", "temp");
        write_file(root, "sub/.env", "SUB_SECRET=1");
        write_file(root, "sub/keep.rs", "pub fn ok() {}");

        let filter = SmartFilter::new(&FilterConfig::default()).expect("build filter");
        let tracked = filter.walk_tracked(root).expect("walk tracked");

        assert!(tracked.contains(&"sub/.env".to_string()));
        assert!(tracked.contains(&"sub/keep.rs".to_string()));
        assert!(!tracked.contains(&"sub/cache.tmp".to_string()));
    }
}
