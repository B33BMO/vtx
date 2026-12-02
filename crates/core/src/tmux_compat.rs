//! Parser for tmux.conf files, converting tmux keybindings and settings
//! into vtx-compatible configuration.
//!
//! Supports a practical subset of tmux directives:
//! - `set -g <option> <value>` for prefix, default-shell, history-limit, base-index, mouse,
//!   status-left/right, window-status(-current)-format, and the options in
//!   `crate::options` (monitor-activity, monitor-bell, synchronize-panes, ...)
//! - `bind [-n] <key> <command> [args...]` for keybindings
//! - `unbind <key>` to remove a binding
//! - Comments (`#`) and blank lines are ignored
//! - Unsupported directives produce a warning on stderr but do not cause errors

use std::path::Path;

use crate::command;

/// Configuration imported from a tmux.conf file.
#[derive(Debug, Clone, Default)]
pub struct TmuxConfig {
    /// Prefix key in vtx notation, e.g. "ctrl-a".
    pub prefix: Option<String>,
    /// Default shell path.
    pub default_shell: Option<String>,
    /// Scrollback history limit in lines.
    pub scrollback: Option<usize>,
    /// Whether mouse support is enabled.
    pub mouse: Option<bool>,
    /// Base index for windows.
    pub base_index: Option<usize>,
    /// Base index for panes.
    pub pane_base_index: Option<usize>,
    /// tmux formats for the status bar (`status-left`, `status-right`,
    /// `window-status-format`, `window-status-current-format`).
    pub status_left: Option<String>,
    pub status_right: Option<String>,
    pub window_format: Option<String>,
    pub window_current_format: Option<String>,
    /// Global values for options in `crate::options`.
    pub options: crate::options::Options,
    /// Keybindings as (modifier, key, action) tuples, compatible with
    /// the Lua config system's `vtx.bind(modifier, key, action)` format.
    /// Actions are tmux command lines.
    pub bindings: Vec<(String, String, String)>,
    /// Lines that couldn't be imported, for the user to review.
    pub warnings: Vec<String>,
}

/// Parse a tmux.conf file at the given path and return a `TmuxConfig`.
///
/// If the file cannot be read, the returned config carries a warning.
pub fn parse_tmux_conf(path: &str) -> TmuxConfig {
    match std::fs::read_to_string(Path::new(path)) {
        Ok(s) => parse_tmux_conf_str(&s),
        Err(e) => TmuxConfig {
            warnings: vec![format!("could not read {path}: {e}")],
            ..Default::default()
        },
    }
}

/// Parse tmux.conf content from a string. Useful for testing.
pub fn parse_tmux_conf_str(source: &str) -> TmuxConfig {
    let mut config = TmuxConfig::default();

    // Join `\`-continued lines, remembering where each logical line started.
    let mut lines: Vec<(usize, String)> = Vec::new();
    let mut pending: Option<(usize, String)> = None;
    for (no, raw) in source.lines().enumerate() {
        let (start, mut text) = pending.take().unwrap_or((no, String::new()));
        match raw.strip_suffix('\\') {
            Some(head) if !raw.ends_with("\\\\") => {
                text.push_str(head);
                text.push(' ');
                pending = Some((start, text));
            }
            _ => {
                text.push_str(raw);
                lines.push((start, text));
            }
        }
    }
    lines.extend(pending);

    for (line_no, line) in lines {
        let ln = line_no + 1;
        let commands = match command::tokenize(&line) {
            Ok(c) => c,
            Err(e) => {
                config.warnings.push(format!("line {ln}: {e}"));
                continue;
            }
        };
        let Some((first, rest)) = commands.split_first() else { continue };
        let args = &first[1..];
        match first[0].as_str() {
            "set" | "set-option" | "setw" | "set-window-option" => parse_set(args, &mut config, ln),
            // `bind` swallows the rest of the line, including `\;`-separated
            // follow-on commands, as the bound command list.
            "bind" | "bind-key" => parse_bind(args, rest, &mut config, ln),
            "unbind" | "unbind-key" => parse_unbind(args, &mut config, ln),
            other => config.warnings.push(format!("line {ln}: ignoring unsupported directive '{other}'")),
        }
    }

    config
}

