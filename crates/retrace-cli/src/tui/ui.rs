use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, List, ListItem, ListState, Paragraph, Wrap};
use retrace_core::{CheckpointKind, DiffStatus};

use crate::tui::app::{App, DiffMode, Pane};
use crate::{display_checkpoint_message, format_relative_time, now_unix_ms};

const WIDE_LAYOUT_MIN_WIDTH: u16 = 120;
const WIDE_STATUS_MIN_WIDTH: u16 = 110;
const SELECTION_BG: Color = Color::Rgb(45, 52, 64);

pub fn draw(frame: &mut Frame<'_>, app: &App) {
    let outer = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(3), Constraint::Length(1)])
        .split(frame.area());

    if app.checkpoints.is_empty() {
        let empty = Paragraph::new(vec![
            Line::from(""),
            Line::from(Span::styled(
                "No checkpoints recorded yet.",
                Style::default().add_modifier(Modifier::BOLD),
            )),
            Line::from(""),
            Line::from("Run `rtr save` or `rtr -- <CMD...>` to capture your first snapshot."),
            Line::from("Press `q` to quit."),
        ])
        .block(
            Block::default()
                .title(" retrace ")
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Cyan)),
        )
        .wrap(Wrap { trim: false });
        frame.render_widget(empty, outer[0]);
        render_status_bar(frame, app, outer[1]);
        return;
    }

    let (checkpoints_area, files_area, diff_area) = if frame.area().width >= WIDE_LAYOUT_MIN_WIDTH {
        let cols = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([
                Constraint::Percentage(24),
                Constraint::Percentage(30),
                Constraint::Percentage(46),
            ])
            .split(outer[0]);
        (cols[0], cols[1], cols[2])
    } else {
        let cols = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(42), Constraint::Percentage(58)])
            .split(outer[0]);
        let left_rows = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Percentage(35), Constraint::Percentage(65)])
            .split(cols[0]);
        (left_rows[0], left_rows[1], cols[1])
    };

    render_checkpoints_pane(frame, app, checkpoints_area);
    render_files_pane(frame, app, files_area);
    render_diff_pane(frame, app, diff_area);
    render_status_bar(frame, app, outer[1]);

    if let Some(ref modal) = app.modal {
        render_confirm_modal(frame, modal.checkpoint_id, &modal.surgical_paths);
    }
}

fn pane_border_style(focused: bool) -> Style {
    if focused {
        Style::default().fg(Color::Cyan)
    } else {
        Style::default().fg(Color::DarkGray)
    }
}

fn compact_kind_label(kind: CheckpointKind) -> &'static str {
    match kind {
        CheckpointKind::PreRun => "pre-run",
        CheckpointKind::AutoBurst => "auto",
        CheckpointKind::Manual => "manual",
        CheckpointKind::PreRollback => "pre-rb",
        CheckpointKind::PostRun => "post",
    }
}

/// Middle-truncate a forward-slash relative path while preserving the filename whenever possible.
/// Example: `truncate_path_middle("crates/retrace-core/tests/gc.rs", 22)` -> `"crates/…/tests/gc.rs"`
/// or `"…/gc.rs"` on very tight widths.
pub fn truncate_path_middle(path: &str, max_width: usize) -> String {
    if max_width == 0 {
        return String::new();
    }
    let total_chars = path.chars().count();
    if total_chars <= max_width {
        return path.to_string();
    }
    if max_width == 1 {
        return "…".to_string();
    }

    let Some(slash_idx) = path.rfind('/') else {
        // No directory segments: keep the tail or start with ellipsis.
        let keep = max_width - 1;
        let tail: String = path.chars().skip(total_chars - keep).collect();
        return format!("…{tail}");
    };

    let filename = &path[slash_idx + 1..];
    let file_len = filename.chars().count();
    let dir_part = &path[..slash_idx];

    // If even `…/<filename>` doesn't fit, preserve the end of the filename.
    if file_len + 2 > max_width {
        let keep = max_width - 1;
        let tail: String = filename.chars().skip(file_len - keep).collect();
        return format!("…{tail}");
    }

    // Reserve room for `…/<filename>` (and keep parent directories from the right first,
    // plus leading root segment if space allows).
    let remaining = max_width - (file_len + 2);
    if remaining == 0 {
        return format!("…/{filename}");
    }

    let segments: Vec<&str> = dir_part.split('/').collect();
    if let Some(first) = segments.first() {
        let first_len = first.chars().count();
        // Check if we can show `<first>/…/<last_dir>/<filename>` or `<first>/…/<filename>`.
        if segments.len() >= 2
            && let Some(last_dir) = segments.last()
        {
            let both_candidate = format!("{first}/…/{last_dir}/{filename}");
            if both_candidate.chars().count() <= max_width {
                return both_candidate;
            }
        }
        let first_candidate = format!("{first}/…/{filename}");
        if first_len < remaining && first_candidate.chars().count() <= max_width {
            return first_candidate;
        }
    }

    // Fallback: keep as much trailing parent directory as fits before filename.
    let tail_dir_len = remaining.saturating_sub(1);
    if tail_dir_len > 0
        && let Some(last_dir) = segments.last()
        && last_dir.chars().count() <= tail_dir_len
    {
        return format!("…/{last_dir}/{filename}");
    }

    format!("…/{filename}")
}

