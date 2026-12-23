# Project Specification: retrace (`rtr`)

> Instant local time-machine and surgical undo for AI coding agents.

## 1. Architecture & Workspace Layout
Cargo workspace with two crates:
- `crates/retrace-core`: Pure synchronous library (storage, SQLite metadata, smart filter, watcher, diff, atomic restore). Zero CLI/TUI dependencies.
- `crates/retrace-cli`: Thin binary wrapper (Clap CLI, `portable-pty` runner, `ratatui` TUI) providing both `retrace` and `rtr` binaries via a shared `lib.rs`.

## 2. Hard Invariants (Non-Negotiable)
1. **Strictly Synchronous:** No `tokio` or async runtime. Use `std::thread`, `crossbeam-channel`, and `rayon`.
2. **Zero Git Interference:** Never read, write, lock, or modify `.git/`.
3. **External Storage Only:** Store all snapshots and SQLite DB outside the project root under `directories::ProjectDirs::from("", "", "retrace")`, scoped by `<blake3_of_canonical_workspace_path>/`.
4. **Hybrid Storage Engine:**
   - Fast path: OS Copy-on-Write via `reflink-copy` (`objects/cow/<hash>`).
   - Fallback path: Content-Addressed Storage via `blake3` + `zstd` (`objects/cas/<hash>.zst`) when CoW fails (`EXDEV`/unsupported FS) OR when `RETRACE_FORCE_FALLBACK=1`.
   - Deduplicate by `blake3_hash` before writing any blob.
5. **Atomic Safety:**
   - Every restore operation MUST capture an automatic `pre-rollback` checkpoint first.
   - File writes during restore MUST write/clone to a sibling temp file in the target directory, apply permissions, then atomically `rename`.
   - Validate all restored paths stay strictly inside workspace root (reject `..` and external symlinks).
   - Clean up empty parent directories left behind when deleting files created after the target checkpoint.
6. **Full Manifest per Checkpoint:** Store complete tracked file entries per checkpoint (not fragile delta chains) to keep `diff`, `restore`, and `gc` fast and deterministic.
7. **Code Hygiene:**
   - No `.unwrap()` or `.expect()` in non-test code inside `retrace-core`. Use `thiserror` for structured errors and `anyhow` in `retrace-cli`.
   - Every phase must pass `cargo test` and `cargo clippy --all-targets -- -D warnings`.

## 3. CLI Interface (`retrace` / `rtr`)
- `rtr -- <CMD...>` — Run command inside PTY with baseline `pre-run` snapshot and debounced `auto-burst` checkpoints.
- `rtr save [MESSAGE]` — Create a manual checkpoint.
- `rtr log [-n LIMIT]` — List checkpoints with timestamp, kind, summary (`+A ~M -D`), and message.
- `rtr diff [ID] [-- PATH...]` — Show unified diff between checkpoint `ID` (default: latest) and working tree.
- `rtr undo` — Roll back to the previous checkpoint (with automatic `pre-rollback` safety snapshot).
- `rtr restore <ID> [--only PATH...] [--dry-run]` — Full or surgical restore to checkpoint `ID`.
- `rtr tui` — Interactive 3-pane `ratatui` timeline, file selector, and diff preview.
- `rtr gc [--keep N]` — Prune old checkpoints beyond `N` (default: 50), delete unreferenced blobs, and `VACUUM`.

## 4. Config File (`.retrace.toml`, Optional)
Default behavior requires zero config. If `.retrace.toml` exists in workspace root:
- `debounce_ms` (default: `1500`)
- `max_file_size_mb` (default: `250`)
- `filter.ignore`: default `["node_modules/", "target/", ".next/", "dist/", "build/", ".git/"]`
- `filter.always_track`: default `[".env*", "**/*.db", "**/*.sqlite*"]` (overrides `.gitignore`)

## 5. SQLite Schema (`meta.db`)
Initialize every connection with:
- `PRAGMA journal_mode = WAL;`
- `PRAGMA foreign_keys = ON;`
- `PRAGMA busy_timeout = 5000;`

```sql
CREATE TABLE IF NOT EXISTS sessions (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    command     TEXT NOT NULL,
    started_at  INTEGER NOT NULL, -- Unix timestamp in milliseconds
    ended_at    INTEGER,
    exit_code   INTEGER
);

CREATE TABLE IF NOT EXISTS checkpoints (
    id             INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id     INTEGER REFERENCES sessions(id) ON DELETE SET NULL,
    parent_id      INTEGER REFERENCES checkpoints(id) ON DELETE SET NULL,
    kind           TEXT NOT NULL CHECK (kind IN ('pre-run', 'auto-burst', 'manual', 'pre-rollback', 'post-run')),
    message        TEXT,
    created_at     INTEGER NOT NULL, -- Unix timestamp in milliseconds
    files_added    INTEGER NOT NULL DEFAULT 0,
    files_modified INTEGER NOT NULL DEFAULT 0,
    files_deleted  INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS blobs (
    blake3_hash    TEXT PRIMARY KEY,
    size           INTEGER NOT NULL,
    storage_kind   TEXT NOT NULL CHECK (storage_kind IN ('cow', 'cas')),
    rel_store_path TEXT NOT NULL,
    created_at     INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS file_entries (
    checkpoint_id INTEGER NOT NULL REFERENCES checkpoints(id) ON DELETE CASCADE,
    rel_path      TEXT NOT NULL,     -- Forward-slash normalized relative path
    blake3_hash   TEXT REFERENCES blobs(blake3_hash) ON DELETE RESTRICT,
    size          INTEGER NOT NULL DEFAULT 0,
    mtime_ns      INTEGER NOT NULL DEFAULT 0,
    unix_mode     INTEGER NOT NULL DEFAULT 420, -- 0644 octal
    is_binary     INTEGER NOT NULL DEFAULT 0,   -- 0 or 1
    is_deleted    INTEGER NOT NULL DEFAULT 0,   -- 0 or 1
    PRIMARY KEY (checkpoint_id, rel_path)
);

CREATE INDEX IF NOT EXISTS idx_checkpoints_created_at ON checkpoints(created_at DESC);
CREATE INDEX IF NOT EXISTS idx_file_entries_hash ON file_entries(blake3_hash);
```

## 6. Approved Dependencies
- `retrace-core`: `rusqlite` (features = `["bundled"]`), `reflink-copy`, `blake3`, `zstd`, `ignore`, `globset`, `rayon`, `notify`, `notify-debouncer-full`, `similar`, `directories`, `serde`, `toml`, `thiserror`, `crossbeam-channel`
- `retrace-cli`: `clap` (features = `["derive"]`), `portable-pty`, `ratatui`, `crossterm`, `anyhow`
- `dev-dependencies`: `tempfile`

## 7. Implementation Roadmap
- **Phase 1:** Cargo workspace (`retrace-core`, `retrace-cli` with `retrace`/`rtr` binaries), `config.rs`, `filter.rs`, `db.rs`, and unit tests.
- **Phase 2:** `storage` module (`HybridStore` with CoW + CAS fallback and `RETRACE_FORCE_FALLBACK=1` support) and atomic extraction.
- **Phase 3:** `snapshot.rs`, `diff.rs`, `restore.rs`, and core CLI commands (`save`, `log`, `diff`, `restore`, `undo`).
- **Phase 4:** `watcher.rs` (debounced FS events) and `pty.rs` (`portable-pty` wrapper with raw mode drop guard and `SIGWINCH` forwarding).
- **Phase 5:** `rtr gc` (prune & vacuum) and `rtr tui` (3-pane `ratatui` interface).