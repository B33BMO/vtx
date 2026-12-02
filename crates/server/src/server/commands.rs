//! Executes tmux-style commands (`vtx_core::command`) against server state.
//!
//! Every way of issuing a command ends up here: the `prefix + :` prompt and
//! command key bindings (from an attached client), and `vtx <command>` from a
//! shell (an unattached client). Where an existing `ClientMsg` handler already
//! implements the behaviour, the command is translated into that message and
//! run against a client context pointed at the command's target.

use std::collections::HashMap;

use vtx_core::command::{self, Command};
use vtx_core::ipc::{ClientMsg, ServerMsg};
use vtx_core::{PaneId, SessionId};
use vtx_plugin::hooks::{HookContext, HookEvent};

use super::{ClientState, ServerState, handle_message, process_plugin_actions};
use crate::pane::Pane;
use crate::session::{Session, Window};

/// Where a command acts: a pane in a window of a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Ctx {
    pub sid: SessionId,
    pub win: usize,
    pub pane: PaneId,
}

/// Outcome of running a command line.
#[derive(Default)]
struct Outcome {
    output: Vec<String>,
    /// A message that should replace the generic result (e.g. `Detached`
    /// when the client's own session was killed).
    special: Option<ServerMsg>,
}

/// Run a command line and build the reply for the client that sent it.
pub(super) fn run(st: &mut ServerState, cs: &mut ClientState, line: &str) -> ServerMsg {
    let commands = match command::parse(line) {
        Ok(c) => c,
        Err(e) => return ServerMsg::CommandResult { output: vec![], error: Some(e) },
    };
    let mut out = Outcome::default();
    let mut error = None;
    for cmd in commands {
        let result = execute(st, cs, cmd, &mut out);
        let global = &st.config.options;
        for s in st.sessions.values_mut() {
            s.renumber(global);
        }
        // Keep last-window / last-pane history current between commands,
        // so `select-window -t 2 ; last-window` behaves.
        for s in st.sessions.values_mut() {
            s.note_focus();
        }
        if let Err(e) = result {
            error = Some(e);
            break;
        }
        if out.special.is_some() {
            break;
        }
    }
    if error.is_some() {
        return ServerMsg::CommandResult { output: out.output, error };
    }
    // The client's session may have gone away (kill-session, last pane).
    if let Some(sid) = cs.attached_session
        && !st.sessions.contains_key(&sid)
    {
        cs.attached_session = None;
        return ServerMsg::Detached;
    }
    out.special
        .unwrap_or(ServerMsg::CommandResult { output: out.output, error: None })
}

/// The context a command acts on when it doesn't name a target: the attached
/// client's current pane; for `vtx <cmd>` run from a shell, the pane that
/// shell lives in; otherwise the newest session.
pub(super) fn default_ctx(st: &ServerState, cs: &ClientState) -> Result<Ctx, String> {
    if let Some(sid) = cs.attached_session
        && let Some(s) = st.sessions.get(&sid)
    {
        return Ok(Ctx { sid, win: s.active_window, pane: s.active_window().focused_pane });
    }
    if let Some(pid) = cs.peer_pid
        && let Some(ctx) = pane_containing_process(st, pid)
    {
        return Ok(ctx);
    }
    let (sid, s) = st
        .sessions
        .iter()
        .max_by_key(|(id, _)| id.0)
        .ok_or("no sessions")?;
    Ok(Ctx { sid: *sid, win: s.active_window, pane: s.active_window().focused_pane })
}

/// Find the pane whose shell is an ancestor of `pid`, by walking the parent
/// chain in /proc. This is how `vtx split-window` typed in a pane knows which
/// pane it was typed in, without relying on environment variables.
fn pane_containing_process(st: &ServerState, pid: u32) -> Option<Ctx> {
    let mut by_pid: HashMap<u32, Ctx> = HashMap::new();
    for (sid, s) in &st.sessions {
        for (wi, w) in s.windows.iter().enumerate() {
            for (id, p) in &w.panes {
                if let Some(child) = p.child_pid {
                    by_pid.insert(child, Ctx { sid: *sid, win: wi, pane: *id });
                }
            }
        }
    }
    let mut cur = pid;
    for _ in 0..64 {
        if let Some(ctx) = by_pid.get(&cur) {
            return Some(*ctx);
        }
        cur = parent_pid(cur)?;
        if cur <= 1 {
            return None;
        }
    }
    None
}

fn parent_pid(pid: u32) -> Option<u32> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // Fields after the parenthesised command name: state, ppid, ...
    let after = &stat[stat.rfind(')')? + 1..];
    after.split_whitespace().nth(1)?.parse().ok()
}

// ---------------------------------------------------------------------------
// Target resolution: [session][:window][.pane], %pane-id, $session-id
// ---------------------------------------------------------------------------

fn find_session(st: &ServerState, name: &str) -> Result<SessionId, String> {
    if let Some(id) = name.strip_prefix('$').and_then(|n| n.parse().ok()) {
        let sid = SessionId(id);
        if st.sessions.contains_key(&sid) {
            return Ok(sid);
        }
    }
    st.sessions
        .iter()
        .find(|(_, s)| s.name == name)
        .map(|(id, _)| *id)
        .ok_or_else(|| format!("can't find session: {name}"))
}

/// Window `spec` in `s`; numbers count from `base` (tmux base-index).
fn find_window(s: &Session, spec: &str, current: usize, base: usize) -> Result<usize, String> {
    let n = s.windows.len();
    let idx = match spec {
        "" => current,
        "!" => s.last_window.filter(|w| *w < n).ok_or("no last window")?,
        "+" => (current + 1) % n,
        "-" => (current + n - 1) % n,
        "^" => 0,
        "$" => n - 1,
        _ => match spec.parse::<usize>() {
            Ok(i) => s.window_index(i, base).ok_or_else(|| format!("can't find window: {spec}"))?,
            Err(_) => s
                .windows
                .iter()
                .position(|w| w.name == spec)
                .ok_or_else(|| format!("can't find window: {spec}"))?,
        },
    };
    if idx < n { Ok(idx) } else { Err(format!("can't find window: {spec}")) }
}

/// Pane `spec` in `w`; numbers count from `base` (tmux pane-base-index).
fn find_pane(w: &Window, spec: &str, current: PaneId, last: Option<PaneId>, base: usize) -> Result<PaneId, String> {
    let ids = w.layout.pane_ids();
    let pos = ids.iter().position(|p| *p == current).unwrap_or(0);
    let id = match spec {
        "" => current,
        "!" => last.filter(|p| ids.contains(p)).ok_or("no last pane")?,
        "+" => ids[(pos + 1) % ids.len()],
        "-" => ids[(pos + ids.len() - 1) % ids.len()],
        _ => {
            if let Some(id) = spec.strip_prefix('%').and_then(|n| n.parse().ok()) {
                PaneId(id)
            } else {
                let i: usize = spec.parse().map_err(|_| format!("can't find pane: {spec}"))?;
                let i = i.checked_sub(base).ok_or_else(|| format!("can't find pane: {spec}"))?;
                *ids.get(i).ok_or_else(|| format!("can't find pane: {spec}"))?
            }
        }
    };
    if w.panes.contains_key(&id) { Ok(id) } else { Err(format!("can't find pane: {spec}")) }
}

/// Resolve a pane target relative to `ctx`.
fn resolve_pane(st: &ServerState, ctx: Ctx, target: Option<&str>) -> Result<Ctx, String> {
    let Some(t) = target else { return Ok(ctx) };

    // %N: a pane id, searched in the current session first.
    if let Some(id) = t.strip_prefix('%').and_then(|n| n.parse::<u32>().ok()) {
        let id = PaneId(id);
        let mut order: Vec<SessionId> = vec![ctx.sid];
        order.extend(st.sessions.keys().filter(|s| **s != ctx.sid));
        for sid in order {
            if let Some(s) = st.sessions.get(&sid)
                && let Some(win) = s.windows.iter().position(|w| w.panes.contains_key(&id))
            {
                return Ok(Ctx { sid, win, pane: id });
            }
        }
        return Err(format!("can't find pane: {t}"));
    }

    let (sess_part, rest) = match t.split_once(':') {
        Some((s, r)) => (Some(s), Some(r)),
        None => (None, None),
    };
    let (win_part, pane_part) = match rest {
        Some(r) => match r.split_once('.') {
            Some((w, p)) => (w, Some(p)),
            None => (r, None),
        },
        // No ':' — "N", "+", "!" etc. name a pane in the current window;
        // anything else is a session name.
        None => match t.split_once('.') {
            Some((w, p)) => (w, Some(p)),
            None if t.parse::<usize>().is_ok() || ["+", "-", "!"].contains(&t) => ("", Some(t)),
            None => {
                let sid = find_session(st, t)?;
                let s = &st.sessions[&sid];
                return Ok(Ctx { sid, win: s.active_window, pane: s.active_window().focused_pane });
            }
        },
    };

    let sid = match sess_part {
        Some("") | None => ctx.sid,
        Some(name) => find_session(st, name)?,
    };
    let s = st.sessions.get(&sid).ok_or("session gone")?;
    let current_win = if sid == ctx.sid { ctx.win } else { s.active_window };
    let win = find_window(s, win_part, current_win, st.config.number(Some(&s.options), "base-index"))?;
    let w = &s.windows[win];
    let current_pane = if sid == ctx.sid && win == ctx.win { ctx.pane } else { w.focused_pane };
    let pane = find_pane(w, pane_part.unwrap_or(""), current_pane, s.last_pane, st.config.number(Some(&w.options), "pane-base-index"))?;
    Ok(Ctx { sid, win, pane })
}