/// Format a list of paths for compact display, keeping the filename visible and preserving
/// a distinguishing directory segment whenever two or more paths share the same filename.
pub fn truncate_paths_with_disambiguation(paths: &[&str], max_width: usize) -> Vec<String> {
    let mut name_counts: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
    for path in paths {
        let name = path.rsplit('/').next().unwrap_or(path);
        *name_counts.entry(name).or_insert(0) += 1;
    }

    paths
        .iter()
        .map(|path| {
            if max_width == 0 || path.chars().count() <= max_width {
                return (*path).to_string();
            }
            let name = path.rsplit('/').next().unwrap_or(path);
            let is_duplicate = name_counts.get(name).copied().unwrap_or(0) > 1;
            if !is_duplicate || !path.contains('/') {
                return truncate_path_middle(path, max_width);
            }

            let segs: Vec<&str> = path.split('/').collect();
            let dirs = &segs[..segs.len() - 1];
            // Collect directory segments of sibling paths with the same filename.
            let siblings: Vec<Vec<&str>> = paths
                .iter()
                .filter(|other| *other != path && other.rsplit('/').next().unwrap_or(other) == name)
                .map(|other| {
                    let parts: Vec<&str> = other.split('/').collect();
                    parts[..parts.len().saturating_sub(1)].to_vec()
                })
                .collect();

            // Find the rightmost directory segment that distinguishes this path from its siblings.
            let mut distinct_idx = None;
            for (i, seg) in dirs.iter().enumerate().rev() {
                if siblings.iter().all(|sib| !sib.contains(seg)) {
                    distinct_idx = Some(i);
                    break;
                }
            }
            // Fallback: pick the rightmost index where at least one sibling differs.
            if distinct_idx.is_none() {
                for (i, seg) in dirs.iter().enumerate().rev() {
                    if siblings.iter().any(|sib| sib.get(i) != Some(seg)) {
                        distinct_idx = Some(i);
                        break;
                    }
                }
            }

            if let Some(idx) = distinct_idx {
                let distinct = dirs[idx];
                let is_immediate_parent = idx + 1 == dirs.len();
                let is_first = idx == 0;

                let candidate = match (is_first, is_immediate_parent) {
                    (true, true) => format!("{distinct}/{name}"),
                    (true, false) => format!("{distinct}/…/{name}"),
                    (false, true) => format!("…/{distinct}/{name}"),
                    (false, false) => format!("…/{distinct}/…/{name}"),
                };
                if candidate.chars().count() <= max_width {
                    return candidate;
                }
            }

            truncate_path_middle(path, max_width)
        })
        .collect()
}

