//! Key handling shared by the TTY and GPU clients: the prefix-key state
//! machine, default and user key bindings (tmux semantics), turning command
//! lines into client actions, and encoding keys and pastes for the pane.
//!
//! Keys arrive as crossterm `KeyEvent`s; the GPU client translates winit
//! events into the same type (see `gpu_input`).

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use vtx_core::config::Config;
use vtx_core::ipc::{ClientMsg, Direction, LayoutPreset};
use vtx_core::lua_config::KeyBinding;

/// Client-side input action after processing keys.
#[derive(Debug)]
pub enum InputAction {
    Send(ClientMsg),
    Detach,
    ScrollUp,
    ScrollDown,
    EnterCopyMode,
    EnterSearchMode,
    SourceConfig,
    OpenSettings,
    /// Open the command prompt in the status bar. On Enter the text (or
    /// `template` with `%%` replaced by it) runs as a command.
    Prompt { label: String, initial: String, template: Option<String> },
    /// Open the session/window chooser.
    ChooseTree { windows_expanded: bool },
    /// Open the paste-buffer picker.
    ChooseBuffer,
    None,
}

/// Keybinding configuration: the prefix key and the user's bindings.
#[derive(Debug, Clone)]
pub struct KeyConfig {
    pub prefix_key: char,
    pub bindings: Vec<KeyBinding>,
}

impl KeyConfig {
    pub fn from_config(config: &Config) -> Self {
        // "ctrl-a" -> 'a'
        let prefix_key = config.prefix.strip_prefix("ctrl-").and_then(|s| s.chars().next()).unwrap_or('a');
        KeyConfig { prefix_key, bindings: config.bindings.clone() }
    }

    /// Is this the prefix key (Ctrl + prefix)?
    pub fn is_prefix(&self, key: &KeyEvent) -> bool {
        key.code == KeyCode::Char(self.prefix_key) && key.modifiers.contains(KeyModifiers::CONTROL)
    }
}

/// Turn a command line into what the client should do: client-side commands
/// (detach, copy mode, prompts) are handled locally, everything else goes to
/// the server.
pub fn command_action(line: &str) -> InputAction {
    use vtx_core::command::Command;
    match vtx_core::command::parse(line) {
        Ok(mut cmds) if cmds.len() == 1 && cmds[0].is_client_side() => match cmds.remove(0) {
            Command::DetachClient => InputAction::Detach,
            Command::FindPrompt => InputAction::EnterSearchMode,
            Command::ShowSettings => InputAction::OpenSettings,
            Command::ChooseTree { windows_expanded } => InputAction::ChooseTree { windows_expanded },
            Command::ChooseBuffer => InputAction::ChooseBuffer,
            Command::CommandPrompt { prompt, initial, template } => InputAction::Prompt {
                label: prompt.map(|p| format!("({p}) ")).unwrap_or_else(|| ":".into()),
                initial: initial.unwrap_or_default(),
                template,
            },
            _ => InputAction::None,
        },
        // Server-side commands, and parse errors (the server reports those).
        _ => InputAction::Send(ClientMsg::Command { line: line.to_string() }),
    }
}

/// A key event in tmux key notation (`k`, `C-u`, `M-x`, `Escape`, `PPage`),
/// for keys sent to server-side copy mode.
pub fn tmux_key_name(key: &KeyEvent) -> Option<String> {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let shift = key.modifiers.contains(KeyModifiers::SHIFT);
    let base = match key.code {
        KeyCode::Char(' ') => "Space".to_string(),
        KeyCode::Char(c) => c.to_string(),
        KeyCode::Enter => "Enter".into(),
        KeyCode::Esc => "Escape".into(),
        KeyCode::Up => "Up".into(),
        KeyCode::Down => "Down".into(),
        KeyCode::Left => "Left".into(),
        KeyCode::Right => "Right".into(),
        KeyCode::Home => "Home".into(),
        KeyCode::End => "End".into(),
        KeyCode::PageUp => "PPage".into(),
        KeyCode::PageDown => "NPage".into(),
        KeyCode::Backspace => "BSpace".into(),
        KeyCode::Tab => "Tab".into(),
        KeyCode::BackTab => "BTab".into(),
        KeyCode::Insert => "Insert".into(),
        KeyCode::Delete => "Delete".into(),
        KeyCode::F(n) => format!("F{n}"),
        _ => return None,
    };
    let ctrl = if ctrl { "C-" } else { "" };
    let alt = if alt { "M-" } else { "" };
    let shift = if shift && !matches!(key.code, KeyCode::BackTab) { "S-" } else { "" };
    Some(vtx_core::bindings::normalize(&format!("{ctrl}{alt}{shift}{base}")))
}

