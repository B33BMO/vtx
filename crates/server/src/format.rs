//! tmux formats, shared by commands (`display-message`, `run-shell`, ...)
//! and the status bar.
//!
//! Supported: `#S #W #I #P #D #T #H #h #F ##`, `#{variable}`, option names
//! as variables (`#{synchronize-panes}`), conditionals `#{?cond,then,else}`
//! (cond may itself be a format), comparisons `#{==:a,b}` `#{!=:a,b}`
//! `#{<:a,b}` `#{>:a,b}` `#{<=:a,b}` `#{>=:a,b}`, logic `#{||:a,b}`
//! `#{&&:a,b}`, truncation `#{=N:var}` / `#{=-N:var}`, and `#,` for a
//! literal comma inside a conditional.

use vtx_core::PaneId;
use vtx_core::options::{self, Options, Scope};

use crate::session::Session;

/// What a format is expanded against.
#[derive(Clone, Copy)]
pub struct FormatCtx<'a> {
    pub session: &'a Session,
    pub win: usize,
    pub pane: PaneId,
    pub base_index: usize,
    pub pane_base_index: usize,
    pub global: &'a Options,
    /// The client's prefix key is pressed (`client_prefix`).
    pub client_prefix: bool,
}

impl<'a> FormatCtx<'a> {
    /// The same context pointed at window `win` (and its focused pane).
    pub fn for_window(&self, win: usize) -> FormatCtx<'a> {
        let pane = self.session.windows.get(win).map(|w| w.focused_pane).unwrap_or(self.pane);
        FormatCtx { win, pane, ..*self }
    }
}

fn bool_str(b: bool) -> String {
    if b { "1".into() } else { "0".into() }
}

fn hostname() -> Option<String> {
    std::fs::read_to_string("/proc/sys/kernel/hostname").ok().map(|h| h.trim().to_string())
}

/// tmux's window flags: `#` activity, `!` bell, `~` silence, `*` current,
/// `-` last, `Z` zoomed. Alerts never show on the current window.
pub fn window_flags(s: &Session, wi: usize) -> String {
    let Some(w) = s.windows.get(wi) else { return String::new() };
    let current = wi == s.active_window;
    let mut f = String::new();
    if !current {
        if w.alerts.activity {
            f.push('#');
        }
        if w.alerts.bell {
            f.push('!');
        }
        if w.alerts.silence {
            f.push('~');
        }
    }
    if current {
        f.push('*');
    } else if s.last_window == Some(wi) {
        f.push('-');
    }
    if w.zoomed_pane.is_some() {
        f.push('Z');
    }
    f
}