fn render_checkpoints_pane(frame: &mut Frame<'_>, app: &App, area: Rect) {
    let now_ms = now_unix_ms();

    let items: Vec<ListItem<'_>> = app
        .checkpoints
        .iter()
        .map(|cp| {
            let kind = compact_kind_label(cp.kind);
            let age = format_relative_time(cp.created_at, now_ms);
            let msg = display_checkpoint_message(cp.kind, cp.message.as_deref());
            let line = Line::from(vec![
                Span::styled(
                    format!("#{} ", cp.id),
                    Style::default().add_modifier(Modifier::BOLD),
                ),
                Span::styled(format!("{kind} "), Style::default().fg(Color::Blue)),
                Span::styled(
                    format!("+{}", cp.files_added),
                    Style::default().fg(Color::Green),
                ),
                Span::raw(" "),
                Span::styled(
                    format!("~{}", cp.files_modified),
                    Style::default().fg(Color::Yellow),
                ),
                Span::raw(" "),
                Span::styled(
                    format!("-{}", cp.files_deleted),
                    Style::default().fg(Color::Red),
                ),
                Span::styled(format!(" {age}"), Style::default().fg(Color::Gray)),
                Span::raw(if msg.is_empty() {
                    String::new()
                } else {
                    format!(" {msg}")
                }),
            ]);
            ListItem::new(line)
        })
        .collect();

    let mut state = ListState::default();
    state.select(Some(app.selected_checkpoint));

    let list = List::new(items)
        .block(
            Block::default()
                .title(" Checkpoints ")
                .borders(Borders::ALL)
                .border_style(pane_border_style(app.focused_pane == Pane::Checkpoints)),
        )
        .highlight_style(
            Style::default()
                .bg(SELECTION_BG)
                .add_modifier(Modifier::BOLD),
        );

    frame.render_stateful_widget(list, area, &mut state);
}

fn render_files_pane(frame: &mut Frame<'_>, app: &App, area: Rect) {
    let inner_width = area.width.saturating_sub(2) as usize;
    let title = if inner_width >= 28 {
        format!(" Files ({}) ", app.diff_mode.label())
    } else {
        match app.diff_mode {
            DiffMode::WorkingTree => " Files [tree] ".to_string(),
            DiffMode::Parent => " Files [parent] ".to_string(),
        }
    };

    if app.files.is_empty() {
        let p = Paragraph::new("No changes.").block(
            Block::default()
                .title(title)
                .borders(Borders::ALL)
                .border_style(pane_border_style(app.focused_pane == Pane::Files)),
        );
        frame.render_widget(p, area);
        return;
    }

    let all_paths: Vec<&str> = app.files.iter().map(|f| f.rel_path.as_str()).collect();
    let items: Vec<ListItem<'_>> = app
        .files
        .iter()
        .map(|f| {
            let checked = if app.checked_paths.contains(&f.rel_path) {
                "[x] "
            } else {
                "[ ] "
            };
            let (status_ch, status_color) = match f.status {
                DiffStatus::Added => ("A", Color::Green),
                DiffStatus::Modified => ("M", Color::Yellow),
                DiffStatus::Deleted => ("D", Color::Red),
            };
            let tag = if f.is_binary {
                " [bin]"
            } else if f.too_large {
                " [>10M]"
            } else {
                ""
            };
            // Prefix is `[x] A ` (6 chars); reserve room for tag too.
            let prefix_width = 6;
            let tag_width = tag.chars().count();
            let path_budget = inner_width.saturating_sub(prefix_width + tag_width);
            let display_path = truncate_paths_with_disambiguation(&all_paths, path_budget)
                .into_iter()
                .zip(all_paths.iter())
                .find(|(_, raw)| **raw == f.rel_path.as_str())
                .map(|(disp, _)| disp)
                .unwrap_or_else(|| truncate_path_middle(&f.rel_path, path_budget));

            let line = Line::from(vec![
                Span::raw(checked),
                Span::styled(
                    format!("{status_ch} "),
                    Style::default()
                        .fg(status_color)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::raw(display_path),
                Span::styled(tag, Style::default().fg(Color::Magenta)),
            ]);
            ListItem::new(line)
        })
        .collect();

    let mut state = ListState::default();
    state.select(Some(app.selected_file));

    let list = List::new(items)
        .block(
            Block::default()
                .title(title)
                .borders(Borders::ALL)
                .border_style(pane_border_style(app.focused_pane == Pane::Files)),
        )
        .highlight_style(
            Style::default()
                .bg(SELECTION_BG)
                .add_modifier(Modifier::BOLD),
        );

    frame.render_stateful_widget(list, area, &mut state);
}

fn render_diff_pane(frame: &mut Frame<'_>, app: &App, area: Rect) {
    let wrap_tag = if app.wrap_diff { "wrap" } else { "nowrap" };
    let block = Block::default()
        .title(format!(" Unified Diff [{wrap_tag}] "))
        .borders(Borders::ALL)
        .border_style(pane_border_style(app.focused_pane == Pane::Diff));

    let lines: Vec<Line<'_>> = match app.current_file() {
        None => vec![Line::from("Select a changed file to inspect its diff.")],
        Some(f) if f.is_binary => {
            vec![Line::from(Span::styled(
                format!(
                    "Binary file `{}` changed (diff preview omitted).",
                    f.rel_path
                ),
                Style::default().fg(Color::Magenta),
            ))]
        }
        Some(f) if f.too_large => {
            vec![Line::from(Span::styled(
                format!("File `{}` exceeds 10 MB diff preview limit.", f.rel_path),
                Style::default().fg(Color::Magenta),
            ))]
        }
        Some(f) => f
            .unified_diff
            .lines()
            .map(|line| {
                let style = if line.starts_with('+') && !line.starts_with("+++") {
                    Style::default().fg(Color::Green)
                } else if line.starts_with('-') && !line.starts_with("---") {
                    Style::default().fg(Color::Red)
                } else if line.starts_with("@@") {
                    Style::default().fg(Color::Cyan)
                } else if line.starts_with("---") || line.starts_with("+++") {
                    Style::default().add_modifier(Modifier::BOLD)
                } else {
                    Style::default()
                };
                Line::from(Span::styled(line.to_string(), style))
            })
            .collect(),
    };

    let mut p = Paragraph::new(lines).block(block);
    if app.wrap_diff {
        p = p.wrap(Wrap { trim: false }).scroll((app.diff_scroll, 0));
    } else {
        p = p.scroll((app.diff_scroll, app.diff_hscroll));
    }
    frame.render_widget(p, area);
}

