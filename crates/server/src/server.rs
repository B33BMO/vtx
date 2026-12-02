use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{mpsc, watch, Mutex};
use tracing::{error, info, warn};

use vtx_core::config::Config;
use vtx_core::ipc::{ClientMsg, LayoutPreset, PaneRender, PopupRect, SavedPane, SavedSession, SavedWindow, ServerMsg, SessionInfo, StatusSegment, StyledStatus};
use vtx_core::{PaneId, SessionId};
use vtx_layout::Rect;
use vtx_plugin::PluginManager;
use vtx_plugin::hooks::{HookContext, HookEvent};

use crate::animation::AnimationRegistry;
use crate::pane::Pane;
use crate::session::Session;

mod commands;

/// Per-client state tracked by the server.
struct ClientState {
    attached_session: Option<SessionId>,
    cols: u16,
    rows: u16,
    scroll_offset: i32,
    /// PID of the connecting process (SO_PEERCRED), used to find the pane a
    /// `vtx <command>` was typed in.
    peer_pid: Option<u32>,
    /// Session this client was attached to before its last `switch-client`.
    last_session: Option<SessionId>,
    /// Copy mode, when this client is in it.
    copy: Option<crate::copy_mode::CopyMode>,
    /// Text copied since the last frame, to send for the client's clipboard.
    pending_clipboard: Option<String>,
    /// The client's prefix key is active (for the `client_prefix` format).
    prefix: bool,
    /// The session and `bell_seq` this client has passed bells on for.
    seen_bell: (Option<SessionId>, u64),
}

/// Shared server state behind a mutex.
struct ServerState {
    config: Config,
    tables: vtx_core::bindings::Tables,
    binding_revision: u64,
    sessions: HashMap<SessionId, Session>,
    next_session_id: u32,
    plugins: PluginManager,
    plugin_depth: usize,
    /// Name of the currently active theme.
    active_theme: String,
    /// Frame counter bumped whenever any session drains new output. Clients
    /// subscribe and re-render their attached session when it changes.
    frame_tx: watch::Sender<u64>,
    /// In-flight animations, advanced by the drain tick.
    animations: AnimationRegistry,
    /// Results of `run-shell` commands, posted from their worker threads and
    /// shown as status messages by the drain tick.
    shell_results_tx: std::sync::mpsc::Sender<(SessionId, String)>,
    shell_results_rx: std::sync::mpsc::Receiver<(SessionId, String)>,
    /// Paste buffers shared by all sessions, as in tmux.
    buffers: crate::buffers::PasteBuffers,
}

impl ServerState {
    pub fn new(config: Config) -> Self {
        let mut plugins = PluginManager::new();
        load_plugins_from_dir(&mut plugins);

        let (frame_tx, _frame_rx) = watch::channel(0u64);
        let (shell_results_tx, shell_results_rx) = std::sync::mpsc::channel();

        let tables = config.tables.clone();
        ServerState {
            config,
            tables,
            binding_revision: 0,
            sessions: HashMap::new(),
            next_session_id: 0,
            plugins,
            plugin_depth: 0,
            active_theme: "Tokyo Night".to_string(),
            frame_tx,
            animations: AnimationRegistry::default(),
            shell_results_tx,
            shell_results_rx,
            buffers: Default::default(),
        }
    }
}

fn binding_update(st: &ServerState, cs: &ClientState, last: &mut Option<(SessionId, u64)>) -> Option<String> {
    let sid = cs.attached_session?;
    let key = (sid, st.binding_revision);
    if *last == Some(key) { return None; }
    let session = st.sessions.get(&sid)?;
    *last = Some(key);
    let levels = [&session.options, &st.config.options];
    let msg = ServerMsg::Bindings {
        tables: st.tables.clone(),
        prefix: st.config.string(Some(&session.options), "prefix"),
        prefix2: vtx_core::options::lookup(&levels, "prefix2").map_or_else(String::new, |v| v.to_string()),
        repeat_time: vtx_core::options::number(&levels, "repeat-time") as u64,
        mouse: vtx_core::options::flag(&levels, "mouse"),
        escape_time: vtx_core::options::number(&levels, "escape-time") as u64,
    };
    Some(serde_json::to_string(&msg).unwrap() + "\n")
}

pub struct VtxServer {
    state: Arc<Mutex<ServerState>>,
}

impl VtxServer {
    pub fn new(config: Config) -> Self {
        VtxServer {
            state: Arc::new(Mutex::new(ServerState::new(config))),
        }
    }

    pub async fn run(self) -> vtx_core::Result<()> {
        // Detach from the launching terminal's session. The client auto-spawns
        // us, so without this we'd share its controlling tty and get SIGHUP'd
        // (taking every session with us) when that terminal window closes.
        // Fails harmlessly when already a process-group leader, i.e. when run
        // by hand as `vtx server` in the foreground.
        let _ = nix::unistd::setsid();

        let socket_path = {
            let state = self.state.lock().await;
            state.config.socket_path.clone()
        };

        if Path::new(&socket_path).exists() {
            std::fs::remove_file(&socket_path)?;
        }
        if let Some(parent) = Path::new(&socket_path).parent() {
            std::fs::create_dir_all(parent)?;
        }

        let listener = UnixListener::bind(&socket_path)?;
        info!("vtx server listening on {socket_path}");

        // Periodic auto-save: save all sessions every 60 seconds
        let autosave_state = Arc::clone(&self.state);
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(60));
            interval.tick().await; // first tick fires immediately, skip it
            loop {
                interval.tick().await;
                let st = autosave_state.lock().await;
                for session in st.sessions.values() {
                    if let Err(e) = save_session_to_disk(session) {
                        warn!("Auto-save failed for session '{}': {e}", session.name);
                    }
                }
            }
        });

        // Server-owned drain tick: drains all sessions ~125x/sec regardless of
        // attached clients (fixes the detached-session memory leak) and bumps
        // the frame counter so attached clients re-render. Costs one
        // uncontended lock acquisition every 8ms even when idle — acceptable.
        let drain_state = Arc::clone(&self.state);
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_millis(8));
            let mut ticks: u32 = 0;
            loop {
                interval.tick().await;
                ticks = ticks.wrapping_add(1);
                let mut st = drain_state.lock().await;
                let mut drained = drain_all_sessions(&mut st);
                // Automatic window names cost a couple of /proc reads per
                // window, so refresh them twice a second, not every tick.
                if ticks % 60 == 0 {
                    drained |= refresh_window_names(&mut st);
                }
                drained |= reap_dead_panes(&mut st);
                drained |= update_status_messages(&mut st);
                drained |= st.sessions.values().any(|s| {
                    let seconds = st.config.number(Some(&s.options), "status-interval");
                    seconds != 0 && (ticks as usize).is_multiple_of(seconds.saturating_mul(125))
                });
                let now = std::time::Instant::now();
                let done = st.animations.prune(now);
                for kind in &done {
                    let crate::animation::AnimationKind::PaneClose { session, pane, .. } = kind;
                    // PaneId is per-session: only remove the pane from the
                    // session that owns this animation.
                    if let Some(s) = st.sessions.get_mut(session) {
                        for w in s.windows.iter_mut() {
                            w.panes.remove(pane);
                        }
                    }
                }
                let animating = !st.animations.is_empty();
                if drained || animating || !done.is_empty() {
                    st.frame_tx.send_modify(|v| *v = v.wrapping_add(1));
                }
            }
        });

        loop {
            match listener.accept().await {
                Ok((stream, _)) => {
                    info!("Client connected");
                    let state = Arc::clone(&self.state);
                    tokio::spawn(async move {
                        if let Err(e) = handle_client(state, stream).await {
                            error!("Client error: {e}");
                        }
                        info!("Client disconnected");
                    });
                }
                Err(e) => error!("Accept error: {e}"),
            }
        }
    }
}

async fn handle_client(
    state: Arc<Mutex<ServerState>>,
    stream: UnixStream,
) -> vtx_core::Result<()> {
    let peer_pid = stream.peer_cred().ok().and_then(|c| c.pid()).map(|p| p as u32);
    let (reader, writer) = stream.into_split();
    let mut reader = BufReader::new(reader);
    let writer = Arc::new(Mutex::new(writer));

    // Channel for client messages — read_line runs in its own task so it's never cancelled
    let (msg_tx, mut msg_rx) = mpsc::channel::<ClientMsg>(64);

    let mut cs = ClientState {
        attached_session: None,
        cols: 80,
        rows: 24,
        scroll_offset: 0,
        peer_pid,
        last_session: None,
        copy: None,
        pending_clipboard: None,
        prefix: false,
        seen_bell: (None, 0),
    };

    // Re-render this client whenever any session drains output.
    let mut frame_rx = {
        let st = state.lock().await;
        st.frame_tx.subscribe()
    };

    // Dedicated reader task — read_line is NOT cancel-safe in select!,
    // so we give it its own task where it's never cancelled.
    let reader_handle = tokio::spawn(async move {
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line).await {
                Ok(0) => break,
                Ok(_) => {
                    match serde_json::from_str::<ClientMsg>(&line) {
                        Ok(msg) => {
                            if msg_tx.send(msg).await.is_err() {
                                break;
                            }
                        }
                        Err(e) => {
                            error!("Bad client message: {e}");
                        }
                    }
                }
                Err(e) => {
                    error!("Read error: {e}");
                    break;
                }
            }
        }
    });

    let mut last_bindings = None;
    // Main message loop — only uses cancel-safe channel receives
    loop {
        tokio::select! {
            _ = frame_rx.changed() => {
                if let Some(sid) = cs.attached_session {
                    // Build the frame under the state lock, then release it
                    // before the socket write so a slow client can't stall
                    // every other client holding the global lock.
                    let json = {
                        let st = state.lock().await;
                        st.sessions.get(&sid).map(|session| {
                            let mut msg = build_render_msg_scrolled(session, cs.cols, cs.rows, cs.scroll_offset, &st.config, Some(&st.animations));
                            apply_client_view(&st, &mut cs, &mut msg);
                            let mut json = binding_update(&st, &cs, &mut last_bindings).unwrap_or_default();
                            json.push_str(&serde_json::to_string(&msg).unwrap());
                            json.push('\n');
                            json
                        })
                    };
                    let json = json.unwrap_or_else(|| {
                        // Session ended underneath us (its last pane exited).
                        cs.attached_session = None;
                        let mut json = serde_json::to_string(&ServerMsg::Detached).unwrap();
                        json.push('\n');
                        json
                    });
                    let mut w = writer.lock().await;
                    if w.write_all(json.as_bytes()).await.is_err() {
                        break;
                    }
                }
            }

            result = msg_rx.recv() => {
                match result {
                    Some(msg) => {
                        let (response, bindings) = {
                            let mut st = state.lock().await;
                            let is_command = matches!(msg, ClientMsg::Command { .. });
                            let is_typing = matches!(msg, ClientMsg::Input { .. } | ClientMsg::PaneInput { .. } | ClientMsg::ScrollBack { .. });
                            let mut response = handle_message(&mut st, &mut cs, msg);
                            apply_client_view(&st, &mut cs, &mut response);
                            if !is_typing {
                                // Name new windows now rather than at the next refresh.
                                refresh_window_names(&mut st);
                            }
                            let st = &mut *st;
                            let config = &st.config;
                            if let Some(session) = cs.attached_session.and_then(|sid| st.sessions.get_mut(&sid)) {
                                session.area = (cs.cols, pane_rows(config, &session.options, cs.rows));
                                // Size panes of a newly selected window, which
                                // may have been laid out at an older size.
                                session.reflow_active();
                            }
                            if is_command {
                                // A command can change any session (from the
                                // CLI, usually not the sender's), so refresh
                                // every client.
                                for session in st.sessions.values_mut() {
                                    session.reflow_active();
                                }
                                st.frame_tx.send_modify(|v| *v = v.wrapping_add(1));
                            }
                            for session in st.sessions.values_mut() {
                                session.note_focus();
                            }
                            let bindings = binding_update(st, &cs, &mut last_bindings);
                            (response, bindings)
                        };

                        let is_shutdown = matches!(response, ServerMsg::ServerShutdown);

                        let response_json = serde_json::to_string(&response).unwrap() + "\n";
                        let bindings = bindings.unwrap_or_default();
                        let json = if matches!(response, ServerMsg::SessionReady { .. }) {
                            response_json + &bindings
                        } else {
                            bindings + &response_json
                        };
                        let mut w = writer.lock().await;
                        if w.write_all(json.as_bytes()).await.is_err() {
                            break;
                        }
                        drop(w);

                        if is_shutdown {
                            // Give the response time to flush, then exit
                            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                            std::process::exit(0);
                        }
                    }
                    None => break, // reader task ended
                }
            }
        }
    }

    reader_handle.abort();
    Ok(())
}