/// Returns true if this key event is "normal typing" that should snap scroll back to bottom.
pub fn is_typing_input(key: &KeyEvent) -> bool {
    if key.modifiers.contains(KeyModifiers::ALT) {
        return false;
    }
    matches!(key.code, KeyCode::Char(_) | KeyCode::Enter | KeyCode::Backspace | KeyCode::Tab)
}

/// Convert an action name (from Lua config) into an InputAction.
pub fn action_from_name(name: &str) -> InputAction {
    let focus = |dir| InputAction::Send(ClientMsg::FocusDirection { dir });
    let resize = |dir| InputAction::Send(ClientMsg::ResizePane { dir, amount: 5 });
    let layout = |preset| InputAction::Send(ClientMsg::SelectLayout { preset });
    match name {
        "split-horizontal" => InputAction::Send(ClientMsg::Split { horizontal: true }),
        "split-vertical" => InputAction::Send(ClientMsg::Split { horizontal: false }),
        "kill-pane" => InputAction::Send(ClientMsg::KillPane),
        "detach" => InputAction::Detach,
        "focus-left" => focus(Direction::Left),
        "focus-right" => focus(Direction::Right),
        "focus-up" => focus(Direction::Up),
        "focus-down" => focus(Direction::Down),
        "resize-left" => resize(Direction::Left),
        "resize-right" => resize(Direction::Right),
        "resize-up" => resize(Direction::Up),
        "resize-down" => resize(Direction::Down),
        "scroll-up" => InputAction::ScrollUp,
        "scroll-down" => InputAction::ScrollDown,
        "zoom" => InputAction::Send(ClientMsg::ZoomPane),
        "copy-mode" => InputAction::EnterCopyMode,
        "search" => InputAction::EnterSearchMode,
        "new-window" => InputAction::Send(ClientMsg::NewWindow { name: None }),
        "next-window" => InputAction::Send(ClientMsg::NextWindow),
        "prev-window" => InputAction::Send(ClientMsg::PrevWindow),
        "layout-cycle" => InputAction::Send(ClientMsg::LayoutCycle),
        "layout-even-h" => layout(LayoutPreset::EvenHorizontal),
        "layout-even-v" => layout(LayoutPreset::EvenVertical),
        "layout-main-v" => layout(LayoutPreset::MainVertical),
        "layout-main-h" => layout(LayoutPreset::MainHorizontal),
        "layout-tiled" => layout(LayoutPreset::Tiled),
        "popup" => InputAction::Send(ClientMsg::PopupPane { command: None }),
        "close-popup" => InputAction::Send(ClientMsg::ClosePopup),
        "source-config" => InputAction::SourceConfig,
        "settings" => InputAction::OpenSettings,
        // Anything else is a command line: `vtx.bind("prefix", "S",
        // "split-window -h -c '#{pane_current_path}'")`.
        other => {
            if let Some(index) = other.strip_prefix("select-window-index ").and_then(|n| n.parse().ok()) {
                InputAction::Send(ClientMsg::SelectWindow { index })
            } else { command_action(other) }
        },
    }
}

/// Modifiers a binding requires or a key event carries.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Mods {
    prefix: bool,
    ctrl: bool,
    alt: bool,
    shift: bool,
}

/// Canonical (lowercase) name for a non-character key, accepting tmux names.
fn canonical_key_name(name: &str) -> String {
    let lower = name.to_ascii_lowercase();
    match lower.as_str() {
        "ppage" | "pgup" => "pageup".into(),
        "npage" | "pgdn" => "pagedown".into(),
        "bspace" => "backspace".into(),
        "escape" => "esc".into(),
        "ic" => "insert".into(),
        "dc" => "delete".into(),
        "btab" => "backtab".into(),
        _ => lower,
    }
}

