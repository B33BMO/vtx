//! Translating winit input into the crossterm events the shared client code
//! (`keys`, `state`, `mouse`) works with, so the GPU window gets the same
//! key bindings, prompt, chooser, copy mode and mouse passthrough as the
//! terminal client.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use winit::event::{ElementState, MouseButton as WinitButton, MouseScrollDelta};
use winit::keyboard::{Key, ModifiersState, NamedKey};

/// A translated key press.
#[derive(Debug, PartialEq, Eq)]
pub enum KeyInput {
    Key(KeyEvent),
    /// Text that isn't a single key (IME commit, compose sequences).
    Text(String),
}

pub fn modifiers(m: ModifiersState) -> KeyModifiers {
    let mut out = KeyModifiers::NONE;
    if m.shift_key() {
        out |= KeyModifiers::SHIFT;
    }
    if m.control_key() {
        out |= KeyModifiers::CONTROL;
    }
    if m.alt_key() {
        out |= KeyModifiers::ALT;
    }
    out
}

/// Translate a winit logical key with the current modifiers.
pub fn translate_key(key: &Key, mods: ModifiersState) -> Option<KeyInput> {
    let m = modifiers(mods);
    let code = match key {
        Key::Character(s) => {
            let mut chars = s.chars();
            let (Some(c), None) = (chars.next(), chars.next()) else {
                return (!s.is_empty()).then(|| KeyInput::Text(s.to_string()));
            };
            // Some platforms hand over the control character itself for
            // Ctrl+letter; turn it back into the letter.
            let c = match c as u32 {
                0x01..=0x1a if m.contains(KeyModifiers::CONTROL) => (b'a' + c as u8 - 1) as char,
                _ => c,
            };
            KeyCode::Char(c)
        }
        Key::Named(named) => match named {
            NamedKey::Space => KeyCode::Char(' '),
            NamedKey::Enter => KeyCode::Enter,
            NamedKey::Backspace => KeyCode::Backspace,
            NamedKey::Tab if m.contains(KeyModifiers::SHIFT) => KeyCode::BackTab,
            NamedKey::Tab => KeyCode::Tab,
            NamedKey::Escape => KeyCode::Esc,
            NamedKey::ArrowUp => KeyCode::Up,
            NamedKey::ArrowDown => KeyCode::Down,
            NamedKey::ArrowLeft => KeyCode::Left,
            NamedKey::ArrowRight => KeyCode::Right,
            NamedKey::Home => KeyCode::Home,
            NamedKey::End => KeyCode::End,
            NamedKey::PageUp => KeyCode::PageUp,
            NamedKey::PageDown => KeyCode::PageDown,
            NamedKey::Insert => KeyCode::Insert,
            NamedKey::Delete => KeyCode::Delete,
            NamedKey::F1 => KeyCode::F(1),
            NamedKey::F2 => KeyCode::F(2),
            NamedKey::F3 => KeyCode::F(3),
            NamedKey::F4 => KeyCode::F(4),
            NamedKey::F5 => KeyCode::F(5),
            NamedKey::F6 => KeyCode::F(6),
            NamedKey::F7 => KeyCode::F(7),
            NamedKey::F8 => KeyCode::F(8),
            NamedKey::F9 => KeyCode::F(9),
            NamedKey::F10 => KeyCode::F(10),
            NamedKey::F11 => KeyCode::F(11),
            NamedKey::F12 => KeyCode::F(12),
            _ => return None,
        },
        _ => return None,
    };
    Some(KeyInput::Key(KeyEvent::new(code, m)))
}

/// Ctrl+Shift+V or Shift+Insert: paste the system clipboard.
pub fn is_paste_shortcut(key: &Key, mods: ModifiersState) -> bool {
    match key {
        Key::Character(s) => mods.control_key() && mods.shift_key() && s.eq_ignore_ascii_case("v"),
        Key::Named(NamedKey::Insert) => mods.shift_key() && !mods.control_key(),
        Key::Named(NamedKey::Paste) => true,
        _ => false,
    }
}

fn button(b: WinitButton) -> Option<MouseButton> {
    match b {
        WinitButton::Left => Some(MouseButton::Left),
        WinitButton::Right => Some(MouseButton::Right),
        WinitButton::Middle => Some(MouseButton::Middle),
        _ => None,
    }
}

/// Turns winit's pixel-based pointer events into cell-based crossterm mouse
/// events: tracks the cell under the pointer and the held button (for drag
/// vs. move), and accumulates smooth-scroll deltas into whole lines.
#[derive(Debug, Default)]
pub struct MouseTracker {
    pub col: u16,
    pub row: u16,
    held: Option<MouseButton>,
    wheel: f64,
}

impl MouseTracker {
    fn event(&self, kind: MouseEventKind, mods: ModifiersState) -> MouseEvent {
        MouseEvent { kind, column: self.col, row: self.row, modifiers: modifiers(mods) }
    }

    /// The pointer moved to pixel (`x`, `y`) with cells of `cell_w` x
    /// `cell_h` pixels. Only reports when it enters a different cell.
    pub fn moved(&mut self, x: f64, y: f64, cell_w: u32, cell_h: u32, mods: ModifiersState) -> Option<MouseEvent> {
        let col = (x.max(0.0) / cell_w as f64) as u16;
        let row = (y.max(0.0) / cell_h as f64) as u16;
        if (col, row) == (self.col, self.row) {
            return None;
        }
        self.col = col;
        self.row = row;
        let kind = match self.held {
            Some(b) => MouseEventKind::Drag(b),
            None => MouseEventKind::Moved,
        };
        Some(self.event(kind, mods))
    }