fn render_status_bar(frame: &mut Frame<'_>, app: &App, area: Rect) {
    let text = if area.width < WIDE_STATUS_MIN_WIDTH {
        let mode_short = match app.diff_mode {
            DiffMode::WorkingTree => "vs tree",
            DiffMode::Parent => "vs parent",
        };
        let keys = "Tab  j/k  Spc  a  c  w  Enter:restore  q:quit";
        let base = format!(" {mode_short} | sel:{} | {keys}", app.checked_paths.len());
        if let Some(ref notice) = app.status_message {
            let max = area.width as usize;
            let suffix = format!(" | {keys}");
            if max > suffix.chars().count() + 4 {
                let prefix_budget = max - suffix.chars().count();
                let mut trimmed = format!(" {notice}");
                if trimmed.chars().count() > prefix_budget {
                    trimmed = trimmed
                        .chars()
                        .take(prefix_budget.saturating_sub(1))
                        .collect();
                    trimmed.push('…');
                }
                format!("{trimmed}{suffix}")
            } else {
                base
            }
        } else {
            base
        }
    } else if let Some(ref notice) = app.status_message {
        format!(
            " {} | {} | sel:{} | Tab/h/l:pane j/k:nav Space:mark a:all c:mode w:wrap Enter:restore q:quit",
            notice,
            app.diff_mode.label(),
            app.checked_paths.len()
        )
    } else {
        format!(
            " mode: {} | selected: {} | Tab/h/l:pane j/k:nav Space:mark a:all c:mode w:wrap Enter:restore q:quit",
            app.diff_mode.label(),
            app.checked_paths.len()
        )
    };

    let bar = Paragraph::new(text).style(Style::default().bg(Color::DarkGray).fg(Color::White));
    frame.render_widget(bar, area);
}