/// Split a binding into required modifiers and key. Modifiers can be in the
/// modifier string (`"prefix"`, `"alt-shift"`, `"none"`) or prefixed onto the
/// key, vtx- or tmux-style (`"ctrl-c"`, `"C-c"`, `"M-h"`, `"S-Left"`).
fn parse_binding(modifier: &str, key: &str) -> (Mods, String) {
    let mut m = Mods::default();
    for part in modifier.split('-') {
        match part {
            "prefix" => m.prefix = true,
            "ctrl" => m.ctrl = true,
            "alt" | "meta" => m.alt = true,
            "shift" => m.shift = true,
            _ => {}
        }
    }
    let mut k = key;
    loop {
        let strip = |p: &str| k.strip_prefix(p).filter(|r| !r.is_empty());
        if let Some(r) = strip("ctrl-").or_else(|| strip("C-")) {
            m.ctrl = true;
            k = r;
        } else if let Some(r) = strip("alt-").or_else(|| strip("M-")) {
            m.alt = true;
            k = r;
        } else if let Some(r) = strip("shift-").or_else(|| strip("S-")) {
            m.shift = true;
            k = r;
        } else {
            break;
        }
    }
    let k = match k {
        "Space" | "space" => " ".to_string(),
        k if k.chars().count() == 1 => k.to_string(),
        k => canonical_key_name(k),
    };
    (m, k)
}

/// Does `binding` match this key event? Follows tmux: letter case matters
/// (`R` is not `r`), Shift on a character key is expressed by its case (so
/// `alt-shift` + `h`, `alt` + `H`, and `M-H` all mean Alt+Shift+h), while
/// Shift on a named key (`S-Left`) must match.
fn binding_matches(binding: &KeyBinding, key: &KeyEvent, prefix_active: bool) -> bool {
    let ev = Mods {
        prefix: prefix_active,
        ctrl: key.modifiers.contains(KeyModifiers::CONTROL),
        alt: key.modifiers.contains(KeyModifiers::ALT),
        shift: key.modifiers.contains(KeyModifiers::SHIFT),
    };
    let (want, bkey) = parse_binding(&binding.modifier, &binding.key);
    if want.prefix != ev.prefix || want.ctrl != ev.ctrl || want.alt != ev.alt {
        return false;
    }
    match key.code {
        KeyCode::Char(c) => {
            let mut bchars = bkey.chars();
            let (Some(b), None) = (bchars.next(), bchars.next()) else { return false };
            if ev.ctrl {
                // Terminals can't distinguish C-a from C-A.
                b.eq_ignore_ascii_case(&c)
            } else if want.shift {
                b.to_uppercase().eq(c.to_uppercase())
            } else {
                b == c
            }
        }
        _ => {
            let name = match key.code {
                KeyCode::Up => "up".to_string(),
                KeyCode::Down => "down".into(),
                KeyCode::Left => "left".into(),
                KeyCode::Right => "right".into(),
                KeyCode::PageUp => "pageup".into(),
                KeyCode::PageDown => "pagedown".into(),
                KeyCode::Home => "home".into(),
                KeyCode::End => "end".into(),
                KeyCode::Enter => "enter".into(),
                KeyCode::Tab => "tab".into(),
                KeyCode::BackTab => "backtab".into(),
                KeyCode::Backspace => "backspace".into(),
                KeyCode::Delete => "delete".into(),
                KeyCode::Insert => "insert".into(),
                KeyCode::Esc => "esc".into(),
                KeyCode::F(n) => format!("f{n}"),
                _ => return false,
            };
            want.shift == ev.shift && bkey == name
        }
    }
}

/// Check if any user-defined binding matches the current key event. Later
/// bindings win, so a config's `vtx.bind` overrides an earlier default.
fn check_user_binding(key: &KeyEvent, prefix_active: bool, cfg: &KeyConfig) -> Option<InputAction> {
    cfg.bindings
        .iter()
        .rev()
        .find(|b| binding_matches(b, key, prefix_active))
        .map(|b| action_from_name(&b.action))
}

pub struct LiveKeys {
    pub tables: vtx_core::bindings::Tables,
    pub prefix: String,
    pub prefix2: String,
    pub repeat_time: u64,
    pub next_table: Option<String>,
    pub repeat_until: Option<std::time::Instant>,
}

impl LiveKeys {
    pub fn is_prefix(&self, key: &KeyEvent) -> bool {
        tmux_key_name(key).is_some_and(|k| k == self.prefix || k == self.prefix2)
    }

