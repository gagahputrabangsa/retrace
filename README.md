# retrace (`rtr`)

> **Instant local time-machine and surgical undo for AI coding agents.**

[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](LICENSE-MIT)
[![Rust 1.89+](https://img.shields.io/badge/rust-1.89%2B-orange.svg)](https://www.rust-lang.org)
<!-- TODO: enable CI badge once pushed to GitHub:
[![CI](https://github.com/gagahputrabangsa/retrace/actions/workflows/ci.yml/badge.svg)](https://github.com/gagahputrabangsa/retrace/actions/workflows/ci.yml)
-->

<!-- TODO: replace with 15s demo GIF -->

`retrace` wraps any CLI coding agent in a transparent PTY, captures debounced full-manifest checkpoints in the background, and lets you inspect diffs and surgically undo mistakes — **including changes to `.env` files, local SQLite databases, and shell side effects** — without touching `.git/`.

---

## 60-Second Quickstart

### Install

**Shell installer (macOS / Linux):**

```sh
curl -fsSL https://raw.githubusercontent.com/gagahputrabangsa/retrace/main/install.sh | sh
```

*(Pin a version with `RETRACE_VERSION=v0.1.0` or change install path with `INSTALL_DIR=/usr/local/bin`.)*

**Prebuilt archives (macOS, Linux, Windows):**

Download from [GitHub Releases](https://github.com/gagahputrabangsa/retrace/releases) and verify with `SHA256SUMS.txt`.

**From source (Rust 1.89+):**

```sh
cargo install --path crates/retrace-cli
```

Both `retrace` and its short alias `rtr` are installed.

### Use

```sh
# Wrap any AI coding agent or command in a watched PTY
rtr -- claude
rtr -- aider --model sonnet

# Manual checkpoint
rtr save "before auth refactor"

# Inspect timeline (relative timestamps by default, or exact UTC)
rtr log
rtr log -n 10 --utc

# Diff latest (or specific) checkpoint against working tree
rtr diff
rtr diff 3 -- src/

# Interactive 3-pane TUI (timeline, file checkboxes, colored unified diff)
rtr tui

# Undo the last change (always takes a pre-rollback safety checkpoint first)
rtr undo

# Surgical restore of specific files or directories (or preview with --dry-run)
rtr restore 3 --only .env --only dev.db
rtr restore 3 --dry-run

# Prune old checkpoints, delete unreferenced blobs, and VACUUM meta.db
rtr gc --keep 50
```

---

## Why `retrace`?

| Capability | `retrace` (`rtr`) | `git checkout` | IDE Checkpoints |
| :--- | :---: | :---: | :---: |
| Captures terminal / bash side effects | Yes | No (uncommitted lost) | Often partial |
| Protects `.gitignore`d `.env` & SQLite DBs | Yes (by default) | No | No |
| Works across any CLI agent via PTY wrapper | Yes | Manual | Tied to one IDE |
| Hybrid OS CoW + BLAKE3/zstd CAS storage | Yes | Packfiles | Varies |
| Zero `.git/` interference or lock contention | Yes | N/A | Sometimes |
| Surgical restore + automatic `pre-rollback` | Yes | Manual | Limited |
| Concurrent `.retrace.lock` GC safety | Yes | No | N/A |

---

## How It Works

- **`retrace-core` (strictly synchronous):** Pure library with zero async runtime (`std::thread`, `crossbeam-channel`, `rayon`).
- **Hybrid Storage Engine:** Uses OS Copy-on-Write (`reflink-copy`) into `objects/cow/<hash>` when supported, automatically falling back to streaming `zstd`-compressed CAS (`objects/cas/<hash>.zst`) when CoW fails or `RETRACE_FORCE_FALLBACK=1`. Every blob is deduplicated by `blake3` hash and committed atomically via sibling temp files + `rename`.
- **Full-Manifest Checkpoints:** SQLite (`meta.db`, WAL mode + `foreign_keys = ON`) stores complete file manifests per checkpoint so `diff`, `restore`, and `gc` stay fast and deterministic.
- **Debounced Watcher:** Uses `notify-debouncer-full` filtered through `SmartFilter`, ignoring `.git/` and `node_modules/` while honoring `always_track`.
- **Safe Concurrency:** Short-lived advisory file locks (`.retrace.lock`) guard mutations (`create_checkpoint`, `restore`, `gc`). `gc` uses `try_lock()` and a 1-hour orphan grace window so it never destroys in-flight files.

---

## Configuration & Environment Variables

Zero config is required. To customize defaults, add `.retrace.toml` to your workspace root:

```toml
debounce_ms = 1500
max_file_size_mb = 250

[filter]
ignore = ["node_modules/", "target/", ".next/", "dist/", "build/", ".git/"]
always_track = [".env*", "**/*.db", "**/*.sqlite*"]
```

Environment variables:

- `RETRACE_FORCE_FALLBACK=1` — Force the `blake3` + `zstd` CAS storage path instead of OS Copy-on-Write.
- `RETRACE_STORAGE_DIR=/path/to/dir` — Override the default external `ProjectDirs` storage directory.

> **Privacy & security:** `.env*`, `**/*.db`, and `**/*.sqlite*` are tracked by default and stored unencrypted in your local OS data directory. See [SECURITY.md](SECURITY.md) for opt-out config and wipe commands.

---

## Development & Testing

```sh
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test --workspace
```

## License

Dual-licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT License](LICENSE-MIT) at your option.