    pub fn button(&mut self, state: ElementState, b: WinitButton, mods: ModifiersState) -> Option<MouseEvent> {
        let b = button(b)?;
        let kind = match state {
            ElementState::Pressed => {
                self.held = Some(b);
                MouseEventKind::Down(b)
            }
            ElementState::Released => {
                if self.held == Some(b) {
                    self.held = None;
                }
                MouseEventKind::Up(b)
            }
        };
        Some(self.event(kind, mods))
    }

    /// Wheel motion as one event per line scrolled.
    pub fn wheel(&mut self, delta: MouseScrollDelta, cell_h: u32, mods: ModifiersState) -> Vec<MouseEvent> {
        self.wheel += match delta {
            MouseScrollDelta::LineDelta(_, y) => y as f64,
            MouseScrollDelta::PixelDelta(p) => p.y / cell_h as f64,
        };
        let lines = self.wheel.trunc();
        self.wheel -= lines;
        let kind = if lines > 0.0 { MouseEventKind::ScrollUp } else { MouseEventKind::ScrollDown };
        (0..lines.abs() as usize).map(|_| self.event(kind, mods)).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use winit::dpi::PhysicalPosition;

    fn ch(s: &str) -> Key {
        Key::Character(s.into())
    }

    fn key(code: KeyCode, m: KeyModifiers) -> Option<KeyInput> {
        Some(KeyInput::Key(KeyEvent::new(code, m)))
    }

    #[test]
    fn characters_and_modifiers() {
        let none = ModifiersState::empty();
        assert_eq!(translate_key(&ch("a"), none), key(KeyCode::Char('a'), KeyModifiers::NONE));
        assert_eq!(translate_key(&ch("A"), ModifiersState::SHIFT), key(KeyCode::Char('A'), KeyModifiers::SHIFT));
        assert_eq!(translate_key(&ch("a"), ModifiersState::CONTROL), key(KeyCode::Char('a'), KeyModifiers::CONTROL));
        // Ctrl+A delivered as the control character.
        assert_eq!(translate_key(&ch("\u{1}"), ModifiersState::CONTROL), key(KeyCode::Char('a'), KeyModifiers::CONTROL));
        let alt_shift = ModifiersState::ALT | ModifiersState::SHIFT;
        assert_eq!(translate_key(&ch("H"), alt_shift), key(KeyCode::Char('H'), KeyModifiers::ALT | KeyModifiers::SHIFT));
        assert_eq!(translate_key(&ch("é̃"), none), Some(KeyInput::Text("é̃".into())));
    }

    #[test]
    fn named_keys() {
        let none = ModifiersState::empty();
        assert_eq!(translate_key(&Key::Named(NamedKey::Space), none), key(KeyCode::Char(' '), KeyModifiers::NONE));
        assert_eq!(translate_key(&Key::Named(NamedKey::Tab), ModifiersState::SHIFT), key(KeyCode::BackTab, KeyModifiers::SHIFT));
        assert_eq!(translate_key(&Key::Named(NamedKey::PageUp), ModifiersState::SHIFT), key(KeyCode::PageUp, KeyModifiers::SHIFT));
        assert_eq!(translate_key(&Key::Named(NamedKey::F5), none), key(KeyCode::F(5), KeyModifiers::NONE));
        assert_eq!(translate_key(&Key::Named(NamedKey::Shift), none), None);
    }

    #[test]
    fn paste_shortcuts() {
        let cs = ModifiersState::CONTROL | ModifiersState::SHIFT;
        assert!(is_paste_shortcut(&ch("V"), cs));
        assert!(!is_paste_shortcut(&ch("v"), ModifiersState::CONTROL));
        assert!(is_paste_shortcut(&Key::Named(NamedKey::Insert), ModifiersState::SHIFT));
    }

    #[test]
    fn mouse_tracks_cells_and_drags() {
        let none = ModifiersState::empty();
        let mut t = MouseTracker::default();
        let m = t.moved(17.0, 33.0, 8, 16, none).unwrap();
        assert_eq!((m.kind, m.column, m.row), (MouseEventKind::Moved, 2, 2));
        // Same cell: nothing.
        assert!(t.moved(20.0, 40.0, 8, 16, none).is_none());
        let d = t.button(ElementState::Pressed, WinitButton::Left, none).unwrap();
        assert_eq!(d.kind, MouseEventKind::Down(MouseButton::Left));
        assert_eq!(t.moved(30.0, 40.0, 8, 16, none).unwrap().kind, MouseEventKind::Drag(MouseButton::Left));
        assert_eq!(t.button(ElementState::Released, WinitButton::Left, none).unwrap().kind, MouseEventKind::Up(MouseButton::Left));
        assert_eq!(t.moved(50.0, 40.0, 8, 16, none).unwrap().kind, MouseEventKind::Moved);
        assert!(t.button(ElementState::Pressed, WinitButton::Back, none).is_none());
    }

    #[test]
    fn wheel_accumulates_into_lines() {
        let none = ModifiersState::empty();
        let mut t = MouseTracker::default();
        assert_eq!(t.wheel(MouseScrollDelta::LineDelta(0.0, 2.0), 16, none).len(), 2);
        let down = t.wheel(MouseScrollDelta::LineDelta(0.0, -1.0), 16, none);
        assert_eq!(down[0].kind, MouseEventKind::ScrollDown);
        // Half a line of pixels twice makes one line.
        assert!(t.wheel(MouseScrollDelta::PixelDelta(PhysicalPosition::new(0.0, 8.0)), 16, none).is_empty());
        assert_eq!(t.wheel(MouseScrollDelta::PixelDelta(PhysicalPosition::new(0.0, 8.0)), 16, none).len(), 1);
    }
}