    pub fn process(&mut self, key: KeyEvent, active: &mut bool, app_cursor: bool, now: std::time::Instant) -> InputAction {
        let name = tmux_key_name(&key);
        let get = |table: &str| self.tables.get(table).and_then(|t| t.get(name.as_deref()?));
        let action = |b: &vtx_core::bindings::Binding| if b.legacy { action_from_name(&b.line) } else { command_action(&b.line) };
        let repeat = self.repeat_until.take().is_some_and(|end| now < end);
        if let Some(table) = self.next_table.take() {
            return get(&table).map_or(InputAction::None, action);
        }
        let explicit = std::mem::take(active);
        if explicit || repeat {
            if let Some(b) = get("prefix").filter(|b| explicit || b.repeat) {
                if b.repeat && self.repeat_time > 0 {
                    self.repeat_until = now.checked_add(std::time::Duration::from_millis(self.repeat_time));
                }
                return action(b);
            }
            if explicit {
                // The double-prefix escape hatch sends the actual prefix key.
                return if self.is_prefix(&key) && self.tables.get("prefix").is_some_and(|t| !t.is_empty()) {
                    InputAction::Send(ClientMsg::Input { data: key_event_to_bytes(&key, app_cursor) })
                } else { InputAction::None };
            }
        }
        if let Some(b) = get("root") { return action(b); }
        if self.is_prefix(&key) { *active = true; return InputAction::None; }
        let data = key_event_to_bytes(&key, app_cursor);
        if data.is_empty() { InputAction::None } else { InputAction::Send(ClientMsg::Input { data }) }
    }
}

/// Process a key event, handling prefix mode and direct bindings.
/// `app_cursor` is the focused pane's DECCKM state (for arrow/Home/End).
pub fn process_key(key: KeyEvent, prefix_active: &mut bool, cfg: &KeyConfig, app_cursor: bool) -> InputAction {
    // === Prefix command (the key after the prefix) ===
    // Handle this first and clear the flag immediately, so a following Alt/Shift
    // key can't return early and leave the prefix stuck active.
    if *prefix_active {
        *prefix_active = false;
        if let Some(action) = check_user_binding(&key, true, cfg) {
            return action;
        }
        return handle_prefix_key(key, cfg);
    }

    // === Scroll (Shift+PageUp/Down from keyboard) ===
    if key.modifiers.contains(KeyModifiers::SHIFT) {
        match key.code {
            KeyCode::PageUp => return InputAction::ScrollUp,
            KeyCode::PageDown => return InputAction::ScrollDown,
            _ => {}
        }
    }

    // === User-defined bindings (non-prefix) ===
    if let Some(action) = check_user_binding(&key, false, cfg) {
        return action;
    }

    // === Direct bindings (no prefix needed) ===
    if key.modifiers.contains(KeyModifiers::ALT) {
        let focus = |dir| InputAction::Send(ClientMsg::FocusDirection { dir });
        let resize = |dir| InputAction::Send(ClientMsg::ResizePane { dir, amount: 5 });
        if key.modifiers.contains(KeyModifiers::SHIFT) {
            return match key.code {
                KeyCode::Char('H') => resize(Direction::Left),
                KeyCode::Char('J') => resize(Direction::Down),
                KeyCode::Char('K') => resize(Direction::Up),
                KeyCode::Char('L') => resize(Direction::Right),
                _ => InputAction::None,
            };
        }
        return match key.code {
            KeyCode::Char('h') | KeyCode::Left => focus(Direction::Left),
            KeyCode::Char('j') | KeyCode::Down => focus(Direction::Down),
            KeyCode::Char('k') | KeyCode::Up => focus(Direction::Up),
            KeyCode::Char('l') | KeyCode::Right => focus(Direction::Right),
            KeyCode::Char('x') => InputAction::Send(ClientMsg::KillPane),
            KeyCode::Char('a') => InputAction::Send(ClientMsg::Split { horizontal: true }),
            // Alt+1-9: switch to window by index
            KeyCode::Char(c @ '1'..='9') => {
                InputAction::Send(ClientMsg::SelectWindow { index: (c as usize) - ('1' as usize) })
            }
            _ => InputAction::None,
        };
    }

    // === Prefix key (configurable) ===
    if cfg.is_prefix(&key) {
        *prefix_active = true;
        return InputAction::None;
    }

    // === Normal mode — forward input to shell ===
    let data = key_event_to_bytes(&key, app_cursor);
    if data.is_empty() { InputAction::None } else { InputAction::Send(ClientMsg::Input { data }) }
}