/// Resolve a window target: like a pane target, but a bare number names a
/// window rather than a pane (`select-window -t 2`).
fn resolve_window(st: &ServerState, ctx: Ctx, target: Option<&str>) -> Result<Ctx, String> {
    match target {
        Some(t) if !t.contains(':') && !t.starts_with('%') && !t.starts_with('$') => {
            let s = st.sessions.get(&ctx.sid).ok_or("session gone")?;
            match find_window(s, t, ctx.win, st.config.number(Some(&s.options), "base-index")) {
                Ok(win) => Ok(Ctx { sid: ctx.sid, win, pane: s.windows[win].focused_pane }),
                // Fall back to a session name, as tmux does.
                Err(e) => match find_session(st, t) {
                    Ok(sid) => resolve_pane(st, ctx, Some(&format!("{}:", st.sessions[&sid].name))),
                    Err(_) => Err(e),
                },
            }
        }
        Some(t) if !t.contains(':') && t.starts_with('$') => resolve_pane(st, ctx, Some(&format!("{t}:"))),
        _ => resolve_pane(st, ctx, target),
    }
}

fn resolve_session(st: &ServerState, ctx: Ctx, target: Option<&str>) -> Result<SessionId, String> {
    match target {
        None => Ok(ctx.sid),
        Some(t) => find_session(st, t.split(':').next().unwrap_or(t)),
    }
}

// ---------------------------------------------------------------------------
// Formats: see crate::format
// ---------------------------------------------------------------------------

/// Expand tmux format strings against `ctx`. Unknown variables expand to
/// nothing, as in tmux.
pub(super) fn expand(st: &ServerState, ctx: Ctx, fmt: &str) -> String {
    let Some(session) = st.sessions.get(&ctx.sid) else { return fmt.to_string() };
    let fctx = crate::format::FormatCtx {
        session,
        win: ctx.win,
        pane: ctx.pane,
        base_index: st.config.number(Some(&session.options), "base-index"),
        pane_base_index: st.config.number(Some(&session.windows[ctx.win].options), "pane-base-index"),
        global: &st.config.options,
        client_prefix: false,
    };
    crate::format::expand(&fctx, fmt)
}

// ---------------------------------------------------------------------------
// Execution
// ---------------------------------------------------------------------------

/// Run an existing `ClientMsg` handler as if sent by a client attached to
/// `ctx.sid` with `ctx` focused. With `restore`, the session's previous
/// active window and focus are put back afterwards (for commands like
/// `resize-pane -t` that act on a pane without selecting it).
fn via_msg(st: &mut ServerState, cs: &mut ClientState, ctx: Ctx, restore: bool, msg: ClientMsg) -> Result<Option<ServerMsg>, String> {
    let saved = {
        let s = st.sessions.get_mut(&ctx.sid).ok_or("session gone")?;
        let saved = (s.active_window, s.windows.get(ctx.win).map(|w| w.focused_pane));
        s.active_window = ctx.win;
        s.windows[ctx.win].focused_pane = ctx.pane;
        saved
    };
    let (cols, rows) = match cs.attached_session {
        Some(sid) if sid == ctx.sid => (cs.cols, cs.rows),
        _ => {
            let a = st.sessions[&ctx.sid].area;
            (a.0, a.1 + 1)
        }
    };
    let mut tmp = ClientState { attached_session: Some(ctx.sid), cols, rows, scroll_offset: 0, peer_pid: None, last_session: None, copy: None, pending_clipboard: None, prefix: false, seen_bell: (None, 0) };
    let reply = handle_message(st, &mut tmp, msg);

    if restore
        && let Some(s) = st.sessions.get_mut(&ctx.sid)
    {
        if saved.0 < s.windows.len() {
            s.active_window = saved.0;
        }
        if let (Some(f), Some(w)) = (saved.1, s.windows.get_mut(ctx.win))
            && w.panes.contains_key(&f)
        {
            w.focused_pane = f;
        }
    }
    match reply {
        ServerMsg::Error { msg } => Err(msg),
        ServerMsg::Render { .. } | ServerMsg::CommandResult { .. } => Ok(None),
        other => Ok(Some(other)),
    }
}