fn handle_message(
    st: &mut ServerState,
    cs: &mut ClientState,
    msg: ClientMsg,
) -> ServerMsg {
    match msg {
        ClientMsg::NewSession { name } => {
            let session_name = name.clone().unwrap_or_else(|| format!("vtx-{}", st.next_session_id));

            // Auto-restore a saved session, but only when the user named it.
            // Auto-generated names (vtx-N) get reused across server restarts,
            // so restoring them would resurrect some unrelated old layout.
            let saved_path = sessions_dir().join(format!("{}.json", session_name));
            if name.is_some() && saved_path.exists() {
                info!("Found saved session '{}', restoring...", session_name);
                match restore_session_from_disk(st, cs, &session_name) {
                    Ok(msg) => return msg,
                    Err(e) => {
                        warn!("Failed to restore saved session '{}': {e}, creating fresh", session_name);
                        // Fall through to create a new session
                    }
                }
            }

            let sid = SessionId(st.next_session_id);
            st.next_session_id += 1;

            let pane_id = PaneId(0);
            let pane_rows = pane_rows(&st.config, &Default::default(), cs.rows);
            let shell = st.config.string(None, "default-shell");
            let command = st.config.string(None, "default-command");
            match Pane::spawn_with(pane_id, cs.cols, pane_rows, &shell, None, (!command.is_empty()).then_some(command.as_str())) {
                Ok(pane) => {
                    let session = Session::new(sid, session_name, pane);
                    st.sessions.insert(sid, session);
                    cs.attached_session = Some(sid);
                    info!("Created session {sid}");

                    // Dispatch plugin hooks and process returned actions
                    let actions = st.plugins.dispatch_hook(HookEvent::SessionCreate, &HookContext {
                        session_id: Some(sid.0),
                        pane_id: Some(pane_id.0),
                        ..Default::default()
                    });
                    process_plugin_actions(st, cs, actions);

                    ServerMsg::SessionReady {
                        session: sid,
                        cols: cs.cols,
                        rows: cs.rows,
                    }
                }
                Err(e) => ServerMsg::Error {
                    msg: e.to_string(),
                },
            }
        }
        ClientMsg::ListSessions => {
            let list = st
                .sessions
                .values()
                .map(|s| SessionInfo {
                    id: s.id,
                    name: s.name.clone(),
                    pane_count: s.total_pane_count(),
                    created: s.created,
                })
                .collect();
            ServerMsg::Sessions { list }
        }
        ClientMsg::Attach { session } => {
            if st.sessions.contains_key(&session) {
                cs.attached_session = Some(session);
                ServerMsg::SessionReady {
                    session,
                    cols: cs.cols,
                    rows: cs.rows,
                }
            } else {
                ServerMsg::Error {
                    msg: format!("Session {session} not found"),
                }
            }
        }
        ClientMsg::Input { data } => {
            if let Some(sid) = cs.attached_session {
                if let Some(session) = st.sessions.get_mut(&sid) {
                    let win = session.active_window_mut();
                    // When a popup is active, route input to the popup pane
                    let target = if let Some((popup_id, _)) = win.popup {
                        popup_id
                    } else {
                        win.focused_pane
                    };
                    // With synchronize-panes, every pane in the window gets it.
                    win.write_input(target, &data, &st.config.options);
                    return build_render_msg(session, cs.cols, cs.rows, &st.config);
                }
            }
            ServerMsg::Error { msg: "No session attached".into() }
        }
        ClientMsg::Resize { cols, rows } => {
            cs.cols = cols;
            cs.rows = rows;

            if let Some(sid) = cs.attached_session {
                if let Some(session) = st.sessions.get_mut(&sid) {
                    // Recalculate layout and resize each pane to its rect
                    let pane_area_rows = pane_rows(&st.config, &session.options, rows);
                    let rects = session.resolve_layout(cols, pane_area_rows);
                    let win = session.active_window_mut();
                    for (pid, rect) in &rects {
                        if let Some(pane) = win.panes.get_mut(pid) {
                            let _ = pane.resize(rect.cols, rect.rows);
                        }
                    }
                    // Also resize popup pane if active
                    if let Some((popup_id, ref mut prect)) = win.popup {
                        let popup_cols = (cols as f32 * 0.8) as u16;
                        let popup_rows = (pane_area_rows as f32 * 0.8) as u16;
                        let popup_x = (cols.saturating_sub(popup_cols)) / 2;
                        let popup_y = (pane_area_rows.saturating_sub(popup_rows)) / 2;
                        prect.x = popup_x;
                        prect.y = popup_y;
                        prect.cols = popup_cols;
                        prect.rows = popup_rows;
                        if let Some(pane) = win.panes.get_mut(&popup_id) {
                            let _ = pane.resize(popup_cols, popup_rows);
                        }
                    }
                    return build_render_msg(session, cols, rows, &st.config);
                }
            }
            ServerMsg::Error { msg: "No session attached".into() }
        }
        ClientMsg::Split { horizontal: _ } => {
            if let Some(sid) = cs.attached_session {
                if let Some(session) = st.sessions.get_mut(&sid) {
                    let target = session.active_window().focused_pane;
                    // Dwindle-style: alternate split direction with each new pane.
                    // Odd pane count → horizontal (side by side), even → vertical (top/bottom).
                    // This gives the classic spiral: A|B, then B splits to B/C, then C splits to C|D, etc.
                    let pane_count = session.active_window().panes.len();
                    let dir = if pane_count % 2 == 1 {
                        vtx_layout::SplitDir::Horizontal
                    } else {
                        vtx_layout::SplitDir::Vertical
                    };

                    // Calculate what size the new pane should be
                    let pane_rows = cs.rows.saturating_sub(1);
                    match session.split_pane(target, dir, &st.config.default_shell, cs.cols, pane_rows) {
                        Ok(new_id) => {
                            // Now resize all panes to their layout rects
                            let rects = session.resolve_layout(cs.cols, pane_rows);
                            let win = session.active_window_mut();
                            for (pid, rect) in &rects {
                                if let Some(pane) = win.panes.get_mut(pid) {
                                    let _ = pane.resize(rect.cols, rect.rows);
                                }
                            }
                            let actions = st.plugins.dispatch_hook(HookEvent::PaneCreate, &HookContext {
                                pane_id: Some(new_id.0),
                                session_id: cs.attached_session.map(|s| s.0),
                                ..Default::default()
                            });
                            process_plugin_actions(st, cs, actions);
                            if let Some(session) = st.sessions.get(&sid) {
                                return build_render_msg(session, cs.cols, cs.rows, &st.config);
                            }
                            return ServerMsg::Error { msg: "Session lost".into() };
                        }
                        Err(e) => return ServerMsg::Error { msg: e.to_string() },
                    }
                }
            }
            ServerMsg::Error { msg: "No session attached".into() }
        }
        ClientMsg::FocusDirection { dir } => {
            if let Some(sid) = cs.attached_session {
                if let Some(session) = st.sessions.get_mut(&sid) {
                    let pane_rows = cs.rows.saturating_sub(1);
                    let area = Rect { x: 0, y: 0, cols: cs.cols, rows: pane_rows };
                    let win = session.active_window_mut();
                    if let Some(next) = win.layout.find_neighbor(area, win.focused_pane, dir) {
                        win.focused_pane = next;
                    }
                    return build_render_msg(session, cs.cols, cs.rows, &st.config);
                }
            }
            ServerMsg::Error { msg: "No session attached".into() }
        }
        ClientMsg::FocusPane { pane } => {
            if let Some(sid) = cs.attached_session {
                if let Some(session) = st.sessions.get_mut(&sid) {
                    let win = session.active_window_mut();
                    if win.panes.contains_key(&pane) {
                        win.focused_pane = pane;
                        return build_render_msg(session, cs.cols, cs.rows, &st.config);
                    }
                }
            }
            ServerMsg::Error { msg: "Pane not found".into() }
        }
        ClientMsg::Command { line } => commands::run(st, cs, &line),
        ClientMsg::CopyKey { key, mouse } => {
            let table = cs.attached_session.and_then(|sid| st.sessions.get(&sid)).map(|s| {
                if st.config.string(Some(&s.active_window().options), "mode-keys") == "emacs" { "copy-mode" } else { "copy-mode-vi" }
            });
            let key = vtx_core::bindings::normalize(&key);
            let binding = table.and_then(|t| st.tables.get(t)).and_then(|t| t.get(&key)).cloned();
            // Mouse keys first put the cursor under the pointer.
            if let (Some((col, row)), Some(sid)) = (mouse, cs.attached_session)
                && let Some(cm) = cs.copy.as_mut()
                && let Some(p) = st.sessions.get(&sid).and_then(|s| s.active_window().panes.get(&cm.pane))
            {
                cm.mouse_to(&p.parser.grid, col, row);
            }
            // vi-style repeat counts: unbound digits (and 0 after a digit)
            // build a count for the next command.
            if let Some(cm) = cs.copy.as_mut()
                && mouse.is_none()
                && let Some(d) = key.chars().next().filter(|_| key.len() == 1).and_then(|c| c.to_digit(10))
                && (binding.is_none() || (d == 0 && cm.has_count()))
                && cm.push_count(d)
            {
                return match cs.attached_session.and_then(|sid| st.sessions.get(&sid)) {
                    Some(session) => build_render_msg(session, cs.cols, cs.rows, &st.config),
                    None => ServerMsg::Detached,
                };
            }
            if binding.is_none() && mouse.is_none() && let Some(cm) = cs.copy.as_mut() {
                cm.take_count();
            }
            if cs.copy.is_some()
                && let Some(binding) = binding
            {
                let line = binding.line.clone();
                let result = commands::run(st, cs, &line);
                st.frame_tx.send_modify(|v| *v = v.wrapping_add(1));
                if !matches!(&result, ServerMsg::CommandResult { output, error: None } if output.is_empty()) {
                    return result;
                }
            }
            match cs.attached_session.and_then(|sid| st.sessions.get(&sid)) {
                Some(session) => build_render_msg(session, cs.cols, cs.rows, &st.config),
                None => ServerMsg::Detached,
            }
        }
        ClientMsg::GetBuffers => ServerMsg::Buffers {
            list: st
                .buffers
                .iter()
                .map(|b| vtx_core::ipc::BufferInfo {
                    name: b.name.clone(),
                    size: b.data.len(),
                    preview: crate::buffers::preview(&b.data, 200),
                })
                .collect(),
        },
        ClientMsg::GetTree => {
            let mut sessions: Vec<&Session> = st.sessions.values().collect();
            sessions.sort_by_key(|s| s.id.0);
            let sessions = sessions
                .into_iter()
                .map(|s| vtx_core::ipc::TreeSession {
                    id: s.id,
                    name: s.name.clone(),
                    active_window: s.active_window,
                    windows: s
                        .windows
                        .iter()
                        .zip(s.window_numbers(st.config.number(Some(&s.options), "base-index")))
                        .map(|(w, number)| vtx_core::ipc::TreeWindow {
                            number: Some(number),
                            name: w.name.clone(),
                            panes: w.layout.pane_ids().len(),
                            command: w
                                .panes
                                .get(&w.focused_pane)
                                .and_then(|p| p.current_command())
                                .unwrap_or_default(),
                        })
                        .collect(),
                })
                .collect();
            ServerMsg::Tree { sessions, attached: cs.attached_session, base_index: st.config.base_index }
        }
        ClientMsg::SetPrefix { active } => {
            cs.prefix = active;
            match cs.attached_session.and_then(|sid| st.sessions.get(&sid)) {
                Some(session) => build_render_msg_scrolled(session, cs.cols, cs.rows, cs.scroll_offset, &st.config, None),
                None => ServerMsg::Error { msg: "No session attached".into() },
            }
        }
        ClientMsg::PaneInput { pane, data } => {
            let Some(session) = cs.attached_session.and_then(|sid| st.sessions.get_mut(&sid)) else {
                return ServerMsg::Error { msg: "No session attached".into() };
            };
            if let Some(p) = session.active_window_mut().panes.get_mut(&pane) {
                let _ = p.write_input(&data);
            }
            build_render_msg(session, cs.cols, cs.rows, &st.config)
        }
        ClientMsg::KillPane => {
            if let Some(sid) = cs.attached_session {
                if st.sessions.contains_key(&sid) {
                    let pane_rows = cs.rows.saturating_sub(1);
                    let area = Rect { x: 0, y: 0, cols: cs.cols, rows: pane_rows };

                    // Identify the target pane and its current rect (the anim `from`).
                    // `has_others` and the refocus candidate are based on panes
                    // still resident in the LAYOUT, not win.panes: when animating,
                    // the dying pane is kept in win.panes (so it keeps drawing
                    // while it shrinks), so win.panes over-counts.
                    let (target, from_rect, has_others, live) = {
                        let session = st.sessions.get(&sid).unwrap();
                        let win = session.active_window();
                        let target = win.focused_pane;
                        let live: Vec<PaneId> = win.layout.pane_ids();
                        let from = win
                            .layout
                            .resolve(area)
                            .into_iter()
                            .find(|(pid, _)| *pid == target)
                            .map(|(_, r)| r);
                        let has_others = live.iter().any(|p| *p != target);
                        (target, from, has_others, live)
                    };

                    // Animated close: shrink the pane to nothing while the rest
                    // reflow. Only when there are other panes to reflow into and
                    // we know the pane's current rect; otherwise fall through to
                    // the immediate path (which also handles window/session
                    // teardown when the last pane is killed).
                    if st.config.animations.enabled && has_others {
                        if let Some(from) = from_rect {
                            let to = Rect {
                                x: from.x + from.cols / 2,
                                y: from.y + from.rows / 2,
                                cols: 0,
                                rows: 0,
                            };
                            st.animations.push(
                                crate::animation::AnimationKind::PaneClose { session: sid, pane: target, from, to },
                                std::time::Instant::now(),
                                std::time::Duration::from_millis(st.config.animations.duration_ms.max(1)),
                                st.config.animations.easing,
                            );

                            let actions = st.plugins.dispatch_hook(HookEvent::PaneClose, &HookContext {
                                pane_id: Some(target.0),
                                session_id: Some(sid.0),
                                ..Default::default()
                            });
                            process_plugin_actions(st, cs, actions);

                            let session = match st.sessions.get_mut(&sid) {
                                Some(s) => s,
                                None => return ServerMsg::Detached,
                            };
                            let win = session.active_window_mut();
                            // Collapse the split in the layout tree, but KEEP the
                            // pane in win.panes so it keeps drawing while it
                            // shrinks. The drain tick removes it (and reaps its
                            // child) once the animation completes.
                            win.layout.remove(target);
                            // Refocus a pane that is still in the layout (not just
                            // win.panes, which still contains the dying pane).
                            if let Some(first) = live.iter().find(|p| **p != target).copied() {
                                win.focused_pane = first;
                            }
                            // Reflow the surviving panes into the reclaimed space.
                            let rects = session.resolve_layout(cs.cols, pane_rows);
                            let win = session.active_window_mut();
                            for (pid, rect) in &rects {
                                if let Some(pane) = win.panes.get_mut(pid) {
                                    let _ = pane.resize(rect.cols, rect.rows);
                                }
                            }
                            // Re-fetch as a shared borrow so we can pass the
                            // animation registry; this makes the first frame
                            // already show the pane at near-full size.
                            let session = match st.sessions.get(&sid) {
                                Some(s) => s,
                                None => return ServerMsg::Detached,
                            };
                            return build_render_msg_scrolled(session, cs.cols, cs.rows, 0, &st.config, Some(&st.animations));
                        }
                    }

                    // Immediate close (animations disabled, or last pane).
                    let session = st.sessions.get_mut(&sid).unwrap();
                    let win = session.active_window_mut();
                    win.panes.remove(&target);

                    let actions = st.plugins.dispatch_hook(HookEvent::PaneClose, &HookContext {
                        pane_id: Some(target.0),
                        session_id: Some(sid.0),
                        ..Default::default()
                    });
                    process_plugin_actions(st, cs, actions);

                    // Re-fetch session after plugin actions
                    let session = match st.sessions.get_mut(&sid) {
                        Some(s) => s,
                        None => return ServerMsg::Detached,
                    };
                    let win = session.active_window_mut();
                    if win.panes.is_empty() {
                        // Last pane in window — remove the window
                        let win_idx = session.active_window;
                        session.remove_window(win_idx);

                        if session.windows.is_empty() {
                            // Last window — remove session
                            st.sessions.remove(&sid);
                            cs.attached_session = None;
                            return ServerMsg::Detached;
                        }

                        // Adjust active_window index
                        if session.active_window >= session.windows.len() {
                            session.active_window = session.windows.len() - 1;
                        }
                        return build_render_msg(session, cs.cols, cs.rows, &st.config);
                    }

                    // Remove from layout tree (collapses the split node)
                    win.layout.remove(target);

                    // Focus the first remaining pane
                    let first = *win.panes.keys().next().unwrap();
                    win.focused_pane = first;

                    // Resize remaining panes to fill the space
                    let rects = session.resolve_layout(cs.cols, pane_rows);
                    let win = session.active_window_mut();
                    for (pid, rect) in &rects {
                        if let Some(pane) = win.panes.get_mut(pid) {
                            let _ = pane.resize(rect.cols, rect.rows);
                        }
                    }
                    return build_render_msg(session, cs.cols, cs.rows, &st.config);
                }
            }
            ServerMsg::Error { msg: "No session attached".into() }
        }
        ClientMsg::ResizePane { dir, amount } => {
            if let Some(sid) = cs.attached_session {
                if let Some(session) = st.sessions.get_mut(&sid) {
                    let pane_rows = cs.rows.saturating_sub(1);
                    // Convert pixel amount to ratio delta based on total size
                    let total = match dir {
                        vtx_core::ipc::Direction::Left | vtx_core::ipc::Direction::Right => cs.cols as f32,
                        vtx_core::ipc::Direction::Up | vtx_core::ipc::Direction::Down => pane_rows as f32,
                    };
                    let delta = amount as f32 / total;
                    let win = session.active_window_mut();
                    win.layout.resize_pane(win.focused_pane, dir, delta);

                    // Resize all PTYs to match new layout
                    let rects = session.resolve_layout(cs.cols, pane_rows);
                    let win = session.active_window_mut();
                    for (pid, rect) in &rects {
                        if let Some(pane) = win.panes.get_mut(pid) {
                            let _ = pane.resize(rect.cols, rect.rows);
                        }
                    }
                    return build_render_msg(session, cs.cols, cs.rows, &st.config);
                }
            }
            ServerMsg::Error { msg: "No session attached".into() }
        }
        ClientMsg::SshPane { host, user, port } => {
            if let Some(sid) = cs.attached_session {
                if let Some(session) = st.sessions.get_mut(&sid) {
                    let new_id = session.alloc_pane_id();
                    let pane_rows = cs.rows.saturating_sub(1);
                    match Pane::spawn_ssh(
                        new_id,
                        cs.cols,
                        pane_rows,
                        &host,
                        user.as_deref(),
                        port,
                    ) {
                        Ok(pane) => {
                            let win = session.active_window_mut();
                            let target = win.focused_pane;
                            win.panes.insert(new_id, pane);
                            win.layout.split(target, new_id, vtx_layout::SplitDir::Vertical);
                            win.focused_pane = new_id;

                            // Resize all panes to their layout rects
                            let rects = session.resolve_layout(cs.cols, pane_rows);
                            let win = session.active_window_mut();
                            for (pid, rect) in &rects {
                                if let Some(p) = win.panes.get_mut(pid) {
                                    let _ = p.resize(rect.cols, rect.rows);
                                }
                            }
                            return build_render_msg(session, cs.cols, cs.rows, &st.config);
                        }
                        Err(e) => return ServerMsg::Error { msg: e.to_string() },
                    }
                }
            }
            ServerMsg::Error { msg: "No session attached".into() }
        }
        ClientMsg::Widget { kind } => {
            if let Some(sid) = cs.attached_session {
                if let Some(session) = st.sessions.get_mut(&sid) {
                    let new_id = session.alloc_pane_id();
                    let pane_rows = cs.rows.saturating_sub(1);
                    match Pane::spawn_widget(new_id, cs.cols, pane_rows, &kind) {
                        Ok(pane) => {
                            let win = session.active_window_mut();
                            let target = win.focused_pane;
                            win.panes.insert(new_id, pane);
                            win.layout.split(target, new_id, vtx_layout::SplitDir::Vertical);
                            win.focused_pane = new_id;

                            // Resize all panes to their layout rects
                            let rects = session.resolve_layout(cs.cols, pane_rows);
                            let win = session.active_window_mut();
                            for (pid, rect) in &rects {
                                if let Some(p) = win.panes.get_mut(pid) {
                                    let _ = p.resize(rect.cols, rect.rows);
                                }
                            }
                            return build_render_msg(session, cs.cols, cs.rows, &st.config);
                        }
                        Err(e) => return ServerMsg::Error { msg: e.to_string() },
                    }
                }
            }
            ServerMsg::Error {
                msg: "No session attached".into(),
            }
        }
        ClientMsg::ScrollBack { offset } => {
            cs.scroll_offset = offset;
            if let Some(sid) = cs.attached_session {
                if let Some(session) = st.sessions.get(&sid) {
                    return build_render_msg_scrolled(session, cs.cols, cs.rows, offset, &st.config, None);
                }
            }
            ServerMsg::Error { msg: "No session attached".into() }
        }
        ClientMsg::ZoomPane => {
            if let Some(sid) = cs.attached_session {
                if let Some(session) = st.sessions.get_mut(&sid) {
                    let win = session.active_window_mut();
                    let focused = win.focused_pane;
                    if win.zoomed_pane == Some(focused) {
                        // Unzoom — restore normal layout sizes
                        win.zoomed_pane = None;
                        let pane_rows = cs.rows.saturating_sub(1);
                        let rects = session.resolve_layout(cs.cols, pane_rows);
                        let win = session.active_window_mut();
                        for (pid, rect) in &rects {
                            if let Some(pane) = win.panes.get_mut(pid) {
                                let _ = pane.resize(rect.cols, rect.rows);
                            }
                        }
                    } else {
                        // Zoom the focused pane to full size
                        win.zoomed_pane = Some(focused);
                        let pane_rows = cs.rows.saturating_sub(1);
                        if let Some(pane) = win.panes.get_mut(&focused) {
                            let _ = pane.resize(cs.cols, pane_rows);
                        }
                    }
                    return build_render_msg(session, cs.cols, cs.rows, &st.config);
                }
            }
            ServerMsg::Error { msg: "No session attached".into() }
        }
        ClientMsg::SearchScrollback { query } => {
            if let Some(sid) = cs.attached_session {
                if let Some(session) = st.sessions.get(&sid) {
                    let win = session.active_window();
                    let focused = win.focused_pane;
                    if let Some(pane) = win.panes.get(&focused) {
                        let matches = pane.parser.grid.search(&query);
                        let total_matches = matches.len();
                        if let Some(&line_idx) = matches.first() {
                            let sb_len = pane.parser.grid.scrollback_len();
                            let screen_rows = pane.parser.grid.rows as usize;
                            let total = sb_len + screen_rows;
                            let half_view = screen_rows / 2;
                            let lines_from_bottom = total.saturating_sub(line_idx).saturating_sub(1);
                            let offset = lines_from_bottom.saturating_sub(half_view);
                            let offset = offset.min(sb_len) as i32;
                            cs.scroll_offset = offset;
                            return ServerMsg::SearchResult {
                                offset,
                                matches: total_matches,
                            };
                        } else {
                            return ServerMsg::SearchResult {
                                offset: cs.scroll_offset,
                                matches: 0,
                            };
                        }
                    }
                }
            }
            ServerMsg::Error { msg: "No session attached".into() }
        }
        ClientMsg::PopupPane { command } => {
            if let Some(sid) = cs.attached_session {
                if let Some(session) = st.sessions.get_mut(&sid) {
                    let win = session.active_window_mut();
                    // Close existing popup if any
                    if let Some((old_id, _)) = win.popup.take() {
                        win.panes.remove(&old_id);
                    }

                    let pane_area_rows = cs.rows.saturating_sub(1);
                    // 80% of the terminal, centered
                    let popup_cols = (cs.cols as f32 * 0.8) as u16;
                    let popup_rows = (pane_area_rows as f32 * 0.8) as u16;
                    let popup_x = (cs.cols.saturating_sub(popup_cols)) / 2;
                    let popup_y = (pane_area_rows.saturating_sub(popup_rows)) / 2;

                    let new_id = session.alloc_pane_id();
                    let shell = st.config.default_shell.clone();
                    match Pane::spawn_with(new_id, popup_cols, popup_rows, &shell, None, command.as_deref()) {
                        Ok(pane) => {
                            let win = session.active_window_mut();
                            win.panes.insert(new_id, pane);
                            win.popup = Some((new_id, PopupRect {
                                x: popup_x,
                                y: popup_y,
                                cols: popup_cols,
                                rows: popup_rows,
                            }));
                            return build_render_msg(session, cs.cols, cs.rows, &st.config);
                        }
                        Err(e) => return ServerMsg::Error { msg: e.to_string() },
                    }
                }
            }
            ServerMsg::Error { msg: "No session attached".into() }
        }
        ClientMsg::ClosePopup => {
            if let Some(sid) = cs.attached_session {
                if let Some(session) = st.sessions.get_mut(&sid) {
                    let win = session.active_window_mut();
                    if let Some((popup_id, _)) = win.popup.take() {
                        win.panes.remove(&popup_id);
                    }
                    return build_render_msg(session, cs.cols, cs.rows, &st.config);
                }
            }
            ServerMsg::Error { msg: "No session attached".into() }
        }
        ClientMsg::NewWindow { name } => {
            if let Some(sid) = cs.attached_session {
                if let Some(session) = st.sessions.get_mut(&sid) {
                    let new_id = session.alloc_pane_id();
                    let pane_rows = cs.rows.saturating_sub(1);
                    match Pane::spawn(new_id, cs.cols, pane_rows, &st.config.default_shell) {
                        Ok(pane) => {
                            let auto_name = name.is_none();
                            let window_name = name.unwrap_or_default();
                            let mut panes = HashMap::new();
                            panes.insert(new_id, pane);
                            let window = crate::session::Window {
                                auto_name,
                                name: window_name,
                                layout: vtx_layout::LayoutNode::single(new_id),
                                panes,
                                focused_pane: new_id,
                                zoomed_pane: None,
                                popup: None,
                                current_preset: None,
                                options: Default::default(),
                                alerts: Default::default(),
                                gap: 0,
                            };
                            session.windows.push(window);
                            session.active_window = session.windows.len() - 1;
                            // Dispatch window create hook
                            let actions = st.plugins.dispatch_hook(HookEvent::WindowCreate, &HookContext {
                                session_id: Some(sid.0),
                                pane_id: Some(new_id.0),
                                ..Default::default()
                            });
                            process_plugin_actions(st, cs, actions);
                            if let Some(session) = st.sessions.get(&sid) {
                                return build_render_msg(session, cs.cols, cs.rows, &st.config);
                            }
                            return ServerMsg::Error { msg: "Session lost".into() };
                        }
                        Err(e) => return ServerMsg::Error { msg: e.to_string() },
                    }
                }
            }
            ServerMsg::Error { msg: "No session attached".into() }
        }
        ClientMsg::NextWindow => {
            if let Some(sid) = cs.attached_session {
                if let Some(session) = st.sessions.get_mut(&sid) {
                    if session.windows.len() > 1 {
                        session.active_window = (session.active_window + 1) % session.windows.len();
                    }
                    return build_render_msg(session, cs.cols, cs.rows, &st.config);
                }
            }
            ServerMsg::Error { msg: "No session attached".into() }
        }
        ClientMsg::PrevWindow => {
            if let Some(sid) = cs.attached_session {
                if let Some(session) = st.sessions.get_mut(&sid) {
                    if session.windows.len() > 1 {
                        if session.active_window == 0 {
                            session.active_window = session.windows.len() - 1;
                        } else {
                            session.active_window -= 1;
                        }
                    }
                    return build_render_msg(session, cs.cols, cs.rows, &st.config);
                }
            }
            ServerMsg::Error { msg: "No session attached".into() }
        }
        ClientMsg::SelectWindow { index } => {
            if let Some(sid) = cs.attached_session {
                if let Some(session) = st.sessions.get_mut(&sid) {
                    if index < session.windows.len() {
                        session.active_window = index;
                    }
                    return build_render_msg(session, cs.cols, cs.rows, &st.config);
                }
            }
            ServerMsg::Error { msg: "No session attached".into() }
        }
        ClientMsg::RenameWindow { name } => {
            if let Some(sid) = cs.attached_session {
                if let Some(session) = st.sessions.get_mut(&sid) {
                    let w = session.active_window_mut();
                    w.auto_name = name.is_empty();
                    w.name = name;
                    return build_render_msg(session, cs.cols, cs.rows, &st.config);
                }
            }
            ServerMsg::Error { msg: "No session attached".into() }
        }
        ClientMsg::LayoutCycle => {
            if let Some(sid) = cs.attached_session {
                if let Some(session) = st.sessions.get_mut(&sid) {
                    let win = session.active_window_mut();
                    let next_preset = win.current_preset
                        .unwrap_or(LayoutPreset::EvenHorizontal)
                        .next();
                    win.current_preset = Some(next_preset);

                    // Collect pane IDs from current layout (preserves order)
                    let pane_ids = win.layout.pane_ids();
                    win.layout = vtx_layout::build_preset(&next_preset, &pane_ids);

                    // Resize all PTYs to match the new layout
                    let pane_rows = cs.rows.saturating_sub(1);
                    let rects = session.resolve_layout(cs.cols, pane_rows);
                    let win = session.active_window_mut();
                    for (pid, rect) in &rects {
                        if let Some(pane) = win.panes.get_mut(pid) {
                            let _ = pane.resize(rect.cols, rect.rows);
                        }
                    }
                    return build_render_msg(session, cs.cols, cs.rows, &st.config);
                }
            }
            ServerMsg::Error { msg: "No session attached".into() }
        }
        ClientMsg::SelectLayout { preset } => {
            if let Some(sid) = cs.attached_session {
                if let Some(session) = st.sessions.get_mut(&sid) {
                    let win = session.active_window_mut();
                    win.current_preset = Some(preset);

                    let pane_ids = win.layout.pane_ids();
                    win.layout = vtx_layout::build_preset(&preset, &pane_ids);

                    let pane_rows = cs.rows.saturating_sub(1);
                    let rects = session.resolve_layout(cs.cols, pane_rows);
                    let win = session.active_window_mut();
                    for (pid, rect) in &rects {
                        if let Some(pane) = win.panes.get_mut(pid) {
                            let _ = pane.resize(rect.cols, rect.rows);
                        }
                    }
                    return build_render_msg(session, cs.cols, cs.rows, &st.config);
                }
            }
            ServerMsg::Error { msg: "No session attached".into() }
        }
        ClientMsg::DragBorder { border_x, border_y, horizontal, delta } => {
            if let Some(sid) = cs.attached_session {
                if let Some(session) = st.sessions.get_mut(&sid) {
                    let pane_rows = cs.rows.saturating_sub(1);
                    let area = Rect { x: 0, y: 0, cols: cs.cols, rows: pane_rows };
                    let win = session.active_window_mut();
                    win.layout.adjust_border_at(area, border_x, border_y, horizontal, delta);

                    // Resize all PTYs to match new layout
                    let rects = session.resolve_layout(cs.cols, pane_rows);
                    let win = session.active_window_mut();
                    for (pid, rect) in &rects {
                        if let Some(pane) = win.panes.get_mut(pid) {
                            let _ = pane.resize(rect.cols, rect.rows);
                        }
                    }
                    return build_render_msg(session, cs.cols, cs.rows, &st.config);
                }
            }
            ServerMsg::Error { msg: "No session attached".into() }
        }
        ClientMsg::SwapPane { dir } => {
            if let Some(sid) = cs.attached_session {
                if let Some(session) = st.sessions.get_mut(&sid) {
                    let pane_rows = cs.rows.saturating_sub(1);
                    let area = Rect { x: 0, y: 0, cols: cs.cols, rows: pane_rows };
                    let win = session.active_window_mut();
                    let focused = win.focused_pane;
                    if let Some(neighbor) = win.layout.find_neighbor(area, focused, dir) {
                        win.layout.swap_panes(focused, neighbor);
                        // Resize all PTYs to match swapped positions
                        let rects = session.resolve_layout(cs.cols, pane_rows);
                        let win = session.active_window_mut();
                        for (pid, rect) in &rects {
                            if let Some(pane) = win.panes.get_mut(pid) {
                                let _ = pane.resize(rect.cols, rect.rows);
                            }
                        }
                    }
                    return build_render_msg(session, cs.cols, cs.rows, &st.config);
                }
            }
            ServerMsg::Error { msg: "No session attached".into() }
        }
        ClientMsg::RespawnPane => {
            if let Some(sid) = cs.attached_session {
                if let Some(session) = st.sessions.get_mut(&sid) {
                    let pane_rows = cs.rows.saturating_sub(1);
                    let rects = session.resolve_layout(cs.cols, pane_rows);
                    let win = session.active_window_mut();
                    let focused = win.focused_pane;

                    // Find the rect for the focused pane
                    let rect = rects.iter().find(|(pid, _)| *pid == focused).map(|(_, r)| *r);
                    let (pcols, prows) = rect.map(|r| (r.cols, r.rows)).unwrap_or((cs.cols, pane_rows));

                    // Remove old pane and spawn a fresh one with the same ID
                    win.panes.remove(&focused);
                    match Pane::spawn(focused, pcols, prows, &st.config.default_shell) {
                        Ok(pane) => {
                            win.panes.insert(focused, pane);
                        }
                        Err(e) => return ServerMsg::Error { msg: e.to_string() },
                    }
                    return build_render_msg(session, cs.cols, cs.rows, &st.config);
                }
            }
            ServerMsg::Error { msg: "No session attached".into() }
        }
        ClientMsg::Detach => {
            // Auto-save session on detach
            if let Some(sid) = cs.attached_session {
                if let Some(session) = st.sessions.get(&sid) {
                    if let Err(e) = save_session_to_disk(session) {
                        warn!("Failed to auto-save session on detach: {e}");
                    } else {
                        info!("Auto-saved session '{}' on detach", session.name);
                    }
                }
                // Dispatch session detach hook
                let actions = st.plugins.dispatch_hook(HookEvent::SessionDetach, &HookContext {
                    session_id: Some(sid.0),
                    ..Default::default()
                });
                process_plugin_actions(st, cs, actions);
            }
            ServerMsg::Detached
        }
        ClientMsg::SaveSession => {
            if let Some(sid) = cs.attached_session {
                if let Some(session) = st.sessions.get(&sid) {
                    match save_session_to_disk(session) {
                        Ok(()) => {
                            info!("Saved session '{}'", session.name);
                            ServerMsg::SessionSaved
                        }
                        Err(e) => ServerMsg::Error { msg: format!("Failed to save session: {e}") },
                    }
                } else {
                    ServerMsg::Error { msg: "Session not found".into() }
                }
            } else {
                ServerMsg::Error { msg: "No session attached".into() }
            }
        }
        ClientMsg::RestoreSession { name } => {
            match restore_session_from_disk(st, cs, &name) {
                Ok(msg) => msg,
                Err(e) => ServerMsg::Error { msg: format!("Failed to restore session: {e}") },
            }
        }
        ClientMsg::ListSavedSessions => {
            match list_saved_sessions() {
                Ok(list) => ServerMsg::SavedSessions { list },
                Err(e) => ServerMsg::Error { msg: format!("Failed to list saved sessions: {e}") },
            }
        }
        ClientMsg::SourceConfig { path } => {
            let result = if let Some(ref p) = path {
                vtx_core::lua_config::load_from_path(std::path::Path::new(p))
            } else {
                // Reload from default config path
                let lua_cfg = vtx_core::lua_config::load();
                Ok(lua_cfg)
            };
            match result {
                Ok(lua_cfg) => {
                    st.config.reload_from_lua(lua_cfg);
                    st.tables = st.config.tables.clone();
                    st.binding_revision = st.binding_revision.wrapping_add(1);
                    st.frame_tx.send_modify(|v| *v = v.wrapping_add(1));
                    info!("Config reloaded{}", path.map(|p| format!(" from {p}")).unwrap_or_default());
                    ServerMsg::ConfigReloaded
                }
                Err(e) => ServerMsg::Error { msg: format!("Config reload failed: {e}") },
            }
        }
        ClientMsg::KillSession { name } => {
            let found = st.sessions.iter()
                .find(|(_, s)| s.name == name)
                .map(|(id, _)| *id);
            if let Some(sid) = found {
                st.sessions.remove(&sid);
                if cs.attached_session == Some(sid) {
                    cs.attached_session = None;
                }
                info!("Killed session '{name}'");
                ServerMsg::SessionKilled { name }
            } else {
                ServerMsg::Error { msg: format!("Session '{name}' not found") }
            }
        }
        ClientMsg::SwitchTheme { name } => {
            if let Some(theme) = vtx_core::lua_config::find_theme(&name) {
                st.config.status_bg = theme.status_bg.as_tuple();
                st.config.status_fg = theme.status_fg.as_tuple();
                // Themes are colours: keep the user's window formats.
                let (wf, wcf) = (st.config.status_bar.window_format.take(), st.config.status_bar.window_current_format.take());
                st.config.status_bar = theme.bar;
                st.config.status_bar.window_format = wf;
                st.config.status_bar.window_current_format = wcf;
                st.active_theme = theme.name.to_string();
                info!("Switched theme to '{}'", theme.name);
                ServerMsg::ConfigReloaded
            } else {
                ServerMsg::Error { msg: format!("Unknown theme: {name}") }
            }
        }
        ClientMsg::ListThemes => {
            let themes = vtx_core::lua_config::builtin_themes()
                .iter()
                .map(|t| t.name.to_string())
                .collect();
            ServerMsg::ThemeList { themes, active: st.active_theme.clone() }
        }
        ClientMsg::KillServer => {
            info!("Server shutdown requested by client");
            // Clean up socket and exit
            let socket_path = st.config.socket_path.clone();
            let _ = std::fs::remove_file(&socket_path);
            // Send response then exit
            // We use std::process::exit after sending the response
            // The caller will handle sending ServerShutdown and then the process exits
            ServerMsg::ServerShutdown
        }
    }
}

