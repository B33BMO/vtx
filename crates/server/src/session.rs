use std::collections::HashMap;
use vtx_core::ipc::{LayoutPreset, PopupRect};
use vtx_core::{PaneId, SessionId};
use vtx_layout::{LayoutNode, Rect, SplitDir};

use crate::pane::Pane;

/// A single window (tab) within a session. Each window has its own layout tree and panes.
pub struct Window {
    pub name: String,
    pub layout: LayoutNode,
    pub panes: HashMap<PaneId, Pane>,
    pub focused_pane: PaneId,
    /// When Some, the given pane is zoomed to fill the entire pane area.
    pub zoomed_pane: Option<PaneId>,
    /// When Some, a floating popup pane is active overlaying the tiled layout.
    pub popup: Option<(PaneId, PopupRect)>,
    /// The current layout preset applied to this window, if any.
    pub current_preset: Option<LayoutPreset>,
    /// Name the window after its focused pane's running program (tmux's
    /// automatic-rename). Cleared when the window is renamed explicitly.
    pub auto_name: bool,
}

pub struct Session {
    pub id: SessionId,
    pub name: String,
    pub windows: Vec<Window>,
    pub active_window: usize,
    next_pane_id: u32,
    pub created: u64,
    /// Size of the pane area (excluding the status bar) as last seen by an
    /// attached client. Used to reflow when panes change without a client
    /// request in hand (e.g. a shell exiting on its own).
    pub area: (u16, u16),
    /// Message shown in place of the status bar until the deadline
    /// (`display-message`, `run-shell` results).
    pub message: Option<(String, std::time::Instant)>,
    /// Focus as of the last `note_focus`, and what was focused before it
    /// (for `last-window` / `select-pane -l`).
    seen_focus: (usize, PaneId),
    pub last_window: Option<usize>,
    pub last_pane: Option<PaneId>,
}

impl Session {
    pub fn new(id: SessionId, name: String, first_pane: Pane) -> Self {
        let pane_id = first_pane.id;
        let mut panes = HashMap::new();
        panes.insert(pane_id, first_pane);

        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();

        let window = Window {
            name: String::new(),
            layout: LayoutNode::single(pane_id),
            panes,
            focused_pane: pane_id,
            zoomed_pane: None,
            popup: None,
            current_preset: None,
            auto_name: true,
        };

        Session {
            id,
            name,
            windows: vec![window],
            active_window: 0,
            next_pane_id: pane_id.0 + 1,
            created: now,
            area: (80, 23),
            message: None,
            seen_focus: (0, pane_id),
            last_window: None,
            last_pane: None,
        }
    }

    /// Get a reference to the active window.
    pub fn active_window(&self) -> &Window {
        &self.windows[self.active_window]
    }

    /// Get a mutable reference to the active window.
    pub fn active_window_mut(&mut self) -> &mut Window {
        &mut self.windows[self.active_window]
    }

    pub fn alloc_pane_id(&mut self) -> PaneId {
        let id = PaneId(self.next_pane_id);
        self.next_pane_id += 1;
        id
    }

    pub fn split_pane(
        &mut self,
        target: PaneId,
        dir: SplitDir,
        shell: &str,
        cols: u16,
        rows: u16,
    ) -> vtx_core::Result<PaneId> {
        let new_id = self.alloc_pane_id();
        let pane = Pane::spawn(new_id, cols, rows, shell)?;
        let win = self.active_window_mut();
        win.panes.insert(new_id, pane);
        win.layout.split(target, new_id, dir);
        win.focused_pane = new_id;
        Ok(new_id)
    }

    pub fn resolve_layout(&self, cols: u16, rows: u16) -> Vec<(PaneId, Rect)> {
        let area = Rect {
            x: 0,
            y: 0,
            cols,
            rows,
        };
        self.active_window().layout.resolve(area)
    }

    /// Remove `pane` from window `win_idx`, collapsing its split, fixing up
    /// focus/zoom/popup, and dropping the window if it has no tiled panes
    /// left. Dropping the pane kills and reaps its child. Returns true if the
    /// window was removed; the caller decides what an empty session means.
    pub fn remove_pane(&mut self, win_idx: usize, pane: PaneId) -> bool {
        // Dropping the taken pane kills its child.
        self.take_pane(win_idx, pane).is_some_and(|(_, window_removed)| window_removed)
    }