fn execute(st: &mut ServerState, cs: &mut ClientState, cmd: Command, out: &mut Outcome) -> Result<(), String> {
    if cmd.is_client_side() {
        return Err("this command only works from an attached client (key binding or prompt)".into());
    }
    // These don't need a session.
    match &cmd {
        Command::ListCommands => {
            out.output = command::COMMANDS
                .iter()
                .map(|(name, aliases, usage)| {
                    let alias = if aliases.is_empty() { String::new() } else { format!(" ({})", aliases.join(", ")) };
                    format!("{name}{alias} {usage}").trim_end().to_string()
                })
                .collect();
            return Ok(());
        }
        Command::ListSessions => {
            let mut list: Vec<_> = st.sessions.iter().collect();
            list.sort_by_key(|(id, _)| id.0);
            out.output = list
                .into_iter()
                .map(|(_, s)| format!("{}: {} windows", s.name, s.windows.len()))
                .collect();
            return Ok(());
        }
        Command::KillServer => {
            let reply = handle_message(st, cs, ClientMsg::KillServer);
            out.special = Some(reply);
            return Ok(());
        }
        Command::SetBuffer { name, append, rename, data } => {
            match (data, rename) {
                (Some(d), _) => {
                    st.buffers.set(name.as_deref(), d, *append);
                }
                (None, Some(to)) => st.buffers.rename(name.as_deref(), to)?,
                (None, None) => return Err("set-buffer: no data given".into()),
            }
            return Ok(());
        }
        Command::ListBuffers => {
            out.output = st
                .buffers
                .iter()
                .map(|b| format!("{}: {} bytes: \"{}\"", b.name, b.data.len(), crate::buffers::preview(&b.data, 50)))
                .collect();
            return Ok(());
        }
        Command::ShowBuffer { name } => {
            let b = st.buffers.get(name.as_deref()).ok_or("no buffer")?;
            out.output = b.data.lines().map(str::to_string).collect();
            return Ok(());
        }
        Command::DeleteBuffer { name } => {
            st.buffers.delete(name.as_deref()).ok_or("no buffer")?;
            return Ok(());
        }
        Command::SaveBuffer { name, append, path } => {
            let b = st.buffers.get(name.as_deref()).ok_or("no buffer")?;
            let path = expand_home(path);
            let mut f = std::fs::OpenOptions::new()
                .create(true)
                .write(true)
                .append(*append)
                .truncate(!*append)
                .open(&path)
                .map_err(|e| format!("{}: {e}", path.display()))?;
            std::io::Write::write_all(&mut f, b.data.as_bytes()).map_err(|e| e.to_string())?;
            return Ok(());
        }
        Command::LoadBuffer { name, path } => {
            let path = expand_home(path);
            let data = std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
            st.buffers.set(name.as_deref(), &data, false);
            return Ok(());
        }
        Command::BindKey { table, key, line, repeat } => {
            vtx_core::bindings::insert(&mut st.tables, table, key, line.clone(), *repeat, false);
            st.binding_revision = st.binding_revision.wrapping_add(1);
            return Ok(());
        }
        Command::UnbindKey { table, key } => {
            vtx_core::bindings::remove(&mut st.tables, table, key.as_deref());
            st.binding_revision = st.binding_revision.wrapping_add(1);
            return Ok(());
        }
        Command::ListKeys { table } => {
            for (name, entries) in &st.tables {
                if table.as_ref().is_some_and(|t| t != name) { continue; }
                for (key, b) in entries {
                    let repeat = if b.repeat { " -r" } else { "" };
                    let key = if key == ";" { "';'".into() } else { command::quote(key) };
                    // Nested separators must remain escaped when copied back
                    // into the prompt or a config file.
                    let line = command::tokenize(&b.line).map_or_else(|_| b.line.clone(), |commands| {
                        commands.iter().map(|argv| argv.iter().map(|arg| if arg == ";" { "';'".into() } else { command::quote(arg) }).collect::<Vec<_>>().join(" "))
                            .collect::<Vec<_>>().join(r" \; ")
                    });
                    out.output.push(format!("bind-key{repeat} -T {} {key} {line}", command::quote(name)));
                }
            }
            return Ok(());
        }
        Command::SetOption(change) if change.global || change.server || vtx_core::options::find(&change.name).is_some_and(|d| d.scope == vtx_core::options::Scope::Server) => {
            return set_option(st, None, change);
        }
        Command::ShowOptions { name, global, window, server, value_only, target } => {
            use vtx_core::options::{self, Scope};
            let scope = if *server { Scope::Server } else if *window { Scope::Window } else if let Some(name) = name {
                options::find(name).ok_or_else(|| format!("unknown option: {name}"))?.scope
            } else { Scope::Session };
            let ctx = if *global || scope == Scope::Server { None } else {
                Some(resolve_window(st, default_ctx(st, cs)?, target.as_deref())?)
            };
            for def in options::OPTIONS.iter().filter(|d| d.scope == scope && name.as_ref().is_none_or(|n| n == d.name)) {
                let local = ctx.map(|c| match scope {
                    Scope::Window => &st.sessions[&c.sid].windows[c.win].options,
                    _ => &st.sessions[&c.sid].options,
                });
                let v = st.config.option(local, def.name).expect("known option");
                out.output.push(if *value_only { v.to_string() } else { format!("{} {}", def.name, command::quote(&v.to_string())) });
            }
            if name.is_some() && out.output.is_empty() { return Err("unknown option in this scope".into()); }
            return Ok(());
        }
        _ => {}
    }

    let ctx = default_ctx(st, cs)?;
    let session_options = &st.sessions[&ctx.sid].options;
    let shell = st.config.string(Some(session_options), "default-shell");
    let default_command = st.config.string(Some(session_options), "default-command");
    let default_command = (!default_command.is_empty()).then_some(default_command);

    match cmd {
        Command::SetOption(change) => set_option(st, Some(ctx), &change)?,
        Command::SplitWindow { horizontal, detached, cwd, command, target } => {
            let t = resolve_pane(st, ctx, target.as_deref())?;
            let cwd = match cwd {
                Some(c) => Some(expand(st, t, &c)),
                // Default to the target pane's directory, which is what
                // nearly everyone configures tmux to do anyway.
                None => pane(st, t)?.read_cwd(),
            };
            let s = st.sessions.get_mut(&t.sid).ok_or("session gone")?;
            let (pc, pr) = {
                let g = &s.windows[t.win].panes[&t.pane].parser.grid;
                (g.cols, g.rows)
            };
            let (nc, nr) = if horizontal { (pc / 2, pr) } else { (pc, pr / 2) };
            let new_id = s.alloc_pane_id();
            let p = Pane::spawn_with(new_id, nc.max(1), nr.max(1), &shell, cwd.as_deref(), command.as_deref().or(default_command.as_deref()))
                .map_err(|e| e.to_string())?;
            let w = &mut s.windows[t.win];
            w.zoomed_pane = None;
            w.panes.insert(new_id, p);
            let dir = if horizontal { vtx_layout::SplitDir::Horizontal } else { vtx_layout::SplitDir::Vertical };
            w.layout.split(t.pane, new_id, dir);
            if !detached {
                w.focused_pane = new_id;
                s.active_window = t.win;
            }
            s.reflow(t.win);
            hook(st, cs, HookEvent::PaneCreate, t.sid, new_id);
        }
        Command::NewWindow { name, detached, cwd, command } => {
            let cwd = match cwd {
                Some(c) => Some(expand(st, ctx, &c)),
                None => pane(st, ctx).ok().and_then(|p| p.read_cwd()),
            };
            let s = st.sessions.get_mut(&ctx.sid).ok_or("session gone")?;
            let (cols, rows) = s.area;
            let new_id = s.alloc_pane_id();
            let p = Pane::spawn_with(new_id, cols, rows, &shell, cwd.as_deref(), command.as_deref().or(default_command.as_deref()))
                .map_err(|e| e.to_string())?;
            let default_name = command
                .as_deref()
                .and_then(|c| c.split_whitespace().next())
                .unwrap_or(&shell);
            let auto_name = name.is_none();
            let name = name.unwrap_or_else(|| basename(default_name));
            s.windows.push(Window {
                auto_name,
                name,
                layout: vtx_layout::LayoutNode::single(new_id),
                panes: HashMap::from([(new_id, p)]),
                focused_pane: new_id,
                zoomed_pane: None,
                popup: None,
                current_preset: None,
                options: Default::default(),
                alerts: Default::default(),
                gap: 0,
            });
            if !detached {
                s.active_window = s.windows.len() - 1;
            }
            hook(st, cs, HookEvent::WindowCreate, ctx.sid, new_id);
        }
        Command::KillPane { target } => {
            let t = resolve_pane(st, ctx, target.as_deref())?;
            let s = st.sessions.get_mut(&t.sid).ok_or("session gone")?;
            s.remove_pane(t.win, t.pane);
            if s.windows.is_empty() {
                st.sessions.remove(&t.sid);
            } else {
                s.reflow_active();
            }
            hook(st, cs, HookEvent::PaneClose, t.sid, t.pane);
        }
        Command::KillWindow { target } => {
            let t = resolve_window(st, ctx, target.as_deref())?;
            let s = st.sessions.get_mut(&t.sid).ok_or("session gone")?;
            s.remove_window(t.win);
            if s.windows.is_empty() {
                st.sessions.remove(&t.sid);
            } else {
                s.reflow_active();
            }
        }
        Command::KillSession { target } => {
            let sid = resolve_session(st, ctx, target.as_deref())?;
            st.sessions.remove(&sid);
        }
        Command::SelectPane { dir, last, target } => {
            let t = if last {
                resolve_pane(st, ctx, Some("!"))?
            } else {
                resolve_pane(st, ctx, target.as_deref())?
            };
            match dir {
                Some(dir) => {
                    via_msg(st, cs, t, false, ClientMsg::FocusDirection { dir })?;
                }
                None => {
                    let s = st.sessions.get_mut(&t.sid).ok_or("session gone")?;
                    s.active_window = t.win;
                    s.windows[t.win].focused_pane = t.pane;
                }
            }
        }
        Command::SelectWindow { target, next, previous, last } => {
            let spec = if next {
                Some("+".to_string())
            } else if previous {
                Some("-".to_string())
            } else if last {
                Some("!".to_string())
            } else {
                target
            };
            let t = resolve_window(st, ctx, spec.as_deref())?;
            let s = st.sessions.get_mut(&t.sid).ok_or("session gone")?;
            s.active_window = t.win;
        }
        Command::NextWindow => return execute(st, cs, Command::SelectWindow { target: None, next: true, previous: false, last: false }, out),
        Command::PreviousWindow => return execute(st, cs, Command::SelectWindow { target: None, next: false, previous: true, last: false }, out),
        Command::LastWindow => return execute(st, cs, Command::SelectWindow { target: None, next: false, previous: false, last: true }, out),
        Command::RenameWindow { target, name } => {
            let t = resolve_window(st, ctx, target.as_deref())?;
            let name = expand(st, t, &name);
            let w = &mut st.sessions.get_mut(&t.sid).ok_or("session gone")?.windows[t.win];
            // An empty name hands naming back to automatic-rename.
            w.auto_name = name.is_empty();
            w.name = name;
        }
        Command::RenameSession { target, name } => {
            let sid = resolve_session(st, ctx, target.as_deref())?;
            let name = expand(st, ctx, &name);
            if name.is_empty() || name.contains(':') || name.contains('.') {
                return Err(format!("bad session name: {name}"));
            }
            if st.sessions.iter().any(|(id, s)| *id != sid && s.name == name) {
                return Err(format!("duplicate session: {name}"));
            }
            st.sessions.get_mut(&sid).ok_or("session gone")?.name = name;
        }
        Command::ResizePane { target, dir, amount, zoom } => {
            let t = resolve_pane(st, ctx, target.as_deref())?;
            if zoom {
                via_msg(st, cs, t, false, ClientMsg::ZoomPane)?;
            }
            if let Some(dir) = dir {
                via_msg(st, cs, t, true, ClientMsg::ResizePane { dir, amount })?;
            }
        }
        Command::SwapPane { dir } => {
            via_msg(st, cs, ctx, false, ClientMsg::SwapPane { dir })?;
        }
        Command::SelectLayout { preset, next } => {
            let msg = match preset {
                Some(preset) => ClientMsg::SelectLayout { preset },
                None if next => ClientMsg::LayoutCycle,
                None => return Ok(()),
            };
            via_msg(st, cs, ctx, false, msg)?;
        }
        Command::SendKeys { copy_command: true, keys, repeat, .. } => {
            let (cmd, arg) = keys.split_first().ok_or("send-keys -X: missing command")?;
            if arg.is_empty() && matches!(cmd.as_str(), "search-forward" | "search-backward") {
                if cs.copy.is_none() { return Err("not in copy mode".into()); }
                out.special = Some(ServerMsg::CopySearch { backward: cmd == "search-backward" });
            } else {
                let arg = (!arg.is_empty()).then(|| arg.join(" "));
                copy_command(st, cs, cmd, arg.as_deref(), repeat)?;
            }
        }
        Command::CopyMode { page_up, exit_at_bottom } => {
            let sid = cs.attached_session.ok_or("copy-mode needs an attached client (key binding or prompt)")?;
            let s = st.sessions.get(&sid).ok_or("session gone")?;
            let w = s.active_window();
            let id = w.focused_pane;
            let grid = &w.panes.get(&id).ok_or("pane gone")?.parser.grid;
            if cs.copy.as_ref().is_none_or(|c| c.pane != id) {
                cs.copy = Some(crate::copy_mode::CopyMode::new(id, grid, exit_at_bottom));
            }
            cs.scroll_offset = 0;
            if page_up {
                copy_command(st, cs, "page-up", None, None)?;
            }
        }
        Command::SendKeys { target, literal, keys, .. } => {
            let t = resolve_pane(st, ctx, target.as_deref())?;
            let p = pane_mut(st, t)?;
            let app_cursor = p.parser.grid.application_cursor_keys;
            let mut data = Vec::new();
            for k in &keys {
                if literal {
                    data.extend_from_slice(k.as_bytes());
                } else {
                    data.extend(command::key_bytes(k, app_cursor));
                }
            }
            p.write_input(&data).map_err(|e| e.to_string())?;
            // Like tmux, send-keys honours synchronize-panes.
            let global = &st.config.options;
            if let Some(w) = st.sessions.get_mut(&t.sid).and_then(|s| s.windows.get_mut(t.win)) {
                for id in w.input_targets(t.pane, global).into_iter().skip(1) {
                    if let Some(p) = w.panes.get_mut(&id) {
                        let _ = p.write_input(&data);
                    }
                }
            }
        }
        Command::SendPrefix { target } => {
            let t = resolve_pane(st, ctx, target.as_deref())?;
            let key = st.config.string(Some(&st.sessions[&t.sid].options), "prefix");
            let data = command::key_bytes(&key, false);
            pane_mut(st, t)?.write_input(&data).map_err(|e| e.to_string())?;
        }
        Command::PasteBuffer { name, target, delete, bracketed, raw } => {
            let t = resolve_pane(st, ctx, target.as_deref())?;
            let text = st.buffers.get(name.as_deref()).ok_or("no buffer")?.data.clone();
            // Like tmux: newlines become carriage returns (what Enter
            // sends) unless -r, and -p brackets the paste when the program
            // asked for bracketed paste.
            let text = if raw { text } else { text.replace("\r\n", "\r").replace('\n', "\r") };
            pane(st, t)?;
            let global = &st.config.options;
            let w = st.sessions.get_mut(&t.sid).and_then(|s| s.windows.get_mut(t.win)).ok_or("window gone")?;
            // With synchronize-panes the paste reaches every pane, each
            // bracketed only if its own program asked for that.
            for id in w.input_targets(t.pane, global) {
                let Some(p) = w.panes.get_mut(&id) else { continue };
                let mut data = Vec::with_capacity(text.len() + 12);
                let bracket = bracketed && p.parser.grid.bracketed_paste;
                if bracket {
                    data.extend_from_slice(b"\x1b[200~");
                }
                data.extend_from_slice(text.as_bytes());
                if bracket {
                    data.extend_from_slice(b"\x1b[201~");
                }
                let r = p.write_input(&data).map_err(|e| e.to_string());
                if id == t.pane {
                    r?;
                }
            }
            if delete {
                st.buffers.delete(name.as_deref());
            }
        }
        Command::DisplayMessage { target, print, message } => {
            let t = resolve_pane(st, ctx, target.as_deref())?;
            let text = expand(st, t, &message);
            if print || cs.attached_session.is_none() {
                out.output.push(text);
            } else {
                st.sessions.get_mut(&t.sid).ok_or("session gone")?.show_message(text);
            }
        }
        Command::RunShell { command, background } => {
            let cmdline = expand(st, ctx, &command);
            let cwd = pane(st, ctx).ok().and_then(|p| p.read_cwd());
            let tx = st.shell_results_tx.clone();
            let sid = ctx.sid;
            // Never block the event loop (and every other client) on a
            // user command: run it on its own thread and post the result.
            std::thread::spawn(move || {
                let mut c = std::process::Command::new("/bin/sh");
                c.arg("-c").arg(&cmdline).stdin(std::process::Stdio::null());
                if let Some(cwd) = cwd {
                    c.current_dir(cwd);
                }
                let msg = match c.output() {
                    Ok(o) => {
                        let text = String::from_utf8_lossy(&o.stdout);
                        let last = text.lines().rev().find(|l| !l.trim().is_empty()).map(str::to_string);
                        match (last, o.status.code()) {
                            (_, Some(code)) if code != 0 => format!("'{cmdline}' returned {code}"),
                            (Some(l), _) => l,
                            (None, _) => String::new(),
                        }
                    }
                    Err(e) => format!("run-shell: {e}"),
                };
                if !background && !msg.is_empty() {
                    let _ = tx.send((sid, msg));
                }
            });
        }
        Command::SourceFile { path } => {
            if let Some(reply) = via_msg(st, cs, ctx, false, ClientMsg::SourceConfig { path })? {
                out.special = Some(reply);
            }
        }
        Command::RespawnPane { target } => {
            let t = resolve_pane(st, ctx, target.as_deref())?;
            let (cols, rows, cwd) = {
                let p = pane(st, t)?;
                (p.parser.grid.cols, p.parser.grid.rows, p.read_cwd())
            };
            // Spawn first so a failure leaves the old pane in place.
            let fresh = Pane::spawn_with(t.pane, cols, rows, &shell, cwd.as_deref(), None)
                .map_err(|e| e.to_string())?;
            let s = st.sessions.get_mut(&t.sid).ok_or("session gone")?;
            s.windows[t.win].panes.insert(t.pane, fresh);
        }
        Command::DisplayPopup { command, close } => {
            let msg = if close { ClientMsg::ClosePopup } else { ClientMsg::PopupPane { command } };
            via_msg(st, cs, ctx, false, msg)?;
        }
        Command::ListWindows { target } => {
            let sid = resolve_session(st, ctx, target.as_deref())?;
            let s = &st.sessions[&sid];
            let base = st.config.number(Some(&s.options), "base-index");
            out.output = s
                .windows
                .iter()
                .enumerate()
                .map(|(i, w)| {
                    let flag = if i == s.active_window { "*" } else if Some(i) == s.last_window { "-" } else { "" };
                    format!("{}: {}{flag} ({} panes)", s.window_number(i, base), w.name, w.layout.pane_ids().len())
                })
                .collect();
        }
        Command::ListPanes { target } => {
            let t = resolve_window(st, ctx, target.as_deref())?;
            let w = &st.sessions[&t.sid].windows[t.win];
            let base = st.config.number(Some(&w.options), "pane-base-index");
            out.output = w
                .layout
                .pane_ids()
                .iter()
                .enumerate()
                .filter_map(|(i, id)| {
                    let p = w.panes.get(id)?;
                    let active = if *id == w.focused_pane { " (active)" } else { "" };
                    Some(format!(
                        "{}: [{}x{}] %{} {}{active}",
                        i + base,
                        p.parser.grid.cols,
                        p.parser.grid.rows,
                        id.0,
                        p.current_command().unwrap_or_default()
                    ))
                })
                .collect();
        }
        Command::BreakPane { detached, name, source } => {
            let src = resolve_pane(st, ctx, source.as_deref())?;
            let s = st.sessions.get_mut(&src.sid).ok_or("session gone")?;
            if s.windows[src.win].layout.pane_ids().len() < 2 {
                return Err("can't break with only one pane".into());
            }
            let (pane, _) = s.take_pane(src.win, src.pane).ok_or("pane gone")?;
            let auto_name = name.is_none();
            let name = name.unwrap_or_else(|| pane.current_command().unwrap_or_else(|| basename(&shell)));
            let id = pane.id;
            s.windows.push(Window {
                auto_name,
                name,
                layout: vtx_layout::LayoutNode::single(id),
                panes: HashMap::from([(id, pane)]),
                focused_pane: id,
                zoomed_pane: None,
                popup: None,
                current_preset: None,
                options: Default::default(),
                alerts: Default::default(),
                gap: 0,
            });
            let new_win = s.windows.len() - 1;
            if !detached {
                s.active_window = new_win;
            }
            s.reflow(src.win);
            s.reflow(new_win);
        }
        Command::JoinPane { horizontal, detached, source, target } => {
            if source.is_none() && target.is_none() {
                return Err("join-pane: give a source (-s) or target (-t)".into());
            }
            let src = resolve_pane(st, ctx, source.as_deref())?;
            let mut dst = resolve_pane(st, ctx, target.as_deref())?;
            if src == dst {
                return Err("source and target panes must be different".into());
            }
            let s = st.sessions.get_mut(&src.sid).ok_or("session gone")?;
            let (mut pane, window_removed) = s.take_pane(src.win, src.pane).ok_or("pane gone")?;
            if window_removed && src.sid == dst.sid && src.win < dst.win {
                dst.win -= 1;
            }
            if s.windows.is_empty() {
                st.sessions.remove(&src.sid);
            } else if !window_removed {
                s.reflow(src.win);
            }
            let d = st.sessions.get_mut(&dst.sid).ok_or("target session gone")?;
            if src.sid != dst.sid {
                pane = d.adopt_pane(pane);
            }
            let id = pane.id;
            let w = d.windows.get_mut(dst.win).ok_or("target window gone")?;
            w.zoomed_pane = None;
            w.panes.insert(id, pane);
            let dir = if horizontal { vtx_layout::SplitDir::Horizontal } else { vtx_layout::SplitDir::Vertical };
            w.layout.split(dst.pane, id, dir);
            if !detached {
                w.focused_pane = id;
                d.active_window = dst.win;
            }
            d.reflow(dst.win);
        }
        Command::MoveWindow { renumber: true, target, .. } => {
            // `move-window -r`: close the numbering gaps in a session.
            let sid = resolve_session(st, ctx, target.as_deref())?;
            for w in &mut st.sessions.get_mut(&sid).ok_or("session gone")?.windows {
                w.gap = 0;
            }
        }
        Command::MoveWindow { source, target, .. } => {
            let src = resolve_window(st, ctx, source.as_deref())?;
            // Destination: "session:index", "session:", "index", or "session".
            let (dst_sid, dst_idx) = match target.as_deref() {
                None => return Err("move-window: give a target (-t)".into()),
                Some(t) => match t.split_once(':') {
                    Some((sess, idx)) => {
                        let sid = if sess.is_empty() { src.sid } else { find_session(st, sess)? };
                        (sid, idx.parse::<usize>().ok())
                    }
                    None => match t.parse::<usize>() {
                        Ok(i) => (src.sid, Some(i)),
                        Err(_) => (find_session(st, t)?, None),
                    },
                },
            };
            // The destination is a window number; turn it into a list slot.
            let slot = |s: &Session, n: usize| {
                let base = st.config.number(Some(&s.options), "base-index");
                s.window_numbers(base).iter().position(|x| *x >= n).unwrap_or(s.windows.len())
            };
            let dst_idx = match (dst_idx, st.sessions.get(&dst_sid)) {
                (Some(n), Some(d)) => Some(slot(d, n)),
                _ => None,
            };
            if dst_sid == src.sid {
                let s = st.sessions.get_mut(&src.sid).ok_or("session gone")?;
                let to = dst_idx.unwrap_or(s.windows.len() - 1).min(s.windows.len() - 1);
                move_window_within(s, src.win, to);
            } else {
                let s = st.sessions.get_mut(&src.sid).ok_or("session gone")?;
                let win = s.remove_window(src.win).ok_or("window gone")?;
                if s.windows.is_empty() {
                    st.sessions.remove(&src.sid);
                }
                let d = st.sessions.get_mut(&dst_sid).ok_or("target session gone")?;
                let mut win = d.adopt_window(win);
                win.gap = 0;
                let at = dst_idx.unwrap_or(d.windows.len()).min(d.windows.len());
                d.windows.insert(at, win);
                // Keep the destination's current window current.
                if at <= d.active_window && d.windows.len() > 1 {
                    d.active_window += 1;
                }
                d.reflow(at);
            }
        }
        Command::SwapWindow { source, target } => {
            let a = resolve_window(st, ctx, source.as_deref())?;
            let b = resolve_window(st, ctx, Some(target.as_deref().ok_or("swap-window: give a target (-t)")?))?;
            if a.sid != b.sid {
                return Err("swap-window across sessions isn't supported yet".into());
            }
            let s = st.sessions.get_mut(&a.sid).ok_or("session gone")?;
            s.windows.swap(a.win, b.win);
            // Numbers belong to the slots, not the windows.
            let (ga, gb) = (s.windows[a.win].gap, s.windows[b.win].gap);
            s.windows[a.win].gap = gb;
            s.windows[b.win].gap = ga;
            // The current window follows the swap, as in tmux.
            if s.active_window == a.win {
                s.active_window = b.win;
            } else if s.active_window == b.win {
                s.active_window = a.win;
            }
        }
        Command::NewSession { name, detached, window_name, cwd, command } => {
            if let Some(n) = &name
                && st.sessions.values().any(|s| &s.name == n)
            {
                return Err(format!("duplicate session: {n}"));
            }
            let (cols, total_rows) = if cs.attached_session.is_some() { (cs.cols, cs.rows) } else { (80, 24) };
            let rows = super::pane_rows(&st.config, &Default::default(), total_rows);
            let shell = st.config.string(None, "default-shell");
            let configured = st.config.string(None, "default-command");
            let command = command.or_else(|| (!configured.is_empty()).then_some(configured));
            let cwd = cwd.map(|c| expand(st, ctx, &c));
            while st.sessions.contains_key(&SessionId(st.next_session_id)) {
                st.next_session_id += 1;
            }
            let sid = SessionId(st.next_session_id);
            st.next_session_id += 1;
            let name = name.unwrap_or_else(|| format!("vtx-{}", sid.0));
            let pane = Pane::spawn_with(PaneId(0), cols, rows, &shell, cwd.as_deref(), command.as_deref())
                .map_err(|e| e.to_string())?;
            let mut session = Session::new(sid, name, pane);
            session.area = (cols, rows);
            session.windows[0].auto_name = window_name.is_none();
            session.windows[0].name = window_name.unwrap_or_else(|| {
                basename(command.as_deref().and_then(|c| c.split_whitespace().next()).unwrap_or(&shell))
            });
            st.sessions.insert(sid, session);
            hook(st, cs, HookEvent::SessionCreate, sid, PaneId(0));
            if !detached && cs.attached_session.is_some() {
                switch_to(st, cs, sid);
            }
        }
        Command::SwitchClient { target, next, previous, last, table } => {
            let current = cs.attached_session.ok_or("switch-client needs an attached client (key binding or prompt)")?;
            if let Some(table) = table {
                if !st.tables.contains_key(&table) { return Err(format!("unknown key table: {table}")); }
                out.special = Some(ServerMsg::KeyTable { table });
                if target.is_none() && !next && !previous && !last { return Ok(()); }
            }
            let mut ids: Vec<SessionId> = st.sessions.keys().copied().collect();
            ids.sort_by_key(|s| s.0);
            let pos = ids.iter().position(|s| *s == current).unwrap_or(0);
            let sid = if next {
                ids[(pos + 1) % ids.len()]
            } else if previous {
                ids[(pos + ids.len() - 1) % ids.len()]
            } else if last {
                cs.last_session.filter(|s| st.sessions.contains_key(s)).ok_or("no last session")?
            } else {
                let t = target.as_deref().ok_or("switch-client: give a target (-t)")?;
                let t = resolve_window(st, ctx, Some(&if t.contains(':') || t.starts_with('%') { t.to_string() } else { format!("{t}:") }))?;
                let s = st.sessions.get_mut(&t.sid).ok_or("session gone")?;
                s.active_window = t.win;
                s.windows[t.win].focused_pane = t.pane;
                t.sid
            };
            switch_to(st, cs, sid);
        }
        Command::Widget { kind } => {
            via_msg(st, cs, ctx, false, ClientMsg::Widget { kind })?;
        }
        Command::SetTheme { name } => {
            if let Some(reply) = via_msg(st, cs, ctx, false, ClientMsg::SwitchTheme { name })? {
                out.special = Some(reply);
            }
        }
        Command::BindKey { .. } | Command::UnbindKey { .. } | Command::ListKeys { .. } | Command::ShowOptions { .. }
        | Command::ListCommands
        | Command::ListSessions
        | Command::KillServer
        | Command::SetBuffer { .. }
        | Command::ListBuffers
        | Command::ShowBuffer { .. }
        | Command::DeleteBuffer { .. }
        | Command::SaveBuffer { .. }
        | Command::LoadBuffer { .. } => unreachable!("handled above"),
        Command::DetachClient
        | Command::CommandPrompt { .. }
        | Command::ChooseTree { .. }
        | Command::ChooseBuffer
        | Command::FindPrompt
        | Command::ShowSettings => unreachable!("client-side"),
    }
    Ok(())
}