/// Process plugin actions returned by hook dispatch.
fn process_plugin_actions(
    st: &mut ServerState,
    cs: &mut ClientState,
    actions: Vec<vtx_plugin::lua_plugin::PluginAction>,
) {
    use vtx_plugin::lua_plugin::PluginAction;

    // A command can fire another hook. Bound reentrant calls so a plugin
    // cannot recurse indefinitely by running new-window from a window hook.
    if actions.is_empty() || st.plugin_depth >= 8 { return; }
    st.plugin_depth += 1;
    for action in actions {
        match action {
            PluginAction::VtxCommand { line, reply } => {
                let (output, error) = match commands::run(st, cs, &line) {
                    ServerMsg::CommandResult { output, error } => (output, error),
                    ServerMsg::Error { msg } => (vec![], Some(msg)),
                    ServerMsg::ServerShutdown => std::process::exit(0),
                    _ => (vec![], None),
                };
                if let Some(reply) = reply {
                    process_plugin_actions(st, cs, reply.deliver(output, error));
                } else if let Some(error) = error {
                    warn!("plugin command failed: {error}");
                }
                st.frame_tx.send_modify(|v| *v = v.wrapping_add(1));
            }
            PluginAction::Notify { message } => {
                info!("[plugin] {message}");
            }
            PluginAction::Split { horizontal } => {
                if let Some(sid) = cs.attached_session {
                    if let Some(session) = st.sessions.get_mut(&sid) {
                        let target = session.active_window().focused_pane;
                        let dir = if horizontal {
                            vtx_layout::SplitDir::Horizontal
                        } else {
                            vtx_layout::SplitDir::Vertical
                        };
                        let pane_rows = cs.rows.saturating_sub(1);
                        let _ = session.split_pane(target, dir, &st.config.default_shell, cs.cols, pane_rows);
                    }
                }
            }
            PluginAction::SendKeys { pane_id, data } => {
                if let Some(sid) = cs.attached_session {
                    if let Some(session) = st.sessions.get_mut(&sid) {
                        let pid = PaneId(pane_id);
                        let win = session.active_window_mut();
                        if let Some(pane) = win.panes.get_mut(&pid) {
                            let _ = pane.write_input(&data);
                        }
                    }
                }
            }
            PluginAction::NewWindow { name } => {
                if let Some(sid) = cs.attached_session {
                    if let Some(session) = st.sessions.get_mut(&sid) {
                        let new_id = session.alloc_pane_id();
                        let pane_rows = cs.rows.saturating_sub(1);
                        if let Ok(pane) = Pane::spawn(new_id, cs.cols, pane_rows, &st.config.default_shell) {
                            let mut panes = HashMap::new();
                            panes.insert(new_id, pane);
                            let window = crate::session::Window {
                                auto_name: name.is_none(),
                                name: name.unwrap_or_default(),
                                layout: vtx_layout::LayoutNode::single(new_id),
                                panes,
                                focused_pane: new_id,
                                zoomed_pane: None,
                                popup: None,
                                current_preset: None,
                                options: Default::default(),
                                alerts: Default::default(),
                                gap: 0,
                            };
                            session.windows.push(window);
                            session.active_window = session.windows.len() - 1;
                        }
                    }
                }
            }
            PluginAction::RunCommand { command } => {
                if let Some(sid) = cs.attached_session {
                    if let Some(session) = st.sessions.get_mut(&sid) {
                        let target = session.active_window().focused_pane;
                        let new_id = session.alloc_pane_id();
                        let pane_rows = cs.rows.saturating_sub(1);
                        let shell_cmd = format!("sh -c '{}'", command.replace('\'', "'\\''"));
                        if let Ok(pane) = Pane::spawn(new_id, cs.cols, pane_rows, &shell_cmd) {
                            let win = session.active_window_mut();
                            win.panes.insert(new_id, pane);
                            win.layout.split(target, new_id, vtx_layout::SplitDir::Vertical);
                            win.focused_pane = new_id;
                        }
                    }
                }
            }
            PluginAction::SetLayout { preset } => {
                if let Some(sid) = cs.attached_session {
                    if let Some(session) = st.sessions.get_mut(&sid) {
                        let lp = match preset.as_str() {
                            "even-horizontal" | "even-h" => Some(LayoutPreset::EvenHorizontal),
                            "even-vertical" | "even-v" => Some(LayoutPreset::EvenVertical),
                            "main-vertical" | "main-v" => Some(LayoutPreset::MainVertical),
                            "main-horizontal" | "main-h" => Some(LayoutPreset::MainHorizontal),
                            "tiled" => Some(LayoutPreset::Tiled),
                            _ => None,
                        };
                        if let Some(lp) = lp {
                            let win = session.active_window_mut();
                            win.current_preset = Some(lp);
                            let pane_ids = win.layout.pane_ids();
                            win.layout = vtx_layout::build_preset(&lp, &pane_ids);
                        }
                    }
                }
            }
            PluginAction::RenameWindow { name } => {
                if let Some(sid) = cs.attached_session {
                    if let Some(session) = st.sessions.get_mut(&sid) {
                        let w = session.active_window_mut();
                        w.auto_name = name.is_empty();
                        w.name = name;
                    }
                }
            }
            PluginAction::ZoomPane => {
                if let Some(sid) = cs.attached_session {
                    if let Some(session) = st.sessions.get_mut(&sid) {
                        let win = session.active_window_mut();
                        let focused = win.focused_pane;
                        if win.zoomed_pane == Some(focused) {
                            win.zoomed_pane = None;
                        } else {
                            win.zoomed_pane = Some(focused);
                        }
                    }
                }
            }
            PluginAction::SelectWindow { index } => {
                if let Some(sid) = cs.attached_session {
                    if let Some(session) = st.sessions.get_mut(&sid) {
                        if index < session.windows.len() {
                            session.active_window = index;
                        }
                    }
                }
            }
            PluginAction::KillPane => {
                if let Some(sid) = cs.attached_session {
                    if let Some(session) = st.sessions.get_mut(&sid) {
                        let target = session.active_window().focused_pane;
                        let wi = session.active_window;
                        session.remove_pane(wi, target);
                        if session.windows.is_empty() {
                            st.sessions.remove(&sid);
                            cs.attached_session = None;
                        } else {
                            session.reflow_active();
                        }
                    }
                }
            }
            PluginAction::Popup { command } => {
                if let Some(sid) = cs.attached_session {
                    if let Some(session) = st.sessions.get_mut(&sid) {
                        let pane_area_rows = cs.rows.saturating_sub(1);
                        let popup_cols = (cs.cols as f32 * 0.8) as u16;
                        let popup_rows = (pane_area_rows as f32 * 0.8) as u16;
                        let popup_x = (cs.cols.saturating_sub(popup_cols)) / 2;
                        let popup_y = (pane_area_rows.saturating_sub(popup_rows)) / 2;
                        let new_id = session.alloc_pane_id();
                        let shell = command.unwrap_or_else(|| st.config.default_shell.clone());
                        if let Ok(pane) = Pane::spawn(new_id, popup_cols, popup_rows, &shell) {
                            let win = session.active_window_mut();
                            if let Some((old_id, _)) = win.popup.take() {
                                win.panes.remove(&old_id);
                            }
                            win.panes.insert(new_id, pane);
                            win.popup = Some((new_id, vtx_core::ipc::PopupRect {
                                x: popup_x, y: popup_y, cols: popup_cols, rows: popup_rows,
                            }));
                        }
                    }
                }
            }
        }
    }
    st.plugin_depth -= 1;
}