impl TmuxConfig {
    /// Merge the imported settings into a vtx config. Imported bindings are
    /// appended, and the client lets later bindings win, so they override
    /// the defaults (and a later `vtx.bind` overrides them).
    pub fn apply_to(&self, cfg: &mut crate::lua_config::LuaConfig) {
        if let Some(p) = &self.prefix {
            cfg.prefix = p.clone();
        }
        if let Some(s) = &self.default_shell {
            cfg.shell = s.clone();
        }
        if let Some(n) = self.scrollback {
            cfg.scrollback = n;
        }
        if let Some(n) = self.base_index {
            cfg.base_index = n;
        }
        if let Some(n) = self.pane_base_index {
            cfg.pane_base_index = n;
        }
        // A tmux format becomes one segment in the bar's own colours; its
        // `#[fg=...]` styles are applied when the bar is drawn.
        let segment = |text: &str| crate::lua_config::SegmentDef {
            text: text.to_string(),
            fg: cfg.status_fg,
            bg: cfg.status_bar.bg,
            bold: false,
        };
        if let Some(f) = &self.status_left {
            cfg.status_bar.left = if f.is_empty() { vec![] } else { vec![segment(f)] };
        }
        if let Some(f) = &self.status_right {
            cfg.status_bar.right = if f.is_empty() { vec![] } else { vec![segment(f)] };
        }
        if let Some(f) = &self.window_format {
            cfg.status_bar.window_format = Some(f.clone());
        }
        if let Some(f) = &self.window_current_format {
            cfg.status_bar.window_current_format = Some(f.clone());
        }
        for (name, value) in self.options.iter() {
            cfg.options.set(name, value.clone());
        }
        for (modifier, key, action) in &self.bindings {
            // Later bindings for the same key replace earlier ones.
            cfg.bindings.retain(|b| !(b.modifier == *modifier && b.key == *key));
            cfg.bindings.push(crate::lua_config::KeyBinding {
                modifier: modifier.clone(),
                key: key.clone(),
                action: action.clone(),
            });
        }
    }
}

// ---------------------------------------------------------------------------
// Internal helpers
// ---------------------------------------------------------------------------

/// Handle `set [-g] <option> <value>`.
fn parse_set(args: &[String], config: &mut TmuxConfig, ln: usize) {
    // Skip flags like -g, -s, -w, -u, etc. (-a appends to a string option).
    let mut i = 0;
    let mut append = false;
    while i < args.len() && args[i].starts_with('-') {
        append |= args[i].contains('a');
        i += 1;
    }

    // A flag option with no value toggles, as in tmux.
    if i + 1 == args.len()
        && let Some(def) = crate::options::find(&args[i])
        && def.kind == crate::options::Kind::Flag
    {
        if let Err(e) = config.options.set_str(def.name, None) {
            config.warnings.push(format!("line {ln}: {e}"));
        }
        return;
    }

    if i + 1 >= args.len() {
        // Not enough arguments; silently skip (could be `set -u option`).
        return;
    }

    let option = &args[i];
    let value = &args[i + 1];

    match option.as_str() {
        "prefix" => config.prefix = Some(tmux_key_to_vtx_key(value)),
        "default-shell" => config.default_shell = Some(value.clone()),
        "history-limit" => {
            if let Ok(n) = value.parse::<usize>() {
                config.scrollback = Some(n.min(1_000_000));
            }
        }
        "base-index" => {
            if let Ok(n) = value.parse::<usize>() {
                config.base_index = Some(n);
            }
        }
        "pane-base-index" => {
            if let Ok(n) = value.parse::<usize>() {
                config.pane_base_index = Some(n);
            }
        }
        "mouse" => match value.as_str() {
            "on" | "yes" | "true" | "1" => config.mouse = Some(true),
            "off" | "no" | "false" | "0" => config.mouse = Some(false),
            _ => {}
        },
        "status-left" | "status-right" | "window-status-format" | "window-status-current-format" => {
            let slot = match option.as_str() {
                "status-left" => &mut config.status_left,
                "status-right" => &mut config.status_right,
                "window-status-format" => &mut config.window_format,
                _ => &mut config.window_current_format,
            };
            match slot {
                Some(cur) if append => cur.push_str(value),
                _ => *slot = Some(value.clone()),
            }
        }
        // tmux's visual-bell also takes `both`; vtx shows the message either way.
        "visual-bell" if value == "both" => config.options.set(option, crate::options::OptionValue::Flag(true)),
        name if crate::options::find(name).is_some() => {
            if let Err(e) = config.options.set_str(name, Some(value)) {
                config.warnings.push(format!("line {ln}: {e}"));
            }
        }
        _ => config.warnings.push(format!("line {ln}: ignoring unsupported option '{option}'")),
    }
}

