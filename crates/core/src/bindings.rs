//! Server-owned key tables and canonical tmux key names.
use std::collections::BTreeMap;
use serde::{Deserialize, Serialize};
use crate::lua_config::KeyBinding;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Binding {
    pub line: String,
    pub repeat: bool,
    pub legacy: bool,
}

pub type Tables = BTreeMap<String, BTreeMap<String, Binding>>;

pub fn normalize(key: &str) -> String {
    normalize_with("", key)
}

fn normalize_with(mods: &str, mut key: &str) -> String {
    let mut ctrl = mods.split('-').any(|s| s == "ctrl");
    let mut alt = mods.split('-').any(|s| matches!(s, "alt" | "meta"));
    let mut shift = mods.split('-').any(|s| s == "shift");
    while let Some((m, rest)) = key.split_once('-') {
        if rest.is_empty() { break; }
        match m {
            "C" | "ctrl" => ctrl = true,
            "M" | "alt" | "meta" => alt = true,
            "S" | "shift" => shift = true,
            _ => break,
        }
        key = rest;
    }
    let base = if key.chars().count() == 1 && key != " " {
        let base = if ctrl { key.to_lowercase() } else if shift { key.to_uppercase() } else { key.into() };
        shift = false;
        base
    } else {
        let lower = key.to_ascii_lowercase();
        match lower.as_str() {
            " " | "space" => "Space",
            "ppage" | "pgup" | "pageup" => "PPage",
            "npage" | "pgdn" | "pagedown" => "NPage",
            "bspace" | "backspace" => "BSpace",
            "esc" | "escape" => "Escape",
            "ic" | "insert" => "Insert",
            "dc" | "delete" => "Delete",
            "btab" | "backtab" => "BTab",
            "up" => "Up", "down" => "Down", "left" => "Left", "right" => "Right",
            "home" => "Home", "end" => "End", "tab" => "Tab", "enter" => "Enter",
            "wheeluppane" => "WheelUpPane", "wheeldownpane" => "WheelDownPane",
            _ if lower.starts_with('f') && lower[1..].parse::<u8>().is_ok() => return format!("{}{}{}{}", if ctrl { "C-" } else { "" }, if alt { "M-" } else { "" }, if shift { "S-" } else { "" }, lower.to_ascii_uppercase()),
            _ => key,
        }.into()
    };
    format!("{}{}{}{}", if ctrl { "C-" } else { "" }, if alt { "M-" } else { "" }, if shift { "S-" } else { "" }, base)
}

pub fn insert(tables: &mut Tables, table: &str, key: &str, line: String, repeat: bool, legacy: bool) {
    tables.entry(table.into()).or_default().insert(normalize(key), Binding { line, repeat, legacy });
}

pub fn insert_lua(tables: &mut Tables, binding: &KeyBinding) {
    let table = if binding.modifier.split('-').any(|s| s == "prefix") { "prefix" } else { "root" };
    insert(tables, table, &normalize_with(&binding.modifier, &binding.key), binding.action.clone(), false, true);
}

pub fn remove(tables: &mut Tables, table: &str, key: Option<&str>) {
    if let Some(entries) = tables.get_mut(table) {
        match key { Some(k) => { entries.remove(&normalize(k)); }, None => entries.clear() }
    }
}