/// Directory where saved sessions are stored.
fn sessions_dir() -> PathBuf {
    let config_dir = std::env::var("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
            PathBuf::from(home).join(".config")
        });
    config_dir.join("vtx").join("sessions")
}

/// Save a session's state to disk as JSON.
fn save_session_to_disk(session: &Session) -> std::result::Result<(), String> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();

    let mut saved_windows = Vec::new();
    for win in &session.windows {
        let mut saved_panes = Vec::new();
        for (pid, pane) in &win.panes {
            saved_panes.push(SavedPane {
                id: pid.0,
                cwd: pane.read_cwd(),
                command: None, // Could be extended to read /proc/<pid>/cmdline
            });
        }
        let layout_json = serde_json::to_string(&win.layout)
            .map_err(|e| format!("layout serialize: {e}"))?;
        saved_windows.push(SavedWindow {
            auto_name: win.auto_name,
            name: win.name.clone(),
            panes: saved_panes,
            layout: layout_json,
            focused_pane: win.focused_pane.0,
            options: win.options.clone(),
            gap: win.gap,
        });
    }

    let saved = SavedSession {
        name: session.name.clone(),
        windows: saved_windows,
        active_window: session.active_window,
        saved_at: now,
        options: session.options.clone(),
    };

    let dir = sessions_dir();
    std::fs::create_dir_all(&dir).map_err(|e| format!("create dir: {e}"))?;
    let path = dir.join(format!("{}.json", session.name));
    let json = serde_json::to_string_pretty(&saved)
        .map_err(|e| format!("serialize: {e}"))?;
    std::fs::write(&path, json).map_err(|e| format!("write: {e}"))?;
    Ok(())
}