fn render_confirm_modal(frame: &mut Frame<'_>, checkpoint_id: i64, surgical_paths: &[String]) {
    let area = centered_rect(64, 42, frame.area());
    frame.render_widget(Clear, area);

    let (title, body) = if surgical_paths.is_empty() {
        (
            " Confirm Full Restore ",
            vec![
                Line::from(format!(
                    "Perform a FULL restore of the workspace to checkpoint #{checkpoint_id}?"
                )),
                Line::from(""),
                Line::from("An automatic `pre-rollback` safety checkpoint will be created first."),
                Line::from(""),
                Line::from(Span::styled(
                    "[y / Enter] Confirm    [n / Esc] Cancel",
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                )),
            ],
        )
    } else {
        let mut lines = vec![
            Line::from(format!(
                "Perform a SURGICAL restore of {} file(s) to checkpoint #{checkpoint_id}?",
                surgical_paths.len()
            )),
            Line::from("An automatic `pre-rollback` safety checkpoint will be created first."),
            Line::from(""),
        ];
        for path in surgical_paths.iter().take(4) {
            lines.push(Line::from(format!("  • {path}")));
        }
        if surgical_paths.len() > 4 {
            lines.push(Line::from(format!(
                "  … and {} more",
                surgical_paths.len() - 4
            )));
        }
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            "[y / Enter] Confirm    [n / Esc] Cancel",
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        )));
        (" Confirm Surgical Restore ", lines)
    };

    let modal = Paragraph::new(body)
        .block(
            Block::default()
                .title(title)
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Yellow)),
        )
        .wrap(Wrap { trim: false });
    frame.render_widget(modal, area);
}

