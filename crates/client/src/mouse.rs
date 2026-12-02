//! Encoding mouse events for programs running inside panes.
//!
//! Programs opt in to mouse reporting with DECSET 9/1000/1002/1003 and pick
//! an encoding (legacy X10-style bytes, or SGR with 1006). The server reports
//! each pane's modes in `PaneRender::modes`; this module turns a crossterm
//! event at pane-local coordinates into the bytes that program expects.

use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use vtx_core::ipc::{InputModes, MouseMode};

fn button_code(b: MouseButton) -> u8 {
    match b {
        MouseButton::Left => 0,
        MouseButton::Middle => 1,
        MouseButton::Right => 2,
    }
}

/// Encode `ev` for a pane whose program set `modes`, with `col`/`row` already
/// translated to 0-based pane-local coordinates. Returns `None` when the
/// program didn't ask for this kind of event (or it can't be encoded).
pub fn encode(ev: &MouseEvent, col: u16, row: u16, modes: InputModes) -> Option<Vec<u8>> {
    let mode = modes.mouse;
    let (mut code, release) = match ev.kind {
        MouseEventKind::Down(b) => (button_code(b), false),
        MouseEventKind::Up(b) if mode >= MouseMode::Normal => (button_code(b), true),
        MouseEventKind::Drag(b) if mode >= MouseMode::ButtonMotion => (button_code(b) + 32, false),
        MouseEventKind::Moved if mode == MouseMode::AnyMotion => (3 + 32, false),
        MouseEventKind::ScrollUp if mode >= MouseMode::Normal => (64, false),
        MouseEventKind::ScrollDown if mode >= MouseMode::Normal => (65, false),
        MouseEventKind::ScrollLeft if mode >= MouseMode::Normal => (66, false),
        MouseEventKind::ScrollRight if mode >= MouseMode::Normal => (67, false),
        _ => return None,
    };
    if mode == MouseMode::Off {
        return None;
    }

    // X10 compatibility mode reports no modifiers.
    if mode != MouseMode::Press {
        if ev.modifiers.contains(KeyModifiers::SHIFT) {
            code += 4;
        }
        if ev.modifiers.contains(KeyModifiers::ALT) {
            code += 8;
        }
        if ev.modifiers.contains(KeyModifiers::CONTROL) {
            code += 16;
        }
    }

    let (x, y) = (col as u32 + 1, row as u32 + 1);
    if modes.mouse_sgr {
        let end = if release { 'm' } else { 'M' };
        return Some(format!("\x1b[<{code};{x};{y}{end}").into_bytes());
    }

    // Legacy encoding: release has no button identity, and each value is
    // offset by 32 into a single byte, so positions past 223 can't be sent.
    if release {
        code = (code & !0b11) | 3;
    }
    if x + 32 > 255 || y + 32 > 255 {
        return None;
    }
    Some(vec![0x1b, b'[', b'M', 32 + code, (32 + x) as u8, (32 + y) as u8])
}

/// Wheel input for full-screen programs that didn't enable mouse reporting
/// (less, man, git log): send arrow keys, as most terminals do.
pub fn alternate_scroll(up: bool, app_cursor: bool, lines: usize) -> Vec<u8> {
    let arrow: &[u8] = match (up, app_cursor) {
        (true, true) => b"\x1bOA",
        (true, false) => b"\x1b[A",
        (false, true) => b"\x1bOB",
        (false, false) => b"\x1b[B",
    };
    arrow.repeat(lines)
}