/// The value of format variable `name`, or None if it doesn't exist here.
pub fn var(ctx: &FormatCtx, name: &str) -> Option<String> {
    let s = ctx.session;
    let w = s.windows.get(ctx.win)?;
    let p = w.panes.get(&ctx.pane);
    let not_current = ctx.win != s.active_window;
    Some(match name {
        "session_name" => s.name.clone(),
        "session_id" => format!("${}", s.id.0),
        "session_windows" => s.windows.len().to_string(),
        "session_alerts" => {
            let flagged: Vec<String> = s
                .windows
                .iter()
                .enumerate()
                .filter(|(i, w)| *i != s.active_window && w.alerts.any())
                .map(|(i, _)| format!("{}{}", s.window_number(i, ctx.base_index), window_flags(s, i).trim_end_matches(['-', 'Z'])))
                .collect();
            flagged.join(",")
        }
        "window_index" => s.window_number(ctx.win, ctx.base_index).to_string(),
        "window_name" => w.name.clone(),
        "window_panes" => w.layout.pane_ids().len().to_string(),
        "window_active" => bool_str(ctx.win == s.active_window),
        "window_flags" => window_flags(s, ctx.win),
        "window_activity_flag" => bool_str(not_current && w.alerts.activity),
        "window_bell_flag" => bool_str(not_current && w.alerts.bell),
        "window_silence_flag" => bool_str(not_current && w.alerts.silence),
        "window_last_flag" => bool_str(s.last_window == Some(ctx.win) && not_current),
        "window_zoomed_flag" => bool_str(w.zoomed_pane.is_some()),
        "pane_id" => format!("%{}", ctx.pane.0),
        "pane_index" => (w.layout.pane_ids().iter().position(|id| *id == ctx.pane)? + ctx.pane_base_index).to_string(),
        "pane_active" => bool_str(w.focused_pane == ctx.pane),
        "pane_synchronized" => bool_str(w.flag(ctx.global, "synchronize-panes")),
        "pane_width" => p?.parser.grid.cols.to_string(),
        "pane_height" => p?.parser.grid.rows.to_string(),
        "pane_title" => p?.parser.grid.title.clone(),
        "pane_pid" => p?.child_pid?.to_string(),
        "pane_current_path" => p?.read_cwd()?,
        "pane_current_command" => p?.current_command()?,
        "pane_in_mode" => bool_str(false),
        "pane_dead" => bool_str(p.is_some_and(|p| p.dead)),
        "client_prefix" => bool_str(ctx.client_prefix),
        "host" => hostname()?,
        "host_short" => hostname()?.split('.').next()?.to_string(),
        // Option names work as variables, as in tmux.
        _ => {
            let def = options::find(name)?;
            let levels: [&Options; 2] = match def.scope {
                Scope::Window => [&w.options, ctx.global],
                Scope::Session => [&s.options, ctx.global],
                Scope::Server => [ctx.global, ctx.global],
            };
            options::lookup(&levels, name)?.to_string()
        }
    })
}

/// Expand a format against `ctx`. Unknown variables expand to nothing.
pub fn expand(ctx: &FormatCtx, fmt: &str) -> String {
    expand_with(fmt, &|name| var(ctx, name))
}

fn truthy(v: &str) -> bool {
    !v.is_empty() && v != "0"
}

/// Expand a format, looking variables up with `lookup`.
pub fn expand_with(fmt: &str, lookup: &dyn Fn(&str) -> Option<String>) -> String {
    let short = |v: &str| lookup(v).unwrap_or_default();
    let mut out = String::new();
    let mut chars = fmt.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '#' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('#') => out.push('#'),
            Some(',') => out.push(','),
            Some('S') => out.push_str(&short("session_name")),
            Some('W') => out.push_str(&short("window_name")),
            Some('I') => out.push_str(&short("window_index")),
            Some('F') => out.push_str(&short("window_flags")),
            Some('P') => out.push_str(&short("pane_index")),
            Some('D') => out.push_str(&short("pane_id")),
            Some('T') => out.push_str(&short("pane_title")),
            Some('H') => out.push_str(&short("host")),
            Some('h') => out.push_str(&short("host_short")),
            Some('{') => {
                // Take the body up to the matching '}'.
                let mut depth = 1;
                let mut body = String::new();
                for ch in chars.by_ref() {
                    match ch {
                        '{' => depth += 1,
                        '}' => {
                            depth -= 1;
                            if depth == 0 {
                                break;
                            }
                        }
                        _ => {}
                    }
                    body.push(ch);
                }
                out.push_str(&expand_body(&body, lookup));
            }
            Some(other) => {
                out.push('#');
                out.push(other);
            }
            None => out.push('#'),
        }
    }
    out
}

