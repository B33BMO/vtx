use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tracing::{error, info};

use vtx_core::config::Config;
use vtx_core::ipc::{ClientMsg, Direction, ServerMsg};
use vtx_renderer_tty::{Selection, TtyRenderer};

use crate::keys::KeyConfig;
use crate::state::{ClientState, Effect};

/// Put `text` on the system clipboard via OSC 52 (works over SSH, in most
/// terminals).
pub(crate) fn copy_to_clipboard(text: &str) {
    let osc = format!("\x1b]52;c;{}\x07", base64_encode(text.as_bytes()));
    let mut out = std::io::stdout();
    let _ = std::io::Write::write_all(&mut out, osc.as_bytes());
    let _ = std::io::Write::flush(&mut out);
}

/// Draw the last frame with everything layered on it: the status bar the
/// client state wants (prompt, message), then the context menu, list
/// overlay and settings menu if open.
fn draw(
    renderer: &mut TtyRenderer,
    state: &ClientState,
    selection: Option<&Selection>,
    context_menu: Option<(u16, u16, usize)>,
    settings: Option<(&[String], usize, &str)>,
) {
    if let (Some(f), Some(status)) = (&state.frame, state.display_status())
        && let Err(e) = renderer.render_frame(&f.panes, f.focused, &f.borders, &status, f.total_rows, state.prefix_active, selection)
    {
        error!("Render error: {e}");
    }
    if let Some((x, y, sel)) = context_menu {
        let _ = renderer.render_context_menu(x, y, CONTEXT_MENU_ITEMS, sel);
    }
    if let Some(o) = state.overlay() {
        let _ = renderer.render_list_overlay(&o.title, &o.rows, o.selected, &o.footer);
    }
    if let Some((themes, sel, active)) = settings {
        let _ = renderer.render_settings_menu(themes, sel, active);
    }
}

const CONTEXT_MENU_ITEMS: &[&str] = &[
    "Split Horizontal",
    "Split Vertical",
    "Swap Up",
    "Swap Down",
    "Kill Pane",
    "Respawn Pane",
    "Zoom",
];

/// The message for a context-menu item.
fn context_menu_action(idx: usize) -> Option<ClientMsg> {
    match idx {
        0 => Some(ClientMsg::Split { horizontal: true }),
        1 => Some(ClientMsg::Split { horizontal: false }),
        2 => Some(ClientMsg::SwapPane { dir: Direction::Up }),
        3 => Some(ClientMsg::SwapPane { dir: Direction::Down }),
        4 => Some(ClientMsg::KillPane),
        5 => Some(ClientMsg::RespawnPane),
        6 => Some(ClientMsg::ZoomPane),
        _ => None,
    }
}

/// Events from the blocking input reader thread.
enum TermEvent {
    Key(KeyEvent),
    Mouse(MouseEvent),
    Resize(u16, u16),
    /// Text pasted into the outer terminal (bracketed paste).
    Paste(String),
}

pub struct VtxClient {
    socket_path: String,
    /// Prefix key and user-defined keybindings from Lua config.
    keys: KeyConfig,
    /// Status bar colors
    pub status_bg: (u8, u8, u8),
    pub status_fg: (u8, u8, u8),
}

impl VtxClient {
    pub fn new(config: &Config) -> Self {
        VtxClient {
            socket_path: config.socket_path.clone(),
            keys: KeyConfig::from_config(config),
            status_bg: config.status_bg,
            status_fg: config.status_fg,
        }
    }

