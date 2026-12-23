# Security Policy

## Local-Only Design

`retrace` (`rtr`) is strictly local-only:

- **Zero telemetry** and **zero network calls**.
- **Zero `.git/` interference** — `retrace` never reads, writes, locks, or modifies `.git/`.
- **External storage only** — snapshots and SQLite metadata (`meta.db`) are stored outside your repository under the OS data directory (`directories::ProjectDirs::from("", "", "retrace")`), scoped by the BLAKE3 hash of the canonical workspace path.
- **Path & symlink safety** — restore operations reject `..` traversal, `.git/` targets, and symlinks pointing outside the workspace root.

## Important: Sensitive Files Tracked by Default

By default, `retrace` **overrides `.gitignore`** to capture local state that AI coding agents frequently break or overwrite:

- `.env*`
- `**/*.db`
- `**/*.sqlite*`

These snapshots are stored **unencrypted** on disk inside the external `retrace` data directory, inheriting your local OS user/filesystem permissions.

### How to Exclude Sensitive Files

Create `.retrace.toml` in your project root to customize `filter.always_track` and `filter.ignore`:

```toml
debounce_ms = 1500
max_file_size_mb = 250

[filter]
ignore = ["node_modules/", "target/", ".next/", "dist/", "build/", ".git/", ".env*"]
always_track = ["**/*.db", "**/*.sqlite*"]
```

Or clear `always_track` completely:

```toml
[filter]
always_track = []
```

### Inspecting or Wiping Stored Snapshots

Snapshots live under:

- **macOS:** `~/Library/Application Support/retrace/`
- **Linux:** `${XDG_DATA_HOME:-~/.local/share}/retrace/`
- **Windows:** `%APPDATA%\retrace\data\`

To remove old checkpoints from a workspace safely while keeping the latest ones:

```sh
rtr gc --keep 10
```

To completely wipe all stored snapshots across all workspaces:

```sh
# macOS
rm -rf "$HOME/Library/Application Support/retrace"

# Linux
rm -rf "${XDG_DATA_HOME:-$HOME/.local/share}/retrace"

# Windows (PowerShell)
Remove-Item -Recurse -Force "$env:APPDATA\retrace"
```

*(If you override `RETRACE_STORAGE_DIR`, inspect or remove that custom directory instead.)*

## Reporting a Vulnerability

Please report security issues privately through GitHub Security Advisories on `https://github.com/gagahputrabangsa/retrace/security/advisories/new` rather than opening a public issue.
