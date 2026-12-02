//! The session/window chooser (`choose-tree`, `prefix s` / `prefix w`).
//!
//! Instead of drawing a miniature preview like tmux, moving the selection
//! switches the client to the highlighted window for real, with the tree
//! drawn over it, so the "preview" is the live window at full size. Every
//! session the preview passes through has its original active window
//! remembered, so cancelling puts everything back, and choosing leaves
//! `last-window` / `switch-client -l` pointing where you came from.
//!
//! This module is pure state: it returns command lines for the client to
//! send.

use std::collections::{HashMap, HashSet};

use vtx_core::SessionId;
use vtx_core::command::quote;
use vtx_core::ipc::TreeSession;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use vtx_core::overlay::{ListOverlay, OverlayRow};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Row {
    Session(usize),
    Window(usize, usize),
}

pub struct Chooser {
    tree: Vec<TreeSession>,
    expanded: HashSet<SessionId>,
    pub selected: usize,
    /// Where the client was when the chooser opened.
    origin: (SessionId, usize),
    /// Original active window of every session the preview has visited.
    touched: HashMap<SessionId, usize>,
    /// What the client is currently showing.
    showing: (SessionId, usize),
    /// Number of the first window (tmux base-index). Indices here are
    /// 0-based; this only affects display and the targets sent.
    base: usize,
}

pub const FOOTER: &str = "↑↓ move  ←→ fold  enter select  x kill  esc cancel";

/// What a key pressed in the chooser asks the client to do.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct KeyOutcome {
    /// Command line to send to the server.
    pub send: Option<String>,
    /// Close the chooser.
    pub close: bool,
    /// Ask the server for a fresh tree (after killing something).
    pub refresh: bool,
}

impl Chooser {
    /// `windows_expanded`: start with every session's windows listed
    /// (`choose-tree -w`); otherwise only sessions (`-s`).
    pub fn new(tree: Vec<TreeSession>, attached: SessionId, windows_expanded: bool) -> Self {
        let active = tree.iter().find(|s| s.id == attached).map(|s| s.active_window).unwrap_or(0);
        let expanded = if windows_expanded { tree.iter().map(|s| s.id).collect() } else { HashSet::new() };
        let mut c = Chooser {
            tree,
            expanded,
            selected: 0,
            origin: (attached, active),
            touched: HashMap::from([(attached, active)]),
            showing: (attached, active),
            base: 0,
        };
        c.selected = c.row_of(c.origin).unwrap_or(0);
        c
    }

    pub fn with_base(mut self, base: usize) -> Self {
        self.base = base;
        self
    }

    /// The window's number: from the server, or index plus `base` for
    /// servers that don't send one.
    fn number(&self, sid: SessionId, win: usize) -> usize {
        self.tree
            .iter()
            .find(|s| s.id == sid)
            .and_then(|s| s.windows.get(win))
            .and_then(|w| w.number)
            .unwrap_or(win + self.base)
    }

    /// Command-line target for a window.
    fn target(&self, sid: SessionId, win: usize) -> String {
        quote(&format!("${}:{}", sid.0, self.number(sid, win)))
    }

    /// Replace the tree (after a kill), keeping state consistent with it.
    pub fn update(&mut self, tree: Vec<TreeSession>, attached: Option<SessionId>) {
        self.tree = tree;
        let windows = |sid: SessionId| self.tree.iter().find(|s| s.id == sid).map(|s| s.windows.len());
        self.touched = std::mem::take(&mut self.touched)
            .into_iter()
            .filter_map(|(sid, w)| Some((sid, w.min(windows(sid)?.saturating_sub(1)))))
            .collect();
        if let Some(a) = attached
            && let Some(s) = self.tree.iter().find(|s| s.id == a)
        {
            self.showing = (a, s.active_window);
            if windows(self.origin.0).is_none() {
                self.origin = self.showing;
            }
            self.touched.entry(a).or_insert(s.active_window);
        }
        self.selected = self.selected.min(self.rows().len().saturating_sub(1));
    }