/// Restore a session from a saved JSON file on disk.
fn restore_session_from_disk(
    st: &mut ServerState,
    cs: &mut ClientState,
    name: &str,
) -> std::result::Result<ServerMsg, String> {
    let path = sessions_dir().join(format!("{name}.json"));
    let json = std::fs::read_to_string(&path)
        .map_err(|e| format!("read {}: {e}", path.display()))?;
    let saved: SavedSession = serde_json::from_str(&json)
        .map_err(|e| format!("parse: {e}"))?;

    let sid = SessionId(st.next_session_id);
    st.next_session_id += 1;

    let pane_rows = pane_rows(&st.config, &saved.options, cs.rows);
    let shell = st.config.string(Some(&saved.options), "default-shell");

    // Build the first window's first pane to create the session
    let first_saved_win = saved.windows.first()
        .ok_or_else(|| "Saved session has no windows".to_string())?;
    let first_saved_pane = first_saved_win.panes.first()
        .ok_or_else(|| "Saved window has no panes".to_string())?;

    let first_pane_id = PaneId(first_saved_pane.id);
    let first_pane = if let Some(ref cwd) = first_saved_pane.cwd {
        Pane::spawn_in_cwd(first_pane_id, cs.cols, pane_rows, &shell, cwd)
    } else {
        Pane::spawn(first_pane_id, cs.cols, pane_rows, &shell)
    }.map_err(|e| format!("spawn pane: {e}"))?;

    let mut session = Session::new(sid, saved.name.clone(), first_pane);
    session.options = saved.options.clone();

    // Restore the first window's remaining panes and layout
    {
        let win = &mut session.windows[0];
        win.name = first_saved_win.name.clone();
        win.auto_name = first_saved_win.auto_name;
        win.options = first_saved_win.options.clone();

        // Spawn remaining panes for the first window
        for sp in first_saved_win.panes.iter().skip(1) {
            let pane_id = PaneId(sp.id);
            let pane = if let Some(ref cwd) = sp.cwd {
                Pane::spawn_in_cwd(pane_id, cs.cols, pane_rows, &shell, cwd)
            } else {
                Pane::spawn(pane_id, cs.cols, pane_rows, &shell)
            }.map_err(|e| format!("spawn pane: {e}"))?;
            win.panes.insert(pane_id, pane);
        }

        // Restore layout
        if let Ok(layout) = serde_json::from_str(&first_saved_win.layout) {
            win.layout = layout;
        }
        win.focused_pane = PaneId(first_saved_win.focused_pane);
    }

    // Restore additional windows
    for saved_win in saved.windows.iter().skip(1) {
        if saved_win.panes.is_empty() {
            continue;
        }
        let first_sp = &saved_win.panes[0];
        let first_id = PaneId(first_sp.id);
        let first_pane = if let Some(ref cwd) = first_sp.cwd {
            Pane::spawn_in_cwd(first_id, cs.cols, pane_rows, &shell, cwd)
        } else {
            Pane::spawn(first_id, cs.cols, pane_rows, &shell)
        }.map_err(|e| format!("spawn pane: {e}"))?;

        let mut panes = HashMap::new();
        panes.insert(first_id, first_pane);

        for sp in saved_win.panes.iter().skip(1) {
            let pane_id = PaneId(sp.id);
            let pane = if let Some(ref cwd) = sp.cwd {
                Pane::spawn_in_cwd(pane_id, cs.cols, pane_rows, &shell, cwd)
            } else {
                Pane::spawn(pane_id, cs.cols, pane_rows, &shell)
            }.map_err(|e| format!("spawn pane: {e}"))?;
            panes.insert(pane_id, pane);
        }

        let layout = serde_json::from_str(&saved_win.layout)
            .unwrap_or_else(|_| vtx_layout::LayoutNode::single(first_id));

        let win = crate::session::Window {
            auto_name: saved_win.auto_name,
            name: saved_win.name.clone(),
            layout,
            panes,
            focused_pane: PaneId(saved_win.focused_pane),
            zoomed_pane: None,
            popup: None,
            current_preset: None,
            options: saved_win.options.clone(),
            alerts: Default::default(),
            gap: saved_win.gap,
        };
        session.windows.push(win);
    }

    // Restore active window index
    if saved.active_window < session.windows.len() {
        session.active_window = saved.active_window;
    }

    st.sessions.insert(sid, session);
    cs.attached_session = Some(sid);
    info!("Restored session '{}' as {sid}", saved.name);

    Ok(ServerMsg::SessionReady {
        session: sid,
        cols: cs.cols,
        rows: cs.rows,
    })
}