/// Expand the inside of one `#{...}`.
fn expand_body(body: &str, lookup: &dyn Fn(&str) -> Option<String>) -> String {
    // A condition or operand: a nested format, or a variable name.
    let value = |s: &str| if s.contains('#') { expand_with(s, lookup) } else { lookup(s).unwrap_or_default() };

    if let Some(cond) = body.strip_prefix('?') {
        let parts = split_top_level(cond);
        let test = value(parts.first().map(String::as_str).unwrap_or(""));
        let branch = if truthy(&test) { parts.get(1) } else { parts.get(2) };
        return expand_with(branch.map(String::as_str).unwrap_or(""), lookup);
    }

    // Comparison and logic operators: `op:a,b`. Operands are formats.
    for op in ["==", "!=", "<=", ">=", "<", ">", "||", "&&"] {
        if let Some(rest) = body.strip_prefix(op).and_then(|r| r.strip_prefix(':')) {
            let parts = split_top_level(rest);
            let a = expand_with(parts.first().map(String::as_str).unwrap_or(""), lookup);
            let b = expand_with(parts.get(1).map(String::as_str).unwrap_or(""), lookup);
            let cmp = || match (a.parse::<f64>(), b.parse::<f64>()) {
                (Ok(x), Ok(y)) => x.partial_cmp(&y),
                _ => Some(a.cmp(&b)),
            };
            use std::cmp::Ordering::*;
            let r = match op {
                "==" => a == b,
                "!=" => a != b,
                "<" => cmp() == Some(Less),
                ">" => cmp() == Some(Greater),
                "<=" => matches!(cmp(), Some(Less | Equal)),
                ">=" => matches!(cmp(), Some(Greater | Equal)),
                "||" => truthy(&value(&a)) || truthy(&value(&b)),
                _ => truthy(&value(&a)) && truthy(&value(&b)),
            };
            return bool_str(r);
        }
    }

    // Truncation: `=N:var` keeps the first N chars, `=-N:var` the last N.
    if let Some(rest) = body.strip_prefix('=')
        && let Some((n, inner)) = rest.split_once(':')
        && let Ok(n) = n.parse::<i64>()
    {
        let v = value(inner);
        let len = v.chars().count();
        let keep = n.unsigned_abs() as usize;
        return if n >= 0 {
            v.chars().take(keep).collect()
        } else {
            v.chars().skip(len.saturating_sub(keep)).collect()
        };
    }

    lookup(body).unwrap_or_default()
}

/// Split on commas not nested inside `#{...}` or a `#[...]` style (and not
/// escaped as `#,`).
fn split_top_level(s: &str) -> Vec<String> {
    let mut parts = vec![String::new()];
    let mut depth = 0;
    let mut in_style = false;
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '#' if chars.peek() == Some(&',') => {
                let last = parts.last_mut().unwrap();
                last.push('#');
                last.push(chars.next().unwrap());
                continue;
            }
            '#' if chars.peek() == Some(&'[') => in_style = true,
            ']' => in_style = false,
            '{' => depth += 1,
            '}' => depth -= 1,
            ',' if depth == 0 && !in_style => {
                parts.push(String::new());
                continue;
            }
            _ => {}
        }
        parts.last_mut().unwrap().push(c);
    }
    parts
}

/// Run `fmt` through strftime(3) for the local time, as tmux does for the
/// status bar (`%H:%M`). Text without `%` is returned unchanged.
pub fn strftime(fmt: &str) -> String {
    if !fmt.contains('%') {
        return fmt.to_string();
    }
    let Ok(c) = std::ffi::CString::new(fmt) else { return fmt.to_string() };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as libc::time_t;
    let mut buf = vec![0u8; fmt.len() * 4 + 64];
    // SAFETY: `tm` is fully written by localtime_r before use, `c` is a
    // valid NUL-terminated string, and strftime writes at most `buf.len()`
    // bytes into `buf`.
    let n = unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&now, &mut tm);
        libc::strftime(buf.as_mut_ptr() as *mut libc::c_char, buf.len(), c.as_ptr(), &tm)
    };
    if n == 0 {
        // Too long, or an empty result: keep the text rather than lose it.
        return fmt.to_string();
    }
    String::from_utf8_lossy(&buf[..n]).into_owned()
}

/// A run of status text with its style.
#[derive(Debug, Clone, PartialEq)]
pub struct StyledRun {
    pub text: String,
    pub fg: (u8, u8, u8),
    pub bg: (u8, u8, u8),
    pub bold: bool,
}

