pub mod pty;
pub mod tui;

use std::env;

use anyhow::{Result, bail};
use clap::{Parser, Subcommand};
use crossterm::style::Stylize;
use retrace_core::{CheckpointKind, DiffStatus, RestorePlan, RetraceEngine};

#[derive(Debug, Parser)]
#[command(
    name = "retrace",
    bin_name = "rtr",
    version,
    about = "Instant local time-machine and surgical undo for AI coding agents."
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,

    /// Command and arguments to run inside a watched PTY (`rtr -- <CMD...>`)
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    exec: Vec<String>,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Create a manual checkpoint of the current working tree
    Save {
        /// Optional message describing this checkpoint
        message: Option<String>,
    },
    /// List recent checkpoints
    Log {
        /// Maximum number of checkpoints to display
        #[arg(short = 'n', long = "limit", default_value_t = 20)]
        limit: usize,
        /// Show exact UTC timestamps instead of relative times
        #[arg(long = "utc")]
        utc: bool,
    },
    /// Show unified diff between a checkpoint (default: latest) and working tree
    Diff {
        /// Checkpoint ID to diff against (defaults to latest)
        id: Option<i64>,
        /// Optional path filters (exact file or directory prefix)
        #[arg(last = true)]
        paths: Vec<String>,
    },
    /// Restore workspace (full or surgical) to a checkpoint
    Restore {
        /// Target checkpoint ID
        id: i64,
        /// Restrict restore to specific files or directory prefixes
        #[arg(long = "only")]
        only: Vec<String>,
        /// Preview changes without modifying disk or creating a checkpoint
        #[arg(long = "dry-run")]
        dry_run: bool,
    },
    /// Roll back to the previous checkpoint (with automatic pre-rollback safety snapshot)
    Undo {
        /// Preview changes without modifying disk or creating a checkpoint
        #[arg(long = "dry-run")]
        dry_run: bool,
    },
    /// Launch interactive 3-pane timeline, file selector, and diff preview
    Tui,
    /// Prune old checkpoints, delete unreferenced blobs, and VACUUM the database
    Gc {
        /// Number of most recent checkpoints to keep
        #[arg(long = "keep", default_value_t = 50)]
        keep: usize,
        /// Preview what would be reclaimed without modifying disk or database
        #[arg(long = "dry-run")]
        dry_run: bool,
    },
}