/// Handle `bind [-n] [-r] [-T table] <key> <command> [args...] [; more...]`.
fn parse_bind(args: &[String], more: &[Vec<String>], config: &mut TmuxConfig, ln: usize) {
    let mut no_prefix = false;
    let mut i = 0;

    // Parse flags. A bare "-" is a key, not a flag.
    while i < args.len() && args[i].starts_with('-') && args[i].len() > 1 {
        match args[i].as_str() {
            "-n" => no_prefix = true,
            "-T" => {
                i += 1;
                match args.get(i).map(String::as_str) {
                    Some("root") => no_prefix = true,
                    Some("prefix") => {}
                    // copy-mode tables etc. have no vtx equivalent yet.
                    Some(table) => {
                        config.warnings.push(format!("line {ln}: ignoring binding in key table '{table}'"));
                        return;
                    }
                    None => return,
                }
            }
            "-N" => i += 1, // note text
            _ => {}         // -r (repeat) and friends
        }
        i += 1;
    }

    let Some(tmux_key) = args.get(i) else { return };
    let command_parts = &args[i + 1..];
    if command_parts.is_empty() {
        return;
    }

    let (modifier, key) = parse_tmux_key_spec(tmux_key, no_prefix);
    let quote_all = |argv: &[String]| argv.iter().map(|a| command::quote(a)).collect::<Vec<_>>().join(" ");
    let mut action = quote_all(command_parts);
    for cmd in more {
        action.push_str(" ; ");
        action.push_str(&quote_all(cmd));
    }
    if let Err(e) = command::parse(&action) {
        // Keep the binding: pressing it shows the error, which beats a key
        // that silently does nothing.
        config.warnings.push(format!("line {ln}: binding for {tmux_key}: {e}"));
    }
    config.bindings.push((modifier, key, action));
}

/// Handle `unbind [-n] <key>`.
fn parse_unbind(args: &[String], config: &mut TmuxConfig, _ln: usize) {
    let mut no_prefix = false;
    let mut i = 0;

    while i < args.len() && args[i].starts_with('-') {
        if args[i] == "-n" {
            no_prefix = true;
        }
        i += 1;
    }

    if i >= args.len() {
        return;
    }

    let tmux_key = &args[i];
    let (modifier, key) = parse_tmux_key_spec(tmux_key, no_prefix);

    // Remove any existing binding that matches this modifier+key.
    config
        .bindings
        .retain(|(m, k, _)| !(m == &modifier && k == &key));
}