/// Run a copy-mode command (`send-keys -X ...`) for this client, acting on
/// the outcome: copies go to a new paste buffer and the client's clipboard.
/// Run a `send-keys -X` command in the client's copy mode, `repeat` times
/// (`-N`), or as many as the count typed before it (`5j`).
pub(super) fn copy_command(st: &mut ServerState, cs: &mut ClientState, cmd: &str, arg: Option<&str>, repeat: Option<u32>) -> Result<(), String> {
    let sid = cs.attached_session.ok_or("not attached")?;
    let cm = cs.copy.as_mut().ok_or("not in copy mode")?;
    let grid = st
        .sessions
        .get(&sid)
        .map(|s| s.active_window())
        .and_then(|w| w.panes.get(&cm.pane))
        .map(|p| &p.parser.grid);
    let Some(grid) = grid else {
        cs.copy = None;
        return Err("copy-mode pane is gone".into());
    };
    use crate::copy_mode::Outcome;
    let typed = cm.take_count();
    match cm.apply_n(grid, cmd, arg, repeat.unwrap_or(typed))? {
        Outcome::Stay => {}
        Outcome::Exit => cs.copy = None,
        Outcome::Copy { text, exit } => {
            st.buffers.set(None, &text, false);
            cs.pending_clipboard = Some(text);
            if exit {
                cs.copy = None;
            }
        }
        Outcome::Message(m) => {
            if let Some(s) = st.sessions.get_mut(&sid) {
                s.show_message(m);
            }
        }
    }
    Ok(())
}