    pub async fn run_attach(&self, session_name: Option<String>) -> vtx_core::Result<()> {
        let stream = UnixStream::connect(&self.socket_path).await?;
        let (reader, mut writer) = stream.into_split();
        let mut reader = BufReader::new(reader);

        send_msg(&mut writer, &ClientMsg::NewSession { name: session_name }).await?;

        let mut line = String::new();
        reader.read_line(&mut line).await?;
        let response: ServerMsg = serde_json::from_str(line.trim())?;

        match &response {
            ServerMsg::SessionReady { session, cols, rows } => {
                info!("Attached to session {session} ({cols}x{rows})");
            }
            ServerMsg::Error { msg } => {
                return Err(vtx_core::VtxError::Other(msg.clone()));
            }
            _ => {}
        }
        line.clear();

        // Send initial resize
        if let Ok((cols, rows)) = crossterm::terminal::size() {
            send_msg(&mut writer, &ClientMsg::Resize { cols, rows }).await?;
        }

        let mut renderer = TtyRenderer::new()?;
        renderer.status_fg = vtx_core::cell::Color::Rgb(self.status_fg.0, self.status_fg.1, self.status_fg.2);
        renderer.status_bg = vtx_core::cell::Color::Rgb(self.status_bg.0, self.status_bg.1, self.status_bg.2);

        // Prefix, scrollback, prompt, chooser, buffer picker, copy-mode
        // routing and mouse passthrough (shared with the GPU client).
        let mut state = ClientState::new(self.keys.clone());

        // Mouse selection state
        let mut selection: Option<Selection> = None;
        let mut mouse_dragging = false;
        // Pane bounds for constraining selection (set on mouse down)
        let mut sel_pane_x: u16 = 0;
        let mut sel_pane_y: u16 = 0;
        let mut sel_pane_cols: u16 = 0;
        let mut sel_pane_rows: u16 = 0;

        // Border drag state for divider resizing
        let mut border_dragging = false;
        let mut border_drag_x: u16 = 0;
        let mut border_drag_y: u16 = 0;
        let mut border_drag_horizontal = false;
        let mut border_drag_last_pos: u16 = 0; // last mouse position along drag axis

        // Context menu state
        let mut context_menu_open = false;
        let mut context_menu_x: u16 = 0;
        let mut context_menu_y: u16 = 0;
        let mut context_menu_selected: usize = 0;

        // Settings menu state
        let mut settings_menu_open = false;
        let mut settings_menu_selected: usize = 0;
        let mut settings_themes: Vec<String> = Vec::new();
        let mut settings_active_theme: String = "Tokyo Night".to_string();

        // Redraw the last frame with all overlays.
        macro_rules! redraw {
            () => {
                draw(
                    &mut renderer,
                    &state,
                    selection.as_ref(),
                    context_menu_open.then_some((context_menu_x, context_menu_y, context_menu_selected)),
                    settings_menu_open.then_some((&settings_themes[..], settings_menu_selected, settings_active_theme.as_str())),
                )
            };
        }

        // Carry out the effects from the shared client state.
        macro_rules! apply {
            ($fx:expr) => {{
                let mut draw_needed = false;
                let mut quit = false;
                for effect in $fx {
                    match effect {
                        Effect::Send(m) => send_msg(&mut writer, &m).await?,
                        Effect::Detach => {
                            send_msg(&mut writer, &ClientMsg::Detach).await?;
                            quit = true;
                        }
                        Effect::Redraw => draw_needed = true,
                        Effect::Repaint => {
                            // Overlays draw straight to the terminal, past the
                            // diff buffers; repaint everything.
                            renderer.invalidate();
                            draw_needed = true;
                        }
                        Effect::Clipboard(text) => copy_to_clipboard(&text),
                        Effect::Bell => {
                            let mut out = std::io::stdout();
                            let _ = std::io::Write::write_all(&mut out, b"\x07");
                            let _ = std::io::Write::flush(&mut out);
                        }
                    }
                }
                if quit {
                    break;
                }
                if draw_needed {
                    redraw!();
                }
            }};
        }

        // Channel for all terminal events
        let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<TermEvent>(256);

        // Channel for server messages — read_line runs in its own task
        // because it is NOT cancel-safe in tokio::select!
        let (server_msg_tx, mut server_msg_rx) = tokio::sync::mpsc::channel::<ServerMsg>(64);

        // Spawn dedicated server message reader task (never cancelled)
        let server_reader_handle = tokio::spawn(async move {
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line).await {
                    Ok(0) => break,
                    Ok(_) => {
                        let trimmed = line.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        match serde_json::from_str::<ServerMsg>(trimmed) {
                            Ok(msg) => {
                                if server_msg_tx.send(msg).await.is_err() {
                                    break;
                                }
                            }
                            Err(e) => {
                                error!("Bad server msg: {e}");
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

        // tmux escape-time, updated from the server's Bindings message.
        let escape_time = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(state.escape_time));

        // Spawn blocking input reader with mouse capture
        let input_handle = {
            let tx = event_tx.clone();
            let escape_time = escape_time.clone();
            tokio::task::spawn_blocking(move || {
                let _ = crossterm::execute!(
                    std::io::stdout(),
                    crossterm::event::EnableMouseCapture,
                    crossterm::event::EnableBracketedPaste
                );

                // `abort()` can't stop a blocking task, and the runtime waits
                // for it on shutdown, so exit on our own once the attach loop
                // drops the receiver (detach, session end, server gone).
                let convert = |ev| match ev {
                    Event::Key(ke) => Some(TermEvent::Key(ke)),
                    Event::Mouse(me) => Some(TermEvent::Mouse(me)),
                    Event::Resize(c, r) => Some(TermEvent::Resize(c, r)),
                    Event::Paste(text) => Some(TermEvent::Paste(text)),
                    _ => None,
                };
                'input: while !tx.is_closed() {
                    if !event::poll(Duration::from_millis(8)).unwrap_or(false) {
                        continue;
                    }
                    let Ok(ev) = event::read() else { break };
                    let mut events = Vec::with_capacity(2);
                    // escape-time: a lone Escape followed by a key within the
                    // window is Meta+key (how terminals send Alt).
                    let wait = escape_time.load(std::sync::atomic::Ordering::Relaxed);
                    match ev {
                        Event::Key(esc) if esc.code == KeyCode::Esc && esc.modifiers.is_empty() && wait > 0
                            && event::poll(Duration::from_millis(wait)).unwrap_or(false) =>
                        {
                            let Ok(next) = event::read() else { break };
                            match next {
                                Event::Key(mut k) if k.code != KeyCode::Esc && !k.modifiers.contains(KeyModifiers::ALT) => {
                                    k.modifiers |= KeyModifiers::ALT;
                                    events.push(TermEvent::Key(k));
                                }
                                other => {
                                    events.push(TermEvent::Key(esc));
                                    events.extend(convert(other));
                                }
                            }
                        }
                        other => events.extend(convert(other)),
                    }
                    for ev in events {
                        if tx.blocking_send(ev).is_err() {
                            break 'input;
                        }
                    }
                }

                let _ = crossterm::execute!(
                    std::io::stdout(),
                    crossterm::event::DisableMouseCapture,
                    crossterm::event::DisableBracketedPaste
                );
            })
        };

        // Main loop — only uses cancel-safe channel receives
        loop {
            let message_deadline = state.message_deadline();
            tokio::select! {
                // Clear an expired status message.
                _ = async move {
                    match message_deadline {
                        Some(d) => tokio::time::sleep_until(tokio::time::Instant::from_std(d)).await,
                        None => std::future::pending::<()>().await,
                    }
                } => {
                    apply!(state.expire_message());
                }

                // Server messages (from dedicated reader task)
                result = server_msg_rx.recv() => {
                    let Some(msg) = result else { break }; // reader task ended
                    let old_mouse = state.mouse;
                    let old_title = state.frame.as_ref().and_then(|f| f.status.title.clone());
                    let result = state.on_server_msg(msg);
                    escape_time.store(state.escape_time, std::sync::atomic::Ordering::Relaxed);
                    match result {
                        Ok(fx) => {
                            if state.mouse != old_mouse {
                                if state.mouse {
                                    crossterm::execute!(std::io::stdout(), crossterm::event::EnableMouseCapture)?;
                                } else {
                                    crossterm::execute!(std::io::stdout(), crossterm::event::DisableMouseCapture)?;
                                }
                            }
                            if let Some(title) = state.frame.as_ref().and_then(|f| f.status.title.as_ref())
                                && old_title.as_ref() != Some(title)
                            {
                                crossterm::execute!(std::io::stdout(), crossterm::terminal::SetTitle(title))?;
                            }
                            apply!(fx);
                        },
                        Err(ServerMsg::ThemeList { themes, active }) => {
                            settings_themes = themes;
                            settings_active_theme = active;
                            settings_menu_open = true;
                            settings_menu_selected = settings_themes.iter()
                                .position(|t| t == &settings_active_theme)
                                .unwrap_or(0);
                            redraw!();
                        }
                        Err(ServerMsg::ConfigReloaded) => {
                            // Reload our local config to pick up new prefix, bindings, colors
                            let new_config = vtx_core::config::Config::default();
                            state.keys = KeyConfig::from_config(&new_config);
                            renderer.status_fg = vtx_core::cell::Color::Rgb(
                                new_config.status_fg.0, new_config.status_fg.1, new_config.status_fg.2,
                            );
                            renderer.status_bg = vtx_core::cell::Color::Rgb(
                                new_config.status_bg.0, new_config.status_bg.1, new_config.status_bg.2,
                            );
                            renderer.invalidate();
                            info!("Config reloaded — prefix: ctrl-{}", state.keys.prefix_key);
                        }
                        Err(ServerMsg::Detached) => break,
                        Err(ServerMsg::Error { msg }) => error!("Server error: {msg}"),
                        Err(_) => {}
                    }
                }

                // Terminal events (keyboard, mouse, resize)
                Some(term_event) = event_rx.recv() => {
                    match term_event {
                        TermEvent::Mouse(_) if !state.mouse => {},
                        TermEvent::Mouse(me) if context_menu_open => {
                            // Context menu is open — handle menu mouse interactions
                            let menu_width = CONTEXT_MENU_ITEMS.iter().map(|s| s.len()).max().unwrap_or(0) + 4;
                            let menu_height = CONTEXT_MENU_ITEMS.len() as u16 + 2;
                            let (scols, srows) = renderer.screen_size();
                            let mx = if context_menu_x + menu_width as u16 > scols { scols.saturating_sub(menu_width as u16) } else { context_menu_x };
                            let my = if context_menu_y + menu_height > srows { srows.saturating_sub(menu_height) } else { context_menu_y };
                            let item_y_start = my + 1;
                            let item_y_end = my + 1 + CONTEXT_MENU_ITEMS.len() as u16;
                            let in_menu = me.column >= mx && me.column < mx + menu_width as u16
                                && me.row >= item_y_start && me.row < item_y_end;

                            match me.kind {
                                MouseEventKind::Down(MouseButton::Left) => {
                                    context_menu_open = false;
                                    renderer.invalidate();
                                    if in_menu
                                        && let Some(msg) = context_menu_action((me.row - item_y_start) as usize)
                                    {
                                        send_msg(&mut writer, &msg).await?;
                                    }
                                    redraw!();
                                }
                                MouseEventKind::Moved | MouseEventKind::Drag(_) => {
                                    // Highlight item under cursor
                                    if in_menu {
                                        let new_sel = (me.row - item_y_start) as usize;
                                        if new_sel != context_menu_selected {
                                            context_menu_selected = new_sel;
                                            let _ = renderer.render_context_menu(
                                                context_menu_x, context_menu_y,
                                                CONTEXT_MENU_ITEMS, context_menu_selected,
                                            );
                                        }
                                    }
                                }
                                _ => {
                                    // Any other mouse event — close menu
                                    context_menu_open = false;
                                    renderer.invalidate();
                                    redraw!();
                                }
                            }
                        }
                        TermEvent::Key(key_event) if context_menu_open => {
                            // Context menu keyboard navigation
                            match key_event.code {
                                KeyCode::Up | KeyCode::Char('k') => {
                                    if context_menu_selected > 0 {
                                        context_menu_selected -= 1;
                                    } else {
                                        context_menu_selected = CONTEXT_MENU_ITEMS.len() - 1;
                                    }
                                    let _ = renderer.render_context_menu(
                                        context_menu_x, context_menu_y,
                                        CONTEXT_MENU_ITEMS, context_menu_selected,
                                    );
                                }
                                KeyCode::Down | KeyCode::Char('j') => {
                                    context_menu_selected = (context_menu_selected + 1) % CONTEXT_MENU_ITEMS.len();
                                    let _ = renderer.render_context_menu(
                                        context_menu_x, context_menu_y,
                                        CONTEXT_MENU_ITEMS, context_menu_selected,
                                    );
                                }
                                KeyCode::Enter => {
                                    context_menu_open = false;
                                    renderer.invalidate();
                                    if let Some(msg) = context_menu_action(context_menu_selected) {
                                        send_msg(&mut writer, &msg).await?;
                                    }
                                    redraw!();
                                }
                                KeyCode::Esc | KeyCode::Char('q') => {
                                    context_menu_open = false;
                                    renderer.invalidate();
                                    redraw!();
                                }
                                _ => {}
                            }
                        }
                        TermEvent::Key(key_event) if settings_menu_open => {
                            match key_event.code {
                                KeyCode::Up | KeyCode::Char('k') => {
                                    if settings_menu_selected > 0 {
                                        settings_menu_selected -= 1;
                                    } else {
                                        settings_menu_selected = settings_themes.len().saturating_sub(1);
                                    }
                                    let _ = renderer.render_settings_menu(
                                        &settings_themes, settings_menu_selected, &settings_active_theme,
                                    );
                                }
                                KeyCode::Down | KeyCode::Char('j') => {
                                    if !settings_themes.is_empty() {
                                        settings_menu_selected = (settings_menu_selected + 1) % settings_themes.len();
                                    }
                                    let _ = renderer.render_settings_menu(
                                        &settings_themes, settings_menu_selected, &settings_active_theme,
                                    );
                                }
                                KeyCode::Enter => {
                                    // Apply selected theme
                                    if let Some(theme_name) = settings_themes.get(settings_menu_selected) {
                                        settings_active_theme = theme_name.clone();
                                        send_msg(&mut writer, &ClientMsg::SwitchTheme { name: theme_name.clone() }).await?;
                                    }
                                    settings_menu_open = false;
                                    renderer.invalidate();
                                    redraw!();
                                }
                                KeyCode::Esc | KeyCode::Char('q') => {
                                    settings_menu_open = false;
                                    renderer.invalidate();
                                    redraw!();
                                }
                                _ => {}
                            }
                        }
                        TermEvent::Paste(text) => {
                            apply!(state.on_paste(&text));
                        }
                        TermEvent::Mouse(_) if settings_menu_open => {
                            // Consume mouse events while settings menu is open
                        }
                        TermEvent::Mouse(me) => {
                            // Overlays, copy mode and programs that want the
                            // mouse first; the rest is ours.
                            if let Some(fx) = state.on_mouse(&me, border_dragging || mouse_dragging) {
                                apply!(fx);
                                continue;
                            }
                            match me.kind {
                                MouseEventKind::ScrollUp => {
                                    // Clear selection on scroll
                                    selection = None;
                                    apply!(state.scroll_by(3));
                                }
                                MouseEventKind::ScrollDown => {
                                    selection = None;
                                    apply!(state.scroll_by(-3));
                                }
                                MouseEventKind::Down(MouseButton::Left) => {
                                    // Check if click is on the status bar
                                    let (_scols, srows) = renderer.screen_size();
                                    if state.frame.as_ref().and_then(|f| f.status.row(srows)) == Some(me.row) {
                                        // Hit-test click zones
                                        let mut clicked_action: Option<String> = None;
                                        for zone in &renderer.click_zones {
                                            if me.column >= zone.col_start && me.column < zone.col_end {
                                                clicked_action = Some(zone.action.clone());
                                                break;
                                            }
                                        }
                                        if let Some(action) = clicked_action {
                                            let msg = match action.as_str() {
                                                "new-window" => Some(ClientMsg::NewWindow { name: None }),
                                                "next-window" => Some(ClientMsg::NextWindow),
                                                "prev-window" => Some(ClientMsg::PrevWindow),
                                                a if a.starts_with("select-window-") => {
                                                    a.strip_prefix("select-window-")
                                                        .and_then(|n| n.parse::<usize>().ok())
                                                        .map(|index| ClientMsg::SelectWindow { index })
                                                }
                                                _ => None,
                                            };
                                            if let Some(msg) = msg {
                                                send_msg(&mut writer, &msg).await?;
                                            }
                                        }
                                        // Don't start selection on status bar
                                    } else {
                                    // Check if click is on a border/divider
                                    let mut on_border = false;
                                    if let Some(f) = &state.frame {
                                        for &(bx, by, blen, bhoriz) in &f.borders {
                                            if bhoriz {
                                                // Horizontal border at row=by, from x=bx to x=bx+blen-1
                                                if me.row == by && me.column >= bx && me.column < bx + blen {
                                                    border_dragging = true;
                                                    border_drag_x = bx;
                                                    border_drag_y = by;
                                                    border_drag_horizontal = true;
                                                    border_drag_last_pos = me.row;
                                                    on_border = true;
                                                    break;
                                                }
                                            } else {
                                                // Vertical border at col=bx, from y=by to y=by+blen-1
                                                if me.column == bx && me.row >= by && me.row < by + blen {
                                                    border_dragging = true;
                                                    border_drag_x = bx;
                                                    border_drag_y = by;
                                                    border_drag_horizontal = false;
                                                    border_drag_last_pos = me.column;
                                                    on_border = true;
                                                    break;
                                                }
                                            }
                                        }
                                    }

                                    if !on_border {
                                        // Find the pane that was clicked to constrain selection
                                        let mut found_pane = false;
                                        if let Some(f) = &state.frame {
                                            for pane in &f.panes {
                                                if me.column >= pane.x
                                                    && me.column < pane.x + pane.cols
                                                    && me.row >= pane.y
                                                    && me.row < pane.y + pane.rows
                                                {
                                                    sel_pane_x = pane.x;
                                                    sel_pane_y = pane.y;
                                                    sel_pane_cols = pane.cols;
                                                    sel_pane_rows = pane.rows;
                                                    found_pane = true;
                                                    break;
                                                }
                                            }
                                        }

                                        if found_pane {
                                            let cx = me.column.max(sel_pane_x).min(sel_pane_x + sel_pane_cols - 1);
                                            let cy = me.row.max(sel_pane_y).min(sel_pane_y + sel_pane_rows - 1);
                                            selection = Some(Selection {
                                                start_x: cx,
                                                start_y: cy,
                                                end_x: cx,
                                                end_y: cy,
                                                pane_x: sel_pane_x,
                                                pane_y: sel_pane_y,
                                                pane_cols: sel_pane_cols,
                                                pane_rows: sel_pane_rows,
                                            });
                                            mouse_dragging = true;

                                            // Re-render with selection
                                            redraw!();
                                        }
                                    }
                                    } // end else (not status bar)
                                }
                                MouseEventKind::Drag(MouseButton::Left) => {
                                    if border_dragging {
                                        // Compute delta from last position
                                        let (current_pos, delta) = if border_drag_horizontal {
                                            let cur = me.row;
                                            let d = cur as i16 - border_drag_last_pos as i16;
                                            (cur, d)
                                        } else {
                                            let cur = me.column;
                                            let d = cur as i16 - border_drag_last_pos as i16;
                                            (cur, d)
                                        };
                                        if delta != 0 {
                                            border_drag_last_pos = current_pos;
                                            send_msg(&mut writer, &ClientMsg::DragBorder {
                                                border_x: border_drag_x,
                                                border_y: border_drag_y,
                                                horizontal: border_drag_horizontal,
                                                delta,
                                            }).await?;
                                            // Update tracked border position to follow the border
                                            if border_drag_horizontal {
                                                border_drag_y = (border_drag_y as i16 + delta) as u16;
                                            } else {
                                                border_drag_x = (border_drag_x as i16 + delta) as u16;
                                            }
                                        }
                                    } else if mouse_dragging {
                                        if let Some(ref mut sel) = selection {
                                            // Clamp to the pane where selection started
                                            sel.end_x = me.column.max(sel_pane_x).min(sel_pane_x + sel_pane_cols.saturating_sub(1));
                                            sel.end_y = me.row.max(sel_pane_y).min(sel_pane_y + sel_pane_rows.saturating_sub(1));
                                        }

                                        // Re-render with updated selection
                                        redraw!();
                                    }
                                }
                                MouseEventKind::Up(MouseButton::Left) => {
                                    if border_dragging {
                                        border_dragging = false;
                                    } else if mouse_dragging {
                                        mouse_dragging = false;

                                        if let Some(ref mut sel) = selection {
                                            // Clamp to the pane where selection started
                                            sel.end_x = me.column.max(sel_pane_x).min(sel_pane_x + sel_pane_cols.saturating_sub(1));
                                            sel.end_y = me.row.max(sel_pane_y).min(sel_pane_y + sel_pane_rows.saturating_sub(1));

                                            // If start == end (just a click, no drag), focus clicked pane
                                            if sel.start_x == sel.end_x && sel.start_y == sel.end_y {
                                                selection = None;
                                                // Find which pane was clicked and focus it
                                                if let Some(f) = &state.frame {
                                                    let click_x = me.column;
                                                    let click_y = me.row;
                                                    for pane in &f.panes {
                                                        if click_x >= pane.x
                                                            && click_x < pane.x + pane.cols
                                                            && click_y >= pane.y
                                                            && click_y < pane.y + pane.rows
                                                        {
                                                            send_msg(&mut writer, &ClientMsg::FocusPane { pane: pane.id }).await?;
                                                            break;
                                                        }
                                                    }
                                                }
                                            } else {
                                                // Copy selected text to clipboard via OSC 52
                                                let text = renderer.extract_selection_text(sel);
                                                if !text.is_empty() {
                                                    copy_to_clipboard(&text);
                                                    // Also keep it in a paste buffer (prefix ] pastes it).
                                                    let line = format!("set-buffer -- {}", vtx_core::command::quote(&text));
                                                    send_msg(&mut writer, &ClientMsg::Command { line }).await?;
                                                }
                                            }
                                        }
                                    }
                                }
                                MouseEventKind::Down(MouseButton::Right) => {
                                    // Open context menu at click position
                                    context_menu_open = true;
                                    context_menu_x = me.column;
                                    context_menu_y = me.row;
                                    context_menu_selected = 0;

                                    // First focus the pane that was right-clicked
                                    if let Some(f) = &state.frame {
                                        for pane in &f.panes {
                                            if me.column >= pane.x
                                                && me.column < pane.x + pane.cols
                                                && me.row >= pane.y
                                                && me.row < pane.y + pane.rows
                                            {
                                                send_msg(&mut writer, &ClientMsg::FocusPane { pane: pane.id }).await?;
                                                break;
                                            }
                                        }
                                    }

                                    // Render the context menu overlay
                                    let _ = renderer.render_context_menu(
                                        context_menu_x, context_menu_y,
                                        CONTEXT_MENU_ITEMS, context_menu_selected,
                                    );
                                }
                                _ => {}
                            }
                        }
                        TermEvent::Key(key_event) => {
                            // A keypress in normal mode clears the mouse selection.
                            if selection.is_some() && !state.has_overlay() && state.prompt().is_none() && !state.copy_mode {
                                selection = None;
                                redraw!();
                            }
                            apply!(state.on_key(key_event));
                        }

                        TermEvent::Resize(cols, rows) => {
                            selection = None;
                            // Update the renderer's geometry so the diff buffers and
                            // mouse hit-testing track the new size; the server will
                            // follow with a Render laid out for these dimensions.
                            renderer.resize(cols, rows);
                            send_msg(&mut writer, &ClientMsg::Resize { cols, rows }).await?;
                        }
                    }
                }
            }
        }

        drop(renderer);
        drop(event_rx); // signals the input thread to stop
        input_handle.abort();
        server_reader_handle.abort();
        Ok(())
    }

    /// Launch the GPU-accelerated attach loop.  This takes over the calling
    /// thread (winit requirement) and blocks until the window is closed or
    /// the session is detached.
    #[cfg(feature = "gpu")]
    pub fn run_attach_gpu(&self, session_name: Option<String>) -> vtx_core::Result<()> {
        crate::gpu_attach::run_gpu_attach(self.socket_path.clone(), session_name, self.keys.clone())
    }

    pub async fn send_command(&self, msg: ClientMsg) -> vtx_core::Result<ServerMsg> {
        let stream = UnixStream::connect(&self.socket_path).await?;
        let (reader, mut writer) = stream.into_split();
        let mut reader = BufReader::new(reader);

        send_msg(&mut writer, &msg).await?;

        let mut line = String::new();
        reader.read_line(&mut line).await?;
        let response: ServerMsg = serde_json::from_str(line.trim())?;
        Ok(response)
    }
}

async fn send_msg(
    writer: &mut tokio::net::unix::OwnedWriteHalf,
    msg: &ClientMsg,
) -> vtx_core::Result<()> {
    let mut json = serde_json::to_string(msg).unwrap();
    json.push('\n');
    writer.write_all(json.as_bytes()).await?;
    Ok(())
}

/// Simple base64 encoder (no external dependency needed).
fn base64_encode(data: &[u8]) -> String {
    const CHARS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut result = String::with_capacity(data.len().div_ceil(3) * 4);

    for chunk in data.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let triple = (b0 << 16) | (b1 << 8) | b2;

        result.push(CHARS[((triple >> 18) & 0x3F) as usize] as char);
        result.push(CHARS[((triple >> 12) & 0x3F) as usize] as char);
        if chunk.len() > 1 {
            result.push(CHARS[((triple >> 6) & 0x3F) as usize] as char);
        } else {
            result.push('=');
        }
        if chunk.len() > 2 {
            result.push(CHARS[(triple & 0x3F) as usize] as char);
        } else {
            result.push('=');
        }
    }

    result
}