    pub fn rows(&self) -> Vec<Row> {
        let mut rows = Vec::new();
        for (i, s) in self.tree.iter().enumerate() {
            rows.push(Row::Session(i));
            if self.expanded.contains(&s.id) {
                rows.extend((0..s.windows.len()).map(|w| Row::Window(i, w)));
            }
        }
        rows
    }

    fn row_of(&self, (sid, win): (SessionId, usize)) -> Option<usize> {
        let si = self.tree.iter().position(|s| s.id == sid)?;
        let rows = self.rows();
        rows.iter()
            .position(|r| *r == Row::Window(si, win))
            .or_else(|| rows.iter().position(|r| *r == Row::Session(si)))
    }

    /// The window a row stands for. A session row means that session's
    /// window as it was before the preview touched it.
    fn target_of(&self, row: Row) -> (SessionId, usize) {
        match row {
            Row::Session(i) => {
                let s = &self.tree[i];
                (s.id, self.touched.get(&s.id).copied().unwrap_or(s.active_window))
            }
            Row::Window(i, w) => (self.tree[i].id, w),
        }
    }

    fn selected_row(&self) -> Option<Row> {
        self.rows().get(self.selected).copied()
    }

    /// Command that switches the client to the selection, if it changed.
    fn preview(&mut self) -> Option<String> {
        let t = self.target_of(self.selected_row()?);
        if t == self.showing {
            return None;
        }
        if let Some(s) = self.tree.iter().find(|s| s.id == t.0) {
            self.touched.entry(t.0).or_insert(s.active_window);
        }
        self.showing = t;
        Some(format!("switch-client -t {}", self.target(t.0, t.1)))
    }

    pub fn move_by(&mut self, delta: isize) -> Option<String> {
        let n = self.rows().len();
        if n == 0 {
            return None;
        }
        self.selected = (self.selected as isize + delta).clamp(0, n as isize - 1) as usize;
        self.preview()
    }

    pub fn move_to(&mut self, index: usize) -> Option<String> {
        self.move_by(index as isize - self.selected as isize)
    }

    /// Right/l: unfold a session, or step into its first window.
    pub fn expand(&mut self) -> Option<String> {
        if let Some(Row::Session(i)) = self.selected_row() {
            let id = self.tree[i].id;
            if !self.expanded.insert(id) && !self.tree[i].windows.is_empty() {
                return self.move_by(1);
            }
        }
        None
    }

    /// Left/h: fold the selected session, or jump from a window to its session.
    pub fn collapse(&mut self) -> Option<String> {
        let row = self.selected_row()?;
        let i = match row {
            Row::Session(i) | Row::Window(i, _) => i,
        };
        self.expanded.remove(&self.tree[i].id);
        self.selected = self.rows().iter().position(|r| *r == Row::Session(i)).unwrap_or(0);
        self.preview()
    }

    /// Put every touched session back the way it was, then go to `to`. Going
    /// via the origin keeps last-window/last-session history meaningful.
    fn finish(&self, to: (SessionId, usize)) -> String {
        let mut cmds: Vec<String> = self
            .touched
            .iter()
            .map(|(sid, w)| format!("select-window -t {}", self.target(*sid, *w)))
            .collect();
        cmds.sort(); // deterministic order
        cmds.push(format!("switch-client -t {}", self.target(self.origin.0, self.origin.1)));
        if to != self.origin {
            cmds.push(format!("switch-client -t {}", self.target(to.0, to.1)));
        }
        cmds.join(" ; ")
    }

    /// Enter: go to the selection.
    pub fn choose(&self) -> String {
        let to = self.selected_row().map(|r| self.target_of(r)).unwrap_or(self.origin);
        self.finish(to)
    }

    /// Esc: go back to where the chooser was opened.
    pub fn cancel(&self) -> String {
        self.finish(self.origin)
    }

