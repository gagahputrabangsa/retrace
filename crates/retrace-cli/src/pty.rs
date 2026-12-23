use std::io::{self, IsTerminal, Read, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use crossterm::terminal::{self, disable_raw_mode, enable_raw_mode};
use portable_pty::{CommandBuilder, PtySize, native_pty_system};
use retrace_core::crossbeam_channel::{self, select};
use retrace_core::{CheckpointKind, RetraceEngine, WorkspaceWatcher};

const DEFAULT_COLS: u16 = 80;
const DEFAULT_ROWS: u16 = 24;
const RESIZE_POLL_INTERVAL: Duration = Duration::from_millis(100);
const IO_BUF_BYTES: usize = 8 * 1024;

/// Drop guard that enables terminal raw mode only when attached to a real TTY
/// and installs a chained panic hook to restore terminal state even on panic.
struct RawModeGuard {
    active: Arc<AtomicBool>,
}

impl RawModeGuard {
    fn acquire_if_tty() -> Result<Option<Self>> {
        if !(io::stdin().is_terminal() && io::stdout().is_terminal()) {
            return Ok(None);
        }

        enable_raw_mode().context("failed to enable terminal raw mode")?;
        let active = Arc::new(AtomicBool::new(true));
        let hook_flag = Arc::clone(&active);

        let prev_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            if hook_flag.swap(false, Ordering::SeqCst) {
                let _ = disable_raw_mode();
            }
            prev_hook(info);
        }));

        Ok(Some(Self { active }))
    }
}

impl Drop for RawModeGuard {
    fn drop(&mut self) {
        if self.active.swap(false, Ordering::SeqCst) {
            let _ = disable_raw_mode();
        }
    }
}