/// Split text containing tmux style directives (`#[fg=red,bg=colour235,bold]`)
/// into styled runs. `default` (or `none` for attributes) goes back to the
/// base style. Unknown attributes are ignored.
pub fn style_runs(text: &str, fg: (u8, u8, u8), bg: (u8, u8, u8), bold: bool) -> Vec<StyledRun> {
    let base = (fg, bg, bold);
    let mut cur = base;
    let mut runs: Vec<StyledRun> = Vec::new();
    let mut buf = String::new();
    let mut rest = text;
    let flush = |buf: &mut String, cur: ((u8, u8, u8), (u8, u8, u8), bool), runs: &mut Vec<StyledRun>| {
        if !buf.is_empty() {
            runs.push(StyledRun { text: std::mem::take(buf), fg: cur.0, bg: cur.1, bold: cur.2 });
        }
    };
    while let Some(i) = rest.find("#[") {
        let Some(end) = rest[i..].find(']') else { break };
        buf.push_str(&rest[..i]);
        flush(&mut buf, cur, &mut runs);
        for item in rest[i + 2..i + end].split([',', ' ']).filter(|s| !s.is_empty()) {
            match item.split_once('=') {
                Some(("fg", c)) => cur.0 = if c == "default" { base.0 } else { parse_colour(c).unwrap_or(cur.0) },
                Some(("bg", c)) => cur.1 = if c == "default" { base.1 } else { parse_colour(c).unwrap_or(cur.1) },
                Some(_) => {}
                None => match item {
                    "bold" | "bright" => cur.2 = true,
                    "nobold" | "nobright" => cur.2 = false,
                    "reverse" | "reverse-video" => (cur.0, cur.1) = (cur.1, cur.0),
                    "default" | "none" => cur = base,
                    _ => {}
                },
            }
        }
        rest = &rest[i + end + 1..];
    }
    buf.push_str(rest);
    flush(&mut buf, cur, &mut runs);
    runs
}

/// A tmux colour: `#rrggbb`, `colourN`/`colorN` (0-255), or a name.
pub fn parse_colour(c: &str) -> Option<(u8, u8, u8)> {
    if let Some(hex) = c.strip_prefix('#') {
        return vtx_core::lua_config::Color::from_hex(&format!("#{hex}")).map(|c| c.as_tuple());
    }
    if let Some(n) = c.strip_prefix("colour").or_else(|| c.strip_prefix("color")) {
        return n.parse::<u8>().ok().map(xterm_256);
    }
    const NAMES: [&str; 8] = ["black", "red", "green", "yellow", "blue", "magenta", "cyan", "white"];
    if let Some(name) = c.strip_prefix("bright") {
        return NAMES.iter().position(|n| *n == name).map(|i| xterm_256(i as u8 + 8));
    }
    NAMES.iter().position(|n| *n == c).map(|i| xterm_256(i as u8))
}