fn centered_rect(percent_x: u16, percent_y: u16, area: Rect) -> Rect {
    let vertical = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage((100 - percent_y) / 2),
            Constraint::Percentage(percent_y),
            Constraint::Percentage((100 - percent_y) / 2),
        ])
        .split(area);
    Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage((100 - percent_x) / 2),
            Constraint::Percentage(percent_x),
            Constraint::Percentage((100 - percent_x) / 2),
        ])
        .split(vertical[1])[1]
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::buffer::Buffer;
    use retrace_core::{CheckpointKind, RetraceEngine};
    use std::fs;
    use tempfile::TempDir;

    fn render_buffer(app: &App, width: u16, height: u16) -> Buffer {
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).expect("test terminal");
        terminal.draw(|f| draw(f, app)).expect("draw frame");
        terminal.backend().buffer().clone()
    }

    fn buffer_text(buf: &Buffer) -> String {
        let mut lines = Vec::new();
        for y in 0..buf.area.height {
            let mut row = String::new();
            for x in 0..buf.area.width {
                row.push_str(buf[(x, y)].symbol());
            }
            lines.push(row);
        }
        lines.join("\n")
    }

    fn last_row(buf: &Buffer) -> String {
        let y = buf.area.height - 1;
        let mut row = String::new();
        for x in 0..buf.area.width {
            row.push_str(buf[(x, y)].symbol());
        }
        row.trim_end().to_string()
    }

    #[test]
    fn truncate_path_middle_preserves_filename() {
        assert_eq!(truncate_path_middle("short.rs", 20), "short.rs");
        assert_eq!(
            truncate_path_middle("crates/retrace-core/tests/gc.rs", 31),
            "crates/retrace-core/tests/gc.rs"
        );
        let truncated = truncate_path_middle("crates/retrace-core/tests/gc.rs", 22);
        assert!(truncated.ends_with("gc.rs"), "got: {truncated}");
        assert!(truncated.contains('…'), "got: {truncated}");
        assert!(truncated.chars().count() <= 22, "got: {truncated}");

        let tight = truncate_path_middle("crates/retrace-core/tests/gc.rs", 10);
        assert!(tight.ends_with("gc.rs"), "got: {tight}");
        assert!(tight.chars().count() <= 10, "got: {tight}");
    }

    #[test]
    fn disambiguates_duplicate_filenames_when_truncating() {
        let paths = [
            "crates/retrace-core/src/lib.rs",
            "crates/retrace-cli/src/lib.rs",
        ];
        let out = truncate_paths_with_disambiguation(&paths, 24);
        assert_eq!(out.len(), 2);
        assert_ne!(out[0], out[1]);
        assert!(out[0].contains("retrace-core"), "got: {}", out[0]);
        assert!(out[0].ends_with("lib.rs"), "got: {}", out[0]);
        assert!(out[1].contains("retrace-cli"), "got: {}", out[1]);
        assert!(out[1].ends_with("lib.rs"), "got: {}", out[1]);
        assert!(out[0].chars().count() <= 24);
        assert!(out[1].chars().count() <= 24);
    }

    #[test]
    fn renders_empty_repo_at_compact_and_wide_sizes() {
        let ws = TempDir::new().expect("ws");
        let storage = TempDir::new().expect("storage");
        let engine =
            RetraceEngine::open_with_storage_dir(ws.path(), storage.path(), true).expect("engine");
        let app = App::new(engine).expect("app");

        for (w, h) in [(95, 17), (80, 24), (120, 30)] {
            let buf = render_buffer(&app, w, h);
            let bar = last_row(&buf);
            assert!(
                bar.contains("q:quit") || bar.contains("q: quit"),
                "{w}x{h} bar: {bar}"
            );
        }
    }

    #[test]
    fn renders_populated_repo_at_95x17_80x24_and_120x30_with_visible_filename_and_status() {
        let ws = TempDir::new().expect("ws");
        let storage = TempDir::new().expect("storage");
        let deep_path = ws.path().join("crates/retrace-core/tests/gc.rs");
        fs::create_dir_all(deep_path.parent().expect("parent")).expect("mkdir");
        fs::write(&deep_path, "fn old_test() { let x = 1; }\n").expect("write gc.rs");
        fs::write(ws.path().join("app.db"), b"SQLite\x00data").expect("write db");

        let mut engine =
            RetraceEngine::open_with_storage_dir(ws.path(), storage.path(), true).expect("engine");
        engine
            .create_checkpoint(
                CheckpointKind::PreRun,
                Some("pre-run: initial"),
                None,
                false,
            )
            .expect("cp1");

        fs::write(
            &deep_path,
            "fn new_test() { let x = 42; println!(\"a very long line that should wrap cleanly in compact panes\"); }\n",
        )
        .expect("edit gc.rs");
        fs::write(ws.path().join("app.db"), b"SQLite\x00changed").expect("edit db");

        let mut app = App::new(engine).expect("app");

        let buf_95 = render_buffer(&app, 95, 17);
        let text_95 = buffer_text(&buf_95);
        assert!(text_95.contains("gc.rs"), "95x17 missing gc.rs:\n{text_95}");
        assert!(
            text_95.contains("pre-run"),
            "95x17 missing pre-run:\n{text_95}"
        );
        assert!(
            !text_95.contains("pre-run:"),
            "95x17 should strip redundant pre-run: prefix:\n{text_95}"
        );
        let bar_95 = last_row(&buf_95);
        assert!(bar_95.contains("Enter:restore"), "95x17 bar: {bar_95}");
        assert!(bar_95.ends_with("q:quit"), "95x17 bar: {bar_95}");

        let buf_80 = render_buffer(&app, 80, 24);
        let text_80 = buffer_text(&buf_80);
        assert!(text_80.contains("gc.rs"), "80x24 missing gc.rs:\n{text_80}");
        let bar_80 = last_row(&buf_80);
        assert!(bar_80.contains("Enter:restore"), "80x24 bar: {bar_80}");
        assert!(bar_80.ends_with("q:quit"), "80x24 bar: {bar_80}");

        let buf_120 = render_buffer(&app, 120, 30);
        let text_120 = buffer_text(&buf_120);
        assert!(
            text_120.contains("gc.rs"),
            "120x30 missing gc.rs:\n{text_120}"
        );
        assert!(
            !text_120.contains("pre-run:"),
            "120x30 should strip redundant pre-run: prefix:\n{text_120}"
        );
        let bar_120 = last_row(&buf_120);
        assert!(bar_120.contains("Enter:restore"), "120x30 bar: {bar_120}");
        assert!(bar_120.ends_with("q:quit"), "120x30 bar: {bar_120}");

        app.modal = Some(crate::tui::app::ConfirmModal {
            checkpoint_id: 1,
            surgical_paths: vec!["crates/retrace-core/tests/gc.rs".to_string()],
        });
        let _ = render_buffer(&app, 95, 17);
        let _ = render_buffer(&app, 80, 24);
        let _ = render_buffer(&app, 120, 30);
    }
}