/// List saved session names from disk.
fn list_saved_sessions() -> std::result::Result<Vec<String>, String> {
    let dir = sessions_dir();
    if !dir.exists() {
        return Ok(vec![]);
    }
    let mut names = Vec::new();
    let entries = std::fs::read_dir(&dir)
        .map_err(|e| format!("read dir: {e}"))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("read entry: {e}"))?;
        let path = entry.path();
        if path.extension().map(|e| e == "json").unwrap_or(false) {
            if let Some(stem) = path.file_stem() {
                names.push(stem.to_string_lossy().into_owned());
            }
        }
    }
    names.sort();
    Ok(names)
}

fn pane_rows(cfg: &Config, opts: &vtx_core::options::Options, rows: u16) -> u16 {
    rows.saturating_sub(u16::from(vtx_core::options::flag(&[opts, &cfg.options], "status")))
}

fn build_render_msg(session: &Session, cols: u16, total_rows: u16, cfg: &Config) -> ServerMsg {
    build_render_msg_scrolled(session, cols, total_rows, 0, cfg, None)
}

fn build_render_msg_scrolled(session: &Session, cols: u16, total_rows: u16, scroll_offset: i32, cfg: &Config, anim: Option<&AnimationRegistry>) -> ServerMsg {
    let pane_area_rows = pane_rows(cfg, &session.options, total_rows);
    let top = u16::from(pane_area_rows != total_rows && cfg.string(Some(&session.options), "status-position") == "top");
    let offset = scroll_offset.max(0) as usize;
    let win = session.active_window();
    let focused_id = win.focused_pane;

    // If a pane is zoomed, render only that pane at full size with no borders.
    if let Some(zoomed_id) = win.zoomed_pane {
        let panes: Vec<PaneRender> = win
            .panes
            .get(&zoomed_id)
            .map(|pane| {
                let content = if zoomed_id == focused_id && offset > 0 {
                    pane.parser.grid.content_cells_scrolled(offset)
                } else {
                    pane.parser.grid.content_cells()
                };
                let cursor_visible = if zoomed_id == focused_id && offset > 0 {
                    false
                } else {
                    pane.parser.grid.cursor_visible
                };
                vec![PaneRender {
                    id: zoomed_id,
                    x: 0,
                    y: top,
                    cols,
                    rows: pane_area_rows,
                    content,
                    cursor_x: pane.parser.grid.cursor_x,
                    cursor_y: pane.parser.grid.cursor_y,
                    cursor_visible,
                    floating: false,
                    modes: pane.parser.grid.input_modes(),
                }]
            })
            .unwrap_or_default();

        let status = build_status_bar(session, cfg, false);

        return ServerMsg::Render {
            panes,
            focused: focused_id,
            borders: vec![],
            status,
            total_rows,
            copy_mode: false,
            clipboard: None,
            bell: false,
        };
    }

    let area = Rect { x: 0, y: top, cols, rows: pane_area_rows };

    let rects = win.layout.resolve(area);
    let borders = win.layout.borders(area);

    let mut panes: Vec<PaneRender> = rects
        .iter()
        .filter_map(|(pid, rect)| {
            win.panes.get(pid).map(|pane| {
                // Only apply scroll offset to the focused pane
                let content = if *pid == focused_id && offset > 0 {
                    pane.parser.grid.content_cells_scrolled(offset)
                } else {
                    pane.parser.grid.content_cells()
                };
                let cursor_visible = if *pid == focused_id && offset > 0 {
                    false // hide cursor when scrolling
                } else {
                    pane.parser.grid.cursor_visible
                };
                PaneRender {
                    id: *pid,
                    x: rect.x,
                    y: rect.y,
                    cols: rect.cols,
                    rows: rect.rows,
                    content,
                    cursor_x: pane.parser.grid.cursor_x,
                    cursor_y: pane.parser.grid.cursor_y,
                    cursor_visible,
                    floating: false,
                    modes: pane.parser.grid.input_modes(),
                }
            })
        })
        .collect();

    // If there's a popup, add it as a floating pane
    if let Some((popup_id, popup_rect)) = &win.popup {
        if let Some(pane) = win.panes.get(popup_id) {
            panes.push(PaneRender {
                id: *popup_id,
                x: popup_rect.x,
                y: popup_rect.y.saturating_add(top),
                cols: popup_rect.cols,
                rows: popup_rect.rows,
                content: pane.parser.grid.content_cells(),
                cursor_x: pane.parser.grid.cursor_x,
                cursor_y: pane.parser.grid.cursor_y,
                cursor_visible: pane.parser.grid.cursor_visible,
                floating: true,
                modes: pane.parser.grid.input_modes(),
            });
        }
    }

    // Inject panes that are mid-close animation. These were removed from
    // win.layout (so they're absent from `rects`) but kept in win.panes so we
    // can keep drawing them shrinking toward nothing.
    if let Some(anim) = anim {
        let now = std::time::Instant::now();
        for (pid, pane) in win.panes.iter() {
            if let Some(r) = anim.pane_rect(session.id, *pid, now) {
                if r.cols == 0 || r.rows == 0 {
                    continue;
                }
                panes.push(PaneRender {
                    id: *pid,
                    x: r.x,
                    y: r.y.saturating_add(top),
                    cols: r.cols,
                    rows: r.rows,
                    content: pane.parser.grid.content_cells(),
                    cursor_x: 0,
                    cursor_y: 0,
                    cursor_visible: false,
                    floating: true,
                    // Dying pane: never route input to it.
                    modes: Default::default(),
                });
            }
        }
    }

    let status = build_status_bar(session, cfg, false);

    let border_data: Vec<(u16, u16, u16, bool)> = borders
        .iter()
        .map(|b| (b.x, b.y, b.length, b.horizontal))
        .collect();

    // When popup is active, focus the popup pane for cursor positioning
    let effective_focused = if let Some((popup_id, _)) = win.popup {
        popup_id
    } else {
        win.focused_pane
    };

    ServerMsg::Render {
        panes,
        focused: effective_focused,
        borders: border_data,
        status,
        total_rows,
        copy_mode: false,
        clipboard: None,
        bell: false,
    }
}