pub fn defaults() -> Tables {
    let mut tables = Tables::new();
    let prefix = [
        ("|", "split-window -h"), ("-", "split-window -v"), ("x", "kill-pane"), ("z", "resize-pane -Z"),
        ("[", "copy-mode"), ("/", "find"), ("c", "new-window"), ("n", "next-window"), ("p", "previous-window"),
        ("d", "detach-client"), ("D", "detach-client"), ("r", "source-file"), ("R", "source-file"),
        ("S", "show-settings"), ("C-s", "set-window-option synchronize-panes"),
        ("s", "choose-tree -s"), ("w", "choose-tree -w"), ("!", "break-pane"), ("P", "display-popup"),
        ("]", "paste-buffer -p"), ("=", "choose-buffer"), ("#", "list-buffers"),
        ("h", "select-pane -L"), ("j", "select-pane -D"), ("k", "select-pane -U"), ("l", "select-pane -R"),
        ("Left", "select-pane -L"), ("Down", "select-pane -D"), ("Up", "select-pane -U"), ("Right", "select-pane -R"),
        ("Space", "next-layout"), (":", "command-prompt"), ("\"", "split-window -v"), ("%", "split-window -h"),
        (",", "command-prompt -p rename-window 'rename-window -- %%'"),
        ("$", "command-prompt -p rename-session 'rename-session -- %%'"),
        ("&", "kill-window"), (";", "select-pane -l"), ("o", "select-pane -t :.+"),
        ("{", "swap-pane -U"), ("}", "swap-pane -D"), ("L", "last-window"),
    ];
    for (key, line) in prefix { insert(&mut tables, "prefix", key, line.into(), false, false); }
    for n in 0..=9 { insert(&mut tables, "prefix", &n.to_string(), format!("select-window -t {n}"), false, false); }
    for (key, line) in [("M-x", "kill-pane"), ("M-a", "split-window -h"), ("S-PPage", "scroll-up"), ("S-NPage", "scroll-down"),
                        ("M-Left", "focus-left"), ("M-Down", "focus-down"), ("M-Up", "focus-up"), ("M-Right", "focus-right")] {
        insert(&mut tables, "root", key, line.into(), false, true);
    }
    for n in 1..=9 { insert(&mut tables, "root", &format!("M-{n}"), format!("select-window-index {}", n - 1), false, true); }
    // Mouse in copy mode (both tables): press clears, dragging selects,
    // releasing copies and leaves, as in tmux.
    for table in ["copy-mode-vi", "copy-mode"] {
        for (key, action) in [
            ("MouseDown1Pane", "clear-selection"), ("MouseDrag1Pane", "begin-selection"),
            ("MouseDragEnd1Pane", "copy-selection-and-cancel"),
        ] {
            insert(&mut tables, table, key, format!("send-keys -X {action}"), false, false);
        }
    }
    // emacs-style copy mode (`mode-keys emacs`).
    for (keys, action) in [
        ("C-b Left", "cursor-left"), ("C-f Right", "cursor-right"), ("C-p Up", "cursor-up"), ("C-n Down", "cursor-down"),
        ("C-a Home", "start-of-line"), ("C-e End", "end-of-line"), ("M-m", "back-to-indentation"),
        ("M-f", "next-word-end"), ("M-b", "previous-word"), ("C-v NPage", "page-down"), ("M-v PPage", "page-up"),
        ("M-<", "history-top"), ("M->", "history-bottom"), ("M-r", "middle-line"), ("C-Up", "scroll-up"),
        ("C-Down", "scroll-down"), ("WheelUpPane", "scroll-up 3"), ("WheelDownPane", "scroll-down 3"),
        ("C-Space", "begin-selection"), ("C-g", "clear-selection"), ("R", "rectangle-toggle"),
        ("M-w C-w", "copy-selection-and-cancel"), ("n", "search-again"), ("N", "search-reverse"),
        ("C-s", "search-forward"), ("C-r", "search-backward"), ("q Escape C-c", "cancel"),
    ] {
        for key in keys.split_whitespace() {
            insert(&mut tables, "copy-mode", key, format!("send-keys -X {action}"), false, false);
        }
    }
    for (keys, action) in [
        ("h Left", "cursor-left"), ("j Down", "cursor-down"), ("k Up", "cursor-up"), ("l Right", "cursor-right"),
        ("w", "next-word"), ("e", "next-word-end"), ("b", "previous-word"), ("0 Home", "start-of-line"),
        ("^", "back-to-indentation"), ("$ End", "end-of-line"), ("g", "history-top"), ("G", "history-bottom"),
        ("H", "top-line"), ("M", "middle-line"), ("L", "bottom-line"), ("C-u", "halfpage-up"), ("C-d", "halfpage-down"),
        ("C-b PPage", "page-up"), ("C-f NPage", "page-down"), ("C-y", "scroll-up"), ("C-e", "scroll-down"),
        ("WheelUpPane", "scroll-up 3"), ("WheelDownPane", "scroll-down 3"), ("v", "toggle-selection"),
        ("Space", "begin-selection"), ("V", "select-line"), ("C-v", "rectangle-toggle"), ("o", "other-end"),
        ("y Enter", "copy-selection-and-cancel"), ("Y", "copy-line"), ("n", "search-again"),
        ("N", "search-reverse"), ("Escape", "clear-or-cancel"), ("q C-c", "cancel"),
        ("/", "search-forward"), ("?", "search-backward"),
    ] {
        for key in keys.split_whitespace() {
            insert(&mut tables, "copy-mode-vi", key, format!("send-keys -X {action}"), false, false);
        }
    }
    tables
}