/// Handle the key pressed after the prefix key.
fn handle_prefix_key(key: KeyEvent, cfg: &KeyConfig) -> InputAction {
    let focus = |dir| InputAction::Send(ClientMsg::FocusDirection { dir });
    match key.code {
        KeyCode::Char('|') => InputAction::Send(ClientMsg::Split { horizontal: true }),
        KeyCode::Char('-') => InputAction::Send(ClientMsg::Split { horizontal: false }),
        KeyCode::Char('x') => InputAction::Send(ClientMsg::KillPane),
        KeyCode::Char('z') => InputAction::Send(ClientMsg::ZoomPane),
        KeyCode::Char('[') => InputAction::EnterCopyMode,
        KeyCode::Char('/') => InputAction::EnterSearchMode,
        KeyCode::Char('c') => InputAction::Send(ClientMsg::NewWindow { name: None }),
        KeyCode::Char('n') => InputAction::Send(ClientMsg::NextWindow),
        KeyCode::Char('p') => InputAction::Send(ClientMsg::PrevWindow),
        KeyCode::Char('D') | KeyCode::Char('d') => InputAction::Detach,
        KeyCode::Char('R') | KeyCode::Char('r') => InputAction::SourceConfig,
        KeyCode::Char('S') => InputAction::OpenSettings,
        KeyCode::Char('s') if key.modifiers.contains(KeyModifiers::CONTROL) && cfg.prefix_key != 's' => {
            command_action("set-window-option synchronize-panes")
        }
        KeyCode::Char('s') => command_action("choose-tree -s"),
        KeyCode::Char('w') => command_action("choose-tree -w"),
        KeyCode::Char('!') => command_action("break-pane"),
        KeyCode::Char(']') => command_action("paste-buffer -p"),
        KeyCode::Char('=') => command_action("choose-buffer"),
        KeyCode::Char('#') => command_action("list-buffers"),
        KeyCode::Char(c) if c == cfg.prefix_key && key.modifiers.contains(KeyModifiers::CONTROL) => {
            // Double-tap prefix sends the literal key
            InputAction::Send(ClientMsg::Input { data: ctrl_byte(c) })
        }
        KeyCode::Up | KeyCode::Char('k') => focus(Direction::Up),
        KeyCode::Down | KeyCode::Char('j') => focus(Direction::Down),
        KeyCode::Left | KeyCode::Char('h') => focus(Direction::Left),
        KeyCode::Right | KeyCode::Char('l') => focus(Direction::Right),
        KeyCode::Char(' ') => InputAction::Send(ClientMsg::LayoutCycle),
        // tmux defaults
        KeyCode::Char(':') => command_action("command-prompt"),
        KeyCode::Char('"') => command_action("split-window -v"),
        KeyCode::Char('%') => command_action("split-window -h"),
        KeyCode::Char(',') => command_action("command-prompt -p rename-window 'rename-window -- %%'"),
        KeyCode::Char('$') => command_action("command-prompt -p rename-session 'rename-session -- %%'"),
        KeyCode::Char('&') => command_action("kill-window"),
        KeyCode::Char(';') => command_action("select-pane -l"),
        KeyCode::Char('o') => command_action("select-pane -t :.+"),
        KeyCode::Char('{') => command_action("swap-pane -U"),
        KeyCode::Char('}') => command_action("swap-pane -D"),
        KeyCode::Char('L') => command_action("last-window"),
        KeyCode::Char(c @ '0'..='9') => command_action(&format!("select-window -t {c}")),
        _ => InputAction::None,
    }
}

/// Map a Ctrl-modified character to the byte sent to the PTY. Control codes
/// exist for `@ A-Z [ \ ] ^ _` (and lowercase letters) which map to 0x00–0x1f;
/// other characters have no control mapping and are forwarded as-is.
fn ctrl_byte(c: char) -> Vec<u8> {
    let upper = (c as u8).to_ascii_uppercase();
    if c == ' ' {
        vec![0x00] // Ctrl-Space == Ctrl-@ == NUL
    } else if c.is_ascii() && (0x40..=0x5f).contains(&upper) {
        vec![upper & 0x1f]
    } else if c.is_ascii() {
        vec![c as u8]
    } else {
        let mut buf = [0u8; 4];
        c.encode_utf8(&mut buf).as_bytes().to_vec()
    }
}