    /// Like `remove_pane`, but hands the pane back instead of killing it, so
    /// it can be moved elsewhere (`break-pane`, `join-pane`). Returns the pane
    /// and whether its window was removed.
    pub fn take_pane(&mut self, win_idx: usize, pane: PaneId) -> Option<(Pane, bool)> {
        let win = self.windows.get_mut(win_idx)?;
        let taken = win.panes.remove(&pane)?;
        if win.popup.is_some_and(|(id, _)| id == pane) {
            win.popup = None;
        }
        if win.zoomed_pane == Some(pane) {
            win.zoomed_pane = None;
        }

        let ids = win.layout.pane_ids();
        if ids.contains(&pane) {
            if ids.len() == 1 {
                self.remove_window(win_idx);
                return Some((taken, true));
            }
            win.layout.remove(pane);
        }
        if (win.focused_pane == pane || !win.panes.contains_key(&win.focused_pane))
            && let Some(first) = win.layout.pane_ids().first()
        {
            win.focused_pane = *first;
        }
        Some((taken, false))
    }

    /// Move `pane` into this session's id space: give it a fresh id and
    /// return the pane with its new id.
    pub fn adopt_pane(&mut self, mut pane: Pane) -> Pane {
        pane.id = self.alloc_pane_id();
        pane
    }

    /// Add a window whose panes came from another session, re-numbering its
    /// panes into this session's id space.
    pub fn adopt_window(&mut self, mut win: Window) -> Window {
        let mut map = std::collections::HashMap::new();
        let old: Vec<PaneId> = win.panes.keys().copied().collect();
        let mut panes = HashMap::new();
        for id in old {
            let p = self.adopt_pane(win.panes.remove(&id).expect("listed"));
            map.insert(id, p.id);
            panes.insert(p.id, p);
        }
        win.panes = panes;
        win.layout.remap_ids(&map);
        win.focused_pane = map.get(&win.focused_pane).copied().unwrap_or(win.focused_pane);
        win.zoomed_pane = win.zoomed_pane.and_then(|z| map.get(&z).copied());
        win.popup = win.popup.and_then(|(id, r)| map.get(&id).map(|n| (*n, r)));
        win
    }

    /// Remove a window, keeping `active_window` pointing at the same window
    /// (or its nearest neighbour if it was the one removed).
    pub fn remove_window(&mut self, win_idx: usize) -> Option<Window> {
        if win_idx >= self.windows.len() {
            return None;
        }
        let win = self.windows.remove(win_idx);
        if win_idx < self.active_window {
            self.active_window -= 1;
        }
        if self.active_window >= self.windows.len() {
            self.active_window = self.windows.len().saturating_sub(1);
        }
        Some(win)
    }

    /// Resize every tiled pane of the active window to its layout rect.
    pub fn reflow_active(&mut self) {
        self.reflow(self.active_window);
    }

    /// Resize every tiled pane of window `win_idx` to its layout rect.
    /// Cheap when nothing changed: `Pane::resize` skips same-size resizes.
    pub fn reflow(&mut self, win_idx: usize) {
        let (cols, rows) = self.area;
        let Some(win) = self.windows.get_mut(win_idx) else { return };
        let area = Rect { x: 0, y: 0, cols, rows };
        let rects = match win.zoomed_pane {
            Some(z) => vec![(z, area)],
            None => win.layout.resolve(area),
        };
        for (pid, rect) in &rects {
            if let Some(pane) = win.panes.get_mut(pid) {
                let _ = pane.resize(rect.cols, rect.rows);
            }
        }
    }

    /// Record the current focus, remembering the previous window/pane when it
    /// changed. Called after anything that may move focus.
    pub fn note_focus(&mut self) {
        let Some(win) = self.windows.get(self.active_window) else { return };
        let now = (self.active_window, win.focused_pane);
        if now != self.seen_focus {
            if now.0 != self.seen_focus.0 {
                self.last_window = Some(self.seen_focus.0);
            } else {
                self.last_pane = Some(self.seen_focus.1);
            }
            self.seen_focus = now;
        }
    }

    /// Show `text` in place of the status bar for a few seconds.
    pub fn show_message(&mut self, text: impl Into<String>) {
        let until = std::time::Instant::now() + std::time::Duration::from_secs(3);
        self.message = Some((text.into(), until));
    }

    /// Total number of panes across all windows.
    pub fn total_pane_count(&self) -> usize {
        self.windows.iter().map(|w| w.panes.len()).sum()
    }
}