/// Shared entrypoint for both `retrace` and `rtr` binaries.
/// Returns the desired process exit code (propagating child exit code for `rtr -- <CMD...>`).
pub fn run() -> Result<i32> {
    let cli = Cli::parse();
    let cwd = env::current_dir()?;
    let mut engine = RetraceEngine::open(&cwd)?;

    match cli.command {
        None => {
            if cli.exec.is_empty() {
                bail!("no subcommand or command provided. Run `rtr --help` or `rtr -- <CMD...>`.");
            }
            pty::run_watched_command(&mut engine, &cli.exec)
        }
        Some(Commands::Save { message }) => {
            let cp = engine.create_checkpoint(
                CheckpointKind::Manual,
                message.as_deref(),
                None,
                false,
            )?;
            if let Some(cp) = cp {
                println!(
                    "Saved checkpoint #{} ({}) {}",
                    cp.id,
                    cp.kind.as_str(),
                    format_counts(cp.files_added, cp.files_modified, cp.files_deleted)
                );
            }
            Ok(0)
        }
        Some(Commands::Log { limit, utc }) => {
            let checkpoints = engine.db().list_checkpoints(limit)?;
            if checkpoints.is_empty() {
                println!("No checkpoints recorded yet.");
                return Ok(0);
            }
            let now_ms = now_unix_ms();
            for cp in checkpoints {
                let ts = if utc {
                    format_utc_millis(cp.created_at)
                } else {
                    format_relative_time(cp.created_at, now_ms)
                };
                let msg = display_checkpoint_message(cp.kind, cp.message.as_deref());
                println!(
                    "#{:<4} {}  {:<12} {}  {}",
                    cp.id,
                    ts,
                    cp.kind.as_str(),
                    format_counts(cp.files_added, cp.files_modified, cp.files_deleted),
                    msg
                );
            }
            Ok(0)
        }
        Some(Commands::Diff { id, paths }) => {
            let diffs = engine.diff_to_working_tree(id, &paths)?;
            if diffs.is_empty() {
                println!("No changes.");
                return Ok(0);
            }
            for diff in diffs {
                let status_label = match diff.status {
                    DiffStatus::Added => "A".green().to_string(),
                    DiffStatus::Modified => "M".yellow().to_string(),
                    DiffStatus::Deleted => "D".red().to_string(),
                };
                println!("{} {}", status_label, diff.rel_path.clone().bold());
                if diff.is_binary {
                    println!("  (binary file changed)\n");
                } else if diff.too_large {
                    println!("  (file exceeds diff size limit)\n");
                } else {
                    for line in diff.unified_diff.lines() {
                        if line.starts_with('+') && !line.starts_with("+++") {
                            println!("{}", line.green());
                        } else if line.starts_with('-') && !line.starts_with("---") {
                            println!("{}", line.red());
                        } else if line.starts_with("@@") {
                            println!("{}", line.cyan());
                        } else {
                            println!("{line}");
                        }
                    }
                    println!();
                }
            }
            Ok(0)
        }
        Some(Commands::Restore { id, only, dry_run }) => {
            let plan = engine.restore(id, &only, dry_run)?;
            print_restore_plan(&plan, dry_run);
            Ok(0)
        }
        Some(Commands::Undo { dry_run }) => {
            let plan = engine.undo(dry_run)?;
            print_restore_plan(&plan, dry_run);
            Ok(0)
        }
        Some(Commands::Tui) => {
            tui::run_tui(engine)?;
            Ok(0)
        }
        Some(Commands::Gc { keep, dry_run }) => {
            let report = engine.gc(keep, dry_run)?;
            let prefix = if dry_run { "[dry-run] " } else { "" };
            println!(
                "{prefix}GC complete (keep={keep}): {} checkpoint(s) pruned, {} blob(s) pruned, {} orphan file(s) swept, {} reclaimed.",
                report.checkpoints_removed,
                report.blobs_removed,
                report.orphan_files_removed,
                format_bytes(report.bytes_reclaimed)
            );
            Ok(0)
        }
    }
}

fn format_counts(added: i64, modified: i64, deleted: i64) -> String {
    format!(
        "{} {} {}",
        format!("+{added}").green(),
        format!("~{modified}").yellow(),
        format!("-{deleted}").red()
    )
}

fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.2} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.2} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.2} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

fn print_restore_plan(plan: &RestorePlan, dry_run: bool) {
    let prefix = if dry_run { "[dry-run] " } else { "" };
    if let Some(safety_id) = plan.safety_checkpoint_id {
        println!(
            "{prefix}Created safety checkpoint #{safety_id} (pre-rollback) before restoring #{}.",
            plan.target_checkpoint_id
        );
    } else {
        println!(
            "{prefix}Plan for restoring checkpoint #{}:",
            plan.target_checkpoint_id
        );
    }

    if plan.to_restore.is_empty() && plan.to_delete.is_empty() {
        println!("{prefix}Workspace already matches checkpoint.");
        return;
    }

    for path in &plan.to_restore {
        println!("{prefix}  {} {path}", "restore".green());
    }
    for path in &plan.to_delete {
        println!("{prefix}  {}  {path}", "delete".red());
    }
}

/// Strip a redundant leading `<kind>: ` prefix for display without altering stored DB messages.
pub(crate) fn display_checkpoint_message(kind: CheckpointKind, message: Option<&str>) -> String {
    let Some(raw) = message else {
        return String::new();
    };
    let trimmed = raw.trim();
    let kind_prefix = format!("{}: ", kind.as_str());
    if let Some(rest) = trimmed.strip_prefix(&kind_prefix) {
        return rest.to_string();
    }
    if kind == CheckpointKind::PreRollback
        && let Some(rest) = trimmed.strip_prefix("pre-rollback ")
    {
        return rest.to_string();
    }
    trimmed.to_string()
}

