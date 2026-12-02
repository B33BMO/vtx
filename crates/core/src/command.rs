//! tmux-compatible command language.
//!
//! One parser shared by every way of issuing a command: the `prefix + :`
//! prompt, key bindings, `vtx <command>` from a shell, and tmux.conf import.
//! Command names, aliases, and flags follow tmux so existing muscle memory
//! and scripts carry over.
//!
//! A command line is split into tokens (shell-like quoting), then into a
//! list of commands at `;` separators, and each command's argv is parsed
//! into a [`Command`].

use crate::ipc::{Direction, LayoutPreset};

/// Split a command line into argv lists, one per `;`-separated command.
///
/// Quoting follows tmux/sh closely enough for config files and prompts:
/// `'single'` is literal, `"double"` honours `\` escapes, a bare `\` escapes
/// the next character, and an unquoted `#` at the start of a token begins a
/// comment. An unquoted `;` at the end of a token (or `\;` on its own, as
/// written in tmux.conf bindings) separates commands.
pub fn tokenize(line: &str) -> Result<Vec<Vec<String>>, String> {
    tokenize_impl(line, false)
}

// Internal marker distinguishes an escaped nested separator from a quoted
// literal semicolon. It is consumed when encoding the bound command.
const BIND_SEPARATOR: &str = "\0vtx-bind-separator";

fn tokenize_impl(line: &str, binding_lists: bool) -> Result<Vec<Vec<String>>, String> {
    let mut commands: Vec<Vec<String>> = Vec::new();
    let mut argv: Vec<String> = Vec::new();
    let mut tok = String::new();
    let mut in_tok = false; // distinguishes "" (empty token) from no token
    let mut chars = line.chars().peekable();

    fn end_command(argv: &mut Vec<String>, commands: &mut Vec<Vec<String>>) {
        if !argv.is_empty() {
            commands.push(std::mem::take(argv));
        }
    }

    while let Some(c) = chars.next() {
        match c {
            ' ' | '\t' | '\n' | '\r' => {
                if in_tok {
                    argv.push(std::mem::take(&mut tok));
                    in_tok = false;
                }
            }
            '#' if !in_tok => break,
            '\'' => {
                in_tok = true;
                loop {
                    match chars.next() {
                        Some('\'') => break,
                        Some(ch) => tok.push(ch),
                        None => return Err("unterminated single quote".into()),
                    }
                }
            }
            '"' => {
                in_tok = true;
                loop {
                    match chars.next() {
                        Some('"') => break,
                        Some('\\') => match chars.next() {
                            Some(ch) => tok.push(ch),
                            None => return Err("unterminated double quote".into()),
                        },
                        Some(ch) => tok.push(ch),
                        None => return Err("unterminated double quote".into()),
                    }
                }
            }
            '\\' => match chars.next() {
                // `\;` standing alone is tmux.conf's way of writing a separator
                // that survives to the bound command.
                Some(';') if !in_tok && matches!(chars.peek(), None | Some(' ' | '\t')) => {
                    if binding_lists && argv.first().is_some_and(|s| matches!(s.as_str(), "bind" | "bind-key")) {
                        argv.push(BIND_SEPARATOR.into());
                    } else {
                        end_command(&mut argv, &mut commands);
                    }
                }
                Some(ch) => {
                    in_tok = true;
                    tok.push(ch);
                }
                None => {
                    in_tok = true;
                    tok.push('\\');
                }
            },
            ';' if matches!(chars.peek(), None | Some(' ' | '\t' | '\n')) => {
                if in_tok {
                    argv.push(std::mem::take(&mut tok));
                    in_tok = false;
                }
                end_command(&mut argv, &mut commands);
            }
            _ => {
                in_tok = true;
                tok.push(c);
            }
        }
    }
    if in_tok {
        argv.push(tok);
    }
    end_command(&mut argv, &mut commands);
    Ok(commands)
}

/// Quote `arg` so [`tokenize`] reads it back as a single token. A bare `;`
/// is left alone so it still separates commands.
pub fn quote(arg: &str) -> String {
    let plain = !arg.is_empty()
        && arg
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./:%@+=,^~{}[]!$".contains(c));
    if plain || arg == ";" {
        arg.to_string()
    } else {
        format!("'{}'", arg.replace('\'', r"'\''"))
    }
}