/// Build the styled status bar from the user's StatusBarConfig segments.
/// Segment text is a template: vtx's own variables (`#{session}`,
/// `#{windows}`, `#{git}`, `#{cpu}`, ...) plus tmux formats and styles
/// (`#S`, `#{?client_prefix,...}`, `#[fg=red]`, `%H:%M`).
fn build_status_bar(session: &Session, cfg: &Config, client_prefix: bool) -> StyledStatus {
    use crate::format::{self, FormatCtx};
    use crate::status;

    let status_cfg = &cfg.status_bar;
    let hidden = !vtx_core::options::flag(&[&session.options, &cfg.options], "status");
    let top = cfg.string(Some(&session.options), "status-position") == "top";
    let base = cfg.number(Some(&session.options), "base-index");
    let title = vtx_core::options::flag(&[&session.options, &cfg.options], "set-titles")
        .then(|| format!("{}: {}", session.name, session.active_window().name).chars().filter(|c| !c.is_control()).collect());
    // A pending message (display-message, run-shell) replaces the bar.
    if let Some((text, until)) = &session.message
        && *until > std::time::Instant::now()
    {
        return StyledStatus { top, hidden, title, ..StyledStatus::simple(&format!(" {text}"), (0x1a, 0x1b, 0x26), (0xe0, 0xaf, 0x68)) };
    }

    let win = session.active_window();
    let fctx = FormatCtx {
        session,
        win: session.active_window,
        pane: win.focused_pane,
        base_index: base,
        pane_base_index: cfg.number(Some(&win.options), "pane-base-index"),
        global: &cfg.options,
        client_prefix,
    };

    // The plain-text window list for `#{windows}` used inside other text.
    let window_list = || -> String {
        session
            .windows
            .iter()
            .enumerate()
            .map(|(i, w)| format!("{}:{}{}", session.window_number(i, base), w.name, format::window_flags(session, i)))
            .collect::<Vec<_>>()
            .join(" \u{2502} ")
    };

    // vtx's own template variables.
    let vtx_var = |var: &str| -> Option<String> {
        match var {
            "session" => Some(session.name.clone()),
            "windows" => Some(window_list()),
            "git" => {
                let g = win.panes.get(&win.focused_pane)
                    .and_then(|p| p.read_cwd())
                    .and_then(|cwd| status::git_info(std::path::Path::new(&cwd)))?;
                let mut s = format!("\u{e0a0} {}", g.branch);
                if g.dirty { s.push('*'); }
                if g.ahead > 0 { s.push_str(&format!("\u{2191}{}", g.ahead)); }
                if g.behind > 0 { s.push_str(&format!("\u{2193}{}", g.behind)); }
                Some(s)
            }
            "cpu" => {
                let sys = status::sys_info();
                Some(format!("cpu {:.0}%", sys.cpu_pct))
            }
            "mem" => {
                let sys = status::sys_info();
                Some(format!("{}/{}", status::format_mem(sys.mem_used_mb), status::format_mem(sys.mem_total_mb)))
            }
            "time" => Some(status::local_time()),
            "pane" => Some(format!("{}", win.focused_pane)),
            "cwd" => {
                let cwd = win.panes.get(&win.focused_pane)
                    .and_then(|p| p.read_cwd())?;
                let home = std::env::var("HOME").unwrap_or_default();
                if !home.is_empty() && cwd.starts_with(&home) {
                    Some(format!("~{}", &cwd[home.len()..]))
                } else {
                    Some(cwd)
                }
            }
            _ => None,
        }
    };

    // Expand a segment's template. Returns None if a variable came out
    // empty and left nothing to show (e.g. #{git} outside a repo), so the
    // segment is dropped rather than drawn as an empty block.
    let resolve_text = |text: &str| -> Option<String> {
        let had_empty = std::cell::Cell::new(false);
        let lookup = |name: &str| {
            let v = vtx_var(name).or_else(|| format::var(&fctx, name));
            if v.as_deref().is_none_or(str::is_empty) {
                had_empty.set(true);
            }
            v
        };
        let result = format::expand_with(&format::strftime(text), &lookup);
        if result.is_empty() || (had_empty.get() && result.trim().is_empty()) {
            return None;
        }
        Some(result)
    };

    // A run of text with tmux `#[...]` styles split into segments.
    let styled = |text: &str, fg, bg, bold, click: Option<String>| -> Vec<StatusSegment> {
        format::style_runs(text, fg, bg, bold)
            .into_iter()
            .map(|r| StatusSegment { text: r.text, fg: r.fg, bg: r.bg, bold: r.bold, click: click.clone() })
            .collect()
    };

    let apply_style = |style: &str, fg, bg, bold| {
        format::style_runs(&format!("#[{style}]x"), fg, bg, bold).last()
            .map_or((fg, bg, bold), |r| (r.fg, r.bg, r.bold))
    };
    let bar_style = cfg.string(Some(&session.options), "status-style");
    let (bar_fg, bar_bg, bar_bold) = apply_style(&bar_style, cfg.status_fg, status_cfg.bg.as_tuple(), false);
    let blend = |a: (u8, u8, u8), b: (u8, u8, u8)| {
        (
            ((a.0 as u16 + b.0 as u16) / 2) as u8,
            ((a.1 as u16 + b.1 as u16) / 2) as u8,
            ((a.2 as u16 + b.2 as u16) / 2) as u8,
        )
    };

    // Build individual window tab segments (clickable).
    let build_window_tabs = |base_fg: (u8, u8, u8), base_bg: (u8, u8, u8), bold: bool| -> Vec<StatusSegment> {
        session.windows.iter().enumerate().flat_map(|(i, w)| {
            let is_active = i == session.active_window;
            let wctx = fctx.for_window(i);
            let opt = |name| w.options.get(name).or_else(|| cfg.options.get(name)).map(ToString::to_string);
            let standard = || opt("window-status-format").or_else(|| status_cfg.window_format.clone());
            let fmt = if is_active {
                opt("window-status-current-format").or_else(|| status_cfg.window_current_format.clone()).or_else(standard)
            } else { standard() };
            let label = match fmt {
                Some(f) => format::expand(&wctx, &format::strftime(&f)),
                None => format!(" {}:{}{} ", session.window_number(i, base), w.name, format::window_flags(session, i)),
            };
            // Active tab gets the configured colours; inactive tabs are
            // dimmed toward the bar, and flagged ones stand out (tmux's
            // window-status-bell-style / -activity-style).
            let (fg, bg, bold) = if is_active {
                (base_fg, base_bg, bold)
            } else if w.alerts.bell {
                ((0x1a, 0x1b, 0x26), (0xf7, 0x76, 0x8e), true)
            } else if w.alerts.activity {
                ((0x1a, 0x1b, 0x26), (0xe0, 0xaf, 0x68), true)
            } else if w.alerts.silence {
                ((0x1a, 0x1b, 0x26), (0xbb, 0x9a, 0xf7), true)
            } else {
                (blend(base_fg, bar_bg), blend(base_bg, bar_bg), false)
            };
            let kind = if w.alerts.bell { "window-status-bell-style" }
                else if w.alerts.activity { "window-status-activity-style" }
                else if is_active { "window-status-current-style" }
                else { "window-status-style" };
            let (fg, bg, bold) = apply_style(&cfg.string(Some(&w.options), kind), fg, bg, bold);
            styled(&label, fg, bg, bold, Some(format!("select-window-{}", i)))
        }).collect()
    };

    let build_segments = |defs: &[vtx_core::lua_config::SegmentDef]| -> Vec<StatusSegment> {
        let mut out = Vec::new();
        for seg in defs {
            // Special case: if the segment text is purely #{windows}, expand to per-tab segments
            let trimmed = seg.text.trim();
            if trimmed == "#{windows}" {
                let (fg, bg, bold) = apply_style(&bar_style, seg.fg.as_tuple(), seg.bg.as_tuple(), seg.bold);
                let tabs = build_window_tabs(fg, bg, bold);
                out.extend(tabs);
                continue;
            }
            if let Some(text) = resolve_text(&seg.text) {
                let (fg, bg, bold) = apply_style(&bar_style, seg.fg.as_tuple(), seg.bg.as_tuple(), seg.bold);
                out.extend(styled(&text, fg, bg, bold, None));
            }
        }
        out
    };

    let side = |name: &str, defs: &[vtx_core::lua_config::SegmentDef]| {
        match session.options.get(name).or_else(|| cfg.options.get(name)) {
            Some(value) => {
                let value = value.to_string();
                if value.trim() == "#{windows}" { return build_window_tabs(bar_fg, bar_bg, bar_bold); }
                resolve_text(&value).map_or_else(Vec::new, |text| styled(&text, bar_fg, bar_bg, bar_bold, None))
            }
            None => build_segments(defs),
        }
    };
    let mut left = side("status-left", &status_cfg.left);
    let right = side("status-right", &status_cfg.right);

    // Add [+] new tab button after the left segments
    left.push(StatusSegment {
        text: " + ".to_string(),
        fg: bar_bg,
        bg: (0x56, 0x5f, 0x89), // muted accent
        bold: true,
        click: Some("new-window".to_string()),
    });

    // Mode indicators as bright left segments.
    let mut marks = Vec::new();
    if win.zoomed_pane.is_some() {
        marks.push("[Z]");
    } else if win.popup.is_some() {
        marks.push("[POPUP]");
    }
    if win.flag(&cfg.options, "synchronize-panes") {
        marks.push("[SYNC]");
    }
    for m in marks {
        left.push(StatusSegment {
            text: format!(" {m} "),
            fg: (0x1a, 0x1b, 0x26),
            bg: (0xe0, 0xaf, 0x68),
            bold: true,
            click: None,
        });
    }

    StyledStatus {
        top, hidden, title, left,
        right,
        bg: bar_bg,
    }
}

/// Discover and load plugins from `~/.config/vtx/plugins/`.
fn load_plugins_from_dir(mgr: &mut PluginManager) {
    let plugin_dir = match dirs_path("plugins") {
        Some(p) => p,
        None => return,
    };

    if !plugin_dir.is_dir() {
        return;
    }

    let entries = match std::fs::read_dir(&plugin_dir) {
        Ok(e) => e,
        Err(e) => {
            warn!("Failed to read plugin dir {}: {e}", plugin_dir.display());
            return;
        }
    };

    for entry in entries.flatten() {
        let path = entry.path();
        match path.extension().and_then(|e| e.to_str()) {
            Some("lua") => {
                match mgr.load_lua_plugin(&path) {
                    Ok(name) => info!("Loaded Lua plugin: {name}"),
                    Err(e) => warn!("Failed to load {}: {e}", path.display()),
                }
            }
            Some("wasm") => {
                match mgr.load_wasm_plugin(&path) {
                    Ok(name) => info!("Loaded WASM plugin: {name}"),
                    Err(e) => warn!("Failed to load {}: {e}", path.display()),
                }
            }
            _ => {}
        }
    }
}

/// Drain pending PTY output from every pane of every session into its grid,
/// raising activity/bell/silence alerts as it goes. Returns `true` if any
/// pane produced output or an alert changed. Runs regardless of whether a
/// client is attached, so detached sessions don't accumulate unbounded output.
fn drain_all_sessions(state: &mut ServerState) -> bool {
    let mut any_output = false;
    let now = std::time::Instant::now();
    let global = &state.config.options;
    for session in state.sessions.values_mut() {
        let base = state.config.number(Some(&session.options), "base-index");
        let history = state.config.number(Some(&session.options), "history-limit");
        let mut out = AlertOutcome::default();
        any_output |= session.renumber(global);
        let numbers = session.window_numbers(base);
        for (wi, window) in session.windows.iter_mut().enumerate() {
            let mut activity = false;
            let mut bell = false;
            for pane in window.panes.values_mut() {
                if history != pane.parser.grid.scrollback_limit {
                    pane.parser.grid.set_scrollback_limit(history);
                    any_output = true;
                }
                let seq = pane.output_seq;
                if pane.drain_output() {
                    any_output = true;
                }
                activity |= pane.output_seq != seq;
                bell |= std::mem::take(&mut pane.parser.grid.bell);
            }
            check_alerts(window, wi == session.active_window, activity, bell, now, global, numbers[wi], &mut out);
        }
        any_output |= out.changed;
        if out.ring {
            // visual-bell shows a message instead of ringing the terminal.
            if vtx_core::options::flag(&[&session.options, global], "visual-bell") {
                session.show_message(out.message.unwrap_or_default());
            } else {
                session.bell_seq = session.bell_seq.wrapping_add(1);
            }
            any_output = true;
        }
        any_output |= session.clear_active_alerts();
    }
    any_output
}

/// What a tick's alert checks asked the session to do.
#[derive(Default)]
struct AlertOutcome {
    /// A window's alert flags changed (redraw the status bar).
    changed: bool,
    /// A bell should reach attached clients' terminals.
    ring: bool,
    /// The visual-bell message, if one rang.
    message: Option<String>,
}