pub(crate) fn now_unix_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

/// Pure-std relative time formatter (`< 5s` → `"just now"`, `< 60s` → `"{s}s ago"`,
/// `< 60m` → `"{m}m ago"`, `< 24h` → `"{h}h ago"`, `< 30d` → `"{d}d ago"`, else `"YYYY-MM-DD"`).
pub(crate) fn format_relative_time(created_at_ms: i64, now_ms: i64) -> String {
    let delta_secs = now_ms.saturating_sub(created_at_ms).max(0) / 1000;
    if delta_secs < 5 {
        "just now".to_string()
    } else if delta_secs < 60 {
        format!("{delta_secs}s ago")
    } else if delta_secs < 3600 {
        format!("{}m ago", delta_secs / 60)
    } else if delta_secs < 86_400 {
        format!("{}h ago", delta_secs / 3600)
    } else if delta_secs < 30 * 86_400 {
        format!("{}d ago", delta_secs / 86_400)
    } else {
        let days = created_at_ms.div_euclid(1000).div_euclid(86_400);
        let (y, m, d) = civil_from_days(days);
        format!("{y:04}-{m:02}-{d:02}")
    }
}

/// Format a Unix timestamp in milliseconds as UTC `YYYY-MM-DD HH:MM:SSZ` without extra crates.
pub(crate) fn format_utc_millis(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let days = secs.div_euclid(86_400);
    let secs_of_day = secs.rem_euclid(86_400);
    let hour = secs_of_day / 3600;
    let minute = (secs_of_day % 3600) / 60;
    let second = secs_of_day % 60;

    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}Z")
}

/// Howard Hinnant's algorithm converting days since Unix epoch (1970-01-01) to (Y, M, D).
fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_relative_time_covers_all_buckets_and_clock_skew() {
        let now = 1_700_000_000_000i64;
        assert_eq!(format_relative_time(now + 5_000, now), "just now");
        assert_eq!(format_relative_time(now - 4_000, now), "just now");
        assert_eq!(format_relative_time(now - 5_000, now), "5s ago");
        assert_eq!(format_relative_time(now - 59_000, now), "59s ago");
        assert_eq!(format_relative_time(now - 60_000, now), "1m ago");
        assert_eq!(format_relative_time(now - 45 * 60_000, now), "45m ago");
        assert_eq!(format_relative_time(now - 3_600_000, now), "1h ago");
        assert_eq!(format_relative_time(now - 5 * 3_600_000, now), "5h ago");
        assert_eq!(format_relative_time(now - 86_400_000, now), "1d ago");
        assert_eq!(format_relative_time(now - 29 * 86_400_000, now), "29d ago");
        assert_eq!(format_relative_time(0, now), "1970-01-01");
    }

    #[test]
    fn display_checkpoint_message_strips_redundant_kind_prefix() {
        assert_eq!(
            display_checkpoint_message(CheckpointKind::PreRun, Some("pre-run: aider --model x")),
            "aider --model x"
        );
        assert_eq!(
            display_checkpoint_message(CheckpointKind::PostRun, Some("post-run: cargo test")),
            "cargo test"
        );
        assert_eq!(
            display_checkpoint_message(CheckpointKind::Manual, Some("manual: before refactor")),
            "before refactor"
        );
        assert_eq!(
            display_checkpoint_message(
                CheckpointKind::PreRollback,
                Some("pre-rollback: restoring #1")
            ),
            "restoring #1"
        );
        assert_eq!(
            display_checkpoint_message(
                CheckpointKind::PreRollback,
                Some("pre-rollback before restoring #1")
            ),
            "before restoring #1"
        );
        assert_eq!(
            display_checkpoint_message(CheckpointKind::Manual, Some("clean note")),
            "clean note"
        );
        assert_eq!(
            display_checkpoint_message(CheckpointKind::AutoBurst, None),
            ""
        );
    }
}