/// Attach the client to another session, sized to the client's terminal.
/// `set-option` / `set-window-option` for the options in
/// `vtx_core::options`: on the target window or session, or globally with
/// `-g` (`ctx` is None then).
fn set_option(st: &mut ServerState, ctx: Option<Ctx>, change: &command::SetOption) -> Result<(), String> {
    use vtx_core::options::{self, Scope};
    let mut change_option = || -> Result<(), String> {
        let def = options::find(&change.name).ok_or_else(|| format!("unknown option: {}", change.name))?;
        if (change.window && def.scope != Scope::Window) || (change.server && def.scope != Scope::Server) {
            return Err(format!("option {} does not belong to this scope", change.name));
        }
        if let Some(ctx) = ctx {
            let t = resolve_window(st, ctx, change.target.as_deref())?;
            let s = st.sessions.get_mut(&t.sid).ok_or("session gone")?;
            let local = match def.scope {
                Scope::Window => &mut s.windows[t.win].options,
                Scope::Session => &mut s.options,
                Scope::Server => unreachable!(),
            };
            options::update(local, Some(&st.config.options), change)
        } else {
            options::update(&mut st.config.options, None, change)
        }
    };
    match change_option() {
        Ok(()) => {
            st.binding_revision = st.binding_revision.wrapping_add(1);
            Ok(())
        }
        Err(_) if change.quiet => Ok(()),
        Err(e) => Err(e),
    }
}

fn switch_to(st: &mut ServerState, cs: &mut ClientState, sid: SessionId) {
    if cs.attached_session == Some(sid) {
        return;
    }
    cs.copy = None;
    cs.last_session = cs.attached_session;
    cs.attached_session = Some(sid);
    cs.scroll_offset = 0;
    if let Some(s) = st.sessions.get_mut(&sid) {
        s.area = (cs.cols, super::pane_rows(&st.config, &s.options, cs.rows));
        s.reflow_active();
    }
}

/// Move window `from` to position `to` in the same session, keeping the
/// active and last windows pointing at the same windows.
fn move_window_within(s: &mut Session, from: usize, to: usize) {
    let mut order: Vec<usize> = (0..s.windows.len()).collect();
    let moved = order.remove(from);
    order.insert(to, moved);
    let gaps: Vec<usize> = s.windows.iter().map(|w| w.gap).collect();
    let mut old: Vec<Option<Window>> = std::mem::take(&mut s.windows).into_iter().map(Some).collect();
    s.windows = order.iter().map(|i| old[*i].take().expect("each index once")).collect();
    // Numbers belong to the slots, not the windows.
    for (w, gap) in s.windows.iter_mut().zip(gaps) {
        w.gap = gap;
    }
    fn new_pos(order: &[usize], i: usize) -> usize {
        order.iter().position(|o| *o == i).unwrap_or(0)
    }
    s.active_window = new_pos(&order, s.active_window);
    s.last_window = s.last_window.map(|i| new_pos(&order, i));
}

fn pane(st: &ServerState, ctx: Ctx) -> Result<&Pane, String> {
    st.sessions
        .get(&ctx.sid)
        .and_then(|s| s.windows.get(ctx.win))
        .and_then(|w| w.panes.get(&ctx.pane))
        .ok_or_else(|| "pane gone".to_string())
}

fn pane_mut(st: &mut ServerState, ctx: Ctx) -> Result<&mut Pane, String> {
    st.sessions
        .get_mut(&ctx.sid)
        .and_then(|s| s.windows.get_mut(ctx.win))
        .and_then(|w| w.panes.get_mut(&ctx.pane))
        .ok_or_else(|| "pane gone".to_string())
}

