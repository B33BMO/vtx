//! Typed tmux-style options.
//!
//! Every option vtx knows is listed in [`OPTIONS`] with its scope, type and
//! default. Values live in [`Options`] maps at three levels, looked up in
//! order: a window's (or session's) own map, then the global map from the
//! config file (`set -g` in tmux.conf), then the table default.

use std::collections::BTreeMap;

/// Where an option is set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    Session,
    Window,
    Server,
}

/// What kind of value an option holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// on/off; setting it with no value toggles it.
    Flag,
    Number,
    String,
}

pub struct OptionDef {
    pub name: &'static str,
    pub scope: Scope,
    pub kind: Kind,
    pub default: &'static str,
}

/// Every option vtx understands.
pub const OPTIONS: &[OptionDef] = &[
    OptionDef { name: "prefix", scope: Scope::Session, kind: Kind::String, default: "C-a" },
    OptionDef { name: "prefix2", scope: Scope::Session, kind: Kind::String, default: "None" },
    OptionDef { name: "repeat-time", scope: Scope::Session, kind: Kind::Number, default: "500" },
    OptionDef { name: "base-index", scope: Scope::Session, kind: Kind::Number, default: "0" },
    OptionDef { name: "pane-base-index", scope: Scope::Window, kind: Kind::Number, default: "0" },
    OptionDef { name: "status", scope: Scope::Session, kind: Kind::Flag, default: "on" },
    OptionDef { name: "status-position", scope: Scope::Session, kind: Kind::String, default: "bottom" },
    OptionDef { name: "status-interval", scope: Scope::Session, kind: Kind::Number, default: "15" },
    OptionDef { name: "history-limit", scope: Scope::Session, kind: Kind::Number, default: "50000" },
    OptionDef { name: "escape-time", scope: Scope::Server, kind: Kind::Number, default: "10" },
    OptionDef { name: "mouse", scope: Scope::Session, kind: Kind::Flag, default: "on" },
    OptionDef { name: "default-shell", scope: Scope::Session, kind: Kind::String, default: "/bin/sh" },
    OptionDef { name: "default-command", scope: Scope::Session, kind: Kind::String, default: "" },
    OptionDef { name: "renumber-windows", scope: Scope::Session, kind: Kind::Flag, default: "on" },
    OptionDef { name: "automatic-rename", scope: Scope::Window, kind: Kind::Flag, default: "on" },
    OptionDef { name: "allow-rename", scope: Scope::Window, kind: Kind::Flag, default: "off" },
    OptionDef { name: "set-titles", scope: Scope::Session, kind: Kind::Flag, default: "off" },
    OptionDef { name: "mode-keys", scope: Scope::Window, kind: Kind::String, default: "vi" },
    OptionDef { name: "status-left", scope: Scope::Session, kind: Kind::String, default: "" },
    OptionDef { name: "status-right", scope: Scope::Session, kind: Kind::String, default: "" },
    OptionDef { name: "window-status-format", scope: Scope::Window, kind: Kind::String, default: "" },
    OptionDef { name: "window-status-current-format", scope: Scope::Window, kind: Kind::String, default: "" },
    OptionDef { name: "status-style", scope: Scope::Session, kind: Kind::String, default: "" },
    OptionDef { name: "window-status-style", scope: Scope::Window, kind: Kind::String, default: "" },
    OptionDef { name: "window-status-current-style", scope: Scope::Window, kind: Kind::String, default: "" },
    OptionDef { name: "window-status-activity-style", scope: Scope::Window, kind: Kind::String, default: "" },
    OptionDef { name: "window-status-bell-style", scope: Scope::Window, kind: Kind::String, default: "" },
    OptionDef { name: "monitor-activity", scope: Scope::Window, kind: Kind::Flag, default: "off" },
    OptionDef { name: "monitor-bell", scope: Scope::Window, kind: Kind::Flag, default: "on" },
    OptionDef { name: "monitor-silence", scope: Scope::Window, kind: Kind::Number, default: "0" },
    OptionDef { name: "synchronize-panes", scope: Scope::Window, kind: Kind::Flag, default: "off" },
    OptionDef { name: "visual-bell", scope: Scope::Session, kind: Kind::Flag, default: "off" },
];

pub fn find(name: &str) -> Option<&'static OptionDef> {
    OPTIONS.iter().find(|o| o.name == name)
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum OptionValue {
    Flag(bool),
    Number(i64),
    String(String),
}

impl std::fmt::Display for OptionValue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            OptionValue::Flag(b) => f.write_str(if *b { "on" } else { "off" }),
            OptionValue::Number(n) => write!(f, "{n}"),
            OptionValue::String(s) => f.write_str(s),
        }
    }
}

fn parse_flag(s: &str) -> Option<bool> {
    match s {
        "on" | "yes" | "true" | "1" => Some(true),
        "off" | "no" | "false" | "0" => Some(false),
        _ => None,
    }
}