/// The bytes a terminal sends for `event`. Arrows, Home and End follow the
/// pane's cursor-key mode: `ESC O x` in application mode (DECCKM), `ESC [ x`
/// otherwise.
pub fn key_event_to_bytes(event: &KeyEvent, app_cursor: bool) -> Vec<u8> {
    if event.modifiers.contains(KeyModifiers::ALT) {
        return vec![];
    }
    let cursor = |c: u8| if app_cursor { vec![0x1b, b'O', c] } else { vec![0x1b, b'[', c] };
    match event.code {
        KeyCode::Char(c) => {
            if event.modifiers.contains(KeyModifiers::CONTROL) {
                ctrl_byte(c)
            } else {
                let mut buf = [0u8; 4];
                c.encode_utf8(&mut buf).as_bytes().to_vec()
            }
        }
        KeyCode::Enter => vec![b'\r'],
        KeyCode::Backspace => vec![0x7f],
        KeyCode::Tab => vec![b'\t'],
        KeyCode::BackTab => b"\x1b[Z".to_vec(),
        KeyCode::Esc => vec![0x1b],
        KeyCode::Up => cursor(b'A'),
        KeyCode::Down => cursor(b'B'),
        KeyCode::Right => cursor(b'C'),
        KeyCode::Left => cursor(b'D'),
        KeyCode::Home => cursor(b'H'),
        KeyCode::End => cursor(b'F'),
        KeyCode::Delete => b"\x1b[3~".to_vec(),
        KeyCode::PageUp => b"\x1b[5~".to_vec(),
        KeyCode::PageDown => b"\x1b[6~".to_vec(),
        KeyCode::Insert => b"\x1b[2~".to_vec(),
        KeyCode::F(n) => match n {
            1 => b"\x1bOP".to_vec(),
            2 => b"\x1bOQ".to_vec(),
            3 => b"\x1bOR".to_vec(),
            4 => b"\x1bOS".to_vec(),
            5 => b"\x1b[15~".to_vec(),
            6 => b"\x1b[17~".to_vec(),
            7 => b"\x1b[18~".to_vec(),
            8 => b"\x1b[19~".to_vec(),
            9 => b"\x1b[20~".to_vec(),
            10 => b"\x1b[21~".to_vec(),
            11 => b"\x1b[23~".to_vec(),
            12 => b"\x1b[24~".to_vec(),
            _ => vec![],
        },
        _ => vec![],
    }
}