/// tmux's alerts for one window after a drain: `activity` (it produced
/// output) and `bell` (a pane rang). Flags are only raised on windows that
/// aren't active; `number` is the window's displayed index.
#[allow(clippy::too_many_arguments)]
fn check_alerts(
    window: &mut crate::session::Window,
    is_active: bool,
    activity: bool,
    bell: bool,
    now: std::time::Instant,
    global: &vtx_core::options::Options,
    number: usize,
    out: &mut AlertOutcome,
) {
    let monitor_activity = window.flag(global, "monitor-activity");
    let monitor_bell = window.flag(global, "monitor-bell");
    let silence_secs = window.number(global, "monitor-silence");
    let alerts = &mut window.alerts;
    if activity {
        alerts.last_output = now;
        alerts.silence_armed = true;
        if monitor_activity && !is_active && !alerts.activity {
            alerts.activity = true;
            out.changed = true;
        }
    }
    if bell && monitor_bell {
        // Like tmux's bell-action any: a bell in any window reaches the
        // terminal (or, with visual-bell, the status line).
        out.ring = true;
        if is_active {
            out.message.get_or_insert_with(|| "Bell in current window".into());
        } else {
            out.message = Some(format!("Bell in window {number}"));
            if !alerts.bell {
                alerts.bell = true;
                out.changed = true;
            }
        }
    }
    if silence_secs > 0 && alerts.silence_armed && now.duration_since(alerts.last_output).as_secs() >= silence_secs as u64 {
        // The timer fires once per quiet spell, like tmux's.
        alerts.silence_armed = false;
        if !is_active && !alerts.silence {
            alerts.silence = true;
            out.changed = true;
        }
    }
}

/// Remove panes whose process has exited, collapsing their splits and tearing
/// down windows and sessions that end up empty. Returns true if anything was
/// removed so attached clients re-render (or learn their session is gone).
fn reap_dead_panes(state: &mut ServerState) -> bool {
    let mut dead: Vec<(SessionId, usize, PaneId)> = Vec::new();
    for (sid, session) in &state.sessions {
        for (wi, win) in session.windows.iter().enumerate() {
            for (pid, pane) in &win.panes {
                if pane.dead {
                    dead.push((*sid, wi, *pid));
                }
            }
        }
    }
    if dead.is_empty() {
        return false;
    }

    // Remove from the highest window index down so earlier indices stay valid
    // when a window is dropped.
    dead.sort_by(|a, b| b.1.cmp(&a.1));
    for (sid, wi, pid) in dead {
        // Notify plugins. There's no client context to apply their actions
        // against here, so they're dropped.
        let _ = state.plugins.dispatch_hook(HookEvent::PaneClose, &HookContext {
            pane_id: Some(pid.0),
            session_id: Some(sid.0),
            ..Default::default()
        });
        let Some(session) = state.sessions.get_mut(&sid) else { continue };
        session.remove_pane(wi, pid);
        if session.windows.is_empty() {
            info!("Session '{}' ended: last pane exited", session.name);
            state.sessions.remove(&sid);
        } else {
            session.reflow_active();
        }
    }
    true
}

/// Finish a frame for one client: show its copy-mode view of the copied
/// pane (cursor, selection, position indicator) and hand over any text it
/// just copied. Drops copy mode if the pane went away, lost focus, or
/// switched screens.
fn apply_client_view(st: &ServerState, cs: &mut ClientState, msg: &mut ServerMsg) {
    let ServerMsg::Render { panes, status, copy_mode, clipboard, bell, .. } = msg else { return };
    *clipboard = cs.pending_clipboard.take();
    if let Some(session) = cs.attached_session.and_then(|sid| st.sessions.get(&sid)) {
        // Pass each bell on once; a client new to the session starts quiet.
        if cs.seen_bell.0 == Some(session.id) && cs.seen_bell.1 != session.bell_seq {
            *bell = true;
        }
        cs.seen_bell = (Some(session.id), session.bell_seq);
        // The status bar is built without client state; redo it for a
        // client whose prefix is down so `client_prefix` formats see it.
        if cs.prefix {
            *status = build_status_bar(session, &st.config, true);
        }
    }
    let Some(cm) = cs.copy.as_mut() else { return };
    let pane = cs
        .attached_session
        .and_then(|sid| st.sessions.get(&sid))
        .map(|s| s.active_window())
        .filter(|w| w.focused_pane == cm.pane)
        .and_then(|w| w.panes.get(&cm.pane))
        .filter(|p| p.parser.grid.using_alt_screen == cm.alt);
    let Some(pane) = pane else {
        cs.copy = None;
        return;
    };
    let grid = &pane.parser.grid;
    cm.sync(grid);
    if let Some(pr) = panes.iter_mut().find(|p| p.id == cm.pane) {
        pr.content = cm.view(grid);
        (pr.cursor_x, pr.cursor_y) = cm.cursor_in_view();
        pr.cursor_visible = true;
        // The mouse belongs to copy mode now, not the program.
        pr.modes.mouse = vtx_core::ipc::MouseMode::Off;
    }
    status.left.push(StatusSegment {
        text: format!(" {} ", cm.indicator(grid)),
        fg: (0x1a, 0x1b, 0x26),
        bg: (0xbb, 0x9a, 0xf7),
        bold: true,
        click: None,
    });
    *copy_mode = true;
}

/// Name automatically-named windows after their focused pane's foreground
/// program (tmux's automatic-rename). Returns true if any name changed.
fn refresh_window_names(state: &mut ServerState) -> bool {
    let mut changed = false;
    for session in state.sessions.values_mut() {
        for win in &mut session.windows {
            if win.flag(&state.config.options, "allow-rename")
                && let Some(pane) = win.panes.get(&win.focused_pane)
                && !pane.parser.grid.title.is_empty()
            {
                let name: String = pane.parser.grid.title.chars().filter(|c| !c.is_control()).take(128).collect();
                if !name.is_empty() && name != win.name { win.name = name; changed = true; }
                continue;
            }
            if !win.auto_name || !win.flag(&state.config.options, "automatic-rename") { continue; }
            if let Some(cmd) = win.panes.get(&win.focused_pane).and_then(|p| p.current_command())
                && !cmd.is_empty()
                && cmd != win.name
            {
                win.name = cmd;
                changed = true;
            }
        }
    }
    changed
}

/// Post finished `run-shell` results as status messages and clear expired
/// messages. Returns true if any status bar changed.
fn update_status_messages(state: &mut ServerState) -> bool {
    let mut changed = false;
    while let Ok((sid, text)) = state.shell_results_rx.try_recv() {
        if let Some(s) = state.sessions.get_mut(&sid) {
            s.show_message(text);
            changed = true;
        }
    }
    let now = std::time::Instant::now();
    for s in state.sessions.values_mut() {
        if s.message.as_ref().is_some_and(|(_, until)| *until <= now) {
            s.message = None;
            changed = true;
        }
    }
    changed
}

/// Get a path under `~/.config/vtx/<subdir>`.
fn dirs_path(subdir: &str) -> Option<PathBuf> {
    let home = std::env::var("HOME").ok()?;
    Some(PathBuf::from(home).join(".config").join("vtx").join(subdir))
}

#[cfg(test)]
mod tests {
    use super::*;
    use vtx_core::config::Config;

    /// H1 (part 1): the drain helper must walk every session/window/pane.
    /// On an empty server it reports no output and does not panic.
    #[test]
    fn drain_all_sessions_on_empty_state_reports_no_output() {
        let mut state = ServerState::new(Config::default());
        assert!(!drain_all_sessions(&mut state));
    }

    /// H1 (part 2): a session with a pane that produced output gets drained by
    /// `drain_all_sessions` even with no client attached.
    #[test]
    fn drain_all_sessions_drains_a_detached_session() {
        use std::time::{Duration, Instant};
        let mut state = ServerState::new(Config::default());

        // --- construct a session with one pane running "/bin/echo" ---
        // (mirrors how NewSession builds session/window/pane)
        let pane = crate::pane::Pane::spawn(PaneId(1), 40, 10, "/bin/echo")
            .expect("spawn echo pane");
        let session = Session::new(SessionId(1), "detached".to_string(), pane);
        state.sessions.insert(SessionId(1), session);

        // Poll the drain for up to 1s for the echo output to arrive.
        let deadline = Instant::now() + Duration::from_secs(1);
        let mut drained = false;
        while Instant::now() < deadline {
            if drain_all_sessions(&mut state) {
                drained = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(drained, "echo output should have been drained");
    }

    /// Drain + reap until `done` holds or 2s pass.
    fn tick_until(state: &mut ServerState, done: impl Fn(&ServerState) -> bool) -> bool {
        use std::time::{Duration, Instant};
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            drain_all_sessions(state);
            reap_dead_panes(state);
            if done(state) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        false
    }

    /// A pane whose process exits is removed and its split collapses, leaving
    /// the surviving pane focused and sized to the whole area.
    #[test]
    fn exited_pane_is_reaped_and_split_collapses() {
        let mut state = ServerState::new(Config::default());
        let sid = SessionId(1);
        let keep = crate::pane::Pane::spawn(PaneId(1), 40, 10, "/bin/cat").unwrap();
        let mut session = Session::new(sid, "s".into(), keep);
        session.area = (80, 23);
        let gone = session
            .split_pane(PaneId(1), vtx_layout::SplitDir::Horizontal, "/bin/true", 40, 23)
            .unwrap();
        state.sessions.insert(sid, session);

        assert!(tick_until(&mut state, |st| {
            !st.sessions[&sid].active_window().panes.contains_key(&gone)
        }), "exited pane should be reaped");

        let win = state.sessions[&sid].active_window();
        assert_eq!(win.layout.pane_ids(), vec![PaneId(1)]);
        assert_eq!(win.focused_pane, PaneId(1));
        let grid = &win.panes[&PaneId(1)].parser.grid;
        assert_eq!((grid.cols, grid.rows), (80, 23));
    }

    /// When the last pane of the last window exits, the session is removed.
    #[test]
    fn session_ends_when_last_pane_exits() {
        let mut state = ServerState::new(Config::default());
        let pane = crate::pane::Pane::spawn(PaneId(1), 40, 10, "/bin/true").unwrap();
        state.sessions.insert(SessionId(1), Session::new(SessionId(1), "s".into(), pane));
        assert!(tick_until(&mut state, |st| st.sessions.is_empty()));
    }

    /// Removing the only pane in a non-active, earlier window drops that
    /// window and keeps the active window index pointing at the same window.
    #[test]
    fn removing_earlier_window_keeps_active_window() {
        let p1 = crate::pane::Pane::spawn(PaneId(1), 40, 10, "/bin/cat").unwrap();
        let mut session = Session::new(SessionId(1), "s".into(), p1);
        let p2 = crate::pane::Pane::spawn(PaneId(2), 40, 10, "/bin/cat").unwrap();
        session.windows.push(crate::session::Window {
            auto_name: false,
            name: "two".into(),
            layout: vtx_layout::LayoutNode::single(PaneId(2)),
            panes: std::collections::HashMap::from([(PaneId(2), p2)]),
            focused_pane: PaneId(2),
            zoomed_pane: None,
            popup: None,
            current_preset: None,
            options: Default::default(),
            alerts: Default::default(),
            gap: 0,
        });
        session.active_window = 1;
        assert!(session.remove_pane(0, PaneId(1)));
        assert_eq!(session.windows.len(), 1);
        assert_eq!(session.active_window, 0);
        assert_eq!(session.active_window().name, "two");
    }

    /// Automatically-named windows follow their focused pane's program;
    /// explicitly named ones don't.
    #[test]
    fn windows_are_named_after_their_program() {
        let mut state = ServerState::new(Config::default());
        let pane = crate::pane::Pane::spawn(PaneId(1), 40, 10, "/bin/cat").unwrap();
        let mut session = Session::new(SessionId(1), "s".into(), pane);
        let p2 = crate::pane::Pane::spawn(PaneId(2), 40, 10, "/bin/cat").unwrap();
        session.windows.push(crate::session::Window {
            auto_name: false,
            name: "mine".into(),
            layout: vtx_layout::LayoutNode::single(PaneId(2)),
            panes: std::collections::HashMap::from([(PaneId(2), p2)]),
            focused_pane: PaneId(2),
            zoomed_pane: None,
            popup: None,
            current_preset: None,
            options: Default::default(),
            alerts: Default::default(),
            gap: 0,
        });
        state.sessions.insert(SessionId(1), session);
        assert!(refresh_window_names(&mut state));
        let s = &state.sessions[&SessionId(1)];
        assert_eq!(s.windows[0].name, "cat");
        assert_eq!(s.windows[1].name, "mine");
        assert!(!refresh_window_names(&mut state), "no change the second time");
    }
}
