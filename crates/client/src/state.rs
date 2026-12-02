//! Client state shared by the TTY and GPU front-ends.
//!
//! `ClientState` owns everything about an attached client that isn't drawing
//! or I/O: the last frame from the server, the prefix key, scrollback offset,
//! the command prompt and its history, the session chooser, the paste-buffer
//! picker, status-bar messages, copy-mode key routing, pastes, and mouse
//! passthrough to programs that asked for it. Front-ends feed it input and
//! server messages and carry out the `Effect`s it returns.

use std::time::{Duration, Instant};

use crossterm::event::{KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use vtx_core::PaneId;
use vtx_core::ipc::{BufferInfo, ClientMsg, InputModes, MouseMode, PaneRender, ServerMsg, StatusSegment, StyledStatus};
use vtx_core::overlay::{ListOverlay, OverlayRow};

use crate::chooser::Chooser;
use crate::keys::{self, InputAction, KeyConfig};
use crate::prompt::{PromptOutcome, PromptState};

/// What the front-end should do after an input or server message.
#[derive(Debug)]
pub enum Effect {
    /// Send this to the server.
    Send(ClientMsg),
    /// Send `Detach` and leave the attach loop.
    Detach,
    /// Draw the last frame again (status bar, overlay or prefix changed).
    Redraw,
    /// An overlay closed: repaint everything (the TTY's overlays bypass its
    /// diff buffers), then draw.
    Repaint,
    /// Put this text on the system clipboard.
    Clipboard(String),
    /// A pane rang the bell: ring the outer terminal / window.
    Bell,
}

/// The last frame the server sent.
#[derive(Debug, Clone)]
pub struct Frame {
    pub panes: Vec<PaneRender>,
    pub focused: PaneId,
    pub borders: Vec<(u16, u16, u16, bool)>,
    /// The status bar as the server sent it (see `display_status`).
    pub status: StyledStatus,
    pub total_rows: u16,
}

/// Paste-buffer picker (`prefix =`).
struct BufferPicker {
    list: Vec<BufferInfo>,
    selected: usize,
}

const MESSAGE_TIME: Duration = Duration::from_secs(3);
const MESSAGE_FG: (u8, u8, u8) = (0x1a, 0x1b, 0x26);
const INFO_BG: (u8, u8, u8) = (0xe0, 0xaf, 0x68);
const ERROR_BG: (u8, u8, u8) = (0xf7, 0x76, 0x8e);
pub const BUFFER_FOOTER: &str = "↑↓ move  enter paste  d delete  esc cancel";

pub struct ClientState {
    pub keys: KeyConfig,
    pub prefix_active: bool,
    live_keys: Option<keys::LiveKeys>,
    pub mouse: bool,
    pub scroll_offset: i32,
    /// Whether the server has this client in copy mode.
    pub copy_mode: bool,
    pub frame: Option<Frame>,
    prompt: Option<PromptState>,
    history: Vec<String>,
    chooser: Option<Chooser>,
    /// A chooser was asked for and is waiting for its tree (`-w` flag).
    chooser_pending: Option<bool>,
    picker: Option<BufferPicker>,
    picker_pending: bool,
    /// Command output or error shown in the status bar until the deadline.
    message: Option<(String, bool, Instant)>,
    /// Pane that received a forwarded mouse press; it keeps getting drag and
    /// release events until the button comes up, even off its edges.
    mouse_capture: Option<PaneId>,
    /// Copy-mode mouse drag: Some(false) after a press, Some(true) once
    /// the pointer moved with the button held.
    copy_drag: Option<bool>,
    /// tmux `escape-time` (ms) from the server; the TTY input reader uses
    /// it to join Escape + key into Meta+key.
    pub escape_time: u64,
}

impl ClientState {
    pub fn new(keys: KeyConfig) -> Self {
        ClientState {
            keys,
            prefix_active: false,
            live_keys: None,
            mouse: true,
            scroll_offset: 0,
            copy_mode: false,
            frame: None,
            prompt: None,
            history: Vec::new(),
            chooser: None,
            chooser_pending: None,
            picker: None,
            picker_pending: false,
            message: None,
            mouse_capture: None,
            copy_drag: None,
            escape_time: 10,
        }
    }

    // ── Queries ──────────────────────────────────────────────────────────

    pub fn focused_pane(&self) -> Option<&PaneRender> {
        let f = self.frame.as_ref()?;
        f.panes.iter().find(|p| p.id == f.focused)
    }

    /// Input modes of the focused pane (DECCKM, bracketed paste, mouse).
    pub fn focused_modes(&self) -> InputModes {
        self.focused_pane().map(|p| p.modes).unwrap_or_default()
    }

    /// A list overlay (chooser or buffer picker) is open.
    pub fn has_overlay(&self) -> bool {
        self.chooser.is_some() || self.picker.is_some()
    }

    pub fn prompt(&self) -> Option<&PromptState> {
        self.prompt.as_ref()
    }

    /// The overlay to draw over the frame, if any.
    pub fn overlay(&self) -> Option<ListOverlay> {
        if let Some(p) = &self.picker {
            let rows = p
                .list
                .iter()
                .enumerate()
                .map(|(n, b)| {
                    let key = if n < 10 { format!("({n}) ") } else { "    ".into() };
                    OverlayRow { text: format!("{key}{}: {} bytes: {}", b.name, b.size, b.preview), ..Default::default() }
                })
                .collect();
            return Some(ListOverlay {
                title: "paste buffers".into(),
                rows,
                selected: p.selected,
                footer: BUFFER_FOOTER.into(),
            });
        }
        self.chooser.as_ref().map(Chooser::overlay)
    }

    /// The status bar to draw: the prompt while it's open, else a message,
    /// else the server's (with a scrollback marker when scrolled).
    pub fn display_status(&self) -> Option<StyledStatus> {
        let status = &self.frame.as_ref()?.status;
        Some(if let Some(p) = &self.prompt {
            StyledStatus { top: status.top, ..p.status(status) }
        } else if let Some((text, is_error, _)) = &self.message {
            StyledStatus { top: status.top, ..StyledStatus::simple(&format!(" {text}"), MESSAGE_FG, if *is_error { ERROR_BG } else { INFO_BG }) }
        } else {
            let mut s = status.clone();
            if self.scroll_offset > 0 {
                s.left.push(StatusSegment {
                    text: format!(" [SCROLL: +{}] ", self.scroll_offset),
                    fg: MESSAGE_FG,
                    bg: (0x7a, 0xa2, 0xf7),
                    bold: true,
                    click: None,
                });
            }
            s
        })
    }

    /// When the current status message should disappear.
    pub fn message_deadline(&self) -> Option<Instant> {
        self.message.as_ref().map(|m| m.2)
    }

    // ── Updates ──────────────────────────────────────────────────────────

    /// Drop an expired status message.
    pub fn expire_message(&mut self) -> Vec<Effect> {
        match self.message.take() {
            Some(_) => vec![Effect::Redraw],
            None => vec![],
        }
    }

    /// Show `text` in the status bar for a few seconds.
    pub fn set_message(&mut self, text: String, is_error: bool) {
        self.message = Some((text, is_error, Instant::now() + MESSAGE_TIME));
    }

    /// Scroll the scrollback view by `delta` lines (positive = back).
    pub fn scroll_by(&mut self, delta: i32) -> Vec<Effect> {
        self.scroll_offset = (self.scroll_offset + delta).max(0);
        vec![Effect::Send(ClientMsg::ScrollBack { offset: self.scroll_offset })]
    }

    /// Handle a server message. Ones that aren't shared client state
    /// (`Detached`, `ThemeList`, `ConfigReloaded`, ...) are handed back.
    // The Err is the caller's message, moved straight back; boxing it
    // would only add an allocation per frame.
    #[allow(clippy::result_large_err)]
    pub fn on_server_msg(&mut self, msg: ServerMsg) -> Result<Vec<Effect>, ServerMsg> {
        let mut fx = Vec::new();
        match msg {
            ServerMsg::Render { panes, focused, borders, status, total_rows, copy_mode, clipboard, bell } => {
                self.copy_mode = copy_mode;
                if bell {
                    fx.push(Effect::Bell);
                }
                if let Some(text) = clipboard {
                    fx.push(Effect::Clipboard(text));
                }
                self.frame = Some(Frame { panes, focused, borders, status, total_rows });
                fx.push(Effect::Redraw);
            }
            ServerMsg::Bindings { tables, prefix, prefix2, repeat_time, mouse, escape_time } => {
                self.mouse = mouse;
                self.escape_time = escape_time;
                self.live_keys = Some(keys::LiveKeys {
                    tables, prefix: vtx_core::bindings::normalize(&prefix), prefix2: vtx_core::bindings::normalize(&prefix2), repeat_time,
                    next_table: None, repeat_until: None,
                });
                return Ok(vec![]);
            }
            ServerMsg::CopySearch { backward } => {
                self.prompt = Some(PromptState::search(backward));
                return Ok(vec![Effect::Redraw]);
            }
            ServerMsg::KeyTable { table } => {
                if let Some(keys) = &mut self.live_keys { keys.next_table = Some(table); }
                return Ok(vec![]);
            }
            ServerMsg::Buffers { list } => {
                if self.picker_pending || self.picker.is_some() {
                    self.picker_pending = false;
                    if list.is_empty() {
                        if self.picker.take().is_some() {
                            fx.push(Effect::Repaint);
                        }
                        self.set_message("no buffers".into(), false);
                        fx.push(Effect::Redraw);
                    } else {
                        let selected = self.picker.as_ref().map(|p| p.selected.min(list.len() - 1)).unwrap_or(0);
                        self.picker = Some(BufferPicker { list, selected });
                        fx.push(Effect::Redraw);
                    }
                }
            }
            ServerMsg::Tree { sessions, attached, base_index } => {
                if let Some(expanded) = self.chooser_pending.take() {
                    if let Some(a) = attached {
                        self.chooser = Some(Chooser::new(sessions, a, expanded).with_base(base_index));
                    }
                } else if let Some(c) = self.chooser.as_mut() {
                    c.update(sessions, attached);
                }
                fx.push(Effect::Redraw);
            }
            ServerMsg::CommandResult { output, error } => {
                match error {
                    Some(e) => self.set_message(e, true),
                    None if !output.is_empty() => self.set_message(output.join("  |  "), false),
                    None => self.message = None,
                }
                fx.push(Effect::Redraw);
            }
            other => return Err(other),
        }
        Ok(fx)
    }

    /// Handle pasted text: into the prompt if it's open, otherwise to the
    /// focused pane (bracketed if its program asked for that).
    pub fn on_paste(&mut self, text: &str) -> Vec<Effect> {
        if let Some(p) = self.prompt.as_mut() {
            p.paste(text);
            return vec![Effect::Redraw];
        }
        if self.has_overlay() {
            return vec![];
        }
        let mut fx = Vec::new();
        if self.scroll_offset > 0 {
            fx.extend(self.scroll_by(-self.scroll_offset));
        }
        let data = keys::paste_bytes(text, self.focused_modes().bracketed_paste);
        fx.push(Effect::Send(ClientMsg::Input { data }));
        fx
    }

    /// Handle a key press.
    pub fn on_key(&mut self, key: KeyEvent) -> Vec<Effect> {
        if self.picker.is_some() {
            return self.picker_key(&key);
        }
        if let Some(c) = self.chooser.as_mut() {
            let out = c.handle_key(&key);
            let mut fx: Vec<Effect> = out.send.map(|line| Effect::Send(ClientMsg::Command { line })).into_iter().collect();
            if out.refresh {
                fx.push(Effect::Send(ClientMsg::GetTree));
            }
            if out.close {
                self.chooser = None;
                fx.push(Effect::Repaint);
            } else {
                fx.push(Effect::Redraw);
            }
            return fx;
        }

        // === Command prompt ===
        let mut fx = Vec::new();
        let mut action = None;
        if let Some(p) = self.prompt.as_mut() {
            match p.handle_key(&key, &mut self.history) {
                PromptOutcome::Edit => return vec![Effect::Redraw],
                PromptOutcome::Cancel => {
                    self.prompt = None;
                    return vec![Effect::Redraw];
                }
                PromptOutcome::Run(line) => {
                    self.prompt = None;
                    fx.push(Effect::Redraw);
                    if line.trim().is_empty() {
                        return fx;
                    }
                    action = Some(keys::command_action(&line));
                }
            }
        }

        // === Copy mode runs on the server: send it the keys ===
        // (The prefix still works, so `prefix d` etc. do too.)
        let prefix = self.live_keys.as_ref().map_or_else(|| self.keys.is_prefix(&key), |live| live.is_prefix(&key) || live.next_table.is_some());
        if action.is_none() && self.copy_mode && !self.prefix_active && !prefix {
            let alt = key.modifiers.contains(KeyModifiers::ALT);
            let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
            let prompt = match key.code {
                _ if alt || ctrl => None,
                crossterm::event::KeyCode::Char('/') if self.live_keys.is_none() => Some(PromptState::search(false)),
                crossterm::event::KeyCode::Char('?') if self.live_keys.is_none() => Some(PromptState::search(true)),
                crossterm::event::KeyCode::Char(':') => Some(PromptState::new(":", "", None)),
                _ => None,
            };
            if let Some(p) = prompt {
                self.prompt = Some(p);
                return vec![Effect::Redraw];
            }
            return keys::tmux_key_name(&key)
                .map(|key| Effect::Send(ClientMsg::CopyKey { key, mouse: None }))
                .into_iter()
                .collect();
        }

        // If scrolled and the user types normal input, snap back to bottom.
        if action.is_none() && self.scroll_offset > 0 && keys::is_typing_input(&key) {
            fx.extend(self.scroll_by(-self.scroll_offset));
        }

        let action = match action {
            Some(a) => a,
            None => {
                let was = self.prefix_active;
                let app_cursor = self.focused_modes().app_cursor;
                let a = match &mut self.live_keys {
                    Some(live) => live.process(key, &mut self.prefix_active, app_cursor, std::time::Instant::now()),
                    None => keys::process_key(key, &mut self.prefix_active, &self.keys, app_cursor),
                };
                if was != self.prefix_active {
                    // The server tracks it for `client_prefix` in status formats.
                    fx.push(Effect::Send(ClientMsg::SetPrefix { active: self.prefix_active }));
                    fx.push(Effect::Redraw);
                }
                a
            }
        };
        fx.extend(self.run_action(action));
        fx
    }

    /// Carry out an input action (from a key, binding, or the prompt).
    pub fn run_action(&mut self, action: InputAction) -> Vec<Effect> {
        let send = |m| vec![Effect::Send(m)];
        match action {
            InputAction::Send(msg) => send(msg),
            InputAction::ScrollUp => self.scroll_by(3),
            InputAction::ScrollDown => self.scroll_by(-3),
            InputAction::Detach => vec![Effect::Detach],
            InputAction::SourceConfig => send(ClientMsg::SourceConfig { path: None }),
            InputAction::EnterCopyMode => send(ClientMsg::Command { line: "copy-mode".into() }),
            InputAction::OpenSettings => send(ClientMsg::ListThemes),
            InputAction::EnterSearchMode => {
                // Search is a copy-mode search, as in tmux: enter copy mode
                // and ask for the text (n/N repeat).
                self.prompt = Some(PromptState::search(true));
                vec![Effect::Send(ClientMsg::Command { line: "copy-mode".into() }), Effect::Redraw]
            }
            InputAction::ChooseBuffer => {
                self.picker_pending = true;
                send(ClientMsg::GetBuffers)
            }
            InputAction::ChooseTree { windows_expanded } => {
                self.chooser_pending = Some(windows_expanded);
                send(ClientMsg::GetTree)
            }
            InputAction::Prompt { label, initial, template } => {
                self.prompt = Some(PromptState::new(label, initial, template));
                vec![Effect::Redraw]
            }
            InputAction::None => vec![],
        }
    }

    fn picker_key(&mut self, key: &KeyEvent) -> Vec<Effect> {
        use crossterm::event::KeyCode;
        let Some(p) = self.picker.as_mut() else { return vec![] };
        let quoted = |n: usize, p: &BufferPicker| vtx_core::command::quote(&p.list[n].name);
        let mut fx = Vec::new();
        let mut close = false;
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => p.selected = p.selected.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => p.selected = (p.selected + 1).min(p.list.len() - 1),
            KeyCode::Enter => {
                fx.push(Effect::Send(ClientMsg::Command { line: format!("paste-buffer -p -b {}", quoted(p.selected, p)) }));
                close = true;
            }
            KeyCode::Char(d @ '0'..='9') if (d as usize - '0' as usize) < p.list.len() => {
                let n = d as usize - '0' as usize;
                fx.push(Effect::Send(ClientMsg::Command { line: format!("paste-buffer -p -b {}", quoted(n, p)) }));
                close = true;
            }
            KeyCode::Char('d') | KeyCode::Char('x') | KeyCode::Delete => {
                fx.push(Effect::Send(ClientMsg::Command { line: format!("delete-buffer -b {}", quoted(p.selected, p)) }));
                fx.push(Effect::Send(ClientMsg::GetBuffers));
            }
            KeyCode::Esc | KeyCode::Char('q') => close = true,
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => close = true,
            _ => {}
        }
        if close {
            self.picker = None;
            fx.push(Effect::Repaint);
        } else {
            fx.push(Effect::Redraw);
        }
        fx
    }

    /// Mouse handling shared by both clients: swallowed while an overlay is
    /// open, wheel-only in copy mode, and forwarded to the program under the
    /// pointer if it enabled mouse reporting (or as arrow keys for the wheel
    /// in full-screen programs). `bypass` (Shift held, or the client is
    /// dragging a selection or border) skips forwarding, as in tmux.
    ///
    /// Returns `None` when the event is left to the front-end (its own
    /// scrollback, selection, focus-on-click, ...).
    /// Mouse in copy mode: the wheel scrolls, and pressing, dragging and
    /// releasing the left button in the copy-mode pane send tmux's
    /// `MouseDown1Pane` / `MouseDrag1Pane` / `MouseDragEnd1Pane` keys with
    /// the pointer position, so the copy-mode tables decide what they do.
    fn copy_mouse(&mut self, me: &MouseEvent) -> Vec<Effect> {
        let copy_key = |key: &str, mouse| Effect::Send(ClientMsg::CopyKey { key: key.into(), mouse });
        let Some(p) = self.focused_pane() else { return vec![] };
        let (x, y, cols, rows) = (p.x, p.y, p.cols.max(1), p.rows.max(1));
        let inside = me.column >= x && me.column < x + cols && me.row >= y && me.row < y + rows;
        let pos = Some((me.column.saturating_sub(x).min(cols - 1), me.row.saturating_sub(y).min(rows - 1)));
        match me.kind {
            MouseEventKind::ScrollUp => vec![copy_key("WheelUpPane", None)],
            MouseEventKind::ScrollDown => vec![copy_key("WheelDownPane", None)],
            MouseEventKind::Down(MouseButton::Left) if inside => {
                self.copy_drag = Some(false);
                vec![copy_key("MouseDown1Pane", pos)]
            }
            MouseEventKind::Drag(MouseButton::Left) => match self.copy_drag {
                Some(false) => {
                    self.copy_drag = Some(true);
                    vec![copy_key("MouseDrag1Pane", pos)]
                }
                Some(true) => {
                    // Dragging past the top or bottom edge scrolls.
                    let mut fx = Vec::new();
                    if me.row < y {
                        fx.push(copy_key("WheelUpPane", None));
                    } else if me.row >= y + rows {
                        fx.push(copy_key("WheelDownPane", None));
                    }
                    fx.push(copy_key("MouseDragMove1Pane", pos));
                    fx
                }
                None => vec![],
            },
            MouseEventKind::Up(MouseButton::Left) => match self.copy_drag.take() {
                Some(true) => vec![copy_key("MouseDragEnd1Pane", pos)],
                Some(false) => vec![copy_key("MouseUp1Pane", pos)],
                None => vec![],
            },
            _ => vec![],
        }
    }

    pub fn on_mouse(&mut self, me: &MouseEvent, bypass: bool) -> Option<Vec<Effect>> {
        if self.has_overlay() {
            return Some(vec![]);
        }
        if self.copy_mode {
            return Some(self.copy_mouse(me));
        }
        let target = if bypass || me.modifiers.contains(KeyModifiers::SHIFT) {
            None
        } else {
            self.frame.as_ref().and_then(|f| {
                let pane = match self.mouse_capture {
                    Some(id) => f.panes.iter().find(|p| p.id == id),
                    None => crate::mouse::pane_at(&f.panes, me.column, me.row),
                }?;
                Some((pane.id, pane.x, pane.y, pane.cols, pane.rows, pane.modes, f.focused))
            })
        };
        if let Some((pid, px, py, pcols, prows, modes, focused)) = target {
            let scroll_up = matches!(me.kind, MouseEventKind::ScrollUp);
            let scroll = scroll_up || matches!(me.kind, MouseEventKind::ScrollDown);
            if modes.mouse != MouseMode::Off {
                match me.kind {
                    MouseEventKind::Down(_) => self.mouse_capture = Some(pid),
                    MouseEventKind::Up(_) => self.mouse_capture = None,
                    _ => {}
                }
                let mut fx = Vec::new();
                if matches!(me.kind, MouseEventKind::Down(_)) && pid != focused {
                    fx.push(Effect::Send(ClientMsg::FocusPane { pane: pid }));
                }
                let col = me.column.saturating_sub(px).min(pcols.saturating_sub(1));
                let row = me.row.saturating_sub(py).min(prows.saturating_sub(1));
                if let Some(data) = crate::mouse::encode(me, col, row, modes) {
                    fx.push(Effect::Send(ClientMsg::PaneInput { pane: pid, data }));
                }
                return Some(fx);
            }
            if scroll && modes.alt_screen && self.scroll_offset == 0 {
                let data = crate::mouse::alternate_scroll(scroll_up, modes.app_cursor, 3);
                return Some(vec![Effect::Send(ClientMsg::PaneInput { pane: pid, data })]);
            }
        }
        if matches!(me.kind, MouseEventKind::Up(_)) {
            self.mouse_capture = None;
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyCode, MouseButton};
    use vtx_core::SessionId;
    use vtx_core::cell::Cell;
    use vtx_core::ipc::{TreeSession, TreeWindow};

    fn key(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE)
    }
    fn code(c: KeyCode) -> KeyEvent {
        KeyEvent::new(c, KeyModifiers::NONE)
    }
    fn ctrl(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
    }

    fn pane(id: u32, x: u16, modes: InputModes) -> PaneRender {
        PaneRender {
            id: PaneId(id),
            x,
            y: 0,
            cols: 10,
            rows: 5,
            content: vec![vec![Cell::default(); 10]; 5],
            cursor_x: 0,
            cursor_y: 0,
            cursor_visible: true,
            floating: false,
            modes,
        }
    }

    fn render(state: &mut ClientState, panes: Vec<PaneRender>, copy_mode: bool, clipboard: Option<&str>) -> Vec<Effect> {
        let focused = panes[0].id;
        state
            .on_server_msg(ServerMsg::Render {
                panes,
                focused,
                borders: vec![],
                status: StyledStatus::simple("status", (1, 1, 1), (2, 2, 2)),
                total_rows: 6,
                copy_mode,
                clipboard: clipboard.map(Into::into),
                bell: false,
            })
            .unwrap()
    }

    fn state() -> ClientState {
        let mut s = ClientState::new(KeyConfig { prefix_key: 'a', bindings: vec![] });
        render(&mut s, vec![pane(1, 0, InputModes::default())], false, None);
        s
    }

    // ClientMsg has no PartialEq; compare through Debug.
    impl PartialEq for Effect {
        fn eq(&self, other: &Self) -> bool {
            format!("{self:?}") == format!("{other:?}")
        }
    }

    fn sends(fx: &[Effect]) -> Vec<String> {
        fx.iter().filter_map(|e| if let Effect::Send(m) = e { Some(format!("{m:?}")) } else { None }).collect()
    }

    fn msgs(m: &[ClientMsg]) -> Vec<String> {
        m.iter().map(|m| format!("{m:?}")).collect()
    }

    fn status_text(s: &ClientState) -> String {
        s.display_status().unwrap().left.iter().map(|seg| seg.text.clone()).collect()
    }

    #[test]
    fn prefix_colon_opens_prompt_and_runs_command() {
        let mut s = state();
        assert_eq!(s.on_key(ctrl('a')), vec![Effect::Send(ClientMsg::SetPrefix { active: true }), Effect::Redraw]);
        assert!(s.prefix_active);
        s.on_key(key(':'));
        assert!(s.prompt().is_some());
        for c in "new-window".chars() {
            s.on_key(key(c));
        }
        assert!(status_text(&s).contains(":new-window_"));
        let fx = s.on_key(code(KeyCode::Enter));
        assert_eq!(sends(&fx), msgs(&[ClientMsg::Command { line: "new-window".into() }]));
        assert!(s.prompt().is_none());
        // History: the next prompt recalls it.
        s.on_key(ctrl('a'));
        s.on_key(key(':'));
        s.on_key(code(KeyCode::Up));
        assert_eq!(s.prompt().unwrap().text, "new-window");
    }

    #[test]
    fn prompt_running_a_client_command_acts_locally() {
        let mut s = state();
        s.run_action(InputAction::Prompt { label: ":".into(), initial: "detach-client".into(), template: None });
        assert!(s.on_key(code(KeyCode::Enter)).contains(&Effect::Detach));
    }

    #[test]
    fn command_result_shows_and_expires() {
        let mut s = state();
        s.on_server_msg(ServerMsg::CommandResult { output: vec![], error: Some("bad".into()) }).unwrap();
        assert!(status_text(&s).contains("bad"));
        assert!(s.message_deadline().is_some());
        assert_eq!(s.expire_message(), vec![Effect::Redraw]);
        assert_eq!(status_text(&s), "status");
    }

    #[test]
    fn copy_mode_routes_keys_and_opens_search() {
        let mut s = state();
        render(&mut s, vec![pane(1, 0, InputModes::default())], true, None);
        assert_eq!(sends(&s.on_key(key('k'))), msgs(&[ClientMsg::CopyKey { key: "k".into(), mouse: None }]));
        assert_eq!(sends(&s.on_key(ctrl('u'))), msgs(&[ClientMsg::CopyKey { key: "C-u".into(), mouse: None }]));
        s.on_key(key('/'));
        for c in "foo".chars() {
            s.on_key(key(c));
        }
        let fx = s.on_key(code(KeyCode::Enter));
        assert_eq!(sends(&fx), msgs(&[ClientMsg::Command { line: "send-keys -X search-forward foo".into() }]));
        // The prefix still works in copy mode.
        s.on_key(ctrl('a'));
        assert_eq!(s.on_key(key('d')), vec![Effect::Send(ClientMsg::SetPrefix { active: false }), Effect::Redraw, Effect::Detach]);
    }

    #[test]
    fn prefix_ctrl_s_toggles_sync_and_bell_is_passed_on() {
        let mut s = state();
        s.on_key(ctrl('a'));
        assert_eq!(
            sends(&s.on_key(ctrl('s'))),
            msgs(&[ClientMsg::SetPrefix { active: false }, ClientMsg::Command { line: "set-window-option synchronize-panes".into() }])
        );
        let focused = 1;
        let fx = s
            .on_server_msg(ServerMsg::Render {
                panes: vec![pane(focused, 0, InputModes::default())],
                focused: PaneId(focused),
                borders: vec![],
                status: StyledStatus::simple("status", (1, 1, 1), (2, 2, 2)),
                total_rows: 6,
                copy_mode: false,
                clipboard: None,
                bell: true,
            })
            .unwrap();
        assert_eq!(fx[0], Effect::Bell);
    }

    #[test]
    fn clipboard_from_server_is_passed_on() {
        let mut s = state();
        let fx = render(&mut s, vec![pane(1, 0, InputModes::default())], false, Some("yanked"));
        assert_eq!(fx[0], Effect::Clipboard("yanked".into()));
    }

    #[test]
    fn chooser_opens_on_tree_and_closes_with_repaint() {
        let mut s = state();
        s.on_key(ctrl('a'));
        assert_eq!(sends(&s.on_key(key('s'))), msgs(&[ClientMsg::SetPrefix { active: false }, ClientMsg::GetTree]));
        assert!(!s.has_overlay());
        let tree = vec![
            TreeSession { id: SessionId(0), name: "main".into(), active_window: 0, windows: vec![TreeWindow { name: "a".into(), panes: 1, command: "zsh".into(), number: None }] },
            TreeSession { id: SessionId(1), name: "work".into(), active_window: 0, windows: vec![TreeWindow { name: "b".into(), panes: 1, command: "zsh".into(), number: None }] },
        ];
        s.on_server_msg(ServerMsg::Tree { sessions: tree, attached: Some(SessionId(0)), base_index: 0 }).unwrap();
        let o = s.overlay().unwrap();
        assert_eq!((o.title.as_str(), o.rows.len(), o.selected), ("sessions", 2, 0));
        // Moving previews live via switch-client.
        let fx = s.on_key(code(KeyCode::Down));
        assert_eq!(sends(&fx), msgs(&[ClientMsg::Command { line: "switch-client -t $1:0".into() }]));
        // Mouse is swallowed while it's open.
        let click = MouseEvent { kind: MouseEventKind::Down(MouseButton::Left), column: 1, row: 1, modifiers: KeyModifiers::NONE };
        assert_eq!(s.on_mouse(&click, false), Some(vec![]));
        let fx = s.on_key(code(KeyCode::Esc));
        assert!(fx.contains(&Effect::Repaint));
        assert!(s.overlay().is_none());
    }

    #[test]
    fn buffer_picker_pastes_and_handles_empty() {
        let mut s = state();
        s.run_action(InputAction::ChooseBuffer);
        s.on_server_msg(ServerMsg::Buffers { list: vec![] }).unwrap();
        assert!(s.overlay().is_none());
        assert!(status_text(&s).contains("no buffers"));

        s.run_action(InputAction::ChooseBuffer);
        let list = vec![
            BufferInfo { name: "buffer1".into(), size: 3, preview: "abc".into() },
            BufferInfo { name: "buffer0".into(), size: 2, preview: "de".into() },
        ];
        s.on_server_msg(ServerMsg::Buffers { list }).unwrap();
        let o = s.overlay().unwrap();
        assert_eq!(o.rows[0].text, "(0) buffer1: 3 bytes: abc");
        s.on_key(code(KeyCode::Down));
        let fx = s.on_key(code(KeyCode::Enter));
        assert_eq!(sends(&fx), msgs(&[ClientMsg::Command { line: "paste-buffer -p -b buffer0".into() }]));
        assert!(fx.contains(&Effect::Repaint));
    }

    #[test]
    fn paste_honours_bracketed_mode_and_prompt() {
        let mut s = state();
        assert_eq!(sends(&s.on_paste("a\nb")), msgs(&[ClientMsg::Input { data: b"a\rb".to_vec() }]));
        let modes = InputModes { bracketed_paste: true, ..Default::default() };
        render(&mut s, vec![pane(1, 0, modes)], false, None);
        assert_eq!(sends(&s.on_paste("x")), msgs(&[ClientMsg::Input { data: b"\x1b[200~x\x1b[201~".to_vec() }]));
        s.run_action(InputAction::Prompt { label: ":".into(), initial: String::new(), template: None });
        assert_eq!(s.on_paste("kill\n"), vec![Effect::Redraw]);
        assert_eq!(s.prompt().unwrap().text, "kill ");
    }

    #[test]
    fn arrows_follow_focused_pane_cursor_mode() {
        let mut s = state();
        let modes = InputModes { app_cursor: true, ..Default::default() };
        render(&mut s, vec![pane(1, 0, modes)], false, None);
        assert_eq!(sends(&s.on_key(code(KeyCode::Up))), msgs(&[ClientMsg::Input { data: b"\x1bOA".to_vec() }]));
    }

    #[test]
    fn mouse_goes_to_programs_that_asked_for_it() {
        let mut s = state();
        let sgr = InputModes { mouse: MouseMode::Normal, mouse_sgr: true, ..Default::default() };
        render(&mut s, vec![pane(1, 0, InputModes::default()), pane(2, 11, sgr)], false, None);
        let ev = |kind, column| MouseEvent { kind, column, row: 2, modifiers: KeyModifiers::NONE };
        // Plain pane: left to the front-end.
        assert_eq!(s.on_mouse(&ev(MouseEventKind::Down(MouseButton::Left), 3), false), None);
        // Mouse-enabled pane: focus it and forward at pane-local coordinates.
        let fx = s.on_mouse(&ev(MouseEventKind::Down(MouseButton::Left), 13), false).unwrap();
        assert_eq!(
            sends(&fx),
            msgs(&[
                ClientMsg::FocusPane { pane: PaneId(2) },
                ClientMsg::PaneInput { pane: PaneId(2), data: b"\x1b[<0;3;3M".to_vec() },
            ])
        );
        // Captured: the release goes there even off its left edge.
        let fx = s.on_mouse(&ev(MouseEventKind::Up(MouseButton::Left), 2), false).unwrap();
        assert_eq!(sends(&fx), msgs(&[ClientMsg::PaneInput { pane: PaneId(2), data: b"\x1b[<0;1;3m".to_vec() }]));
        // Shift bypasses forwarding.
        let shifted = MouseEvent { modifiers: KeyModifiers::SHIFT, ..ev(MouseEventKind::Down(MouseButton::Left), 13) };
        assert_eq!(s.on_mouse(&shifted, false), None);
    }

    #[test]
    fn wheel_in_full_screen_program_sends_arrows() {
        let mut s = state();
        let modes = InputModes { alt_screen: true, app_cursor: true, ..Default::default() };
        render(&mut s, vec![pane(1, 0, modes)], false, None);
        let wheel = MouseEvent { kind: MouseEventKind::ScrollDown, column: 1, row: 1, modifiers: KeyModifiers::NONE };
        let fx = s.on_mouse(&wheel, false).unwrap();
        assert_eq!(sends(&fx), msgs(&[ClientMsg::PaneInput { pane: PaneId(1), data: b"\x1bOB\x1bOB\x1bOB".to_vec() }]));
        // Copy mode turns the wheel into copy-mode keys.
        render(&mut s, vec![pane(1, 0, modes)], true, None);
        let fx = s.on_mouse(&wheel, false).unwrap();
        assert_eq!(sends(&fx), msgs(&[ClientMsg::CopyKey { key: "WheelDownPane".into(), mouse: None }]));
    }

    #[test]
    fn copy_mode_drag_sends_mouse_keys_with_positions() {
        let mut s = state();
        render(&mut s, vec![pane(1, 10, InputModes::default())], true, None);
        let at = |kind, column, row| MouseEvent { kind, column, row, modifiers: KeyModifiers::NONE };
        let key = |k: &str, mouse| ClientMsg::CopyKey { key: k.into(), mouse };
        // Outside the copy-mode pane a press does nothing.
        assert_eq!(s.on_mouse(&at(MouseEventKind::Down(MouseButton::Left), 2, 1), false), Some(vec![]));
        let fx = s.on_mouse(&at(MouseEventKind::Down(MouseButton::Left), 12, 1), false).unwrap();
        assert_eq!(sends(&fx), msgs(&[key("MouseDown1Pane", Some((2, 1)))]));
        let fx = s.on_mouse(&at(MouseEventKind::Drag(MouseButton::Left), 13, 1), false).unwrap();
        assert_eq!(sends(&fx), msgs(&[key("MouseDrag1Pane", Some((3, 1)))]));
        // Past the bottom edge: scroll, then follow at the clamped row.
        let fx = s.on_mouse(&at(MouseEventKind::Drag(MouseButton::Left), 14, 9), false).unwrap();
        assert_eq!(sends(&fx), msgs(&[key("WheelDownPane", None), key("MouseDragMove1Pane", Some((4, 4)))]));
        let fx = s.on_mouse(&at(MouseEventKind::Up(MouseButton::Left), 14, 3), false).unwrap();
        assert_eq!(sends(&fx), msgs(&[key("MouseDragEnd1Pane", Some((4, 3)))]));
        // A click without a drag is MouseUp1Pane.
        s.on_mouse(&at(MouseEventKind::Down(MouseButton::Left), 11, 0), false);
        let fx = s.on_mouse(&at(MouseEventKind::Up(MouseButton::Left), 11, 0), false).unwrap();
        assert_eq!(sends(&fx), msgs(&[key("MouseUp1Pane", Some((1, 0)))]));
    }

    #[test]
    fn bindings_carry_escape_time() {
        let mut s = state();
        let msg = r#"{"Bindings":{"tables":{},"prefix":"C-b","prefix2":"None","repeat_time":500,"mouse":true}}"#;
        s.on_server_msg(serde_json::from_str(msg).unwrap()).unwrap();
        assert_eq!(s.escape_time, 10, "older servers: the default");
        let msg = r#"{"Bindings":{"tables":{},"prefix":"C-b","prefix2":"None","repeat_time":500,"mouse":true,"escape_time":300}}"#;
        s.on_server_msg(serde_json::from_str(msg).unwrap()).unwrap();
        assert_eq!(s.escape_time, 300);
    }
}