fn expand_home(path: &str) -> std::path::PathBuf {
    match path.strip_prefix("~/") {
        Some(rest) => std::path::PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(rest),
        None => std::path::PathBuf::from(path),
    }
}

fn basename(path: &str) -> String {
    path.rsplit('/').next().unwrap_or(path).to_string()
}

fn hook(st: &mut ServerState, cs: &mut ClientState, event: HookEvent, sid: SessionId, pane: PaneId) {
    let actions = st.plugins.dispatch_hook(event, &HookContext {
        pane_id: Some(pane.0),
        session_id: Some(sid.0),
        ..Default::default()
    });
    process_plugin_actions(st, cs, actions);
}

#[cfg(test)]
mod tests {
    use super::*;
    use vtx_core::config::Config;

    /// A server with session "main": window 0 holds panes %1 and %2 (split
    /// side by side), window 1 holds pane %3. Panes run `cat` so they stay up.
    fn setup() -> (ServerState, ClientState) {
        let mut st = ServerState::new(Config::default());
        st.config.default_shell = "/bin/sh".into();
        let p1 = Pane::spawn(PaneId(1), 80, 23, "/bin/cat").unwrap();
        let mut s = Session::new(SessionId(0), "main".into(), p1);
        s.area = (80, 23);
        s.split_pane(PaneId(1), vtx_layout::SplitDir::Horizontal, "/bin/cat", 40, 23).unwrap();
        let p3 = Pane::spawn(PaneId(3), 80, 23, "/bin/cat").unwrap();
        // split_pane allocated %2; keep the allocator ahead of %3.
        assert_eq!(s.alloc_pane_id(), PaneId(3));
        s.windows.push(Window {
            name: "logs".into(),
            layout: vtx_layout::LayoutNode::single(PaneId(3)),
            panes: HashMap::from([(PaneId(3), p3)]),
            focused_pane: PaneId(3),
            zoomed_pane: None,
            popup: None,
            current_preset: None,
            options: Default::default(),
            alerts: Default::default(),
            gap: 0,
            auto_name: false,
        });
        s.windows[0].name = "code".into();
        s.windows[0].auto_name = false;
        s.windows[0].focused_pane = PaneId(1);
        st.sessions.insert(SessionId(0), s);
        st.next_session_id = 1;
        let cs = ClientState { attached_session: Some(SessionId(0)), cols: 80, rows: 24, scroll_offset: 0, peer_pid: None, last_session: None, copy: None, pending_clipboard: None, prefix: false, seen_bell: (None, 0) };
        (st, cs)
    }

    fn ok(st: &mut ServerState, cs: &mut ClientState, line: &str) -> Vec<String> {
        match run(st, cs, line) {
            ServerMsg::CommandResult { output, error: None } => output,
            other => panic!("{line}: {other:?}"),
        }
    }

    fn err(st: &mut ServerState, cs: &mut ClientState, line: &str) -> String {
        match run(st, cs, line) {
            ServerMsg::CommandResult { error: Some(e), .. } => e,
            other => panic!("{line}: expected error, got {other:?}"),
        }
    }

    #[test]
    fn live_bindings_and_copy_table() {
        let (mut st, mut cs) = setup();
        assert!(ok(&mut st, &mut cs, "list-keys -T prefix").iter().any(|s| s == "bind-key -T prefix c new-window"));
        ok(&mut st, &mut cs, "unbind -a ; bind -nr M-S-x display-message rebound");
        assert!(ok(&mut st, &mut cs, "list-keys -T prefix").is_empty());
        assert_eq!(st.tables["root"]["M-X"].line, "display-message rebound");
        ok(&mut st, &mut cs, "copy-mode ; bind -T copy-mode-vi y send-keys -X cursor-up");
        handle_message(&mut st, &mut cs, ClientMsg::CopyKey { key: "y".into(), mouse: None });
        assert!(cs.copy.is_some());
        ok(&mut st, &mut cs, "bind -T copy-mode-vi y send-keys -X cancel");
        handle_message(&mut st, &mut cs, ClientMsg::CopyKey { key: "y".into(), mouse: None });
        assert!(cs.copy.is_none());
    }

    #[test]
    fn renumber_windows_off_keeps_gaps() {
        let (mut st, mut cs) = setup();
        ok(&mut st, &mut cs, "set -g base-index 1 ; new-window -d -n third ; new-window -d -n fourth");
        ok(&mut st, &mut cs, "set -g renumber-windows off ; kill-window -t 2");
        let list = ok(&mut st, &mut cs, "list-windows");
        assert_eq!(list.iter().map(|l| l.split(':').next().unwrap()).collect::<Vec<_>>(), ["1", "3", "4"]);
        // Targets use the numbers, gaps included.
        ok(&mut st, &mut cs, "select-window -t 3");
        assert_eq!(st.sessions[&SessionId(0)].active_window, 1);
        assert!(err(&mut st, &mut cs, "select-window -t 2").contains("can't find window"));
        // A new window goes after the last number; the first one leaving
        // keeps the rest in place.
        ok(&mut st, &mut cs, "new-window -d -n fifth ; kill-window -t 1");
        assert_eq!(st.sessions[&SessionId(0)].window_numbers(1), [3, 4, 5]);
        // move-window -r closes the gaps; turning renumbering on does too.
        ok(&mut st, &mut cs, "move-window -r");
        assert_eq!(st.sessions[&SessionId(0)].window_numbers(1), [1, 2, 3]);
        ok(&mut st, &mut cs, "kill-window -t 2 ; set -g renumber-windows on");
        assert_eq!(st.sessions[&SessionId(0)].window_numbers(1), [1, 2]);
    }

    #[test]
    fn copy_mode_counts_mouse_and_emacs_table() {
        let (mut st, mut cs) = setup();
        let key = |st: &mut ServerState, cs: &mut ClientState, k: &str, mouse| {
            handle_message(st, cs, ClientMsg::CopyKey { key: k.into(), mouse });
        };
        let indicator = |st: &ServerState, cs: &ClientState| {
            let cm = cs.copy.as_ref().unwrap();
            cm.indicator(&st.sessions[&SessionId(0)].windows[0].panes[&cm.pane].parser.grid)
        };
        ok(&mut st, &mut cs, "copy-mode");
        key(&mut st, &mut cs, "1", None);
        key(&mut st, &mut cs, "2", None);
        assert!(indicator(&st, &cs).contains("(repeat: 12)"));
        key(&mut st, &mut cs, "k", None);
        assert!(!indicator(&st, &cs).contains("repeat"), "the motion used the count");
        // Unbound keys drop a pending count too.
        key(&mut st, &mut cs, "3", None);
        key(&mut st, &mut cs, "F7", None);
        assert!(!indicator(&st, &cs).contains("repeat"));
        // Dragging selects from the press point; releasing copies and exits.
        key(&mut st, &mut cs, "MouseDown1Pane", Some((0, 0)));
        key(&mut st, &mut cs, "MouseDrag1Pane", Some((0, 0)));
        assert!(indicator(&st, &cs).contains("VISUAL"));
        key(&mut st, &mut cs, "MouseDragMove1Pane", Some((3, 0)));
        key(&mut st, &mut cs, "MouseDragEnd1Pane", Some((3, 0)));
        assert!(cs.copy.is_none());
        assert!(cs.pending_clipboard.is_some());
        // mode-keys emacs switches to the copy-mode table.
        ok(&mut st, &mut cs, "setw -g mode-keys emacs ; copy-mode");
        key(&mut st, &mut cs, "C-Space", None);
        assert!(indicator(&st, &cs).contains("VISUAL"));
        key(&mut st, &mut cs, "C-g", None);
        assert!(!indicator(&st, &cs).contains("VISUAL"));
        key(&mut st, &mut cs, "q", None);
        assert!(cs.copy.is_none());
    }

    #[test]
    fn send_keys_n_repeats_copy_commands() {
        assert!(matches!(command::parse("send -N 3 -X cursor-up").unwrap()[0], Command::SendKeys { repeat: Some(3), .. }));
        assert!(command::parse("send -N x -X cursor-up").is_err());
    }

    #[test]
    fn show_options_resolves_scope_and_inheritance() {
        let (mut st, mut cs) = setup();
        ok(&mut st, &mut cs, "set -g status-left base ; set -a status-left '-local' ; set -o status-left ignored");
        assert_eq!(ok(&mut st, &mut cs, "show -v status-left"), ["base-local"]);
        assert_eq!(ok(&mut st, &mut cs, "show -gv status-left"), ["base"]);
        ok(&mut st, &mut cs, "setw -t 1 synchronize-panes on ; set -s escape-time 20");
        assert_eq!(ok(&mut st, &mut cs, "show -w -t 1 synchronize-panes"), ["synchronize-panes on"]);
        assert_eq!(ok(&mut st, &mut cs, "show -sv escape-time"), ["20"]);
        ok(&mut st, &mut cs, "set -u status-left");
        assert_eq!(ok(&mut st, &mut cs, "show -v status-left"), ["base"]);
    }

    #[test]
    fn targets_resolve() {
        let (st, _) = setup();
        let ctx = Ctx { sid: SessionId(0), win: 0, pane: PaneId(1) };
        let r = |t: &str| resolve_pane(&st, ctx, Some(t));
        assert_eq!(r("%3").unwrap(), Ctx { sid: SessionId(0), win: 1, pane: PaneId(3) });
        assert_eq!(r("1").unwrap().pane, PaneId(2));
        assert_eq!(r("+").unwrap().pane, PaneId(2));
        assert_eq!(r("main:1").unwrap().win, 1);
        assert_eq!(r(":logs").unwrap().pane, PaneId(3));
        assert_eq!(r("main:0.1").unwrap().pane, PaneId(2));
        assert_eq!(r("main").unwrap().win, 0);
        assert!(r("%9").is_err());
        assert!(r("nope").is_err());
        assert_eq!(resolve_window(&st, ctx, Some("1")).unwrap().win, 1);
        assert_eq!(resolve_window(&st, ctx, Some("logs")).unwrap().win, 1);
    }