/// Convert a tmux key specification and the no-prefix flag into
/// a (modifier, key) pair in vtx format.
///
/// Examples:
///   `C-a`, prefix mode  -> ("prefix", "a")   [but C-a is usually set as prefix itself]
///   `|`, prefix mode    -> ("prefix", "|")
///   `M-h`, no-prefix    -> ("alt", "h")
///   `M-Left`, no-prefix -> ("alt", "Left")
///   `M-S-H`, no-prefix  -> ("alt-shift", "h")
///   `C-h`, prefix mode  -> ("prefix", "ctrl-h")
fn parse_tmux_key_spec(key_str: &str, no_prefix: bool) -> (String, String) {
    let base_modifier = if no_prefix {
        "none".to_string()
    } else {
        "prefix".to_string()
    };

    // Parse modifier prefixes: C- (ctrl), M- (alt/meta), S- (shift).
    let mut remaining = key_str;
    let mut has_ctrl = false;
    let mut has_alt = false;
    let mut has_shift = false;

    loop {
        if remaining.starts_with("C-") && remaining.len() > 2 {
            has_ctrl = true;
            remaining = &remaining[2..];
        } else if remaining.starts_with("M-") && remaining.len() > 2 {
            has_alt = true;
            remaining = &remaining[2..];
        } else if remaining.starts_with("S-") && remaining.len() > 2 {
            has_shift = true;
            remaining = &remaining[2..];
        } else {
            break;
        }
    }

    // Build the modifier string.
    let modifier = if has_alt && has_shift && !no_prefix {
        "prefix-alt-shift".to_string()
    } else if has_alt && has_shift {
        "alt-shift".to_string()
    } else if has_alt && has_ctrl {
        if no_prefix {
            "ctrl-alt".to_string()
        } else {
            "prefix-ctrl-alt".to_string()
        }
    } else if has_alt {
        "alt".to_string()
    } else if has_ctrl && no_prefix {
        "ctrl".to_string()
    } else if has_ctrl && !no_prefix {
        // ctrl + prefix: the key itself includes ctrl
        "prefix".to_string()
    } else if has_shift && no_prefix {
        "shift".to_string()
    } else if has_shift {
        "prefix-shift".to_string()
    } else {
        base_modifier
    };

    // Normalise the key name.
    let key = normalise_key_name(remaining);

    // For ctrl bindings under prefix, embed ctrl in the key name.
    let key = if has_ctrl && !no_prefix && !has_alt {
        format!("ctrl-{key}")
    } else {
        key
    };

    (modifier, key)
}

/// Normalise a tmux key name to vtx conventions (lowercase single chars,
/// named keys keep their casing).
fn normalise_key_name(name: &str) -> String {
    match name {
        // Named keys stay as-is.
        "Left" | "Right" | "Up" | "Down" | "Home" | "End" | "PageUp" | "PageDown"
        | "BSpace" | "Delete" | "Insert" | "Escape" | "Enter" | "Tab" | "Space" => {
            name.to_string()
        }
        // Function keys.
        s if s.starts_with('F') && s[1..].parse::<u32>().is_ok() => s.to_string(),
        // Single characters keep their case: `bind R` and `bind r` differ.
        s if s.chars().count() == 1 => s.to_string(),
        // Anything else: pass through.
        s => s.to_string(),
    }
}