/// RGB for an xterm 256-colour palette index.
fn xterm_256(n: u8) -> (u8, u8, u8) {
    const BASIC: [(u8, u8, u8); 16] = [
        (0x00, 0x00, 0x00), (0xcd, 0x00, 0x00), (0x00, 0xcd, 0x00), (0xcd, 0xcd, 0x00),
        (0x00, 0x00, 0xee), (0xcd, 0x00, 0xcd), (0x00, 0xcd, 0xcd), (0xe5, 0xe5, 0xe5),
        (0x7f, 0x7f, 0x7f), (0xff, 0x00, 0x00), (0x00, 0xff, 0x00), (0xff, 0xff, 0x00),
        (0x5c, 0x5c, 0xff), (0xff, 0x00, 0xff), (0x00, 0xff, 0xff), (0xff, 0xff, 0xff),
    ];
    match n {
        0..=15 => BASIC[n as usize],
        16..=231 => {
            let i = n - 16;
            let level = |v: u8| if v == 0 { 0 } else { 55 + v * 40 };
            (level(i / 36), level((i / 6) % 6), level(i % 6))
        }
        _ => {
            let g = 8 + (n - 232) * 10;
            (g, g, g)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vars(name: &str) -> Option<String> {
        Some(
            match name {
                "session_name" => "main",
                "window_index" => "2",
                "window_name" => "vim",
                "window_flags" => "#!",
                "window_bell_flag" => "1",
                "window_activity_flag" => "0",
                "client_prefix" => "0",
                "pane_title" => "a long pane title",
                "empty" => "",
                _ => return None,
            }
            .to_string(),
        )
    }

    fn x(fmt: &str) -> String {
        expand_with(fmt, &vars)
    }

    #[test]
    fn short_aliases_and_variables() {
        assert_eq!(x("#S:#I:#W#F ##"), "main:2:vim#! #");
        assert_eq!(x("#{session_name}/#{nope}/"), "main//");
        assert_eq!(x("50% #X"), "50% #X");
    }

    #[test]
    fn conditionals() {
        assert_eq!(x("#{?window_bell_flag,BELL,quiet}"), "BELL");
        assert_eq!(x("#{?window_activity_flag,ACT,quiet}"), "quiet");
        assert_eq!(x("#{?client_prefix,PFX,}"), "");
        assert_eq!(x("#{?empty,yes,no}"), "no");
        // Branches are formats, conditions may be formats, `#,` is a comma.
        assert_eq!(x("#{?window_bell_flag,#[fg=red]#I#,#W,}"), "#[fg=red]2,vim");
        assert_eq!(x("#{?window_bell_flag,#[fg=red,bold]!,}"), "#[fg=red,bold]!");
        assert_eq!(x("#{?#{==:#S,main},home,away}"), "home");
        assert_eq!(x("#{?#{==:#S,other},home,away}"), "away");
        // Nested conditionals.
        assert_eq!(x("#{?window_bell_flag,#{?client_prefix,a,b},c}"), "b");
    }

    #[test]
    fn comparisons_and_truncation() {
        assert_eq!(x("#{==:#{session_name},main}"), "1");
        assert_eq!(x("#{!=:#{session_name},main}"), "0");
        assert_eq!(x("#{<:#{window_index},10}"), "1", "numbers compare numerically");
        assert_eq!(x("#{>=:#{window_index},2}"), "1");
        assert_eq!(x("#{||:window_activity_flag,window_bell_flag}"), "1");
        assert_eq!(x("#{&&:window_activity_flag,window_bell_flag}"), "0");
        assert_eq!(x("#{=6:pane_title}"), "a long");
        assert_eq!(x("#{=-5:pane_title}"), "title");
    }

    #[test]
    fn styles_split_into_runs() {
        let fg = (1, 1, 1);
        let bg = (2, 2, 2);
        let runs = style_runs("a#[fg=red,bold]b#[default]c#[bg=#102030]d", fg, bg, false);
        let t: Vec<_> = runs.iter().map(|r| (r.text.as_str(), r.fg, r.bg, r.bold)).collect();
        assert_eq!(t, vec![
            ("a", fg, bg, false),
            ("b", (0xcd, 0, 0), bg, true),
            ("c", fg, bg, false),
            ("d", fg, (0x10, 0x20, 0x30), false),
        ]);
        assert_eq!(parse_colour("colour235"), Some((0x26, 0x26, 0x26)));
        assert_eq!(parse_colour("brightblue"), Some((0x5c, 0x5c, 0xff)));
        assert_eq!(style_runs("plain", fg, bg, true).len(), 1);
    }

    #[test]
    fn strftime_leaves_plain_text_alone() {
        assert_eq!(strftime("no percent"), "no percent");
        let t = strftime("%H:%M");
        assert_eq!(t.len(), 5);
        assert_eq!(&t[2..3], ":");
    }
}