    /// x: kill the selected window or session. When it's the one being
    /// shown, move off it first so the client isn't detached.
    pub fn kill(&self) -> Option<String> {
        match self.selected_row()? {
            Row::Window(i, w) => Some(format!("kill-window -t {}", self.target(self.tree[i].id, w))),
            Row::Session(i) => {
                let id = self.tree[i].id;
                let kill = format!("kill-session -t {}", quote(&format!("${}", id.0)));
                if id != self.showing.0 {
                    return Some(kill);
                }
                let refuge = if self.origin.0 != id {
                    Some(self.origin)
                } else {
                    self.tree.iter().find(|s| s.id != id).map(|s| (s.id, s.active_window))
                };
                Some(match refuge {
                    Some((sid, w)) => format!("switch-client -t {} ; {kill}", self.target(sid, w)),
                    None => kill, // last session: killing it detaches, as in tmux
                })
            }
        }
    }

    /// Handle a key while the chooser is open.
    pub fn handle_key(&mut self, key: &KeyEvent) -> KeyOutcome {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let mut out = KeyOutcome::default();
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => out.send = self.move_by(-1),
            KeyCode::Down | KeyCode::Char('j') => out.send = self.move_by(1),
            KeyCode::PageUp => out.send = self.move_by(-10),
            KeyCode::PageDown => out.send = self.move_by(10),
            KeyCode::Home | KeyCode::Char('g') => out.send = self.move_to(0),
            KeyCode::End | KeyCode::Char('G') => out.send = self.move_to(usize::MAX / 2),
            KeyCode::Left | KeyCode::Char('h') => out.send = self.collapse(),
            KeyCode::Right | KeyCode::Char('l') => out.send = self.expand(),
            KeyCode::Enter => {
                out.send = Some(self.choose());
                out.close = true;
            }
            KeyCode::Char('c') if ctrl => {
                out.send = Some(self.cancel());
                out.close = true;
            }
            KeyCode::Esc | KeyCode::Char('q') => {
                out.send = Some(self.cancel());
                out.close = true;
            }
            KeyCode::Char('x') => {
                out.send = self.kill();
                out.refresh = true;
            }
            KeyCode::Char(d @ '0'..='9') => {
                let n = d as usize - '0' as usize;
                if n < self.rows().len() {
                    self.move_to(n);
                    out.send = Some(self.choose());
                    out.close = true;
                }
            }
            _ => {}
        }
        out
    }

    /// The chooser as a list overlay.
    pub fn overlay(&self) -> ListOverlay {
        ListOverlay { title: "sessions".into(), rows: self.overlay_rows(), selected: self.selected, footer: FOOTER.into() }
    }

    pub fn overlay_rows(&self) -> Vec<OverlayRow> {
        self.rows()
            .iter()
            .enumerate()
            .map(|(n, row)| {
                let key = if n < 10 { format!("({n}) ") } else { "    ".into() };
                match *row {
                    Row::Session(i) => {
                        let s = &self.tree[i];
                        let fold = if self.expanded.contains(&s.id) { '▾' } else { '▸' };
                        let here = if s.id == self.origin.0 { "  (attached)" } else { "" };
                        let n = s.windows.len();
                        OverlayRow {
                            text: format!("{key}{fold} {}: {n} window{}{here}", s.name, if n == 1 { "" } else { "s" }),
                            dim: false,
                            marked: s.id == self.origin.0 && !self.expanded.contains(&s.id),
                        }
                    }
                    Row::Window(i, w) => {
                        let s = &self.tree[i];
                        let win = &s.windows[w];
                        let current = self.touched.get(&s.id).copied().unwrap_or(s.active_window) == w;
                        let flag = if current { "*" } else { " " };
                        let panes = if win.panes == 1 { String::new() } else { format!("  [{} panes]", win.panes) };
                        OverlayRow {
                            text: format!("{key}    {}: {}{flag}  {}{panes}", self.number(s.id, w), win.name, win.command),
                            dim: !current,
                            marked: (s.id, w) == self.origin,
                        }
                    }
                }
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vtx_core::ipc::TreeWindow;

    fn win(name: &str) -> TreeWindow {
        TreeWindow { name: name.into(), panes: 1, command: "zsh".into(), number: None }
    }

    /// main ($0, on window 1 of 2) and work ($1, on window 0 of 1).
    fn tree() -> Vec<TreeSession> {
        vec![
            TreeSession { id: SessionId(0), name: "main".into(), active_window: 1, windows: vec![win("a"), win("b")] },
            TreeSession { id: SessionId(1), name: "work".into(), active_window: 0, windows: vec![win("c")] },
        ]
    }

    #[test]
    fn opens_on_the_current_window() {
        let c = Chooser::new(tree(), SessionId(0), true);
        assert_eq!(c.rows().len(), 5);
        assert_eq!(c.rows()[c.selected], Row::Window(0, 1));
        let c = Chooser::new(tree(), SessionId(0), false);
        assert_eq!(c.rows(), vec![Row::Session(0), Row::Session(1)]);
        assert_eq!(c.selected, 0);
    }

    #[test]
    fn moving_previews_live_and_cancel_restores() {
        let mut c = Chooser::new(tree(), SessionId(0), true);
        assert_eq!(c.move_by(-1).as_deref(), Some("switch-client -t $0:0"));
        // Session row for work → work's own active window.
        assert_eq!(c.move_by(2).as_deref(), Some("switch-client -t $1:0"));
        // Its window row is the same window: no new preview.
        assert_eq!(c.move_by(1), None);
        assert_eq!(
            c.cancel(),
            "select-window -t $0:1 ; select-window -t $1:0 ; switch-client -t $0:1"
        );
    }

    #[test]
    fn choose_goes_via_origin() {
        let mut c = Chooser::new(tree(), SessionId(0), true);
        c.move_to(4);
        assert_eq!(
            c.choose(),
            "select-window -t $0:1 ; select-window -t $1:0 ; switch-client -t $0:1 ; switch-client -t $1:0"
        );
        let mut c = Chooser::new(tree(), SessionId(0), true);
        c.move_by(-1);
        assert_eq!(c.choose(), "select-window -t $0:1 ; switch-client -t $0:1 ; switch-client -t $0:0");
    }

    #[test]
    fn fold_and_unfold() {
        let mut c = Chooser::new(tree(), SessionId(0), false);
        c.move_to(1); // work
        assert_eq!(c.expand(), None); // unfolds
        assert_eq!(c.rows().len(), 3);
        assert_eq!(c.rows()[c.selected], Row::Session(1), "unfolding keeps the selection");
        // Second Right steps into the first window (already shown: no preview).
        assert_eq!(c.expand(), None);
        assert_eq!(c.rows()[c.selected], Row::Window(1, 0));
        c.collapse();
        assert_eq!(c.rows()[c.selected], Row::Session(1));
        assert_eq!(c.rows().len(), 2);
    }

    #[test]
    fn base_index_shifts_targets_and_labels() {
        let mut c = Chooser::new(tree(), SessionId(0), true).with_base(1);
        assert_eq!(c.move_by(-1).as_deref(), Some("switch-client -t $0:1"));
        assert!(c.overlay_rows()[1].text.contains("1: a"));
    }

    #[test]
    fn killing_the_shown_session_moves_off_it_first() {
        let mut c = Chooser::new(tree(), SessionId(0), false);
        c.move_to(1);
        assert_eq!(c.kill().as_deref(), Some("switch-client -t $0:1 ; kill-session -t $1"));
        let c = Chooser::new(tree(), SessionId(0), false);
        assert_eq!(c.kill().as_deref(), Some("switch-client -t $1:0 ; kill-session -t $0"));
    }

    #[test]
    fn update_drops_vanished_sessions() {
        let mut c = Chooser::new(tree(), SessionId(0), true);
        c.move_to(4);
        let mut t = tree();
        t.remove(1);
        c.update(t, Some(SessionId(0)));
        assert_eq!(c.rows().len(), 3);
        assert!(c.selected < 3);
        assert_eq!(c.cancel(), "select-window -t $0:1 ; switch-client -t $0:1");
    }
}