/// Encode argv as one command without losing quoted arguments.
pub fn quote_argv(argv: &[String]) -> String {
    let cmd = argv.first().and_then(|a| canonical(a));
    let bind_key = if cmd == Some("bind-key") {
        Args::parse(&argv[1..], "nr", "TN").ok().map(|a| argv.len() - a.positional.len())
    } else if cmd == Some("unbind-key") {
        Args::parse(&argv[1..], "an", "T").ok().map(|a| argv.len() - a.positional.len())
    } else { None };
    argv.iter().enumerate().map(|(i, a)| match (a.as_str(), bind_key) {
        (";", Some(k)) if i == k => "';'".into(),
        (";", Some(k)) if cmd == Some("bind-key") && i > k => r"\;".into(),
        _ => quote(a),
    }).collect::<Vec<_>>().join(" ")
}

/// Parsed flags and positional arguments, getopt-style.
#[derive(Debug, Default)]
struct Args {
    flags: Vec<char>,
    values: Vec<(char, String)>,
    positional: Vec<String>,
}

impl Args {
    /// `bools` are flags that take no value; `valued` take one (`-c dir` or
    /// `-cdir`). Boolean flags may be combined (`-dh`). Flags end at the
    /// first positional argument or `--`.
    fn parse(argv: &[String], bools: &str, valued: &str) -> Result<Self, String> {
        let mut out = Args::default();
        let mut i = 0;
        while i < argv.len() {
            let a = &argv[i];
            if a == "--" {
                i += 1;
                break;
            }
            if !a.starts_with('-') || a.len() < 2 {
                break;
            }
            for (pos, f) in a[1..].char_indices() {
                if bools.contains(f) {
                    out.flags.push(f);
                } else if valued.contains(f) {
                    let rest = &a[1 + pos + f.len_utf8()..];
                    let value = if !rest.is_empty() {
                        rest.to_string()
                    } else {
                        i += 1;
                        argv.get(i).cloned().ok_or_else(|| format!("-{f} needs an argument"))?
                    };
                    out.values.push((f, value));
                    break;
                } else {
                    return Err(format!("unknown flag -{f}"));
                }
            }
            i += 1;
        }
        out.positional = argv[i..].to_vec();
        Ok(out)
    }

    fn has(&self, f: char) -> bool {
        self.flags.contains(&f)
    }

    fn value(&self, f: char) -> Option<String> {
        self.values.iter().rev().find(|(k, _)| *k == f).map(|(_, v)| v.clone())
    }

    fn direction(&self) -> Option<Direction> {
        // Last one given wins, like tmux.
        self.flags.iter().rev().find_map(|f| match f {
            'L' => Some(Direction::Left),
            'R' => Some(Direction::Right),
            'U' => Some(Direction::Up),
            'D' => Some(Direction::Down),
            _ => None,
        })
    }

