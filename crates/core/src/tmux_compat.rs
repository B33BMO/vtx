//! Import the supported tmux directives using the live command grammar.
use crate::{bindings, command::{self, Command}, lua_config::LuaConfig, options};

#[derive(Default)]
pub struct TmuxConfig {
    directives: Vec<(usize, Command)>,
    pub warnings: Vec<String>,
}

pub fn parse_tmux_conf_str(source: &str) -> TmuxConfig {
    let mut config = TmuxConfig::default();
    let mut pending = String::new();
    let mut start = 1;
    for (i, line) in source.lines().enumerate() {
        if pending.is_empty() { start = i + 1; }
        if let Some(head) = line.strip_suffix('\\').filter(|_| !line.ends_with("\\\\")) {
            pending.push_str(head);
            pending.push(' ');
            continue;
        }
        pending.push_str(line);
        config.parse_line(start, &std::mem::take(&mut pending));
    }
    if !pending.is_empty() { config.parse_line(start, &pending); }
    config
}

impl TmuxConfig {
    fn parse_line(&mut self, line_no: usize, line: &str) {
        match command::parse(line) {
            Ok(commands) => for cmd in commands {
                match cmd {
                    Command::SetOption(_) | Command::BindKey { .. } | Command::UnbindKey { .. } => self.directives.push((line_no, cmd)),
                    _ => self.warnings.push(format!("line {line_no}: ignoring unsupported directive")),
                }
            },
            Err(e) => self.warnings.push(format!("line {line_no}: {e}")),
        }
    }

    pub fn apply_to(&self, cfg: &mut LuaConfig) -> Vec<String> {
        let mut warnings = self.warnings.clone();
        for (line_no, cmd) in &self.directives {
            match cmd {
                Command::BindKey { table, key, line, repeat } => bindings::insert(&mut cfg.tables, table, key, line.clone(), *repeat, false),
                Command::UnbindKey { table, key } => bindings::remove(&mut cfg.tables, table, key.as_deref()),
                Command::SetOption(change) => {
                    if let Err(e) = options::update(&mut cfg.options, None, change) {
                        if !change.quiet { warnings.push(format!("line {line_no}: {e}")); }
                    } else if change.name == "mode-keys" && change.value.as_deref() == Some("emacs") && !change.quiet {
                        warnings.push(format!("line {line_no}: Emacs copy-mode movement is not implemented; using vi defaults in the copy-mode table"));
                    }
                }
                _ => unreachable!(),
            }
        }
        warnings
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn applies_live_grammar_and_default_unbinds() {
        let tmux = parse_tmux_conf_str("set -g prefix C-b\nset -g status-left '#S'\nset -ag status-left ' #F'\nunbind c\nbind -nrT menu M-S-h display-message \\\n 'hi there' \\; display-message bye\nbind -T copy-mode-vi y send-keys -X cancel");
        let mut cfg = LuaConfig::default();
        assert!(tmux.apply_to(&mut cfg).is_empty());
        assert_eq!(cfg.options.get("prefix").unwrap().to_string(), "C-b");
        assert_eq!(cfg.options.get("status-left").unwrap().to_string(), "#S #F");
        assert!(!cfg.tables["prefix"].contains_key("c"));
        let b = &cfg.tables["menu"]["M-H"];
        assert!(b.repeat);
        assert_eq!(command::parse(&b.line).unwrap().len(), 2);
        assert_eq!(cfg.tables["copy-mode-vi"]["y"].line, "send-keys -X cancel");
    }

    #[test]
    fn unsupported_or_invalid_lines_do_not_stop_import() {
        let tmux = parse_tmux_conf_str("run-shell foo\nset -g unknown off\nset -g status off");
        let mut cfg = LuaConfig::default();
        assert_eq!(tmux.apply_to(&mut cfg).len(), 2);
        assert!(!options::flag(&[&cfg.options], "status"));
    }
}