    #[test]
    fn formats_expand() {
        let (st, _) = setup();
        let ctx = Ctx { sid: SessionId(0), win: 0, pane: PaneId(2) };
        assert_eq!(expand(&st, ctx, "#S:#I.#P #{window_name} #{pane_id} ##"), "main:0.1 code %2 #");
        assert_eq!(expand(&st, ctx, "#{?window_zoomed_flag,Z,-}#{?pane_index,second,first}"), "-second");
        assert_eq!(expand(&st, ctx, "[#{nope}]"), "[]");
        assert_eq!(expand(&st, ctx, "#{pane_current_command}"), "cat");
    }

    #[test]
    fn window_commands() {
        let (mut st, mut cs) = setup();
        ok(&mut st, &mut cs, "select-window -t 1");
        assert_eq!(st.sessions[&SessionId(0)].active_window, 1);
        ok(&mut st, &mut cs, "last-window");
        assert_eq!(st.sessions[&SessionId(0)].active_window, 0);
        ok(&mut st, &mut cs, "rename-window -t 1 'build #I'");
        assert_eq!(st.sessions[&SessionId(0)].windows[1].name, "build 1");
        assert_eq!(ok(&mut st, &mut cs, "lsw"), vec!["0: code* (2 panes)", "1: build 1- (1 panes)"]);
        ok(&mut st, &mut cs, "kill-window -t 1");
        assert_eq!(st.sessions[&SessionId(0)].windows.len(), 1);
        assert_eq!(err(&mut st, &mut cs, "select-window -t 5"), "can't find window: 5");
    }

    #[test]
    fn split_and_kill_panes() {
        let (mut st, mut cs) = setup();
        ok(&mut st, &mut cs, "split-window -v -t %2 ; select-pane -t %1");
        let w = &st.sessions[&SessionId(0)].windows[0];
        assert_eq!(w.layout.pane_ids().len(), 3);
        assert_eq!(w.focused_pane, PaneId(1));
        // Sizes follow the layout: %2 and the new pane share the right half.
        assert_eq!(w.panes[&PaneId(2)].parser.grid.rows + w.panes[&PaneId(4)].parser.grid.rows + 1, 23);
        ok(&mut st, &mut cs, "kill-pane -t %4");
        assert_eq!(st.sessions[&SessionId(0)].windows[0].layout.pane_ids(), vec![PaneId(1), PaneId(2)]);
    }