impl OptionDef {
    /// Parse `value` for this option. A flag given no value toggles
    /// `current`, as tmux does.
    pub fn parse(&self, value: Option<&str>, current: &OptionValue) -> Result<OptionValue, String> {
        match (self.kind, value) {
            (Kind::Flag, None) => Ok(OptionValue::Flag(!matches!(current, OptionValue::Flag(true)))),
            (_, None) => Err(format!("{}: missing value", self.name)),
            (Kind::Flag, Some("both")) if self.name == "visual-bell" => Ok(OptionValue::Flag(true)),
            (Kind::Flag, Some(v)) => parse_flag(v)
                .map(OptionValue::Flag)
                .ok_or_else(|| format!("{}: bad value: {v} (use on or off)", self.name)),
            (Kind::Number, Some(v)) => v
                .parse::<i64>()
                .ok()
                .filter(|n| *n >= 0 && (self.name != "history-limit" || *n <= 1_000_000))
                .map(OptionValue::Number)
                .ok_or_else(|| format!("{}: bad number: {v}", self.name)),
            (Kind::String, Some(v)) => {
                match self.name {
                    "prefix" | "prefix2" => Ok(OptionValue::String(crate::bindings::normalize(v))),
                    "mode-keys" if !matches!(v, "vi" | "emacs") => Err("mode-keys: use vi or emacs".into()),
                    "status-position" if !matches!(v, "top" | "bottom") => Err("status-position: use top or bottom".into()),
                    _ => Ok(OptionValue::String(v.to_string())),
                }
            }
        }
    }

    pub fn default_value(&self) -> OptionValue {
        self.parse(Some(self.default), &OptionValue::Flag(false))
            .expect("option table defaults parse")
    }
}

/// One level of option values (a window's, a session's, or the globals).
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Options(BTreeMap<String, OptionValue>);

impl Options {
    pub fn get(&self, name: &str) -> Option<&OptionValue> {
        self.0.get(name)
    }

    pub fn set(&mut self, name: &str, value: OptionValue) {
        self.0.insert(name.to_string(), value);
    }

    pub fn unset(&mut self, name: &str) {
        self.0.remove(name);
    }

    pub fn iter(&self) -> impl Iterator<Item = (&String, &OptionValue)> {
        self.0.iter()
    }

    /// Parse and set a known option by name (for config import).
    pub fn set_str(&mut self, name: &str, value: Option<&str>) -> Result<(), String> {
        let def = find(name).ok_or_else(|| format!("unknown option: {name}"))?;
        let current = self.get(name).cloned().unwrap_or_else(|| def.default_value());
        let v = def.parse(value, &current)?;
        self.set(name, v);
        Ok(())
    }
}

/// Resolve `name` through `levels` (most specific first), falling back to
/// the table default. None for an unknown option.
pub fn lookup(levels: &[&Options], name: &str) -> Option<OptionValue> {
    levels
        .iter()
        .find_map(|o| o.get(name).cloned())
        .or_else(|| find(name).map(|d| d.default_value()))
}

/// Apply a set/unset to one level, using its inherited value when needed.
pub fn update(local: &mut Options, parent: Option<&Options>, change: &crate::command::SetOption) -> Result<(), String> {
    let def = find(&change.name).ok_or_else(|| format!("unknown option: {}", change.name))?;
    if change.only_unset && local.get(def.name).is_some() { return Ok(()); }
    if change.unset { local.unset(def.name); return Ok(()); }
    let current = local.get(def.name).or_else(|| parent.and_then(|p| p.get(def.name))).cloned().unwrap_or_else(|| def.default_value());
    let mut value = def.parse(change.value.as_deref(), &current)?;
    if change.append {
        let (OptionValue::String(mut prefix), OptionValue::String(suffix)) = (current, value) else {
            return Err(format!("{}: append requires a string option", def.name));
        };
        prefix.push_str(&suffix);
        value = def.parse(Some(&prefix), &def.default_value())?;
    }
    local.set(def.name, value);
    Ok(())
}

/// A flag option through `levels`; unknown or non-flag options are off.
pub fn flag(levels: &[&Options], name: &str) -> bool {
    matches!(lookup(levels, name), Some(OptionValue::Flag(true)))
}

/// A number option through `levels`; unknown or non-number options are 0.
pub fn number(levels: &[&Options], name: &str) -> i64 {
    match lookup(levels, name) {
        Some(OptionValue::Number(n)) => n,
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_and_levels() {
        let mut global = Options::default();
        let mut win = Options::default();
        assert!(flag(&[&win, &global], "monitor-bell"));
        assert!(!flag(&[&win, &global], "monitor-activity"));
        global.set_str("monitor-activity", Some("on")).unwrap();
        assert!(flag(&[&win, &global], "monitor-activity"));
        win.set_str("monitor-activity", Some("off")).unwrap();
        assert!(!flag(&[&win, &global], "monitor-activity"));
        win.set_str("monitor-silence", Some("15")).unwrap();
        assert_eq!(number(&[&win, &global], "monitor-silence"), 15);
    }

    #[test]
    fn flags_toggle_and_values_are_checked() {
        let mut o = Options::default();
        o.set_str("synchronize-panes", None).unwrap();
        assert!(flag(&[&o], "synchronize-panes"));
        o.set_str("synchronize-panes", None).unwrap();
        assert!(!flag(&[&o], "synchronize-panes"));
        assert!(o.set_str("synchronize-panes", Some("maybe")).is_err());
        assert!(o.set_str("monitor-silence", Some("-3")).is_err());
        assert!(o.set_str("monitor-silence", None).is_err());
        assert!(o.set_str("no-such-option", Some("on")).is_err());
    }
}