    /// Positional args joined back into one string (for a shell command or
    /// a message), or None if there were none.
    fn rest(&self) -> Option<String> {
        if self.positional.is_empty() {
            None
        } else {
            Some(self.positional.join(" "))
        }
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct SetOption {
    pub name: String,
    pub value: Option<String>,
    pub global: bool,
    pub unset: bool,
    pub window: bool,
    pub server: bool,
    pub quiet: bool,
    pub append: bool,
    pub only_unset: bool,
    pub target: Option<String>,
}

/// A single parsed command. `target` fields hold an unresolved tmux target
/// (`session:window.pane`, `%pane-id`, `$session-id`); the server resolves
/// them against its state.
#[derive(Debug, Clone, PartialEq)]
pub enum Command {
    SplitWindow { horizontal: bool, detached: bool, cwd: Option<String>, command: Option<String>, target: Option<String> },
    NewWindow { name: Option<String>, detached: bool, cwd: Option<String>, command: Option<String> },
    KillPane { target: Option<String> },
    KillWindow { target: Option<String> },
    KillSession { target: Option<String> },
    KillServer,
    SelectPane { dir: Option<Direction>, last: bool, target: Option<String> },
    SelectWindow { target: Option<String>, next: bool, previous: bool, last: bool },
    NextWindow,
    PreviousWindow,
    LastWindow,
    RenameWindow { target: Option<String>, name: String },
    RenameSession { target: Option<String>, name: String },
    ResizePane { target: Option<String>, dir: Option<Direction>, amount: u16, zoom: bool },
    SwapPane { dir: Direction },
    SelectLayout { preset: Option<LayoutPreset>, next: bool },
    /// With `copy_command` (`-X`), `keys` is a copy-mode command and its
    /// argument (`send-keys -X search-forward foo`).
    SendKeys { target: Option<String>, literal: bool, copy_command: bool, keys: Vec<String>, repeat: Option<u32> },
    /// Enter copy mode; `-u` scrolls up a page, `-e` exits at the bottom.
    CopyMode { page_up: bool, exit_at_bottom: bool },
    SendPrefix { target: Option<String> },
    DisplayMessage { target: Option<String>, print: bool, message: String },
    RunShell { command: String, background: bool },
    SourceFile { path: Option<String> },
    RespawnPane { target: Option<String> },
    DisplayPopup { command: Option<String>, close: bool },
    ListSessions,
    ListWindows { target: Option<String> },
    ListPanes { target: Option<String> },
    ListCommands,
    SetBuffer { name: Option<String>, append: bool, rename: Option<String>, data: Option<String> },
    PasteBuffer { name: Option<String>, target: Option<String>, delete: bool, bracketed: bool, raw: bool },
    ListBuffers,
    ShowBuffer { name: Option<String> },
    DeleteBuffer { name: Option<String> },
    SaveBuffer { name: Option<String>, append: bool, path: String },
    LoadBuffer { name: Option<String>, path: String },
    BreakPane { detached: bool, name: Option<String>, source: Option<String> },
    JoinPane { horizontal: bool, detached: bool, source: Option<String>, target: Option<String> },
    MoveWindow { source: Option<String>, target: Option<String>, renumber: bool },
    SwapWindow { source: Option<String>, target: Option<String> },
    NewSession { name: Option<String>, detached: bool, window_name: Option<String>, cwd: Option<String>, command: Option<String> },
    SwitchClient { target: Option<String>, next: bool, previous: bool, last: bool, table: Option<String> },
    BindKey { table: String, key: String, line: String, repeat: bool },
    UnbindKey { table: String, key: Option<String> },
    ListKeys { table: Option<String> },
    /// `set-option` / `set-window-option`. With no `value`, a flag option
    /// toggles. `window` is `-w` (or the `setw` spelling).
    SetOption(SetOption),
    ShowOptions { name: Option<String>, global: bool, window: bool, server: bool, value_only: bool, target: Option<String> },
    // vtx extensions
    Widget { kind: String },
    SetTheme { name: String },
    // Client-side: handled by the attached client, not the server.
    DetachClient,
    CommandPrompt { prompt: Option<String>, initial: Option<String>, template: Option<String> },
    /// Interactive session/window tree. `windows_expanded` (`-w`) starts with
    /// every session's windows shown; `-s` starts collapsed.
    ChooseTree { windows_expanded: bool },
    /// Interactive paste-buffer picker.
    ChooseBuffer,
    FindPrompt,
    ShowSettings,
}

impl Command {
    /// Commands the attached client handles itself (they act on the client's
    /// UI, not on server state).
    pub fn is_client_side(&self) -> bool {
        matches!(
            self,
            Command::DetachClient
                | Command::CommandPrompt { .. }
                | Command::ChooseTree { .. }
                | Command::ChooseBuffer
                | Command::FindPrompt
                | Command::ShowSettings
        )
    }
}

/// Canonical command names with their tmux aliases, for `list-commands` and
/// error messages.
pub const COMMANDS: &[(&str, &[&str], &str)] = &[
    ("break-pane", &["breakp"], "[-d] [-n window-name] [-s src-pane]"),
    ("bind-key", &["bind"], "[-nr] [-T table] key command ..."),
    ("unbind-key", &["unbind"], "[-an] [-T table] [key]"),
    ("list-keys", &["lsk"], "[-T table]"),
    ("choose-buffer", &[], ""),
    ("choose-tree", &[], "[-s|-w]"),
    ("command-prompt", &[], "[-p prompt] [-I initial] [template]"),
    ("copy-mode", &[], "[-eu]"),
    ("delete-buffer", &["deleteb"], "[-b buffer-name]"),
    ("detach-client", &["detach"], ""),
    ("display-message", &["display"], "[-p] [-t target-pane] message"),
    ("display-popup", &["popup"], "[-C] [command]"),
    ("find", &["search"], ""),
    ("join-pane", &["joinp", "move-pane", "movep"], "[-dhv] [-s src-pane] [-t dst-pane]"),
    ("kill-pane", &["killp"], "[-t target-pane]"),
    ("kill-server", &[], ""),
    ("kill-session", &[], "[-t target-session]"),
    ("kill-window", &["killw"], "[-t target-window]"),
    ("last-window", &["last"], ""),
    ("list-buffers", &["lsb"], ""),
    ("list-commands", &["lscm"], ""),
    ("load-buffer", &["loadb"], "[-b buffer-name] path"),
    ("list-panes", &["lsp"], "[-t target-window]"),
    ("list-sessions", &["ls"], ""),
    ("list-windows", &["lsw"], "[-t target-session]"),
    ("move-window", &["movew"], "[-r] [-s src-window] [-t dst-window]"),
    ("new-session", &["new"], "[-d] [-s name] [-n window-name] [-c dir] [command]"),
    ("new-window", &["neww"], "[-d] [-n name] [-c dir] [command]"),
    ("next-layout", &["nextl"], ""),
    ("next-window", &["next"], ""),
    ("paste-buffer", &["pasteb"], "[-dpr] [-b buffer-name] [-t target-pane]"),
    ("previous-window", &["prev"], ""),
    ("rename-session", &["rename"], "[-t target-session] name"),
    ("rename-window", &["renamew"], "[-t target-window] name"),
    ("resize-pane", &["resizep"], "[-LRUDZ] [-t target-pane] [amount]"),
    ("respawn-pane", &["respawnp"], "[-t target-pane]"),
    ("run-shell", &["run"], "[-b] command"),
    ("save-buffer", &["saveb"], "[-a] [-b buffer-name] path"),
    ("select-layout", &["selectl"], "[-n] [layout-name]"),
    ("select-pane", &["selectp"], "[-LRUDl] [-t target-pane]"),
    ("select-window", &["selectw"], "[-lnp] [-t target-window]"),
    ("send-keys", &["send"], "[-lX] [-N count] [-t target-pane] key ..."),
    ("send-prefix", &[], "[-t target-pane]"),
    ("set-buffer", &["setb"], "[-a] [-b buffer-name] [-n new-name] data"),
    ("set-option", &["set"], "[-agoqsuw] [-t target] option [value]"),
    ("show-options", &["show"], "[-gwsv] [-t target] [option]"),
    ("show-window-options", &["showw"], "[-gv] [-t target] [option]"),
    ("set-window-option", &["setw"], "[-gqu] [-t target-window] option [value]"),
    ("set-theme", &[], "name"),
    ("show-buffer", &["showb"], "[-b buffer-name]"),
    ("show-settings", &[], ""),
    ("source-file", &["source"], "[path]"),
    ("split-window", &["splitw"], "[-dhv] [-c dir] [-t target-pane] [command]"),
    ("swap-pane", &["swapp"], "[-LRUD]"),
    ("swap-window", &["swapw"], "[-s src-window] [-t dst-window]"),
    ("switch-client", &["switchc"], "[-lnp] [-t target-session]"),
    ("widget", &[], "cpu|mem|disk|net|sysinfo"),
];

fn canonical(name: &str) -> Option<&'static str> {
    COMMANDS
        .iter()
        .find(|(n, aliases, _)| *n == name || aliases.contains(&name))
        .map(|(n, _, _)| *n)
}

fn layout_by_name(name: &str) -> Option<LayoutPreset> {
    Some(match name {
        "even-horizontal" => LayoutPreset::EvenHorizontal,
        "even-vertical" => LayoutPreset::EvenVertical,
        "main-vertical" => LayoutPreset::MainVertical,
        "main-horizontal" => LayoutPreset::MainHorizontal,
        "tiled" => LayoutPreset::Tiled,
        _ => return None,
    })
}

/// Parse one command's argv.
pub fn parse_argv(argv: &[String]) -> Result<Command, String> {
    let (name, rest) = argv.split_first().ok_or("empty command")?;
    let cmd = canonical(name).ok_or_else(|| format!("unknown command: {name}"))?;
    let p = |bools: &str, valued: &str| Args::parse(rest, bools, valued);
    let need = |a: &Args, what: &str| a.rest().ok_or_else(|| format!("{cmd}: missing {what}"));

    Ok(match cmd {
        "split-window" => {
            // -l/-p/-b/-f/-P/-F/-e are accepted for tmux.conf compatibility
            // but sizing and placement aren't supported yet.
            let a = p("dhvbfIPZ", "ctlpeF")?;
            Command::SplitWindow {
                horizontal: a.has('h'),
                detached: a.has('d'),
                cwd: a.value('c'),
                command: a.rest(),
                target: a.value('t'),
            }
        }
        "new-window" => {
            let a = p("adkPS", "cnteF")?;
            Command::NewWindow { name: a.value('n'), detached: a.has('d'), cwd: a.value('c'), command: a.rest() }
        }
        "kill-pane" => Command::KillPane { target: p("a", "t")?.value('t') },
        "kill-window" => Command::KillWindow { target: p("a", "t")?.value('t') },
        "kill-session" => Command::KillSession { target: p("aC", "t")?.value('t') },
        "kill-server" => Command::KillServer,
        "select-pane" => {
            let a = p("LRUDlZdeMm", "tT")?;
            Command::SelectPane { dir: a.direction(), last: a.has('l'), target: a.value('t') }
        }
        "select-window" => {
            let a = p("lnpT", "t")?;
            Command::SelectWindow { target: a.value('t'), next: a.has('n'), previous: a.has('p'), last: a.has('l') }
        }
        "next-window" => Command::NextWindow,
        "previous-window" => Command::PreviousWindow,
        "last-window" => Command::LastWindow,
        "rename-window" => {
            let a = p("", "t")?;
            Command::RenameWindow { name: need(&a, "name")?, target: a.value('t') }
        }
        "rename-session" => {
            let a = p("", "t")?;
            Command::RenameSession { name: need(&a, "name")?, target: a.value('t') }
        }
        "resize-pane" => {
            let a = p("LRUDZM", "txy")?;
            let amount = match a.positional.first() {
                Some(n) => n.parse().map_err(|_| format!("resize-pane: bad amount: {n}"))?,
                None => 1,
            };
            Command::ResizePane { target: a.value('t'), dir: a.direction(), amount, zoom: a.has('Z') }
        }
        "swap-pane" => {
            let a = p("LRUDdZ", "st")?;
            Command::SwapPane { dir: a.direction().ok_or("swap-pane: give a direction (-U/-D/-L/-R)")? }
        }
        "select-layout" => {
            let a = p("nopE", "t")?;
            let preset = match a.positional.first() {
                Some(n) => Some(layout_by_name(n).ok_or_else(|| format!("unknown layout: {n}"))?),
                None => None,
            };
            Command::SelectLayout { preset, next: a.has('n') || preset.is_none() }
        }
        "next-layout" => Command::SelectLayout { preset: None, next: true },
        "send-keys" => {
            let a = p("lRMHX", "tN")?;
            let repeat = match a.value('N') {
                Some(n) => Some(n.parse::<u32>().map_err(|_| format!("send-keys -N: bad count: {n}"))?),
                None => None,
            };
            Command::SendKeys { target: a.value('t'), literal: a.has('l'), copy_command: a.has('X'), keys: a.positional, repeat }
        }
        "send-prefix" => Command::SendPrefix { target: p("2", "t")?.value('t') },
        "display-message" => {
            let a = p("pvaINl", "tcdF")?;
            Command::DisplayMessage { target: a.value('t'), print: a.has('p'), message: a.rest().unwrap_or_default() }
        }
        "run-shell" => {
            let a = p("bC", "dt")?;
            Command::RunShell { command: need(&a, "command")?, background: a.has('b') }
        }
        "source-file" => Command::SourceFile { path: p("qnFv", "")?.rest() },
        "respawn-pane" => Command::RespawnPane { target: p("k", "tce")?.value('t') },
        "display-popup" => {
            let a = p("CEB", "cdhwxytsbST")?;
            Command::DisplayPopup { command: a.rest(), close: a.has('C') }
        }
        "list-sessions" => Command::ListSessions,
        "list-windows" => Command::ListWindows { target: p("a", "tF")?.value('t') },
        "list-panes" => Command::ListPanes { target: p("as", "tF")?.value('t') },
        "list-commands" => Command::ListCommands,
        "set-buffer" => {
            let a = p("aw", "bnt")?;
            Command::SetBuffer { name: a.value('b'), append: a.has('a'), rename: a.value('n'), data: a.positional.first().cloned() }
        }
        "paste-buffer" => {
            let a = p("dpr", "bst")?;
            Command::PasteBuffer { name: a.value('b'), target: a.value('t'), delete: a.has('d'), bracketed: a.has('p'), raw: a.has('r') }
        }
        "list-buffers" => Command::ListBuffers,
        "show-buffer" => Command::ShowBuffer { name: p("", "b")?.value('b') },
        "delete-buffer" => Command::DeleteBuffer { name: p("", "b")?.value('b') },
        "save-buffer" => {
            let a = p("a", "b")?;
            Command::SaveBuffer { name: a.value('b'), append: a.has('a'), path: need(&a, "path")? }
        }
        "load-buffer" => {
            let a = p("w", "bt")?;
            Command::LoadBuffer { name: a.value('b'), path: need(&a, "path")? }
        }
        "choose-buffer" => {
            p("NrZ", "fFKO")?;
            Command::ChooseBuffer
        }
        "break-pane" => {
            let a = p("dP", "nstF")?;
            Command::BreakPane { detached: a.has('d'), name: a.value('n'), source: a.value('s') }
        }
        "join-pane" => {
            let a = p("bdfhv", "lpst")?;
            Command::JoinPane { horizontal: a.has('h'), detached: a.has('d'), source: a.value('s'), target: a.value('t') }
        }
        "move-window" => {
            let a = p("abdkr", "st")?;
            Command::MoveWindow { source: a.value('s'), target: a.value('t'), renumber: a.has('r') }
        }
        "swap-window" => {
            let a = p("d", "st")?;
            Command::SwapWindow { source: a.value('s'), target: a.value('t') }
        }
        "new-session" => {
            let a = p("dAEPX", "cnstxyFfe")?;
            Command::NewSession {
                name: a.value('s'),
                detached: a.has('d'),
                window_name: a.value('n'),
                cwd: a.value('c'),
                command: a.rest(),
            }
        }
        "switch-client" => {
            let a = p("lnprEZ", "ctTO")?;
            Command::SwitchClient { target: a.value('t'), next: a.has('n'), previous: a.has('p'), last: a.has('l'), table: a.value('T') }
        }
        "bind-key" | "unbind-key" | "list-keys" => {
            let a = match cmd {
                "bind-key" => p("nr", "TN")?,
                "unbind-key" => p("an", "T")?,
                _ => p("", "T")?,
            };
            let table = a.value('T');
            let default_table = || if a.has('n') { "root".into() } else { "prefix".into() };
            let key = a.positional.first().cloned();
            match cmd {
                "bind-key" => {
                    let key = key.ok_or("bind-key: missing key")?;
                    let body = &a.positional[1..];
                    if body.is_empty() { return Err("bind-key: missing command".into()); }
                    let line = body.iter().map(|arg| match arg.as_str() {
                        BIND_SEPARATOR => ";".into(),
                        ";" => "';'".into(),
                        _ => quote(arg),
                    }).collect::<Vec<_>>().join(" ");
                    Command::BindKey { table: table.unwrap_or_else(default_table), key, line, repeat: a.has('r') }
                }
                "unbind-key" => {
                    if !a.has('a') && key.is_none() { return Err("unbind-key: missing key".into()); }
                    if a.positional.len() > usize::from(!a.has('a')) { return Err("unbind-key: too many arguments".into()); }
                    Command::UnbindKey { table: table.unwrap_or_else(default_table), key: if a.has('a') { None } else { key } }
                }
                _ if key.is_some() => return Err("list-keys: too many arguments".into()),
                _ => Command::ListKeys { table },
            }
        }
        "choose-tree" => {
            let a = p("sGNrwZ", "fFKO")?;
            Command::ChooseTree { windows_expanded: a.has('w') }
        }
        "set-option" | "set-window-option" => {
            let a = p("gquwsoa", "t")?;
            let name = a.positional.first().cloned().ok_or_else(|| format!("{cmd}: missing option"))?;
            if a.positional.len() > 2 { return Err(format!("{cmd}: too many arguments")); }
            Command::SetOption(SetOption {
                name, value: a.positional.get(1).cloned(), global: a.has('g'), unset: a.has('u'),
                window: cmd == "set-window-option" || a.has('w'), server: a.has('s'),
                quiet: a.has('q'), append: a.has('a'), only_unset: a.has('o'), target: a.value('t'),
            })
        }
        "show-options" | "show-window-options" => {
            let a = p("gwsv", "t")?;
            if a.positional.len() > 1 { return Err(format!("{cmd}: too many arguments")); }
            Command::ShowOptions { name: a.positional.first().cloned(), global: a.has('g'), window: cmd == "show-window-options" || a.has('w'), server: a.has('s'), value_only: a.has('v'), target: a.value('t') }
        }
        "widget" => Command::Widget { kind: need(&p("", "")?, "widget kind")? },
        "set-theme" => Command::SetTheme { name: need(&p("", "")?, "theme name")? },
        "detach-client" => Command::DetachClient,
        "copy-mode" => {
            let a = p("deHMqSu", "st")?;
            Command::CopyMode { page_up: a.has('u'), exit_at_bottom: a.has('e') }
        }
        "command-prompt" => {
            let a = p("1ikNTW", "Ipt")?;
            Command::CommandPrompt { prompt: a.value('p'), initial: a.value('I'), template: a.rest() }
        }
        "find" => Command::FindPrompt,
        "show-settings" => Command::ShowSettings,
        other => unreachable!("command {other} listed but not parsed"),
    })
}

/// Parse a full command line into its commands.
pub fn parse(line: &str) -> Result<Vec<Command>, String> {
    tokenize_impl(line, true)?.iter().map(|argv| parse_argv(argv)).collect()
}

/// Translate a tmux key name (`Enter`, `C-c`, `M-x`, `Up`, `F5`) into the
/// bytes a terminal sends. Anything not recognised as a key name is sent as
/// literal text, like tmux.
pub fn key_bytes(key: &str, app_cursor: bool) -> Vec<u8> {
    let named: Option<&[u8]> = match key {
        "Enter" | "C-m" => Some(b"\r"),
        "Tab" | "C-i" => Some(b"\t"),
        "BTab" => Some(b"\x1b[Z"),
        "Space" => Some(b" "),
        "Escape" | "C-[" => Some(b"\x1b"),
        "BSpace" => Some(b"\x7f"),
        "Home" => Some(b"\x1b[H"),
        "End" => Some(b"\x1b[F"),
        "IC" | "Insert" => Some(b"\x1b[2~"),
        "DC" | "Delete" => Some(b"\x1b[3~"),
        "PPage" | "PageUp" | "PgUp" => Some(b"\x1b[5~"),
        "NPage" | "PageDown" | "PgDn" => Some(b"\x1b[6~"),
        "F1" => Some(b"\x1bOP"),
        "F2" => Some(b"\x1bOQ"),
        "F3" => Some(b"\x1bOR"),
        "F4" => Some(b"\x1bOS"),
        "F5" => Some(b"\x1b[15~"),
        "F6" => Some(b"\x1b[17~"),
        "F7" => Some(b"\x1b[18~"),
        "F8" => Some(b"\x1b[19~"),
        "F9" => Some(b"\x1b[20~"),
        "F10" => Some(b"\x1b[21~"),
        "F11" => Some(b"\x1b[23~"),
        "F12" => Some(b"\x1b[24~"),
        _ => None,
    };
    if let Some(b) = named {
        return b.to_vec();
    }
    let arrow = match key {
        "Up" => Some('A'),
        "Down" => Some('B'),
        "Right" => Some('C'),
        "Left" => Some('D'),
        _ => None,
    };
    if let Some(a) = arrow {
        return if app_cursor { format!("\x1bO{a}") } else { format!("\x1b[{a}") }.into_bytes();
    }
    // C-x / M-x for a single character x.
    let mut chars = key.chars();
    if let (Some(m), Some('-'), Some(c), None) = (chars.next(), chars.next(), chars.next(), chars.next()) {
        match m {
            'C' if c.is_ascii() => {
                let b = match c.to_ascii_lowercase() {
                    '@' | ' ' | '2' => 0,
                    l @ 'a'..='z' => l as u8 - b'a' + 1,
                    '[' | '3' => 0x1b,
                    '\\' | '4' => 0x1c,
                    ']' | '5' => 0x1d,
                    '^' | '6' => 0x1e,
                    '_' | '7' | '/' => 0x1f,
                    '?' | '8' => 0x7f,
                    _ => return key.as_bytes().to_vec(),
                };
                return vec![b];
            }
            'M' => {
                let mut v = vec![0x1b];
                let mut buf = [0u8; 4];
                v.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
                return v;
            }
            _ => {}
        }
    }
    key.as_bytes().to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn tokenize_quotes_escapes_and_comments() {
        assert_eq!(
            tokenize(r#"send-keys -t %1 'echo "hi"' "a \"b\"" c\ d # comment"#).unwrap(),
            vec![s(&["send-keys", "-t", "%1", r#"echo "hi""#, r#"a "b""#, "c d"])]
        );
        assert_eq!(tokenize("rename-window ''").unwrap(), vec![s(&["rename-window", ""])]);
        assert!(tokenize("display 'oops").is_err());
    }

    #[test]
    fn tokenize_separators() {
        let want = vec![s(&["split-window", "-h"]), s(&["select-pane", "-L"])];
        assert_eq!(tokenize("split-window -h ; select-pane -L").unwrap(), want);
        assert_eq!(tokenize("split-window -h; select-pane -L").unwrap(), want);
        assert_eq!(tokenize(r"split-window -h \; select-pane -L").unwrap(), want);
        // A ';' inside a word or quotes is literal.
        assert_eq!(tokenize("send-keys 'a;b' c;d").unwrap(), vec![s(&["send-keys", "a;b", "c;d"])]);
    }

    #[test]
    fn quote_round_trips() {
        for arg in ["plain", "with space", "it's", "", "#{pane_current_path}", "a\"b"] {
            let line = format!("display-message {}", quote(arg));
            assert_eq!(tokenize(&line).unwrap()[0][1], arg, "arg {arg:?}");
        }
    }

    #[test]
    fn parse_split_window() {
        assert_eq!(
            parse("splitw -h -c '#{pane_current_path}' htop").unwrap(),
            vec![Command::SplitWindow {
                horizontal: true,
                detached: false,
                cwd: Some("#{pane_current_path}".into()),
                command: Some("htop".into()),
                target: None,
            }]
        );
        // Combined flags and attached values.
        match &parse("split-window -dhc/tmp").unwrap()[0] {
            Command::SplitWindow { horizontal: true, detached: true, cwd: Some(c), .. } => assert_eq!(c, "/tmp"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn parse_select_and_resize() {
        assert_eq!(
            parse("select-pane -L").unwrap()[0],
            Command::SelectPane { dir: Some(Direction::Left), last: false, target: None }
        );
        assert_eq!(
            parse("resizep -R 10").unwrap()[0],
            Command::ResizePane { target: None, dir: Some(Direction::Right), amount: 10, zoom: false }
        );
        assert!(matches!(parse("resize-pane -Z").unwrap()[0], Command::ResizePane { zoom: true, .. }));
        assert!(parse("resize-pane -L lots").is_err());
    }

    #[test]
    fn parse_errors_are_helpful() {
        assert_eq!(parse("frobnicate").unwrap_err(), "unknown command: frobnicate");
        assert_eq!(parse("split-window -q").unwrap_err(), "unknown flag -q");
        assert_eq!(parse("rename-window").unwrap_err(), "rename-window: missing name");
        assert_eq!(parse("split-window -c").unwrap_err(), "-c needs an argument");
    }

    #[test]
    fn every_listed_command_parses() {
        for (name, _, _) in COMMANDS {
            let line = match *name {
                "bind-key" => "bind-key a new-window".into(),
                "unbind-key" => "unbind-key -a".into(),
                "rename-window" | "rename-session" | "run-shell" | "widget" | "set-option" | "set-window-option" | "set-theme" | "swap-pane" | "save-buffer" | "load-buffer" => continue,
                n => n.to_string(),
            };
            parse(&line).unwrap_or_else(|e| panic!("{name}: {e}"));
        }
    }

    #[test]
    fn parses_key_tables_and_binding_chains() {
        let mut cmds = parse(r"bind -nrT menu M-x display-message 'hi there' \; new-window ; unbind -a -T prefix ; list-keys -T menu").unwrap();
        assert_eq!(cmds.remove(0), Command::BindKey { table: "menu".into(), key: "M-x".into(), line: "display-message 'hi there' ; new-window".into(), repeat: true });
        assert_eq!(cmds.remove(0), Command::UnbindKey { table: "prefix".into(), key: None });
        assert_eq!(cmds.remove(0), Command::ListKeys { table: Some("menu".into()) });
        assert!(parse("bind -n x").is_err());
    }

    #[test]
    fn parse_set_option() {
        assert_eq!(
            parse("setw synchronize-panes").unwrap()[0],
            Command::SetOption(SetOption { name: "synchronize-panes".into(), window: true, ..Default::default() })
        );
        assert_eq!(
            parse("set -wg -t 2 monitor-silence 10").unwrap()[0],
            Command::SetOption(SetOption { name: "monitor-silence".into(), value: Some("10".into()), global: true, window: true, target: Some("2".into()), ..Default::default() })
        );
        assert!(parse("set-option").is_err());
    }

    #[test]
    fn send_keys_key_names() {
        assert_eq!(key_bytes("Enter", false), b"\r");
        assert_eq!(key_bytes("C-c", false), [3]);
        assert_eq!(key_bytes("M-x", false), b"\x1bx");
        assert_eq!(key_bytes("Up", false), b"\x1b[A");
        assert_eq!(key_bytes("Up", true), b"\x1bOA");
        assert_eq!(key_bytes("ls -la", false), b"ls -la");
        assert_eq!(key_bytes("C-", false), b"C-");
    }
}