    #[test]
    fn send_keys_reaches_the_pane() {
        let (mut st, mut cs) = setup();
        ok(&mut st, &mut cs, "send-keys -t %3 'hello vtx' Enter");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            super::super::drain_all_sessions(&mut st);
            let grid = &st.sessions[&SessionId(0)].windows[1].panes[&PaneId(3)].parser.grid;
            let text: String = grid.content_cells().iter().flatten().map(|c| c.c).collect();
            if text.contains("hello vtx") {
                break;
            }
            assert!(std::time::Instant::now() < deadline, "keys never echoed");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    /// Text on a pane's screen.
    fn screen(st: &ServerState, win: usize, pane: u32) -> String {
        let grid = &st.sessions[&SessionId(0)].windows[win].panes[&PaneId(pane)].parser.grid;
        grid.content_cells().iter().flatten().map(|c| c.c).collect()
    }

    /// Drain until `done` holds (or fail after two seconds).
    fn drain_until(st: &mut ServerState, what: &str, done: impl Fn(&ServerState) -> bool) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            super::super::drain_all_sessions(st);
            if done(st) {
                return;
            }
            assert!(std::time::Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    #[test]
    fn set_window_option_and_sync_targets_skip_dead_panes() {
        let (mut st, mut cs) = setup();
        st.config.options = Default::default();
        let targets = |st: &ServerState| {
            st.sessions[&SessionId(0)].windows[0].input_targets(PaneId(1), &st.config.options)
        };
        assert_eq!(targets(&st), vec![PaneId(1)]);
        // No value toggles a flag, on the current window only.
        ok(&mut st, &mut cs, "setw synchronize-panes");
        assert_eq!(targets(&st), vec![PaneId(1), PaneId(2)]);
        assert!(!st.sessions[&SessionId(0)].windows[1].flag(&st.config.options, "synchronize-panes"));
        assert_eq!(ok(&mut st, &mut cs, "display -p '#{pane_synchronized}#{?synchronize-panes,on,off}'"), vec!["1on"]);
        // A dead pane is skipped.
        st.sessions.get_mut(&SessionId(0)).unwrap().windows[0].panes.get_mut(&PaneId(2)).unwrap().dead = true;
        assert_eq!(targets(&st), vec![PaneId(1)]);
        st.sessions.get_mut(&SessionId(0)).unwrap().windows[0].panes.get_mut(&PaneId(2)).unwrap().dead = false;
        ok(&mut st, &mut cs, "set -w synchronize-panes off");
        assert_eq!(targets(&st), vec![PaneId(1)]);
        // -g sets the global default; a window's own value wins over it.
        ok(&mut st, &mut cs, "setw -g synchronize-panes on");
        assert_eq!(targets(&st), vec![PaneId(1)]);
        ok(&mut st, &mut cs, "setw -u synchronize-panes");
        assert_eq!(targets(&st), vec![PaneId(1), PaneId(2)]);
        // Session options and errors.
        ok(&mut st, &mut cs, "set visual-bell on");
        assert!(vtx_core::options::flag(&[&st.sessions[&SessionId(0)].options], "visual-bell"));
        assert!(err(&mut st, &mut cs, "setw frobnicate on").contains("unknown option"));
        ok(&mut st, &mut cs, "set -q frobnicate on");
        assert!(err(&mut st, &mut cs, "setw monitor-silence soon").contains("bad number"));
        assert!(err(&mut st, &mut cs, "setw monitor-silence").contains("missing value"));
    }

    #[test]
    fn synchronized_input_and_paste_reach_every_pane() {
        let (mut st, mut cs) = setup();
        st.config.options = Default::default();
        ok(&mut st, &mut cs, "setw synchronize-panes on");
        super::super::handle_message(&mut st, &mut cs, ClientMsg::Input { data: b"typed here\r".to_vec() });
        ok(&mut st, &mut cs, "set-buffer 'pasted too' ; paste-buffer");
        drain_until(&mut st, "both panes to echo", |st| {
            [1, 2].iter().all(|p| screen(st, 0, *p).contains("typed here") && screen(st, 0, *p).contains("pasted too"))
        });
        assert!(!screen(&st, 1, 3).contains("typed here"), "other windows aren't synchronized");
    }

    #[test]
    fn alerts_flag_inactive_windows_and_clear_on_select() {
        let (mut st, mut cs) = setup();
        st.config.options = Default::default();
        let alerts = |st: &ServerState, w: usize| st.sessions[&SessionId(0)].windows[w].alerts.clone();
        let status = |st: &ServerState| {
            let bar = super::super::build_status_bar(&st.sessions[&SessionId(0)], &st.config, false);
            bar.left.iter().map(|s| s.text.as_str()).collect::<String>()
        };

        // Activity is off by default, the bell is on.
        ok(&mut st, &mut cs, "send-keys -t %3 quiet Enter");
        drain_until(&mut st, "echo", |st| screen(st, 1, 3).contains("quiet"));
        assert!(!alerts(&st, 1).activity);

        ok(&mut st, &mut cs, "setw -t 1 monitor-activity on");
        ok(&mut st, &mut cs, "send-keys -t %3 busy Enter");
        drain_until(&mut st, "activity flag", |st| alerts(st, 1).activity);
        // Output in the active window never flags it.
        ok(&mut st, &mut cs, "setw monitor-activity on ; send-keys -t %1 here Enter");
        drain_until(&mut st, "echo", |st| screen(st, 0, 1).contains("here"));
        assert!(!alerts(&st, 0).activity);

        // `cat` writes the BEL back: a bell in the background window.
        let rung = st.sessions[&SessionId(0)].bell_seq;
        ok(&mut st, &mut cs, "send-keys -t %3 C-g Enter");
        drain_until(&mut st, "bell flag", |st| alerts(st, 1).bell);
        assert_ne!(st.sessions[&SessionId(0)].bell_seq, rung, "the bell is passed on to clients");
        assert!(status(&st).contains(" 1:logs#! "), "{}", status(&st));
        assert_eq!(ok(&mut st, &mut cs, "display -p -t :1 '#F #{window_bell_flag}#{window_activity_flag}'"), vec!["#! 11"]);

        // Selecting the window clears its flags.
        ok(&mut st, &mut cs, "select-window -t 1");
        assert!(!alerts(&st, 1).activity && !alerts(&st, 1).bell);
        assert!(status(&st).contains(" 1:logs* "), "{}", status(&st));
        assert!(status(&st).contains(" 0:code- "), "{}", status(&st));
    }

    #[test]
    fn silence_and_visual_bell() {
        let (mut st, mut cs) = setup();
        st.config.options = Default::default();
        ok(&mut st, &mut cs, "setw -t 1 monitor-silence 5 ; set visual-bell on");
        let s = st.sessions.get_mut(&SessionId(0)).unwrap();
        s.windows[1].alerts.last_output = std::time::Instant::now() - std::time::Duration::from_secs(6);
        super::super::drain_all_sessions(&mut st);
        assert!(st.sessions[&SessionId(0)].windows[1].alerts.silence);
        assert_eq!(ok(&mut st, &mut cs, "display -p -t :1 '#{window_silence_flag}#F'"), vec!["1~"]);

        // With visual-bell a bell shows a message instead of ringing.
        let rung = st.sessions[&SessionId(0)].bell_seq;
        ok(&mut st, &mut cs, "send-keys -t %3 C-g Enter");
        drain_until(&mut st, "bell message", |st| {
            st.sessions[&SessionId(0)].message.as_ref().is_some_and(|(m, _)| m == "Bell in window 1")
        });
        assert_eq!(st.sessions[&SessionId(0)].bell_seq, rung);
    }

    #[test]
    fn status_bar_takes_tmux_formats() {
        let (mut st, mut cs) = setup();
        st.config.options = Default::default();
        let seg = |text: &str| vtx_core::lua_config::SegmentDef {
            text: text.into(),
            fg: vtx_core::lua_config::Color(1, 1, 1),
            bg: vtx_core::lua_config::Color(2, 2, 2),
            bold: false,
        };
        st.config.status_bar.left = vec![
            seg("[#S] #{?client_prefix,PFX,---} #[fg=red]#{session}"),
            seg("#{windows}"),
        ];
        st.config.status_bar.window_format = Some("<#I:#W#F>".into());
        st.config.status_bar.window_current_format = Some("#[bold](#I:#W#F)".into());
        ok(&mut st, &mut cs, "setw synchronize-panes on");
        let bar = |st: &ServerState, prefix: bool| super::super::build_status_bar(&st.sessions[&SessionId(0)], &st.config, prefix);
        let b = bar(&st, false);
        let text: Vec<&str> = b.left.iter().map(|s| s.text.as_str()).collect();
        assert_eq!(text, vec!["[main] --- ", "main", "(0:code*)", "<1:logs>", " + ", " [SYNC] "]);
        assert_eq!(b.left[1].fg, (0xcd, 0, 0), "#[fg=red] styles the rest of the segment");
        assert!(b.left[2].bold && b.left[2].click.as_deref() == Some("select-window-0"));
        assert!(bar(&st, true).left[0].text.contains("PFX"));
    }

    #[test]
    fn session_commands_and_errors() {
        let (mut st, mut cs) = setup();
        ok(&mut st, &mut cs, "rename-session work");
        assert_eq!(ok(&mut st, &mut cs, "ls"), vec!["work: 2 windows"]);
        assert_eq!(ok(&mut st, &mut cs, "display-message -p '#S/#{window_name}'"), vec!["work/code"]);
        assert_eq!(err(&mut st, &mut cs, "frobnicate"), "unknown command: frobnicate");
        assert!(err(&mut st, &mut cs, "detach-client").contains("attached client"));
        // Killing your own session detaches you.
        assert!(matches!(run(&mut st, &mut cs, "kill-session"), ServerMsg::Detached));
        assert!(st.sessions.is_empty());
    }

    #[test]
    fn paste_buffers() {
        let (mut st, mut cs) = setup();
        ok(&mut st, &mut cs, "set-buffer 'first' ; set-buffer -b named 'line1\nline2' ; set-buffer 'second'");
        assert_eq!(ok(&mut st, &mut cs, "lsb"), vec![
            "buffer1: 6 bytes: \"second\"",
            "named: 11 bytes: \"line1⏎line2\"",
            "buffer0: 5 bytes: \"first\"",
        ]);
        assert_eq!(ok(&mut st, &mut cs, "show-buffer -b named"), vec!["line1", "line2"]);
        // Paste into %3 (cat echoes it back); newlines become CR.
        ok(&mut st, &mut cs, "paste-buffer -b named -t %3 -d");
        assert_eq!(err(&mut st, &mut cs, "show-buffer -b named"), "no buffer");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            super::super::drain_all_sessions(&mut st);
            let grid = &st.sessions[&SessionId(0)].windows[1].panes[&PaneId(3)].parser.grid;
            let text: String = grid.content_cells().iter().flatten().map(|c| c.c).collect();
            if text.contains("line1") && text.contains("line2") {
                break;
            }
            assert!(std::time::Instant::now() < deadline, "paste never echoed");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        // save/load round trip.
        let path = std::env::temp_dir().join(format!("vtx-buf-{}", std::process::id()));
        ok(&mut st, &mut cs, &format!("save-buffer {} ; delete-buffer ; load-buffer -b back {}", path.display(), path.display()));
        assert_eq!(ok(&mut st, &mut cs, "show-buffer -b back"), vec!["second"]);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn base_index_shifts_numbers() {
        let (mut st, mut cs) = setup();
        st.config.base_index = 1;
        st.config.pane_base_index = 1;
        assert_eq!(ok(&mut st, &mut cs, "lsw"), vec!["1: code* (2 panes)", "2: logs (1 panes)"]);
        ok(&mut st, &mut cs, "select-window -t 2");
        assert_eq!(st.sessions[&SessionId(0)].active_window, 1);
        assert_eq!(err(&mut st, &mut cs, "select-window -t 0"), "can't find window: 0");
        ok(&mut st, &mut cs, "select-window -t 1 ; select-pane -t 2");
        assert_eq!(st.sessions[&SessionId(0)].windows[0].focused_pane, PaneId(2));
        assert_eq!(ok(&mut st, &mut cs, "display -p '#I.#P'"), vec!["1.2"]);
    }

    #[test]
    fn break_and_join_pane() {
        let (mut st, mut cs) = setup();
        // %2 becomes its own window and is focused there.
        ok(&mut st, &mut cs, "break-pane -s %2 -n solo");
        let s = &st.sessions[&SessionId(0)];
        assert_eq!(s.windows.len(), 3);
        assert_eq!(s.windows[0].layout.pane_ids(), vec![PaneId(1)]);
        assert_eq!(s.windows[2].name, "solo");
        assert_eq!(s.active_window, 2);
        assert_eq!(s.windows[0].panes[&PaneId(1)].parser.grid.cols, 80, "window 0 reflowed to full width");
        assert_eq!(err(&mut st, &mut cs, "break-pane -s %3"), "can't break with only one pane");
        // Bring it back next to %1; its now-empty window goes away.
        ok(&mut st, &mut cs, "join-pane -h -s %2 -t %1");
        let s = &st.sessions[&SessionId(0)];
        assert_eq!(s.windows.len(), 2);
        assert_eq!(s.windows[0].layout.pane_ids(), vec![PaneId(1), PaneId(2)]);
        assert_eq!(s.active_window, 0);
        assert_eq!(s.windows[0].focused_pane, PaneId(2));
    }

    #[test]
    fn panes_and_windows_move_between_sessions() {
        let (mut st, mut cs) = setup();
        ok(&mut st, &mut cs, "new-session -d -s other");
        // other has pane %0; moving %1 there gives it a fresh id (%1 in
        // "other"'s id space) and keeps it alive.
        let pid = st.sessions[&SessionId(0)].windows[0].panes[&PaneId(1)].child_pid;
        ok(&mut st, &mut cs, "join-pane -s main:0.0 -t other:0.0");
        let other = st.sessions.values().find(|s| s.name == "other").unwrap();
        assert_eq!(other.windows[0].layout.pane_ids().len(), 2);
        let moved = other.windows[0].panes.values().find(|p| p.child_pid == pid).expect("moved pane kept its process");
        assert_ne!(moved.id, PaneId(0));
        // Move window 1 ("logs") of main to other, then swap it to the front.
        ok(&mut st, &mut cs, "move-window -s main:1 -t other:");
        ok(&mut st, &mut cs, "swap-window -s other:0 -t other:1");
        let other = st.sessions.values().find(|s| s.name == "other").unwrap();
        assert_eq!(other.windows[0].name, "logs");
        assert_eq!(other.windows[0].layout.pane_ids(), vec![other.windows[0].focused_pane]);
        assert_eq!(st.sessions[&SessionId(0)].windows.len(), 1);
    }

    #[test]
    fn move_window_within_session_reorders() {
        let (mut st, mut cs) = setup();
        ok(&mut st, &mut cs, "new-window -d -n third");
        ok(&mut st, &mut cs, "move-window -s 2 -t 0");
        let names: Vec<_> = st.sessions[&SessionId(0)].windows.iter().map(|w| w.name.clone()).collect();
        assert_eq!(names, vec!["third", "code", "logs"]);
        assert_eq!(st.sessions[&SessionId(0)].active_window, 1, "still on 'code'");
    }

    #[test]
    fn switch_client_and_new_session() {
        let (mut st, mut cs) = setup();
        ok(&mut st, &mut cs, "new-session -s second");
        let second = find_session(&st, "second").unwrap();
        assert_eq!(cs.attached_session, Some(second));
        ok(&mut st, &mut cs, "switch-client -l");
        assert_eq!(cs.attached_session, Some(SessionId(0)));
        ok(&mut st, &mut cs, "switch-client -t second");
        assert_eq!(cs.attached_session, Some(second));
        ok(&mut st, &mut cs, "switch-client -t main:logs");
        assert_eq!(cs.attached_session, Some(SessionId(0)));
        assert_eq!(st.sessions[&SessionId(0)].active_window, 1);
        assert_eq!(err(&mut st, &mut cs, "new-session -s second"), "duplicate session: second");
        let mut cli = ClientState { attached_session: None, cols: 80, rows: 24, scroll_offset: 0, peer_pid: None, last_session: None, copy: None, pending_clipboard: None, prefix: false, seen_bell: (None, 0) };
        assert!(err(&mut st, &mut cli, "switch-client -n").contains("attached client"));
    }

    #[test]
    fn unattached_client_uses_pane_of_calling_process() {
        let (mut st, _) = setup();
        // Pretend the CLI was launched from inside %3's process tree.
        let pid = st.sessions[&SessionId(0)].windows[1].panes[&PaneId(3)].child_pid.unwrap();
        let mut cli = ClientState { attached_session: None, cols: 80, rows: 24, scroll_offset: 0, peer_pid: Some(pid), last_session: None, copy: None, pending_clipboard: None, prefix: false, seen_bell: (None, 0) };
        assert_eq!(ok(&mut st, &mut cli, "display-message '#{pane_id}'"), vec!["%3"]);
    }
}