/// Convert a tmux key-name like "C-a" into vtx notation like "ctrl-a".
/// Used for the prefix key setting.
fn tmux_key_to_vtx_key(tmux_key: &str) -> String {
    let mut remaining = tmux_key;
    let mut parts = Vec::new();

    loop {
        if remaining.starts_with("C-") && remaining.len() > 2 {
            parts.push("ctrl");
            remaining = &remaining[2..];
        } else if remaining.starts_with("M-") && remaining.len() > 2 {
            parts.push("alt");
            remaining = &remaining[2..];
        } else if remaining.starts_with("S-") && remaining.len() > 2 {
            parts.push("shift");
            remaining = &remaining[2..];
        } else {
            break;
        }
    }

    parts.push(remaining);
    parts.join("-").to_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn b(m: &str, k: &str, a: &str) -> (String, String, String) {
        (m.into(), k.into(), a.into())
    }

    #[test]
    fn settings() {
        let cfg = parse_tmux_conf_str(
            "set -g prefix C-a  # comment\n\
             set -g default-shell \"/bin/my shell\"\n\
             set -g history-limit 100000\n\
             set -g mouse on\n\
             set -g base-index 1",
        );
        assert_eq!(cfg.prefix, Some("ctrl-a".into()));
        assert_eq!(cfg.default_shell, Some("/bin/my shell".into()));
        assert_eq!(cfg.scrollback, Some(100_000));
        assert_eq!(cfg.mouse, Some(true));
        assert_eq!(cfg.base_index, Some(1));
        assert!(cfg.warnings.is_empty(), "{:?}", cfg.warnings);
    }

    #[test]
    fn binds_keep_tmux_command_lines() {
        let cfg = parse_tmux_conf_str(
            "bind | split-window -h -c '#{pane_current_path}'\n\
             bind -n M-h select-pane -L\n\
             bind -n M-Left select-pane -L\n\
             bind -r H resize-pane -L 5\n\
             bind C-c new-window\n\
             bind -T root M-n next-window",
        );
        assert_eq!(cfg.bindings, vec![
            b("prefix", "|", "split-window -h -c '#{pane_current_path}'"),
            b("alt", "h", "select-pane -L"),
            b("alt", "Left", "select-pane -L"),
            b("prefix", "H", "resize-pane -L 5"),
            b("prefix", "ctrl-c", "new-window"),
            b("alt", "n", "next-window"),
        ]);
        for (_, _, action) in &cfg.bindings {
            command::parse(action).unwrap();
        }
    }

    #[test]
    fn bind_with_chained_commands_and_continuations() {
        let cfg = parse_tmux_conf_str(
            "bind r source-file ~/.tmux.conf \\; display 'Reloaded!'\n\
             bind s \\\n  split-window -v",
        );
        assert_eq!(cfg.bindings, vec![
            b("prefix", "r", "source-file ~/.tmux.conf ; display Reloaded!"),
            b("prefix", "s", "split-window -v"),
        ]);
    }

    #[test]
    fn copy_mode_tables_are_skipped_not_bound_to_prefix() {
        let cfg = parse_tmux_conf_str("bind -T copy-mode-vi v send -X begin-selection");
        assert!(cfg.bindings.is_empty());
        assert_eq!(cfg.warnings.len(), 1);
    }

    #[test]
    fn unknown_commands_are_bound_but_warned() {
        let cfg = parse_tmux_conf_str("bind y frobnicate");
        assert_eq!(cfg.bindings.len(), 1);
        assert!(cfg.warnings[0].contains("unknown command: frobnicate"));
    }

    #[test]
    fn unbind_removes() {
        let cfg = parse_tmux_conf_str("bind x kill-pane\nunbind x\nunbind C-b");
        assert!(cfg.bindings.is_empty());
    }

    #[test]
    fn unsupported_directives_warn() {
        let cfg = parse_tmux_conf_str(
            "set -g status-style bg=green\n\
             run-shell ~/something.sh",
        );
        assert!(cfg.prefix.is_none());
        assert_eq!(cfg.warnings.len(), 2);
    }

    #[test]
    fn status_formats_and_alert_options() {
        let cfg = parse_tmux_conf_str(
            "set -g status-left '#[fg=green]#S '\n\
             set -ga status-left '#I'\n\
             set -g status-right '#{?client_prefix,PFX,} %H:%M'\n\
             setw -g window-status-format '#I:#W#F'\n\
             setw -g window-status-current-format '[#I:#W#F]'\n\
             setw -g monitor-activity on\n\
             setw -g monitor-bell off\n\
             setw -g monitor-silence 30\n\
             setw -g synchronize-panes\n\
             set -g visual-bell both",
        );
        assert!(cfg.warnings.is_empty(), "{:?}", cfg.warnings);
        assert_eq!(cfg.status_left.as_deref(), Some("#[fg=green]#S #I"));
        let mut lua = crate::lua_config::LuaConfig::default();
        cfg.apply_to(&mut lua);
        assert_eq!(lua.status_bar.left.len(), 1);
        assert_eq!(lua.status_bar.right[0].text, "#{?client_prefix,PFX,} %H:%M");
        assert_eq!(lua.status_bar.window_format.as_deref(), Some("#I:#W#F"));
        assert_eq!(lua.status_bar.window_current_format.as_deref(), Some("[#I:#W#F]"));
        let o = [&lua.options];
        assert!(crate::options::flag(&o, "monitor-activity"));
        assert!(!crate::options::flag(&o, "monitor-bell"));
        assert_eq!(crate::options::number(&o, "monitor-silence"), 30);
        assert!(crate::options::flag(&o, "synchronize-panes"));
        assert!(crate::options::flag(&o, "visual-bell"));
    }

    #[test]
    fn apply_overrides_defaults() {
        let mut lua = crate::lua_config::LuaConfig::default();
        let cfg = parse_tmux_conf_str("set -g prefix C-b\nbind | split-window -h");
        cfg.apply_to(&mut lua);
        assert_eq!(lua.prefix, "ctrl-b");
        let pipe: Vec<_> = lua.bindings.iter().filter(|b| b.modifier == "prefix" && b.key == "|").collect();
        assert_eq!(pipe.len(), 1);
        assert_eq!(pipe[0].action, "split-window -h");
    }
}
