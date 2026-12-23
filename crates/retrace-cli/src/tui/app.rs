use std::collections::BTreeSet;

use anyhow::Result;
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use retrace_core::{Checkpoint, FileDiff, RetraceEngine};

const MAX_LIST_CHECKPOINTS: usize = 200;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pane {
    Checkpoints,
    Files,
    Diff,
}

impl Pane {
    pub fn next(self) -> Self {
        match self {
            Self::Checkpoints => Self::Files,
            Self::Files => Self::Diff,
            Self::Diff => Self::Checkpoints,
        }
    }

    pub fn prev(self) -> Self {
        match self {
            Self::Checkpoints => Self::Diff,
            Self::Files => Self::Checkpoints,
            Self::Diff => Self::Files,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffMode {
    WorkingTree,
    Parent,
}

impl DiffMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::WorkingTree => "vs working tree",
            Self::Parent => "vs parent",
        }
    }

    pub fn toggle(self) -> Self {
        match self {
            Self::WorkingTree => Self::Parent,
            Self::Parent => Self::WorkingTree,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfirmModal {
    pub checkpoint_id: i64,
    /// When non-empty, performs a surgical restore limited to these paths.
    pub surgical_paths: Vec<String>,
}

pub struct App {
    pub engine: RetraceEngine,
    pub checkpoints: Vec<Checkpoint>,
    pub selected_checkpoint: usize,
    pub files: Vec<FileDiff>,
    pub selected_file: usize,
    pub checked_paths: BTreeSet<String>,
    pub diff_scroll: u16,
    pub diff_hscroll: u16,
    pub wrap_diff: bool,
    pub focused_pane: Pane,
    pub diff_mode: DiffMode,
    pub modal: Option<ConfirmModal>,
    pub status_message: Option<String>,
    pub should_quit: bool,
}

impl App {
    pub fn new(engine: RetraceEngine) -> Result<Self> {
        let mut app = Self {
            engine,
            checkpoints: Vec::new(),
            selected_checkpoint: 0,
            files: Vec::new(),
            selected_file: 0,
            checked_paths: BTreeSet::new(),
            diff_scroll: 0,
            diff_hscroll: 0,
            wrap_diff: true,
            focused_pane: Pane::Checkpoints,
            diff_mode: DiffMode::WorkingTree,
            modal: None,
            status_message: None,
            should_quit: false,
        };
        app.reload()?;
        Ok(app)
    }

    pub fn reload(&mut self) -> Result<()> {
        let prev_cp_id = self.current_checkpoint().map(|c| c.id);
        self.checkpoints = self.engine.db().list_checkpoints(MAX_LIST_CHECKPOINTS)?;

        if self.checkpoints.is_empty() {
            self.selected_checkpoint = 0;
            self.files.clear();
            self.selected_file = 0;
            self.checked_paths.clear();
            self.diff_scroll = 0;
            self.diff_hscroll = 0;
            return Ok(());
        }

        if let Some(id) = prev_cp_id
            && let Some(pos) = self.checkpoints.iter().position(|c| c.id == id)
        {
            self.selected_checkpoint = pos;
        } else if self.selected_checkpoint >= self.checkpoints.len() {
            self.selected_checkpoint = 0;
        }

        self.refresh_diffs()?;
        Ok(())
    }

    pub fn refresh_diffs(&mut self) -> Result<()> {
        self.diff_scroll = 0;
        self.diff_hscroll = 0;
        let Some(cp) = self.current_checkpoint().cloned() else {
            self.files.clear();
            self.selected_file = 0;
            self.checked_paths.clear();
            return Ok(());
        };

        let diffs = match self.diff_mode {
            DiffMode::WorkingTree => self.engine.diff_to_working_tree(Some(cp.id), &[])?,
            DiffMode::Parent => match cp.parent_id {
                Some(parent_id) => self.engine.diff_checkpoints(parent_id, cp.id, &[])?,
                None => Vec::new(),
            },
        };

        self.files = diffs;
        if self.selected_file >= self.files.len() {
            self.selected_file = 0;
        }
        // Keep only checkboxes that are still present in the refreshed diff list.
        let present: BTreeSet<&str> = self.files.iter().map(|f| f.rel_path.as_str()).collect();
        self.checked_paths.retain(|p| present.contains(p.as_str()));

        Ok(())
    }

    pub fn current_checkpoint(&self) -> Option<&Checkpoint> {
        self.checkpoints.get(self.selected_checkpoint)
    }

    pub fn current_file(&self) -> Option<&FileDiff> {
        self.files.get(self.selected_file)
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> Result<()> {
        if key.kind == KeyEventKind::Release {
            return Ok(());
        }

        // Ctrl+C always exits cleanly.
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            self.should_quit = true;
            return Ok(());
        }

        // Modal captures all keys when open.
        if let Some(modal) = self.modal.clone() {
            match key.code {
                KeyCode::Char('y') | KeyCode::Enter => {
                    let only = modal.surgical_paths;
                    let plan = self.engine.restore(modal.checkpoint_id, &only, false)?;
                    let mode_desc = if only.is_empty() {
                        "full restore".to_string()
                    } else {
                        format!("surgical restore ({} file(s))", only.len())
                    };
                    let safety = plan
                        .safety_checkpoint_id
                        .map(|id| format!(" (safety #{id})"))
                        .unwrap_or_default();
                    self.modal = None;
                    self.checked_paths.clear();
                    self.reload()?;
                    self.status_message = Some(format!(
                        "Completed {mode_desc} to #{}{safety}",
                        modal.checkpoint_id
                    ));
                }
                KeyCode::Char('n') | KeyCode::Esc => {
                    self.modal = None;
                    self.status_message = Some("Restore cancelled.".to_string());
                }
                _ => {}
            }
            return Ok(());
        }

        match key.code {
            KeyCode::Char('q') | KeyCode::Esc => {
                self.should_quit = true;
            }
            KeyCode::Tab | KeyCode::Char('l') => {
                self.focused_pane = self.focused_pane.next();
            }
            KeyCode::BackTab | KeyCode::Char('h') => {
                self.focused_pane = self.focused_pane.prev();
            }
            KeyCode::Right => {
                if self.focused_pane == Pane::Diff && !self.wrap_diff {
                    self.diff_hscroll = self.diff_hscroll.saturating_add(4);
                } else {
                    self.focused_pane = self.focused_pane.next();
                }
            }
            KeyCode::Left => {
                if self.focused_pane == Pane::Diff && !self.wrap_diff {
                    self.diff_hscroll = self.diff_hscroll.saturating_sub(4);
                } else {
                    self.focused_pane = self.focused_pane.prev();
                }
            }
            KeyCode::Char('L') => {
                self.diff_hscroll = self.diff_hscroll.saturating_add(4);
            }
            KeyCode::Char('H') => {
                self.diff_hscroll = self.diff_hscroll.saturating_sub(4);
            }
            KeyCode::Char('w') => {
                self.wrap_diff = !self.wrap_diff;
                if self.wrap_diff {
                    self.diff_hscroll = 0;
                }
                let label = if self.wrap_diff { "on" } else { "off" };
                self.status_message = Some(format!("Diff wrap: {label}"));
            }
            KeyCode::Down | KeyCode::Char('j') => match self.focused_pane {
                Pane::Checkpoints => {
                    if !self.checkpoints.is_empty()
                        && self.selected_checkpoint + 1 < self.checkpoints.len()
                    {
                        self.selected_checkpoint += 1;
                        self.selected_file = 0;
                        self.checked_paths.clear();
                        self.refresh_diffs()?;
                    }
                }
                Pane::Files => {
                    if !self.files.is_empty() && self.selected_file + 1 < self.files.len() {
                        self.selected_file += 1;
                        self.diff_scroll = 0;
                        self.diff_hscroll = 0;
                    }
                }
                Pane::Diff => {
                    self.diff_scroll = self.diff_scroll.saturating_add(1);
                }
            },
            KeyCode::Up | KeyCode::Char('k') => match self.focused_pane {
                Pane::Checkpoints => {
                    if self.selected_checkpoint > 0 {
                        self.selected_checkpoint -= 1;
                        self.selected_file = 0;
                        self.checked_paths.clear();
                        self.refresh_diffs()?;
                    }
                }
                Pane::Files => {
                    if self.selected_file > 0 {
                        self.selected_file -= 1;
                        self.diff_scroll = 0;
                        self.diff_hscroll = 0;
                    }
                }
                Pane::Diff => {
                    self.diff_scroll = self.diff_scroll.saturating_sub(1);
                }
            },
            KeyCode::Char(' ') if self.focused_pane == Pane::Files => {
                if let Some(file) = self.current_file() {
                    let path = file.rel_path.clone();
                    if !self.checked_paths.remove(&path) {
                        self.checked_paths.insert(path);
                    }
                }
            }
            KeyCode::Char('a') if self.focused_pane == Pane::Files => {
                if self.checked_paths.len() == self.files.len() && !self.files.is_empty() {
                    self.checked_paths.clear();
                } else {
                    self.checked_paths = self.files.iter().map(|f| f.rel_path.clone()).collect();
                }
            }
            KeyCode::Char('c') => {
                self.diff_mode = self.diff_mode.toggle();
                self.refresh_diffs()?;
                self.status_message = Some(format!("Diff mode: {}", self.diff_mode.label()));
            }
            KeyCode::Enter => {
                if let Some(cp) = self.current_checkpoint() {
                    let surgical_paths: Vec<String> = self.checked_paths.iter().cloned().collect();
                    self.modal = Some(ConfirmModal {
                        checkpoint_id: cp.id,
                        surgical_paths,
                    });
                }
            }
            _ => {}
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use retrace_core::CheckpointKind;
    use std::fs;
    use tempfile::TempDir;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn setup_populated_app() -> (TempDir, TempDir, App) {
        let ws = TempDir::new().expect("ws");
        let storage = TempDir::new().expect("storage");
        fs::write(ws.path().join("a.txt"), "alpha-v1\n").expect("write a");
        fs::write(ws.path().join("b.txt"), "beta-v1\n").expect("write b");

        let mut engine =
            RetraceEngine::open_with_storage_dir(ws.path(), storage.path(), true).expect("engine");
        engine
            .create_checkpoint(CheckpointKind::Manual, Some("cp1"), None, false)
            .expect("cp1");

        fs::write(ws.path().join("a.txt"), "alpha-v2\n").expect("update a");
        fs::write(ws.path().join("b.txt"), "beta-v2\n").expect("update b");
        engine
            .create_checkpoint(CheckpointKind::Manual, Some("cp2"), None, false)
            .expect("cp2");

        let app = App::new(engine).expect("new app");
        (ws, storage, app)
    }

    #[test]
    fn navigation_selection_and_diff_mode_toggle() {
        let (_ws, _storage, mut app) = setup_populated_app();

        // Starts on latest checkpoint (#2), working tree pane focused.
        assert_eq!(app.focused_pane, Pane::Checkpoints);
        assert_eq!(app.current_checkpoint().expect("cp").id, 2);
        assert_eq!(app.diff_mode, DiffMode::WorkingTree);

        // Toggle diff mode to Parent -> should show a.txt and b.txt changed in cp2.
        app.handle_key(key(KeyCode::Char('c'))).expect("toggle c");
        assert_eq!(app.diff_mode, DiffMode::Parent);
        assert_eq!(app.files.len(), 2);

        // Tab to Files pane, toggle Space on first file, then 'a' select-all / clear.
        app.handle_key(key(KeyCode::Tab)).expect("tab");
        assert_eq!(app.focused_pane, Pane::Files);

        app.handle_key(key(KeyCode::Char(' '))).expect("space");
        assert_eq!(app.checked_paths.len(), 1);

        app.handle_key(key(KeyCode::Char('a'))).expect("select all");
        assert_eq!(app.checked_paths.len(), 2);

        app.handle_key(key(KeyCode::Char('a'))).expect("clear all");
        assert!(app.checked_paths.is_empty());

        // Switch pane left/right and scroll diff pane.
        app.handle_key(key(KeyCode::Char('l'))).expect("right");
        assert_eq!(app.focused_pane, Pane::Diff);
        app.handle_key(key(KeyCode::Char('j')))
            .expect("scroll down");
        assert_eq!(app.diff_scroll, 1);
        app.handle_key(key(KeyCode::Char('k'))).expect("scroll up");
        assert_eq!(app.diff_scroll, 0);

        // Toggle wrap off with 'w', test horizontal scroll with Right/Left and L/H.
        assert!(app.wrap_diff);
        app.handle_key(key(KeyCode::Char('w')))
            .expect("toggle wrap off");
        assert!(!app.wrap_diff);
        app.handle_key(key(KeyCode::Right)).expect("hscroll right");
        assert_eq!(app.diff_hscroll, 4);
        app.handle_key(key(KeyCode::Char('L'))).expect("hscroll L");
        assert_eq!(app.diff_hscroll, 8);
        app.handle_key(key(KeyCode::Left)).expect("hscroll left");
        assert_eq!(app.diff_hscroll, 4);
        app.handle_key(key(KeyCode::Char('H'))).expect("hscroll H");
        assert_eq!(app.diff_hscroll, 0);

        // Turning wrap back on resets horizontal scroll.
        app.handle_key(key(KeyCode::Char('L')))
            .expect("hscroll L again");
        assert_eq!(app.diff_hscroll, 4);
        app.handle_key(key(KeyCode::Char('w')))
            .expect("toggle wrap on");
        assert!(app.wrap_diff);
        assert_eq!(app.diff_hscroll, 0);

        app.handle_key(key(KeyCode::Char('h'))).expect("left");
        assert_eq!(app.focused_pane, Pane::Files);
    }

    #[test]
    fn confirm_modal_cancel_and_surgical_vs_full_restore() {
        let (ws, _storage, mut app) = setup_populated_app();

        // Select checkpoint #1 (index 1, since list is DESC).
        app.handle_key(key(KeyCode::Down)).expect("select cp1");
        assert_eq!(app.current_checkpoint().expect("cp1").id, 1);
        assert_eq!(app.files.len(), 2);

        // Cancel modal leaves files untouched.
        app.handle_key(key(KeyCode::Enter)).expect("open modal");
        assert!(app.modal.is_some());
        app.handle_key(key(KeyCode::Char('n'))).expect("cancel");
        assert!(app.modal.is_none());
        assert_eq!(
            fs::read_to_string(ws.path().join("a.txt")).expect("read a"),
            "alpha-v2\n"
        );

        // Check only a.txt and confirm surgical restore to #1.
        app.handle_key(key(KeyCode::Tab)).expect("files pane");
        app.handle_key(key(KeyCode::Char(' ')))
            .expect("check a.txt");
        assert!(app.checked_paths.contains("a.txt"));

        app.handle_key(key(KeyCode::Enter))
            .expect("open surgical modal");
        app.handle_key(key(KeyCode::Char('y')))
            .expect("confirm surgical");
        assert_eq!(
            fs::read_to_string(ws.path().join("a.txt")).expect("read a"),
            "alpha-v1\n"
        );
        assert_eq!(
            fs::read_to_string(ws.path().join("b.txt")).expect("read b"),
            "beta-v2\n"
        );

        // Now no files checked -> Enter performs full restore to #1.
        assert!(app.checked_paths.is_empty());
        app.handle_key(key(KeyCode::Enter))
            .expect("open full modal");
        app.handle_key(key(KeyCode::Enter)).expect("confirm full");
        assert_eq!(
            fs::read_to_string(ws.path().join("b.txt")).expect("read b"),
            "beta-v1\n"
        );
    }
}