/// Topmost pane at screen position (`col`, `row`): floating panes (popups)
/// sit above tiled ones.
pub fn pane_at(panes: &[vtx_core::ipc::PaneRender], col: u16, row: u16) -> Option<&vtx_core::ipc::PaneRender> {
    let hit = |p: &&vtx_core::ipc::PaneRender| {
        col >= p.x && col < p.x + p.cols && row >= p.y && row < p.y + p.rows
    };
    panes
        .iter()
        .rev()
        .filter(|p| p.floating)
        .find(hit)
        .or_else(|| panes.iter().find(hit))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(kind: MouseEventKind, modifiers: KeyModifiers) -> MouseEvent {
        MouseEvent { kind, column: 0, row: 0, modifiers }
    }

    fn modes(mouse: MouseMode, sgr: bool) -> InputModes {
        InputModes { mouse, mouse_sgr: sgr, ..Default::default() }
    }

    #[test]
    fn off_reports_nothing() {
        let e = ev(MouseEventKind::Down(MouseButton::Left), KeyModifiers::NONE);
        assert_eq!(encode(&e, 0, 0, modes(MouseMode::Off, true)), None);
    }

    #[test]
    fn sgr_press_and_release() {
        let m = modes(MouseMode::Normal, true);
        let down = ev(MouseEventKind::Down(MouseButton::Left), KeyModifiers::NONE);
        let up = ev(MouseEventKind::Up(MouseButton::Left), KeyModifiers::NONE);
        assert_eq!(encode(&down, 4, 9, m).unwrap(), b"\x1b[<0;5;10M");
        assert_eq!(encode(&up, 4, 9, m).unwrap(), b"\x1b[<0;5;10m");
    }

    #[test]
    fn legacy_press_and_release() {
        let m = modes(MouseMode::Normal, false);
        let down = ev(MouseEventKind::Down(MouseButton::Right), KeyModifiers::NONE);
        let up = ev(MouseEventKind::Up(MouseButton::Right), KeyModifiers::NONE);
        assert_eq!(encode(&down, 0, 0, m).unwrap(), vec![0x1b, b'[', b'M', 32 + 2, 33, 33]);
        assert_eq!(encode(&up, 0, 0, m).unwrap(), vec![0x1b, b'[', b'M', 32 + 3, 33, 33]);
    }

    #[test]
    fn legacy_cannot_encode_far_positions() {
        let m = modes(MouseMode::Normal, false);
        let down = ev(MouseEventKind::Down(MouseButton::Left), KeyModifiers::NONE);
        assert!(encode(&down, 222, 0, m).is_some());
        assert!(encode(&down, 223, 0, m).is_none());
    }

    #[test]
    fn mode_gates_event_kinds() {
        let drag = ev(MouseEventKind::Drag(MouseButton::Left), KeyModifiers::NONE);
        let moved = ev(MouseEventKind::Moved, KeyModifiers::NONE);
        let up = ev(MouseEventKind::Up(MouseButton::Left), KeyModifiers::NONE);
        assert!(encode(&up, 0, 0, modes(MouseMode::Press, true)).is_none());
        assert!(encode(&drag, 0, 0, modes(MouseMode::Normal, true)).is_none());
        assert_eq!(encode(&drag, 0, 0, modes(MouseMode::ButtonMotion, true)).unwrap(), b"\x1b[<32;1;1M");
        assert!(encode(&moved, 0, 0, modes(MouseMode::ButtonMotion, true)).is_none());
        assert_eq!(encode(&moved, 0, 0, modes(MouseMode::AnyMotion, true)).unwrap(), b"\x1b[<35;1;1M");
    }

    #[test]
    fn wheel_and_modifiers() {
        let m = modes(MouseMode::Normal, true);
        let up = ev(MouseEventKind::ScrollUp, KeyModifiers::CONTROL);
        assert_eq!(encode(&up, 1, 1, m).unwrap(), b"\x1b[<80;2;2M");
        let press = ev(MouseEventKind::Down(MouseButton::Left), KeyModifiers::ALT);
        assert_eq!(encode(&press, 0, 0, modes(MouseMode::Press, true)).unwrap(), b"\x1b[<0;1;1M");
    }

    #[test]
    fn alternate_scroll_respects_cursor_mode() {
        assert_eq!(alternate_scroll(true, false, 2), b"\x1b[A\x1b[A");
        assert_eq!(alternate_scroll(false, true, 1), b"\x1bOB");
    }
}