/// Run an arbitrary command inside a PTY while capturing `pre-run`, debounced `auto-burst`,
/// and `post-run` checkpoints. Returns the child's exit code.
pub fn run_watched_command(engine: &mut RetraceEngine, cmd_args: &[String]) -> Result<i32> {
    if cmd_args.is_empty() {
        bail!("no command provided after `--`");
    }

    let command_str = cmd_args.join(" ");
    let session_id = engine
        .start_session(&command_str)
        .context("failed to create session record")?;

    let mut checkpoints_captured: usize = 0;
    if engine
        .create_checkpoint(
            CheckpointKind::PreRun,
            Some(&format!("pre-run: {command_str}")),
            Some(session_id),
            false,
        )
        .context("failed to capture baseline pre-run checkpoint")?
        .is_some()
    {
        checkpoints_captured += 1;
    }

    let watcher = WorkspaceWatcher::start(
        engine.workspace_root(),
        engine.filter().clone(),
        engine.config().debounce_ms,
    )
    .context("failed to start filesystem watcher")?;

    let is_tty = io::stdin().is_terminal() && io::stdout().is_terminal();
    let (cols, rows) = if is_tty {
        terminal::size().unwrap_or((DEFAULT_COLS, DEFAULT_ROWS))
    } else {
        (DEFAULT_COLS, DEFAULT_ROWS)
    };

    let pty_system = native_pty_system();
    let pair = pty_system
        .openpty(PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        })
        .context("failed to allocate PTY")?;

    let mut cmd = CommandBuilder::new(&cmd_args[0]);
    if cmd_args.len() > 1 {
        cmd.args(&cmd_args[1..]);
    }
    cmd.cwd(engine.workspace_root());

    let mut child = pair
        .slave
        .spawn_command(cmd)
        .with_context(|| format!("failed to spawn command `{}`", cmd_args[0]))?;
    drop(pair.slave);

    let mut pty_reader = pair
        .master
        .try_clone_reader()
        .context("failed to clone PTY reader")?;
    let mut pty_writer = pair
        .master
        .take_writer()
        .context("failed to take PTY writer")?;

    let raw_guard = RawModeGuard::acquire_if_tty()?;

    // Output thread: copy raw PTY bytes directly to stdout and flush immediately.
    let output_handle = thread::spawn(move || {
        let mut stdout = io::stdout();
        let mut buf = [0u8; IO_BUF_BYTES];
        loop {
            match pty_reader.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if stdout.write_all(&buf[..n]).is_err() {
                        break;
                    }
                    let _ = stdout.flush();
                }
            }
        }
    });

    // Input thread: copy raw stdin bytes straight to the PTY.
    // Intentionally NOT joined on exit because a blocked stdin.read() on Unix would hang.
    let _input_handle = thread::spawn(move || {
        let mut stdin = io::stdin();
        let mut buf = [0u8; IO_BUF_BYTES];
        loop {
            match stdin.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if pty_writer.write_all(&buf[..n]).is_err() {
                        break;
                    }
                    let _ = pty_writer.flush();
                }
            }
        }
    });

    // Cross-platform resize poller thread (TTY only, zero unsafe).
    let stop_resize = Arc::new(AtomicBool::new(false));
    let master = pair.master;
    let resize_handle = if is_tty {
        let stop_flag = Arc::clone(&stop_resize);
        let mut last_size = (cols, rows);
        Some(thread::spawn(move || {
            while !stop_flag.load(Ordering::Relaxed) {
                thread::sleep(RESIZE_POLL_INTERVAL);
                if stop_flag.load(Ordering::Relaxed) {
                    break;
                }
                if let Ok(cur) = terminal::size()
                    && cur != last_size
                {
                    let _ = master.resize(PtySize {
                        rows: cur.1,
                        cols: cur.0,
                        pixel_width: 0,
                        pixel_height: 0,
                    });
                    last_size = cur;
                }
            }
        }))
    } else {
        None
    };

    // Child-wait thread sends the exit code over crossbeam-channel.
    let (exit_tx, exit_rx) = crossbeam_channel::bounded::<i32>(1);
    let _wait_handle = thread::spawn(move || {
        let code = match child.wait() {
            Ok(status) => status.exit_code() as i32,
            Err(_) => 1,
        };
        let _ = exit_tx.send(code);
    });

    // Coordinator loop owns RetraceEngine on the main thread (zero Mutex<Connection>).
    let burst_rx = watcher.receiver().clone();
    let exit_code = loop {
        select! {
            recv(burst_rx) -> msg => {
                if msg.is_ok() {
                    match engine.create_checkpoint(
                        CheckpointKind::AutoBurst,
                        None,
                        Some(session_id),
                        true,
                    ) {
                        Ok(Some(_)) => checkpoints_captured += 1,
                        Ok(None) => {}
                        Err(err) => {
                            eprintln!("retrace: warning: auto-burst checkpoint failed: {err}");
                        }
                    }
                }
            }
            recv(exit_rx) -> msg => {
                break msg.unwrap_or(1);
            }
        }
    };

    // Stop watcher and resize poller before final snapshot and summary.
    drop(watcher);
    stop_resize.store(true, Ordering::Relaxed);
    if let Some(handle) = resize_handle {
        let _ = handle.join();
    }
    let _ = output_handle.join();

    match engine.create_checkpoint(
        CheckpointKind::PostRun,
        Some(&format!("post-run: {command_str}")),
        Some(session_id),
        true,
    ) {
        Ok(Some(_)) => checkpoints_captured += 1,
        Ok(None) => {}
        Err(err) => {
            eprintln!("retrace: warning: post-run checkpoint failed: {err}");
        }
    }

    let _ = engine.finish_session(session_id, exit_code);

    // Restore terminal mode BEFORE printing our summary.
    drop(raw_guard);

    eprintln!(
        "retrace: captured {} during session #{session_id} (exit {exit_code}). Run `rtr undo` to roll back.",
        format_checkpoint_count(checkpoints_captured)
    );

    Ok(exit_code)
}

pub(crate) fn format_checkpoint_count(count: usize) -> String {
    if count == 1 {
        "1 checkpoint".to_string()
    } else {
        format!("{count} checkpoints")
    }
}

#[cfg(test)]
mod tests {
    use super::format_checkpoint_count;

    #[test]
    fn pluralizes_checkpoint_summary_count() {
        assert_eq!(format_checkpoint_count(0), "0 checkpoints");
        assert_eq!(format_checkpoint_count(1), "1 checkpoint");
        assert_eq!(format_checkpoint_count(2), "2 checkpoints");
    }
}