/// Pasted text as pane input: newlines become CR (what Enter sends), and the
/// whole thing is wrapped in `ESC [200~ ... ESC [201~` when the program asked
/// for bracketed paste (DECSET 2004), so editors don't auto-indent it.
pub fn paste_bytes(text: &str, bracketed: bool) -> Vec<u8> {
    let body = text.replace("\r\n", "\r").replace('\n', "\r");
    if bracketed {
        // A paste containing the end marker could break out of the bracket.
        let body = body.replace("\x1b[201~", "");
        format!("\x1b[200~{body}\x1b[201~").into_bytes()
    } else {
        body.into_bytes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kb(modifier: &str, key: &str) -> KeyBinding {
        KeyBinding { modifier: modifier.into(), key: key.into(), action: String::new() }
    }

    fn ev(code: KeyCode, mods: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, mods)
    }

    fn cfg() -> KeyConfig {
        KeyConfig { prefix_key: 'a', bindings: vec![] }
    }

    #[test]
    fn bindings_follow_tmux_key_semantics() {
        let none = KeyModifiers::NONE;
        let alt = KeyModifiers::ALT;
        let alt_shift = KeyModifiers::ALT | KeyModifiers::SHIFT;
        let shift = KeyModifiers::SHIFT;
        let ctrl = KeyModifiers::CONTROL;
        let m = |b: &KeyBinding, e: KeyEvent, p: bool| binding_matches(b, &e, p);

        // Case matters after the prefix.
        assert!(m(&kb("prefix", "R"), ev(KeyCode::Char('R'), shift), true));
        assert!(!m(&kb("prefix", "R"), ev(KeyCode::Char('r'), none), true));
        assert!(!m(&kb("prefix", "r"), ev(KeyCode::Char('r'), none), false));
        // Alt+Shift+h, however it's spelled.
        let ash = ev(KeyCode::Char('H'), alt_shift);
        assert!(m(&kb("alt", "H"), ash, false));
        assert!(m(&kb("alt-shift", "h"), ash, false));
        assert!(m(&kb("none", "M-H"), ash, false));
        assert!(!m(&kb("alt", "h"), ash, false));
        assert!(m(&kb("alt", "h"), ev(KeyCode::Char('h'), alt), false));
        // Ctrl, embedded either way, and after the prefix.
        assert!(m(&kb("ctrl", "h"), ev(KeyCode::Char('h'), ctrl), false));
        assert!(m(&kb("none", "C-h"), ev(KeyCode::Char('h'), ctrl), false));
        assert!(m(&kb("prefix", "ctrl-c"), ev(KeyCode::Char('c'), ctrl), true));
        assert!(!m(&kb("prefix", "c"), ev(KeyCode::Char('c'), ctrl), true));
        // Named keys, tmux spellings, and Shift on named keys.
        assert!(m(&kb("alt", "Left"), ev(KeyCode::Left, alt), false));
        assert!(m(&kb("none", "M-Left"), ev(KeyCode::Left, alt), false));
        assert!(m(&kb("prefix", "PPage"), ev(KeyCode::PageUp, none), true));
        assert!(m(&kb("none", "S-Left"), ev(KeyCode::Left, shift), false));
        assert!(!m(&kb("none", "Left"), ev(KeyCode::Left, shift), false));
        assert!(m(&kb("prefix", "Space"), ev(KeyCode::Char(' '), none), true));
        assert!(m(&kb("none", "F5"), ev(KeyCode::F(5), none), false));
    }

    #[test]
    fn later_bindings_win() {
        let cfg = KeyConfig {
            prefix_key: 'a',
            bindings: vec![
                KeyBinding { modifier: "prefix".into(), key: "x".into(), action: "kill-pane".into() },
                KeyBinding { modifier: "prefix".into(), key: "x".into(), action: "detach".into() },
            ],
        };
        let action = check_user_binding(&ev(KeyCode::Char('x'), KeyModifiers::NONE), true, &cfg);
        assert!(matches!(action, Some(InputAction::Detach)));
    }

    #[test]
    fn user_binding_overrides_default_prefix_key() {
        let cfg = KeyConfig {
            prefix_key: 'b',
            bindings: vec![KeyBinding { modifier: "prefix".into(), key: "c".into(), action: "split-window -h".into() }],
        };
        let mut prefix = false;
        let ctrl_b = ev(KeyCode::Char('b'), KeyModifiers::CONTROL);
        assert!(matches!(process_key(ctrl_b, &mut prefix, &cfg, false), InputAction::None));
        assert!(prefix);
        let action = process_key(ev(KeyCode::Char('c'), KeyModifiers::NONE), &mut prefix, &cfg, false);
        assert!(matches!(action, InputAction::Send(ClientMsg::Command { ref line }) if line == "split-window -h"));
    }

    #[test]
    fn live_repeat_obeys_deadline_and_binding_flags() {
        use std::time::{Duration, Instant};
        let mut live = LiveKeys { tables: vtx_core::bindings::defaults(), prefix: "C-b".into(), prefix2: "None".into(), repeat_time: 500, next_table: None, repeat_until: None };
        vtx_core::bindings::insert(&mut live.tables, "prefix", "r", "next-window".into(), true, false);
        let now = Instant::now();
        let mut active = true;
        let r = ev(KeyCode::Char('r'), KeyModifiers::NONE);
        let c = ev(KeyCode::Char('c'), KeyModifiers::NONE);
        assert!(matches!(live.process(r, &mut active, false, now), InputAction::Send(ClientMsg::Command { .. })));
        assert!(matches!(live.process(r, &mut active, false, now + Duration::from_millis(499)), InputAction::Send(ClientMsg::Command { .. })));
        assert!(matches!(live.process(r, &mut active, false, now + Duration::from_millis(999)), InputAction::Send(ClientMsg::Input { .. })));
        active = true;
        live.process(r, &mut active, false, now);
        assert!(matches!(live.process(c, &mut active, false, now), InputAction::Send(ClientMsg::Input { .. })));
    }

    #[test]
    fn default_prefix_keys() {
        let k = |c: char| handle_prefix_key(ev(KeyCode::Char(c), KeyModifiers::NONE), &cfg());
        assert!(matches!(k(':'), InputAction::Prompt { ref label, template: None, .. } if label == ":"));
        assert!(matches!(k(','), InputAction::Prompt { template: Some(_), .. }));
        assert!(matches!(k('s'), InputAction::ChooseTree { windows_expanded: false }));
        assert!(matches!(k('w'), InputAction::ChooseTree { windows_expanded: true }));
        assert!(matches!(k('='), InputAction::ChooseBuffer));
        assert!(matches!(k('['), InputAction::EnterCopyMode));
        assert!(matches!(k('d'), InputAction::Detach));
        assert!(matches!(k('3'), InputAction::Send(ClientMsg::Command { ref line }) if line == "select-window -t 3"));
        // Double-tapped prefix sends the literal control byte.
        let lit = handle_prefix_key(ev(KeyCode::Char('a'), KeyModifiers::CONTROL), &cfg());
        assert!(matches!(lit, InputAction::Send(ClientMsg::Input { ref data }) if data == &[1]));
    }

    #[test]
    fn command_action_routes_client_side_commands() {
        assert!(matches!(command_action("detach-client"), InputAction::Detach));
        assert!(matches!(command_action("choose-buffer"), InputAction::ChooseBuffer));
        assert!(matches!(command_action("new-window"), InputAction::Send(ClientMsg::Command { .. })));
    }

    /// H8: Ctrl+letter maps to its ASCII control code.
    #[test]
    fn ctrl_letter_maps_to_control_code() {
        let a = KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL);
        assert_eq!(key_event_to_bytes(&a, false), vec![1]);
        let m = KeyEvent::new(KeyCode::Char('m'), KeyModifiers::CONTROL);
        assert_eq!(key_event_to_bytes(&m, false), vec![13]);
    }

    /// H8: Ctrl+non-letter must not underflow `(c as u8) - b'a'`.
    #[test]
    fn ctrl_non_letter_does_not_underflow() {
        let rbracket = KeyEvent::new(KeyCode::Char(']'), KeyModifiers::CONTROL);
        assert_eq!(key_event_to_bytes(&rbracket, false), vec![0x1d]);
        let space = KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL);
        assert_eq!(key_event_to_bytes(&space, false), vec![0x00]);
    }

    #[test]
    fn cursor_keys_follow_decckm() {
        let none = KeyModifiers::NONE;
        assert_eq!(key_event_to_bytes(&ev(KeyCode::Up, none), false), b"\x1b[A");
        assert_eq!(key_event_to_bytes(&ev(KeyCode::Up, none), true), b"\x1bOA");
        assert_eq!(key_event_to_bytes(&ev(KeyCode::Left, none), true), b"\x1bOD");
        assert_eq!(key_event_to_bytes(&ev(KeyCode::Home, none), true), b"\x1bOH");
        assert_eq!(key_event_to_bytes(&ev(KeyCode::End, none), false), b"\x1b[F");
        // Not cursor keys: unchanged in application mode.
        assert_eq!(key_event_to_bytes(&ev(KeyCode::PageUp, none), true), b"\x1b[5~");
        let mut prefix = false;
        let action = process_key(ev(KeyCode::Down, none), &mut prefix, &cfg(), true);
        assert!(matches!(action, InputAction::Send(ClientMsg::Input { ref data }) if data == b"\x1bOB"));
    }

    #[test]
    fn paste_is_bracketed_on_request() {
        assert_eq!(paste_bytes("a\nb\r\nc", false), b"a\rb\rc");
        assert_eq!(paste_bytes("ls\n", true), b"\x1b[200~ls\r\x1b[201~");
        assert_eq!(paste_bytes("x\x1b[201~y", true), b"\x1b[200~xy\x1b[201~");
    }

    /// H11: the prefix flag must be cleared after the following key, even when
    /// that key is an Alt combo (which previously returned before the reset).
    #[test]
    fn prefix_is_cleared_after_following_alt_key() {
        let mut prefix = true;
        let alt_x = KeyEvent::new(KeyCode::Char('x'), KeyModifiers::ALT);
        let _ = process_key(alt_x, &mut prefix, &cfg(), false);
        assert!(!prefix, "prefix must be cleared after the key following the prefix");
    }
}
