use crossterm::event::{
    self, Event, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tracing::{error, info};

use vtx_core::config::Config;
use vtx_core::ipc::{ClientMsg, Direction, LayoutPreset, ServerMsg, StyledStatus};
use vtx_core::lua_config::KeyBinding;
use vtx_renderer_tty::{Selection, TtyRenderer};

/// Client-side input action after processing keys.
enum InputAction {
    Send(ClientMsg),
    Detach,
    ScrollUp,
    ScrollDown,
    EnterCopyMode,
    EnterSearchMode,
    SourceConfig,
    OpenSettings,
    /// Open the command prompt in the status bar. On Enter the text (or
    /// `template` with `%%` replaced by it) runs as a command.
    Prompt { label: String, initial: String, template: Option<String> },
    /// Open the session/window chooser.
    ChooseTree { windows_expanded: bool },
    /// Open the paste-buffer picker.
    ChooseBuffer,
    None,
}

/// State of the `command-prompt` line in the status bar.
struct PromptState {
    label: String,
    text: String,
    template: Option<String>,
    /// Index into the history while browsing it with Up/Down.
    history_pos: Option<usize>,
}

impl PromptState {
    fn status(&self, like: &StyledStatus) -> StyledStatus {
        StyledStatus::simple(
            &format!("{}{}_", self.label, self.text),
            like.left.first().map(|s| s.fg).unwrap_or(like.bg),
            like.bg,
        )
    }

    /// The command line to run for the current text.
    fn command_line(&self) -> String {
        match &self.template {
            None => self.text.clone(),
            Some(t) => {
                let q = vtx_core::command::quote(&self.text);
                t.replace("'%%'", &q).replace("\"%%\"", &q).replace("%%", &q).replace("%1", &q)
            }
        }
    }
}

/// Turn a command line into what the client should do: client-side commands
/// (detach, copy mode, prompts) are handled locally, everything else goes to
/// the server.
fn command_action(line: &str) -> InputAction {
    use vtx_core::command::Command;
    match vtx_core::command::parse(line) {
        Ok(mut cmds) if cmds.len() == 1 && cmds[0].is_client_side() => match cmds.remove(0) {
            Command::DetachClient => InputAction::Detach,
            Command::CopyMode => InputAction::EnterCopyMode,
            Command::FindPrompt => InputAction::EnterSearchMode,
            Command::ShowSettings => InputAction::OpenSettings,
            Command::ChooseTree { windows_expanded } => InputAction::ChooseTree { windows_expanded },
            Command::ChooseBuffer => InputAction::ChooseBuffer,
            Command::CommandPrompt { prompt, initial, template } => InputAction::Prompt {
                label: prompt.map(|p| format!("({p}) ")).unwrap_or_else(|| ":".into()),
                initial: initial.unwrap_or_default(),
                template,
            },
            _ => InputAction::None,
        },
        // Server-side commands, and parse errors (the server reports those).
        _ => InputAction::Send(ClientMsg::Command { line: line.to_string() }),
    }
}

/// Draw the paste-buffer picker over the current frame.
fn draw_buffer_picker(renderer: &mut TtyRenderer, list: &[vtx_core::ipc::BufferInfo], selected: usize) {
    let rows: Vec<vtx_renderer_tty::OverlayRow> = list
        .iter()
        .enumerate()
        .map(|(n, b)| {
            let key = if n < 10 { format!("({n}) ") } else { "    ".into() };
            vtx_renderer_tty::OverlayRow {
                text: format!("{key}{}: {} bytes: {}", b.name, b.size, b.preview),
                dim: false,
                marked: false,
            }
        })
        .collect();
    let _ = renderer.render_list_overlay("paste buffers", &rows, selected, "↑↓ move  enter paste  d delete  esc cancel");
}

/// Put `text` on the system clipboard via OSC 52 (works over SSH, in most
/// terminals).
fn copy_to_clipboard(text: &str) {
    let osc = format!("\x1b]52;c;{}\x07", base64_encode(text.as_bytes()));
    let mut out = std::io::stdout();
    let _ = std::io::Write::write_all(&mut out, osc.as_bytes());
    let _ = std::io::Write::flush(&mut out);
}

/// Redraw the last frame with `status` in place of the status bar.
fn redraw_status(
    renderer: &mut TtyRenderer,
    last_frame: &Option<(Vec<vtx_core::ipc::PaneRender>, vtx_core::PaneId, Vec<(u16, u16, u16, bool)>, StyledStatus, u16)>,
    status: impl FnOnce(&StyledStatus) -> StyledStatus,
    prefix_active: bool,
    selection: Option<&Selection>,
) {
    if let Some((panes, focused, borders, last_status, total_rows)) = last_frame {
        let st = status(last_status);
        let _ = renderer.render_frame(panes, *focused, borders, &st, *total_rows, prefix_active, selection);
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
    /// Prefix key (e.g. "ctrl-a", "ctrl-b")
    prefix_key: char,
    /// User-defined keybindings from Lua config
    bindings: Vec<KeyBinding>,
    /// Status bar colors
    pub status_bg: (u8, u8, u8),
    pub status_fg: (u8, u8, u8),
}

impl VtxClient {
    pub fn new(config: &Config) -> Self {
        // Parse prefix key character from config (e.g. "ctrl-a" -> 'a')
        let prefix_key = config
            .prefix
            .strip_prefix("ctrl-")
            .and_then(|s| s.chars().next())
            .unwrap_or('a');

        VtxClient {
            socket_path: config.socket_path.clone(),
            prefix_key,
            bindings: config.bindings.clone(),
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
            reader.read_line(&mut line).await?;
            line.clear();
        }

        let mut renderer = TtyRenderer::new()?;
        renderer.status_fg = vtx_core::cell::Color::Rgb(self.status_fg.0, self.status_fg.1, self.status_fg.2);
        renderer.status_bg = vtx_core::cell::Color::Rgb(self.status_bg.0, self.status_bg.1, self.status_bg.2);

        let mut key_config = KeyConfig {
            prefix_key: self.prefix_key,
            bindings: self.bindings.clone(),
        };
        let mut prefix_active = false;
        let mut scroll_offset: i32 = 0;

        // Search mode state
        let mut search_mode = false;
        let mut search_query = String::new();
        let mut prompt: Option<PromptState> = None;
        // Session/window chooser, and whether one is waiting for its tree.
        let mut chooser: Option<crate::chooser::Chooser> = None;
        let mut chooser_pending: Option<bool> = None;
        // Paste-buffer picker: buffers and selected row; pending while the
        // list is being fetched.
        let mut buffer_picker: Option<(Vec<vtx_core::ipc::BufferInfo>, usize)> = None;
        let mut buffer_picker_pending = false;
        let mut prompt_history: Vec<String> = Vec::new();
        // Command output or error shown in the status bar until the deadline.
        let mut status_message: Option<(String, bool, std::time::Instant)> = None;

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
        // Pane that received a forwarded mouse press; it keeps getting drag
        // and release events until the button comes up, even off its edges.
        let mut mouse_capture: Option<vtx_core::PaneId> = None;
        let mut border_drag_x: u16 = 0;
        let mut border_drag_y: u16 = 0;
        let mut border_drag_horizontal = false;
        let mut border_drag_last_pos: u16 = 0; // last mouse position along drag axis

        // Context menu state
        let mut context_menu_open = false;
        let mut context_menu_x: u16 = 0;
        let mut context_menu_y: u16 = 0;
        let mut context_menu_selected: usize = 0;
        const CONTEXT_MENU_ITEMS: &[&str] = &[
            "Split Horizontal",
            "Split Vertical",
            "Swap Up",
            "Swap Down",
            "Kill Pane",
            "Respawn Pane",
            "Zoom",
        ];

        // Copy mode state
        let mut copy_mode = false;
        let mut copy_cursor_x: u16 = 0;
        let mut copy_cursor_y: u16 = 0;
        let mut copy_selecting = false;
        let mut copy_sel_start_x: u16 = 0;
        let mut copy_sel_start_y: u16 = 0;

        // Settings menu state
        let mut settings_menu_open = false;
        let mut settings_menu_selected: usize = 0;
        let mut settings_themes: Vec<String> = Vec::new();
        let mut settings_active_theme: String = "Tokyo Night".to_string();

        // Store last render frame for re-rendering with selection
        let mut last_frame: Option<(Vec<vtx_core::ipc::PaneRender>, vtx_core::PaneId, Vec<(u16, u16, u16, bool)>, StyledStatus, u16)> = None;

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

        // Spawn blocking input reader with mouse capture
        let input_handle = {
            let tx = event_tx.clone();
            tokio::task::spawn_blocking(move || {
                let _ = crossterm::execute!(
                    std::io::stdout(),
                    crossterm::event::EnableMouseCapture,
                    crossterm::event::EnableBracketedPaste
                );

                // `abort()` can't stop a blocking task, and the runtime waits
                // for it on shutdown, so exit on our own once the attach loop
                // drops the receiver (detach, session end, server gone).
                while !tx.is_closed() {
                    if event::poll(Duration::from_millis(8)).unwrap_or(false) {
                        match event::read() {
                            Ok(Event::Key(ke)) => {
                                if tx.blocking_send(TermEvent::Key(ke)).is_err() {
                                    break;
                                }
                            }
                            Ok(Event::Mouse(me)) => {
                                if tx.blocking_send(TermEvent::Mouse(me)).is_err() {
                                    break;
                                }
                            }
                            Ok(Event::Resize(c, r)) => {
                                let _ = tx.blocking_send(TermEvent::Resize(c, r));
                            }
                            Ok(Event::Paste(text)) => {
                                if tx.blocking_send(TermEvent::Paste(text)).is_err() {
                                    break;
                                }
                            }
                            Ok(_) => {}
                            Err(_) => break,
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
            let message_deadline = status_message.as_ref().map(|m| m.2);
            tokio::select! {
                // Clear an expired status message and get a fresh frame.
                _ = async move {
                    match message_deadline {
                        Some(d) => tokio::time::sleep_until(tokio::time::Instant::from_std(d)).await,
                        None => std::future::pending::<()>().await,
                    }
                } => {
                    status_message = None;
                    send_msg(&mut writer, &ClientMsg::ScrollBack { offset: scroll_offset }).await?;
                }

                // Server messages (from dedicated reader task)
                result = server_msg_rx.recv() => {
                    match result {
                        Some(ServerMsg::Render { panes, focused, borders, status, total_rows }) => {
                            let status_display = if let Some(p) = &prompt {
                                p.status(&status)
                            } else if let Some((text, is_error, _)) = &status_message {
                                let bg = if *is_error { (0xf7, 0x76, 0x8e) } else { (0xe0, 0xaf, 0x68) };
                                StyledStatus::simple(&format!(" {text}"), (0x1a, 0x1b, 0x26), bg)
                            } else if search_mode {
                                StyledStatus::simple(
                                    &format!("search: {}_", search_query),
                                    status.left.first().map(|s| s.fg).unwrap_or(status.bg),
                                    status.bg,
                                )
                            } else {
                                let mut s = status;
                                if copy_mode {
                                    s.left.push(vtx_core::ipc::StatusSegment {
                                        text: " [COPY] ".to_string(),
                                        fg: (0x1a, 0x1b, 0x26),
                                        bg: (0xbb, 0x9a, 0xf7),
                                        bold: true,
                                        click: None,
                                    });
                                }
                                if scroll_offset > 0 {
                                    s.left.push(vtx_core::ipc::StatusSegment {
                                        text: format!(" [SCROLL: +{}] ", scroll_offset),
                                        fg: (0x1a, 0x1b, 0x26),
                                        bg: (0x7a, 0xa2, 0xf7),
                                        bold: true,
                                        click: None,
                                    });
                                }
                                s
                            };
                            if let Err(e) = renderer.render_frame(
                                &panes, focused, &borders, &status_display, total_rows, prefix_active,
                                selection.as_ref(),
                            ) {
                                error!("Render error: {e}");
                            }
                            last_frame = Some((panes, focused, borders, status_display, total_rows));

                            // If context menu is open, redraw it on top of the new frame
                            if context_menu_open {
                                let _ = renderer.render_context_menu(
                                    context_menu_x, context_menu_y,
                                    CONTEXT_MENU_ITEMS, context_menu_selected,
                                );
                            }
                            if let Some(c) = &chooser {
                                let _ = renderer.render_list_overlay("sessions", &c.overlay_rows(), c.selected, crate::chooser::FOOTER);
                            }
                            if let Some((list, sel)) = &buffer_picker {
                                draw_buffer_picker(&mut renderer, list, *sel);
                            }
                            // If settings menu is open, redraw it on top of the new frame
                            if settings_menu_open {
                                let _ = renderer.render_settings_menu(
                                    &settings_themes, settings_menu_selected, &settings_active_theme,
                                );
                            }
                        }
                        Some(ServerMsg::SearchResult { offset, matches }) => {
                            scroll_offset = offset;
                            // Request a render at the new scroll position
                            send_msg(&mut writer, &ClientMsg::ScrollBack { offset: scroll_offset }).await?;
                            // Update status bar with match info on next render
                            if matches == 0 {
                                // Re-render status bar with "no matches" info
                                if let Some((ref panes, focused, ref borders, ref _status, total_rows)) = last_frame {
                                    let search_status = StyledStatus::simple(
                                        &format!("search: {} (no matches)", search_query),
                                        _status.left.first().map(|s| s.fg).unwrap_or(_status.bg),
                                        _status.bg,
                                    );
                                    let _ = renderer.render_frame(
                                        panes, focused, borders, &search_status, total_rows, prefix_active,
                                        selection.as_ref(),
                                    );
                                }
                            }
                        }
                        Some(ServerMsg::ThemeList { themes, active }) => {
                            settings_themes = themes;
                            settings_active_theme = active;
                            settings_menu_open = true;
                            settings_menu_selected = settings_themes.iter()
                                .position(|t| t == &settings_active_theme)
                                .unwrap_or(0);
                            // Re-render frame then overlay menu
                            if let Some((ref panes, focused, ref borders, ref status, total_rows)) = last_frame {
                                let _ = renderer.render_frame(
                                    panes, focused, borders, status, total_rows, prefix_active,
                                    selection.as_ref(),
                                );
                            }
                            let _ = renderer.render_settings_menu(
                                &settings_themes, settings_menu_selected, &settings_active_theme,
                            );
                        }
                        Some(ServerMsg::ConfigReloaded) => {
                            // Reload our local config to pick up new prefix, bindings, colors
                            let new_config = vtx_core::config::Config::default();
                            let new_prefix = new_config.prefix
                                .strip_prefix("ctrl-")
                                .and_then(|s| s.chars().next())
                                .unwrap_or('a');
                            key_config = KeyConfig {
                                prefix_key: new_prefix,
                                bindings: new_config.bindings,
                            };
                            renderer.status_fg = vtx_core::cell::Color::Rgb(
                                new_config.status_fg.0, new_config.status_fg.1, new_config.status_fg.2,
                            );
                            renderer.status_bg = vtx_core::cell::Color::Rgb(
                                new_config.status_bg.0, new_config.status_bg.1, new_config.status_bg.2,
                            );
                            renderer.invalidate();
                            info!("Config reloaded — prefix: ctrl-{new_prefix}");
                        }
                        Some(ServerMsg::Detached) => break,
                        Some(ServerMsg::Buffers { list }) => {
                            if buffer_picker_pending || buffer_picker.is_some() {
                                buffer_picker_pending = false;
                                if list.is_empty() {
                                    if buffer_picker.take().is_some() {
                                        renderer.invalidate();
                                        send_msg(&mut writer, &ClientMsg::ScrollBack { offset: scroll_offset }).await?;
                                    }
                                    let until = std::time::Instant::now() + Duration::from_secs(3);
                                    status_message = Some(("no buffers".into(), false, until));
                                    redraw_status(&mut renderer, &last_frame, |_| StyledStatus::simple(" no buffers", (0x1a, 0x1b, 0x26), (0xe0, 0xaf, 0x68)), prefix_active, selection.as_ref());
                                } else {
                                    let sel = buffer_picker.as_ref().map(|(_, s)| (*s).min(list.len() - 1)).unwrap_or(0);
                                    draw_buffer_picker(&mut renderer, &list, sel);
                                    buffer_picker = Some((list, sel));
                                }
                            }
                        }
                        Some(ServerMsg::Tree { sessions, attached, base_index }) => {
                            if let Some(expanded) = chooser_pending.take() {
                                if let Some(a) = attached {
                                    chooser = Some(crate::chooser::Chooser::new(sessions, a, expanded).with_base(base_index));
                                }
                            } else if let Some(c) = chooser.as_mut() {
                                c.update(sessions, attached);
                            }
                            if let Some(c) = &chooser {
                                let _ = renderer.render_list_overlay("sessions", &c.overlay_rows(), c.selected, crate::chooser::FOOTER);
                            }
                        }
                        Some(ServerMsg::CommandResult { output, error }) => {
                            let until = std::time::Instant::now() + Duration::from_secs(3);
                            status_message = match error {
                                Some(e) => Some((e, true, until)),
                                None if !output.is_empty() => Some((output.join("  |  "), false, until)),
                                None => None,
                            };
                            if let Some((text, is_error, _)) = &status_message {
                                let bg = if *is_error { (0xf7, 0x76, 0x8e) } else { (0xe0, 0xaf, 0x68) };
                                let text = format!(" {text}");
                                redraw_status(&mut renderer, &last_frame, |_| StyledStatus::simple(&text, (0x1a, 0x1b, 0x26), bg), prefix_active, selection.as_ref());
                            }
                        }
                        Some(ServerMsg::Error { msg }) => error!("Server error: {msg}"),
                        Some(_) => {}
                        None => break, // reader task ended
                    }
                }

                // Terminal events (keyboard, mouse, resize)
                Some(term_event) = event_rx.recv() => {
                    match term_event {
                        TermEvent::Mouse(me) if context_menu_open => {
                            // Context menu is open — handle menu mouse interactions
                            let menu_width = CONTEXT_MENU_ITEMS.iter().map(|s| s.len()).max().unwrap_or(0) + 4;
                            let menu_height = CONTEXT_MENU_ITEMS.len() as u16 + 2;
                            let (scols, srows) = renderer.screen_size();
                            let mx = if context_menu_x + menu_width as u16 > scols { scols.saturating_sub(menu_width as u16) } else { context_menu_x };
                            let my = if context_menu_y + menu_height > srows { srows.saturating_sub(menu_height) } else { context_menu_y };

                            match me.kind {
                                MouseEventKind::Down(MouseButton::Left) => {
                                    // Check if click is inside menu
                                    let item_x_start = mx;
                                    let item_x_end = mx + menu_width as u16;
                                    let item_y_start = my + 1;
                                    let item_y_end = my + 1 + CONTEXT_MENU_ITEMS.len() as u16;

                                    if me.column >= item_x_start && me.column < item_x_end
                                        && me.row >= item_y_start && me.row < item_y_end
                                    {
                                        let idx = (me.row - item_y_start) as usize;
                                        context_menu_open = false;
                                        renderer.invalidate();
                                        let action = match idx {
                                            0 => Some(ClientMsg::Split { horizontal: true }),
                                            1 => Some(ClientMsg::Split { horizontal: false }),
                                            2 => Some(ClientMsg::SwapPane { dir: Direction::Up }),
                                            3 => Some(ClientMsg::SwapPane { dir: Direction::Down }),
                                            4 => Some(ClientMsg::KillPane),
                                            5 => Some(ClientMsg::RespawnPane),
                                            6 => Some(ClientMsg::ZoomPane),
                                            _ => None,
                                        };
                                        if let Some(msg) = action {
                                            send_msg(&mut writer, &msg).await?;
                                        }
                                        // Force full re-render to clear menu
                                        if let Some((ref panes, focused, ref borders, ref status, total_rows)) = last_frame {
                                            let _ = renderer.render_frame(
                                                panes, focused, borders, status, total_rows, prefix_active,
                                                selection.as_ref(),
                                            );
                                        }
                                    } else {
                                        // Click outside — close menu
                                        context_menu_open = false;
                                        renderer.invalidate();
                                        if let Some((ref panes, focused, ref borders, ref status, total_rows)) = last_frame {
                                            let _ = renderer.render_frame(
                                                panes, focused, borders, status, total_rows, prefix_active,
                                                selection.as_ref(),
                                            );
                                        }
                                    }
                                }
                                MouseEventKind::Moved | MouseEventKind::Drag(_) => {
                                    // Highlight item under cursor
                                    let item_y_start = my + 1;
                                    let item_y_end = my + 1 + CONTEXT_MENU_ITEMS.len() as u16;
                                    if me.row >= item_y_start && me.row < item_y_end
                                        && me.column >= mx && me.column < mx + menu_width as u16
                                    {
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
                                    if let Some((ref panes, focused, ref borders, ref status, total_rows)) = last_frame {
                                        let _ = renderer.render_frame(
                                            panes, focused, borders, status, total_rows, prefix_active,
                                            selection.as_ref(),
                                        );
                                    }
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
                                    let action = match context_menu_selected {
                                        0 => Some(ClientMsg::Split { horizontal: true }),
                                        1 => Some(ClientMsg::Split { horizontal: false }),
                                        2 => Some(ClientMsg::SwapPane { dir: Direction::Up }),
                                        3 => Some(ClientMsg::SwapPane { dir: Direction::Down }),
                                        4 => Some(ClientMsg::KillPane),
                                        5 => Some(ClientMsg::RespawnPane),
                                        6 => Some(ClientMsg::ZoomPane),
                                        _ => None,
                                    };
                                    if let Some(msg) = action {
                                        send_msg(&mut writer, &msg).await?;
                                    }
                                    if let Some((ref panes, focused, ref borders, ref status, total_rows)) = last_frame {
                                        let _ = renderer.render_frame(
                                            panes, focused, borders, status, total_rows, prefix_active,
                                            selection.as_ref(),
                                        );
                                    }
                                }
                                KeyCode::Esc | KeyCode::Char('q') => {
                                    context_menu_open = false;
                                    renderer.invalidate();
                                    if let Some((ref panes, focused, ref borders, ref status, total_rows)) = last_frame {
                                        let _ = renderer.render_frame(
                                            panes, focused, borders, status, total_rows, prefix_active,
                                            selection.as_ref(),
                                        );
                                    }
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
                                    if let Some((ref panes, focused, ref borders, ref status, total_rows)) = last_frame {
                                        let _ = renderer.render_frame(
                                            panes, focused, borders, status, total_rows, prefix_active,
                                            selection.as_ref(),
                                        );
                                    }
                                }
                                KeyCode::Esc | KeyCode::Char('q') => {
                                    settings_menu_open = false;
                                    renderer.invalidate();
                                    if let Some((ref panes, focused, ref borders, ref status, total_rows)) = last_frame {
                                        let _ = renderer.render_frame(
                                            panes, focused, borders, status, total_rows, prefix_active,
                                            selection.as_ref(),
                                        );
                                    }
                                }
                                _ => {}
                            }
                        }
                        TermEvent::Paste(text) => {
                            if let Some(p) = prompt.as_mut() {
                                p.text.push_str(&text.replace(['\r', '\n'], " "));
                                redraw_status(&mut renderer, &last_frame, |s| p.status(s), prefix_active, selection.as_ref());
                            } else if chooser.is_none() && buffer_picker.is_none() && !search_mode {
                                if scroll_offset > 0 {
                                    scroll_offset = 0;
                                    send_msg(&mut writer, &ClientMsg::ScrollBack { offset: 0 }).await?;
                                }
                                // Send it in one write, bracketed if the
                                // program asked for that (so editors don't
                                // auto-indent a pasted block).
                                let bracketed = last_frame.as_ref().and_then(|(panes, focused, ..)| {
                                    panes.iter().find(|p| p.id == *focused).map(|p| p.modes.bracketed_paste)
                                }).unwrap_or(false);
                                let body = text.replace("\r\n", "\r").replace('\n', "\r");
                                let data = if bracketed {
                                    format!("\x1b[200~{body}\x1b[201~").into_bytes()
                                } else {
                                    body.into_bytes()
                                };
                                send_msg(&mut writer, &ClientMsg::Input { data }).await?;
                            }
                        }
                        TermEvent::Mouse(_) if chooser.is_some() || buffer_picker.is_some() => {
                            // The chooser is keyboard-driven; swallow the mouse.
                        }
                        TermEvent::Mouse(_) if settings_menu_open => {
                            // Consume mouse events while settings menu is open
                        }
                        TermEvent::Mouse(me) => {
                            // In copy mode, only handle scroll events from mouse
                            if copy_mode {
                                match me.kind {
                                    MouseEventKind::ScrollUp => {
                                        scroll_offset += 3;
                                        send_msg(&mut writer, &ClientMsg::ScrollBack { offset: scroll_offset }).await?;
                                    }
                                    MouseEventKind::ScrollDown => {
                                        scroll_offset = (scroll_offset - 3).max(0);
                                        send_msg(&mut writer, &ClientMsg::ScrollBack { offset: scroll_offset }).await?;
                                    }
                                    _ => {}
                                }
                            } else {
                                // Mouse passthrough: if the program in the pane
                                // under the pointer asked for mouse events, send
                                // them there instead of handling them ourselves.
                                // Shift bypasses this so selection and the
                                // context menu stay reachable (as in tmux).
                                let target = if me.modifiers.contains(KeyModifiers::SHIFT)
                                    || border_dragging
                                    || mouse_dragging
                                {
                                    None
                                } else {
                                    last_frame.as_ref().and_then(|(panes, focused, ..)| {
                                        let pane = match mouse_capture {
                                            Some(id) => panes.iter().find(|p| p.id == id),
                                            None => crate::mouse::pane_at(panes, me.column, me.row),
                                        }?;
                                        Some((pane.id, pane.x, pane.y, pane.cols, pane.rows, pane.modes, *focused))
                                    })
                                };
                                if let Some((pid, px, py, pcols, prows, modes, focused)) = target {
                                    let scroll_up = matches!(me.kind, MouseEventKind::ScrollUp);
                                    let scroll = scroll_up || matches!(me.kind, MouseEventKind::ScrollDown);
                                    if modes.mouse != vtx_core::ipc::MouseMode::Off {
                                        match me.kind {
                                            MouseEventKind::Down(_) => mouse_capture = Some(pid),
                                            MouseEventKind::Up(_) => mouse_capture = None,
                                            _ => {}
                                        }
                                        if matches!(me.kind, MouseEventKind::Down(_)) && pid != focused {
                                            send_msg(&mut writer, &ClientMsg::FocusPane { pane: pid }).await?;
                                        }
                                        let col = me.column.saturating_sub(px).min(pcols.saturating_sub(1));
                                        let row = me.row.saturating_sub(py).min(prows.saturating_sub(1));
                                        if let Some(data) = crate::mouse::encode(&me, col, row, modes) {
                                            send_msg(&mut writer, &ClientMsg::PaneInput { pane: pid, data }).await?;
                                        }
                                        continue;
                                    }
                                    if scroll && modes.alt_screen && scroll_offset == 0 {
                                        let data = crate::mouse::alternate_scroll(scroll_up, modes.app_cursor, 3);
                                        send_msg(&mut writer, &ClientMsg::PaneInput { pane: pid, data }).await?;
                                        continue;
                                    }
                                }
                                if matches!(me.kind, MouseEventKind::Up(_)) {
                                    mouse_capture = None;
                                }

                                match me.kind {
                                    MouseEventKind::ScrollUp => {
                                        // Clear selection on scroll
                                        selection = None;
                                        scroll_offset += 3;
                                        send_msg(&mut writer, &ClientMsg::ScrollBack { offset: scroll_offset }).await?;
                                    }
                                    MouseEventKind::ScrollDown => {
                                        selection = None;
                                        scroll_offset = (scroll_offset - 3).max(0);
                                        send_msg(&mut writer, &ClientMsg::ScrollBack { offset: scroll_offset }).await?;
                                    }
                                    MouseEventKind::Down(MouseButton::Left) => {
                                        // Check if click is on the status bar
                                        let (_scols, srows) = renderer.screen_size();
                                        let status_row = srows.saturating_sub(1);
                                        if me.row == status_row {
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
                                        if let Some((_, _, ref borders, _, _)) = last_frame {
                                            for &(bx, by, blen, bhoriz) in borders {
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
                                            if let Some((ref panes, _, _, _, _)) = last_frame {
                                                for pane in panes {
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
                                                if let Some((ref panes, focused, ref borders, ref status, total_rows)) = last_frame {
                                                    let _ = renderer.render_frame(
                                                        panes, focused, borders, status, total_rows, prefix_active,
                                                        selection.as_ref(),
                                                    );
                                                }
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
                                            if let Some((ref panes, focused, ref borders, ref status, total_rows)) = last_frame {
                                                let _ = renderer.render_frame(
                                                    panes, focused, borders, status, total_rows, prefix_active,
                                                    selection.as_ref(),
                                                );
                                            }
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
                                                    if let Some((ref panes, _, _, _, _)) = last_frame {
                                                        let click_x = me.column;
                                                        let click_y = me.row;
                                                        for pane in panes {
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
                                        if let Some((ref panes, _, _, _, _)) = last_frame {
                                            for pane in panes {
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
                        }

                        TermEvent::Key(key_event) => {
                            // === Buffer picker: intercept all keys ===
                            if let Some((list, sel)) = buffer_picker.as_mut() {
                                let mut send: Option<ClientMsg> = None;
                                let mut close = false;
                                match key_event.code {
                                    KeyCode::Up | KeyCode::Char('k') => *sel = sel.saturating_sub(1),
                                    KeyCode::Down | KeyCode::Char('j') => *sel = (*sel + 1).min(list.len() - 1),
                                    KeyCode::Enter => {
                                        let line = format!("paste-buffer -p -b {}", vtx_core::command::quote(&list[*sel].name));
                                        send = Some(ClientMsg::Command { line });
                                        close = true;
                                    }
                                    KeyCode::Char(d @ '0'..='9') if (d as usize - '0' as usize) < list.len() => {
                                        let name = &list[d as usize - '0' as usize].name;
                                        let line = format!("paste-buffer -p -b {}", vtx_core::command::quote(name));
                                        send = Some(ClientMsg::Command { line });
                                        close = true;
                                    }
                                    KeyCode::Char('d') | KeyCode::Char('x') | KeyCode::Delete => {
                                        let line = format!("delete-buffer -b {}", vtx_core::command::quote(&list[*sel].name));
                                        send_msg(&mut writer, &ClientMsg::Command { line }).await?;
                                        send = Some(ClientMsg::GetBuffers);
                                    }
                                    KeyCode::Esc | KeyCode::Char('q') => close = true,
                                    KeyCode::Char('c') if key_event.modifiers.contains(KeyModifiers::CONTROL) => close = true,
                                    _ => {}
                                }
                                if let Some(msg) = send {
                                    send_msg(&mut writer, &msg).await?;
                                }
                                if close {
                                    buffer_picker = None;
                                    renderer.invalidate();
                                    send_msg(&mut writer, &ClientMsg::ScrollBack { offset: scroll_offset }).await?;
                                } else if let Some((list, sel)) = &buffer_picker {
                                    draw_buffer_picker(&mut renderer, list, *sel);
                                }
                                continue;
                            }

                            // === Chooser: intercept all keys ===
                            if let Some(c) = chooser.as_mut() {
                                let ctrl = key_event.modifiers.contains(KeyModifiers::CONTROL);
                                let mut send: Option<String> = None;
                                let mut close = false;
                                let mut refresh = false;
                                match key_event.code {
                                    KeyCode::Up | KeyCode::Char('k') => send = c.move_by(-1),
                                    KeyCode::Down | KeyCode::Char('j') => send = c.move_by(1),
                                    KeyCode::PageUp => send = c.move_by(-10),
                                    KeyCode::PageDown => send = c.move_by(10),
                                    KeyCode::Home | KeyCode::Char('g') => send = c.move_to(0),
                                    KeyCode::End | KeyCode::Char('G') => send = c.move_to(usize::MAX / 2),
                                    KeyCode::Left | KeyCode::Char('h') => send = c.collapse(),
                                    KeyCode::Right | KeyCode::Char('l') => send = c.expand(),
                                    KeyCode::Enter => {
                                        send = Some(c.choose());
                                        close = true;
                                    }
                                    KeyCode::Esc | KeyCode::Char('q') => {
                                        send = Some(c.cancel());
                                        close = true;
                                    }
                                    KeyCode::Char('c') if ctrl => {
                                        send = Some(c.cancel());
                                        close = true;
                                    }
                                    KeyCode::Char('x') => {
                                        send = c.kill();
                                        refresh = true;
                                    }
                                    KeyCode::Char(d @ '0'..='9') => {
                                        let n = d as usize - '0' as usize;
                                        if n < c.rows().len() {
                                            c.move_to(n);
                                            send = Some(c.choose());
                                            close = true;
                                        }
                                    }
                                    _ => {}
                                }
                                if let Some(line) = send {
                                    send_msg(&mut writer, &ClientMsg::Command { line }).await?;
                                }
                                if refresh {
                                    send_msg(&mut writer, &ClientMsg::GetTree).await?;
                                }
                                if close {
                                    chooser = None;
                                    // The overlay bypassed the diff buffers; repaint fully.
                                    renderer.invalidate();
                                    send_msg(&mut writer, &ClientMsg::ScrollBack { offset: scroll_offset }).await?;
                                } else if let Some(c) = &chooser {
                                    let _ = renderer.render_list_overlay("sessions", &c.overlay_rows(), c.selected, crate::chooser::FOOTER);
                                }
                                continue;
                            }

                            // === Command prompt: intercept all keys ===
                            let mut prompt_action: Option<InputAction> = None;
                            if let Some(p) = prompt.as_mut() {
                                let ctrl = key_event.modifiers.contains(KeyModifiers::CONTROL);
                                let mut close = false;
                                match key_event.code {
                                    KeyCode::Esc => close = true,
                                    KeyCode::Char('c') if ctrl => close = true,
                                    KeyCode::Backspace if p.text.is_empty() => close = true,
                                    KeyCode::Backspace => { p.text.pop(); }
                                    KeyCode::Char('u') if ctrl => p.text.clear(),
                                    KeyCode::Char('w') if ctrl => {
                                        let trimmed = p.text.trim_end().len();
                                        p.text.truncate(trimmed);
                                        let cut = p.text.rfind(' ').map(|i| i + 1).unwrap_or(0);
                                        p.text.truncate(cut);
                                    }
                                    KeyCode::Up if !prompt_history.is_empty() => {
                                        let i = p.history_pos.map(|i| i.saturating_sub(1)).unwrap_or(prompt_history.len() - 1);
                                        p.history_pos = Some(i);
                                        p.text = prompt_history[i].clone();
                                    }
                                    KeyCode::Down => {
                                        match p.history_pos {
                                            Some(i) if i + 1 < prompt_history.len() => {
                                                p.history_pos = Some(i + 1);
                                                p.text = prompt_history[i + 1].clone();
                                            }
                                            _ => {
                                                p.history_pos = None;
                                                p.text.clear();
                                            }
                                        }
                                    }
                                    KeyCode::Enter => {
                                        let line = p.command_line();
                                        if p.template.is_none() && !p.text.trim().is_empty()
                                            && prompt_history.last() != Some(&p.text)
                                        {
                                            prompt_history.push(p.text.clone());
                                        }
                                        close = true;
                                        if !line.trim().is_empty() {
                                            prompt_action = Some(command_action(&line));
                                        }
                                    }
                                    KeyCode::Char(c) if !ctrl && !key_event.modifiers.contains(KeyModifiers::ALT) => p.text.push(c),
                                    _ => {}
                                }
                                if close {
                                    prompt = None;
                                    // Ask for a fresh frame to restore the real status bar.
                                    send_msg(&mut writer, &ClientMsg::ScrollBack { offset: scroll_offset }).await?;
                                } else if let Some(p) = &prompt {
                                    redraw_status(&mut renderer, &last_frame, |s| p.status(s), prefix_active, selection.as_ref());
                                }
                                if prompt_action.is_none() {
                                    continue;
                                }
                            }

                            // === Search mode: intercept all keys ===
                            if search_mode {
                                match key_event.code {
                                    KeyCode::Esc => {
                                        // Cancel search, exit search mode
                                        search_mode = false;
                                        search_query.clear();
                                        // Re-render status bar without search prompt
                                        if let Some((ref panes, focused, ref borders, ref _status, total_rows)) = last_frame {
                                            let normal_text = if scroll_offset > 0 {
                                                format!("vtx [SCROLL: +{}]", scroll_offset)
                                            } else {
                                                "vtx".to_string()
                                            };
                                            let normal_status = StyledStatus::simple(
                                                &normal_text,
                                                _status.left.first().map(|s| s.fg).unwrap_or(_status.bg),
                                                _status.bg,
                                            );
                                            let _ = renderer.render_frame(
                                                panes, focused, borders, &normal_status, total_rows, prefix_active,
                                                selection.as_ref(),
                                            );
                                        }
                                        // Request a fresh render from server to restore normal status
                                        send_msg(&mut writer, &ClientMsg::ScrollBack { offset: scroll_offset }).await?;
                                    }
                                    KeyCode::Enter => {
                                        // Submit search query
                                        if !search_query.is_empty() {
                                            send_msg(&mut writer, &ClientMsg::SearchScrollback { query: search_query.clone() }).await?;
                                        }
                                        search_mode = false;
                                    }
                                    KeyCode::Backspace => {
                                        search_query.pop();
                                        // Update status bar with current query
                                        if let Some((ref panes, focused, ref borders, ref _status, total_rows)) = last_frame {
                                            let search_status = StyledStatus::simple(
                                                &format!("search: {}_", search_query),
                                                _status.left.first().map(|s| s.fg).unwrap_or(_status.bg),
                                                _status.bg,
                                            );
                                            let _ = renderer.render_frame(
                                                panes, focused, borders, &search_status, total_rows, prefix_active,
                                                selection.as_ref(),
                                            );
                                        }
                                    }
                                    KeyCode::Char(c) => {
                                        if !key_event.modifiers.contains(KeyModifiers::CONTROL)
                                            && !key_event.modifiers.contains(KeyModifiers::ALT)
                                        {
                                            search_query.push(c);
                                            // Update status bar with current query
                                            if let Some((ref panes, focused, ref borders, ref _status, total_rows)) = last_frame {
                                                let search_status = StyledStatus::simple(
                                                    &format!("search: {}_", search_query),
                                                    _status.left.first().map(|s| s.fg).unwrap_or(_status.bg),
                                                    _status.bg,
                                                );
                                                let _ = renderer.render_frame(
                                                    panes, focused, borders, &search_status, total_rows, prefix_active,
                                                    selection.as_ref(),
                                                );
                                            }
                                        }
                                    }
                                    _ => {}
                                }
                                continue;
                            }

                            // === Copy mode: intercept all keys ===
                            if copy_mode {
                                // Get pane bounds for clamping cursor
                                let (pane_x, pane_y, pane_cols, pane_rows) = if let Some((ref panes, focused, _, _, _)) = last_frame {
                                    if let Some(p) = panes.iter().find(|p| p.id == focused) {
                                        (p.x, p.y, p.cols, p.rows)
                                    } else {
                                        (0, 0, 80, 24)
                                    }
                                } else {
                                    (0, 0, 80, 24)
                                };
                                let min_x = pane_x;
                                let max_x = pane_x + pane_cols.saturating_sub(1);
                                let min_y = pane_y;
                                let max_y = pane_y + pane_rows.saturating_sub(1);

                                let mut copy_handled = true;
                                match (key_event.code, key_event.modifiers) {
                                    // Movement: h/Left
                                    (KeyCode::Char('h'), m) | (KeyCode::Left, m) if !m.contains(KeyModifiers::CONTROL) => {
                                        copy_cursor_x = copy_cursor_x.saturating_sub(1).max(min_x);
                                    }
                                    // Movement: l/Right
                                    (KeyCode::Char('l'), m) | (KeyCode::Right, m) if !m.contains(KeyModifiers::CONTROL) => {
                                        copy_cursor_x = (copy_cursor_x + 1).min(max_x);
                                    }
                                    // Movement: k/Up
                                    (KeyCode::Char('k'), m) | (KeyCode::Up, m) if !m.contains(KeyModifiers::CONTROL) => {
                                        if copy_cursor_y > min_y {
                                            copy_cursor_y -= 1;
                                        } else {
                                            // Scroll up if at top of visible area
                                            scroll_offset += 1;
                                            send_msg(&mut writer, &ClientMsg::ScrollBack { offset: scroll_offset }).await?;
                                        }
                                    }
                                    // Movement: j/Down
                                    (KeyCode::Char('j'), m) | (KeyCode::Down, m) if !m.contains(KeyModifiers::CONTROL) => {
                                        if copy_cursor_y < max_y {
                                            copy_cursor_y += 1;
                                        } else if scroll_offset > 0 {
                                            scroll_offset = (scroll_offset - 1).max(0);
                                            send_msg(&mut writer, &ClientMsg::ScrollBack { offset: scroll_offset }).await?;
                                        }
                                    }
                                    // Ctrl+U: half page up
                                    (KeyCode::Char('u'), m) if m.contains(KeyModifiers::CONTROL) => {
                                        let half = pane_rows / 2;
                                        scroll_offset += half as i32;
                                        send_msg(&mut writer, &ClientMsg::ScrollBack { offset: scroll_offset }).await?;
                                    }
                                    // Ctrl+D: half page down
                                    (KeyCode::Char('d'), m) if m.contains(KeyModifiers::CONTROL) => {
                                        let half = pane_rows / 2;
                                        scroll_offset = (scroll_offset - half as i32).max(0);
                                        send_msg(&mut writer, &ClientMsg::ScrollBack { offset: scroll_offset }).await?;
                                    }
                                    // 0: beginning of line
                                    (KeyCode::Char('0'), _) => {
                                        copy_cursor_x = min_x;
                                    }
                                    // $: end of line
                                    (KeyCode::Char('$'), _) => {
                                        copy_cursor_x = max_x;
                                    }
                                    // w: forward word (simplified: +5 cols)
                                    (KeyCode::Char('w'), _) => {
                                        copy_cursor_x = (copy_cursor_x + 5).min(max_x);
                                    }
                                    // b: backward word (simplified: -5 cols)
                                    (KeyCode::Char('b'), _) => {
                                        copy_cursor_x = copy_cursor_x.saturating_sub(5).max(min_x);
                                    }
                                    // g: jump to top of scrollback
                                    (KeyCode::Char('g'), _) => {
                                        scroll_offset = 100_000;
                                        copy_cursor_x = min_x;
                                        copy_cursor_y = min_y;
                                        send_msg(&mut writer, &ClientMsg::ScrollBack { offset: scroll_offset }).await?;
                                    }
                                    // G: jump to bottom
                                    (KeyCode::Char('G'), _) => {
                                        scroll_offset = 0;
                                        copy_cursor_x = min_x;
                                        copy_cursor_y = max_y;
                                        send_msg(&mut writer, &ClientMsg::ScrollBack { offset: scroll_offset }).await?;
                                    }
                                    // v: toggle visual selection
                                    (KeyCode::Char('v'), _) => {
                                        if copy_selecting {
                                            copy_selecting = false;
                                        } else {
                                            copy_selecting = true;
                                            copy_sel_start_x = copy_cursor_x;
                                            copy_sel_start_y = copy_cursor_y;
                                        }
                                    }
                                    // y: yank selected text and exit copy mode
                                    (KeyCode::Char('y'), _) => {
                                        if copy_selecting {
                                            let yank_sel = Selection {
                                                start_x: copy_sel_start_x,
                                                start_y: copy_sel_start_y,
                                                end_x: copy_cursor_x,
                                                end_y: copy_cursor_y,
                                                pane_x, pane_y, pane_cols, pane_rows,
                                            };
                                            let text = renderer.extract_selection_text(&yank_sel);
                                            if !text.is_empty() {
                                                copy_to_clipboard(&text);
                                                // Also keep it in a paste buffer (prefix ] pastes it).
                                                let line = format!("set-buffer -- {}", vtx_core::command::quote(&text));
                                                send_msg(&mut writer, &ClientMsg::Command { line }).await?;
                                            }
                                        }
                                        // Exit copy mode
                                        copy_mode = false;
                                        copy_selecting = false;
                                        selection = None;
                                        scroll_offset = 0;
                                        send_msg(&mut writer, &ClientMsg::ScrollBack { offset: 0 }).await?;
                                    }
                                    // Enter: copy and exit (like y)
                                    (KeyCode::Enter, _) => {
                                        if copy_selecting {
                                            let yank_sel = Selection {
                                                start_x: copy_sel_start_x,
                                                start_y: copy_sel_start_y,
                                                end_x: copy_cursor_x,
                                                end_y: copy_cursor_y,
                                                pane_x, pane_y, pane_cols, pane_rows,
                                            };
                                            let text = renderer.extract_selection_text(&yank_sel);
                                            if !text.is_empty() {
                                                copy_to_clipboard(&text);
                                                // Also keep it in a paste buffer (prefix ] pastes it).
                                                let line = format!("set-buffer -- {}", vtx_core::command::quote(&text));
                                                send_msg(&mut writer, &ClientMsg::Command { line }).await?;
                                            }
                                        }
                                        copy_mode = false;
                                        copy_selecting = false;
                                        selection = None;
                                        scroll_offset = 0;
                                        send_msg(&mut writer, &ClientMsg::ScrollBack { offset: 0 }).await?;
                                    }
                                    // q or Escape: exit copy mode
                                    (KeyCode::Char('q'), _) | (KeyCode::Esc, _) => {
                                        copy_mode = false;
                                        copy_selecting = false;
                                        selection = None;
                                        scroll_offset = 0;
                                        send_msg(&mut writer, &ClientMsg::ScrollBack { offset: 0 }).await?;
                                    }
                                    _ => {
                                        copy_handled = false;
                                    }
                                }

                                if copy_handled {
                                    // Update the visible selection/cursor highlight
                                    if copy_selecting {
                                        selection = Some(Selection {
                                            start_x: copy_sel_start_x,
                                            start_y: copy_sel_start_y,
                                            end_x: copy_cursor_x,
                                            end_y: copy_cursor_y,
                                            pane_x, pane_y, pane_cols, pane_rows,
                                        });
                                    } else {
                                        // Single-cell cursor highlight
                                        selection = Some(Selection {
                                            start_x: copy_cursor_x,
                                            start_y: copy_cursor_y,
                                            end_x: copy_cursor_x,
                                            end_y: copy_cursor_y,
                                            pane_x, pane_y, pane_cols, pane_rows,
                                        });
                                    }
                                    // Re-render with updated selection
                                    if let Some((ref panes, focused, ref borders, ref status, total_rows)) = last_frame {
                                        let _ = renderer.render_frame(
                                            panes, focused, borders, status, total_rows, prefix_active,
                                            selection.as_ref(),
                                        );
                                    }
                                }
                                // In copy mode, never pass keys to the shell
                                continue;
                            }

                            // Any keypress clears mouse selection (normal mode)
                            if selection.is_some() {
                                selection = None;
                                // Re-render without selection
                                if let Some((ref panes, focused, ref borders, ref status, total_rows)) = last_frame {
                                    let _ = renderer.render_frame(
                                        panes, focused, borders, status, total_rows, prefix_active,
                                        None,
                                    );
                                }
                            }

                            // If scrolled and user types normal input, snap back to bottom
                            if scroll_offset > 0 && is_typing_input(&key_event) {
                                scroll_offset = 0;
                                send_msg(&mut writer, &ClientMsg::ScrollBack { offset: 0 }).await?;
                            }

                            let action = match prompt_action.take() {
                                Some(a) => a,
                                None => process_key(key_event, &mut prefix_active, &key_config),
                            };
                            match action {
                                InputAction::Send(msg) => {
                                    send_msg(&mut writer, &msg).await?;
                                }
                                InputAction::ScrollUp => {
                                    scroll_offset += 3;
                                    send_msg(&mut writer, &ClientMsg::ScrollBack { offset: scroll_offset }).await?;
                                }
                                InputAction::ScrollDown => {
                                    scroll_offset = (scroll_offset - 3).max(0);
                                    send_msg(&mut writer, &ClientMsg::ScrollBack { offset: scroll_offset }).await?;
                                }
                                InputAction::Detach => {
                                    send_msg(&mut writer, &ClientMsg::Detach).await?;
                                    break;
                                }
                                InputAction::SourceConfig => {
                                    send_msg(&mut writer, &ClientMsg::SourceConfig { path: None }).await?;
                                }
                                InputAction::EnterCopyMode => {
                                    copy_mode = true;
                                    copy_selecting = false;
                                    // Position cursor at bottom-right of focused pane
                                    if let Some((ref panes, focused, _, _, _)) = last_frame {
                                        if let Some(p) = panes.iter().find(|p| p.id == focused) {
                                            copy_cursor_x = p.x + p.cols.saturating_sub(1);
                                            copy_cursor_y = p.y + p.rows.saturating_sub(1);
                                            sel_pane_x = p.x;
                                            sel_pane_y = p.y;
                                            sel_pane_cols = p.cols;
                                            sel_pane_rows = p.rows;
                                        }
                                    }
                                    // Show cursor highlight
                                    selection = Some(Selection {
                                        start_x: copy_cursor_x,
                                        start_y: copy_cursor_y,
                                        end_x: copy_cursor_x,
                                        end_y: copy_cursor_y,
                                        pane_x: sel_pane_x,
                                        pane_y: sel_pane_y,
                                        pane_cols: sel_pane_cols,
                                        pane_rows: sel_pane_rows,
                                    });
                                    if let Some((ref panes, focused, ref borders, ref status, total_rows)) = last_frame {
                                        let _ = renderer.render_frame(
                                            panes, focused, borders, status, total_rows, prefix_active,
                                            selection.as_ref(),
                                        );
                                    }
                                }
                                InputAction::OpenSettings => {
                                    // Request theme list from server, which will open the menu
                                    send_msg(&mut writer, &ClientMsg::ListThemes).await?;
                                }
                                InputAction::EnterSearchMode => {
                                    search_mode = true;
                                    search_query.clear();
                                    // Show search prompt on status bar
                                    if let Some((ref panes, focused, ref borders, ref _status, total_rows)) = last_frame {
                                        let search_status = StyledStatus::simple(
                                            "search: _",
                                            _status.left.first().map(|s| s.fg).unwrap_or(_status.bg),
                                            _status.bg,
                                        );
                                        let _ = renderer.render_frame(
                                            panes, focused, borders, &search_status, total_rows, prefix_active,
                                            selection.as_ref(),
                                        );
                                    }
                                }
                                InputAction::ChooseBuffer => {
                                    buffer_picker_pending = true;
                                    send_msg(&mut writer, &ClientMsg::GetBuffers).await?;
                                }
                                InputAction::ChooseTree { windows_expanded } => {
                                    chooser_pending = Some(windows_expanded);
                                    send_msg(&mut writer, &ClientMsg::GetTree).await?;
                                }
                                InputAction::Prompt { label, initial, template } => {
                                    let p = PromptState { label, text: initial, template, history_pos: None };
                                    redraw_status(&mut renderer, &last_frame, |s| p.status(s), prefix_active, selection.as_ref());
                                    prompt = Some(p);
                                }
                                InputAction::None => {}
                            }
                        }

                        TermEvent::Resize(cols, rows) => {
                            selection = None;
                            if copy_mode {
                                copy_mode = false;
                                copy_selecting = false;
                                scroll_offset = 0;
                                send_msg(&mut writer, &ClientMsg::ScrollBack { offset: 0 }).await?;
                            }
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
        crate::gpu_attach::run_gpu_attach(self.socket_path.clone(), session_name)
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

/// Keybinding configuration passed to key processing functions.
struct KeyConfig {
    prefix_key: char,
    bindings: Vec<KeyBinding>,
}

/// Returns true if this key event is "normal typing" that should snap scroll back to bottom.
fn is_typing_input(key: &KeyEvent) -> bool {
    if key.modifiers.contains(KeyModifiers::ALT) {
        return false;
    }
    matches!(
        key.code,
        KeyCode::Char(_) | KeyCode::Enter | KeyCode::Backspace | KeyCode::Tab
    )
}

/// Convert an action name (from Lua config) into an InputAction.
fn action_from_name(name: &str) -> InputAction {
    match name {
        "split-horizontal" => InputAction::Send(ClientMsg::Split { horizontal: true }),
        "split-vertical" => InputAction::Send(ClientMsg::Split { horizontal: false }),
        "kill-pane" => InputAction::Send(ClientMsg::KillPane),
        "detach" => InputAction::Detach,
        "focus-left" => InputAction::Send(ClientMsg::FocusDirection { dir: Direction::Left }),
        "focus-right" => InputAction::Send(ClientMsg::FocusDirection { dir: Direction::Right }),
        "focus-up" => InputAction::Send(ClientMsg::FocusDirection { dir: Direction::Up }),
        "focus-down" => InputAction::Send(ClientMsg::FocusDirection { dir: Direction::Down }),
        "resize-left" => InputAction::Send(ClientMsg::ResizePane { dir: Direction::Left, amount: 5 }),
        "resize-right" => InputAction::Send(ClientMsg::ResizePane { dir: Direction::Right, amount: 5 }),
        "resize-up" => InputAction::Send(ClientMsg::ResizePane { dir: Direction::Up, amount: 5 }),
        "resize-down" => InputAction::Send(ClientMsg::ResizePane { dir: Direction::Down, amount: 5 }),
        "scroll-up" => InputAction::ScrollUp,
        "scroll-down" => InputAction::ScrollDown,
        "zoom" => InputAction::Send(ClientMsg::ZoomPane),
        "copy-mode" => InputAction::EnterCopyMode,
        "search" => InputAction::EnterSearchMode,
        "new-window" => InputAction::Send(ClientMsg::NewWindow { name: None }),
        "next-window" => InputAction::Send(ClientMsg::NextWindow),
        "prev-window" => InputAction::Send(ClientMsg::PrevWindow),
        "layout-cycle" => InputAction::Send(ClientMsg::LayoutCycle),
        "layout-even-h" => InputAction::Send(ClientMsg::SelectLayout { preset: LayoutPreset::EvenHorizontal }),
        "layout-even-v" => InputAction::Send(ClientMsg::SelectLayout { preset: LayoutPreset::EvenVertical }),
        "layout-main-v" => InputAction::Send(ClientMsg::SelectLayout { preset: LayoutPreset::MainVertical }),
        "layout-main-h" => InputAction::Send(ClientMsg::SelectLayout { preset: LayoutPreset::MainHorizontal }),
        "layout-tiled" => InputAction::Send(ClientMsg::SelectLayout { preset: LayoutPreset::Tiled }),
        "popup" => InputAction::Send(ClientMsg::PopupPane { command: None }),
        "close-popup" => InputAction::Send(ClientMsg::ClosePopup),
        "source-config" => InputAction::SourceConfig,
        "settings" => InputAction::OpenSettings,
        // Anything else is a command line: `vtx.bind("prefix", "S",
        // "split-window -h -c '#{pane_current_path}'")`.
        other => command_action(other),
    }
}

/// Modifiers a binding requires or a key event carries.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Mods {
    prefix: bool,
    ctrl: bool,
    alt: bool,
    shift: bool,
}

/// Canonical (lowercase) name for a non-character key, accepting tmux names.
fn canonical_key_name(name: &str) -> String {
    let lower = name.to_ascii_lowercase();
    match lower.as_str() {
        "ppage" | "pgup" => "pageup".into(),
        "npage" | "pgdn" => "pagedown".into(),
        "bspace" => "backspace".into(),
        "escape" => "esc".into(),
        "ic" => "insert".into(),
        "dc" => "delete".into(),
        "btab" => "backtab".into(),
        _ => lower,
    }
}

/// Split a binding into required modifiers and key. Modifiers can be in the
/// modifier string (`"prefix"`, `"alt-shift"`, `"none"`) or prefixed onto the
/// key, vtx- or tmux-style (`"ctrl-c"`, `"C-c"`, `"M-h"`, `"S-Left"`).
fn parse_binding(modifier: &str, key: &str) -> (Mods, String) {
    let mut m = Mods::default();
    for part in modifier.split('-') {
        match part {
            "prefix" => m.prefix = true,
            "ctrl" => m.ctrl = true,
            "alt" | "meta" => m.alt = true,
            "shift" => m.shift = true,
            _ => {}
        }
    }
    let mut k = key;
    loop {
        let strip = |p: &str| k.strip_prefix(p).filter(|r| !r.is_empty());
        if let Some(r) = strip("ctrl-").or_else(|| strip("C-")) {
            m.ctrl = true;
            k = r;
        } else if let Some(r) = strip("alt-").or_else(|| strip("M-")) {
            m.alt = true;
            k = r;
        } else if let Some(r) = strip("shift-").or_else(|| strip("S-")) {
            m.shift = true;
            k = r;
        } else {
            break;
        }
    }
    let k = match k {
        "Space" | "space" => " ".to_string(),
        k if k.chars().count() == 1 => k.to_string(),
        k => canonical_key_name(k),
    };
    (m, k)
}

/// Does `binding` match this key event? Follows tmux: letter case matters
/// (`R` is not `r`), Shift on a character key is expressed by its case (so
/// `alt-shift` + `h`, `alt` + `H`, and `M-H` all mean Alt+Shift+h), while
/// Shift on a named key (`S-Left`) must match.
fn binding_matches(binding: &KeyBinding, key: &KeyEvent, prefix_active: bool) -> bool {
    let ev = Mods {
        prefix: prefix_active,
        ctrl: key.modifiers.contains(KeyModifiers::CONTROL),
        alt: key.modifiers.contains(KeyModifiers::ALT),
        shift: key.modifiers.contains(KeyModifiers::SHIFT),
    };
    let (want, bkey) = parse_binding(&binding.modifier, &binding.key);
    if want.prefix != ev.prefix || want.ctrl != ev.ctrl || want.alt != ev.alt {
        return false;
    }
    match key.code {
        KeyCode::Char(c) => {
            let mut bchars = bkey.chars();
            let (Some(b), None) = (bchars.next(), bchars.next()) else { return false };
            if ev.ctrl {
                // Terminals can't distinguish C-a from C-A.
                b.eq_ignore_ascii_case(&c)
            } else if want.shift {
                b.to_uppercase().eq(c.to_uppercase())
            } else {
                b == c
            }
        }
        _ => {
            let name = match key.code {
                KeyCode::Up => "up".to_string(),
                KeyCode::Down => "down".into(),
                KeyCode::Left => "left".into(),
                KeyCode::Right => "right".into(),
                KeyCode::PageUp => "pageup".into(),
                KeyCode::PageDown => "pagedown".into(),
                KeyCode::Home => "home".into(),
                KeyCode::End => "end".into(),
                KeyCode::Enter => "enter".into(),
                KeyCode::Tab => "tab".into(),
                KeyCode::BackTab => "backtab".into(),
                KeyCode::Backspace => "backspace".into(),
                KeyCode::Delete => "delete".into(),
                KeyCode::Insert => "insert".into(),
                KeyCode::Esc => "esc".into(),
                KeyCode::F(n) => format!("f{n}"),
                _ => return false,
            };
            want.shift == ev.shift && bkey == name
        }
    }
}

/// Check if any user-defined binding matches the current key event. Later
/// bindings win, so a config's `vtx.bind` overrides an earlier default.
fn check_user_binding(key: &KeyEvent, prefix_active: bool, cfg: &KeyConfig) -> Option<InputAction> {
    cfg.bindings
        .iter()
        .rev()
        .find(|b| binding_matches(b, key, prefix_active))
        .map(|b| action_from_name(&b.action))
}

/// Process a key event, handling prefix mode and direct bindings.
fn process_key(key: KeyEvent, prefix_active: &mut bool, cfg: &KeyConfig) -> InputAction {
    // === Prefix command (the key after the prefix) ===
    // Handle this first and clear the flag immediately, so a following Alt/Shift
    // key can't return early and leave the prefix stuck active.
    if *prefix_active {
        *prefix_active = false;
        if let Some(action) = check_user_binding(&key, true, cfg) {
            return action;
        }
        return handle_prefix_key(key, cfg);
    }

    // === Scroll (Shift+PageUp/Down from keyboard) ===
    if key.modifiers.contains(KeyModifiers::SHIFT) {
        match key.code {
            KeyCode::PageUp => return InputAction::ScrollUp,
            KeyCode::PageDown => return InputAction::ScrollDown,
            _ => {}
        }
    }

    // === Check user-defined bindings first (non-prefix) ===
    if !*prefix_active {
        if let Some(action) = check_user_binding(&key, false, cfg) {
            return action;
        }
    }

    // === Direct bindings (no prefix needed) ===
    if key.modifiers.contains(KeyModifiers::ALT) {
        if key.modifiers.contains(KeyModifiers::SHIFT) {
            return match key.code {
                KeyCode::Char('H') => InputAction::Send(ClientMsg::ResizePane {
                    dir: Direction::Left,
                    amount: 5,
                }),
                KeyCode::Char('J') => InputAction::Send(ClientMsg::ResizePane {
                    dir: Direction::Down,
                    amount: 5,
                }),
                KeyCode::Char('K') => InputAction::Send(ClientMsg::ResizePane {
                    dir: Direction::Up,
                    amount: 5,
                }),
                KeyCode::Char('L') => InputAction::Send(ClientMsg::ResizePane {
                    dir: Direction::Right,
                    amount: 5,
                }),
                _ => InputAction::None,
            };
        }

        return match key.code {
            KeyCode::Char('h') => {
                InputAction::Send(ClientMsg::FocusDirection { dir: Direction::Left })
            }
            KeyCode::Char('j') => {
                InputAction::Send(ClientMsg::FocusDirection { dir: Direction::Down })
            }
            KeyCode::Char('k') => {
                InputAction::Send(ClientMsg::FocusDirection { dir: Direction::Up })
            }
            KeyCode::Char('l') => {
                InputAction::Send(ClientMsg::FocusDirection { dir: Direction::Right })
            }
            KeyCode::Left => {
                InputAction::Send(ClientMsg::FocusDirection { dir: Direction::Left })
            }
            KeyCode::Right => {
                InputAction::Send(ClientMsg::FocusDirection { dir: Direction::Right })
            }
            KeyCode::Up => {
                InputAction::Send(ClientMsg::FocusDirection { dir: Direction::Up })
            }
            KeyCode::Down => {
                InputAction::Send(ClientMsg::FocusDirection { dir: Direction::Down })
            }
            KeyCode::Char('x') => InputAction::Send(ClientMsg::KillPane),
            KeyCode::Char('a') => {
                InputAction::Send(ClientMsg::Split { horizontal: true })
            }
            // Alt+1-9: switch to window by index
            KeyCode::Char(c @ '1'..='9') => {
                let index = (c as usize) - ('1' as usize);
                InputAction::Send(ClientMsg::SelectWindow { index })
            }
            _ => InputAction::None,
        };
    }

    // === Prefix key (configurable) ===
    if !*prefix_active
        && key.code == KeyCode::Char(cfg.prefix_key)
        && key.modifiers.contains(KeyModifiers::CONTROL)
    {
        *prefix_active = true;
        return InputAction::None;
    }

    // === Normal mode — forward input to shell ===
    let data = key_event_to_bytes(&key);
    if data.is_empty() {
        InputAction::None
    } else {
        InputAction::Send(ClientMsg::Input { data })
    }
}

/// Handle the key pressed after the prefix key.
fn handle_prefix_key(key: KeyEvent, cfg: &KeyConfig) -> InputAction {
    match key.code {
        KeyCode::Char('|') => InputAction::Send(ClientMsg::Split { horizontal: true }),
        KeyCode::Char('-') => InputAction::Send(ClientMsg::Split { horizontal: false }),
        KeyCode::Char('x') => InputAction::Send(ClientMsg::KillPane),
        KeyCode::Char('z') => InputAction::Send(ClientMsg::ZoomPane),
        KeyCode::Char('[') => InputAction::EnterCopyMode,
        KeyCode::Char('/') => InputAction::EnterSearchMode,
        KeyCode::Char('c') => InputAction::Send(ClientMsg::NewWindow { name: None }),
        KeyCode::Char('n') => InputAction::Send(ClientMsg::NextWindow),
        KeyCode::Char('p') => InputAction::Send(ClientMsg::PrevWindow),
        KeyCode::Char('D') | KeyCode::Char('d') => InputAction::Detach,
        KeyCode::Char('R') | KeyCode::Char('r') => InputAction::SourceConfig,
        KeyCode::Char('S') => InputAction::OpenSettings,
        KeyCode::Char('s') => command_action("choose-tree -s"),
        KeyCode::Char('w') => command_action("choose-tree -w"),
        KeyCode::Char('!') => command_action("break-pane"),
        KeyCode::Char(']') => command_action("paste-buffer -p"),
        KeyCode::Char('=') => command_action("choose-buffer"),
        KeyCode::Char('#') => command_action("list-buffers"),
        KeyCode::Char(c) if c == cfg.prefix_key && key.modifiers.contains(KeyModifiers::CONTROL) => {
            // Double-tap prefix sends the literal key
            let byte = (c as u8).to_ascii_lowercase() - b'a' + 1;
            InputAction::Send(ClientMsg::Input { data: vec![byte] })
        }
        KeyCode::Up => InputAction::Send(ClientMsg::FocusDirection { dir: Direction::Up }),
        KeyCode::Down => {
            InputAction::Send(ClientMsg::FocusDirection { dir: Direction::Down })
        }
        KeyCode::Left => {
            InputAction::Send(ClientMsg::FocusDirection { dir: Direction::Left })
        }
        KeyCode::Right => {
            InputAction::Send(ClientMsg::FocusDirection { dir: Direction::Right })
        }
        KeyCode::Char('h') => {
            InputAction::Send(ClientMsg::FocusDirection { dir: Direction::Left })
        }
        KeyCode::Char('j') => {
            InputAction::Send(ClientMsg::FocusDirection { dir: Direction::Down })
        }
        KeyCode::Char('k') => {
            InputAction::Send(ClientMsg::FocusDirection { dir: Direction::Up })
        }
        KeyCode::Char('l') => {
            InputAction::Send(ClientMsg::FocusDirection { dir: Direction::Right })
        }
        KeyCode::Char(' ') => InputAction::Send(ClientMsg::LayoutCycle),
        // tmux defaults
        KeyCode::Char(':') => command_action("command-prompt"),
        KeyCode::Char('"') => command_action("split-window -v"),
        KeyCode::Char('%') => command_action("split-window -h"),
        KeyCode::Char(',') => command_action("command-prompt -p rename-window 'rename-window -- %%'"),
        KeyCode::Char('$') => command_action("command-prompt -p rename-session 'rename-session -- %%'"),
        KeyCode::Char('&') => command_action("kill-window"),
        KeyCode::Char(';') => command_action("select-pane -l"),
        KeyCode::Char('o') => command_action("select-pane -t :.+"),
        KeyCode::Char('{') => command_action("swap-pane -U"),
        KeyCode::Char('}') => command_action("swap-pane -D"),
        KeyCode::Char('L') => command_action("last-window"),
        KeyCode::Char(c @ '0'..='9') => command_action(&format!("select-window -t {c}")),
        _ => InputAction::None,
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

/// Map a Ctrl-modified character to the byte sent to the PTY. Control codes
/// exist for `@ A-Z [ \ ] ^ _` (and lowercase letters) which map to 0x00–0x1f;
/// other characters have no control mapping and are forwarded as-is.
fn ctrl_byte(c: char) -> Vec<u8> {
    let upper = (c as u8).to_ascii_uppercase();
    if c == ' ' {
        vec![0x00] // Ctrl-Space == Ctrl-@ == NUL
    } else if c.is_ascii() && (0x40..=0x5f).contains(&upper) {
        vec![upper & 0x1f]
    } else if c.is_ascii() {
        vec![c as u8]
    } else {
        let mut buf = [0u8; 4];
        c.encode_utf8(&mut buf).as_bytes().to_vec()
    }
}

fn key_event_to_bytes(event: &KeyEvent) -> Vec<u8> {
    if event.modifiers.contains(KeyModifiers::ALT) {
        return vec![];
    }

    match event.code {
        KeyCode::Char(c) => {
            if event.modifiers.contains(KeyModifiers::CONTROL) {
                ctrl_byte(c)
            } else {
                let mut buf = [0u8; 4];
                let s = c.encode_utf8(&mut buf);
                s.as_bytes().to_vec()
            }
        }
        KeyCode::Enter => vec![b'\r'],
        KeyCode::Backspace => vec![0x7f],
        KeyCode::Tab => vec![b'\t'],
        KeyCode::Esc => vec![0x1b],
        KeyCode::Up => b"\x1b[A".to_vec(),
        KeyCode::Down => b"\x1b[B".to_vec(),
        KeyCode::Right => b"\x1b[C".to_vec(),
        KeyCode::Left => b"\x1b[D".to_vec(),
        KeyCode::Home => b"\x1b[H".to_vec(),
        KeyCode::End => b"\x1b[F".to_vec(),
        KeyCode::Delete => b"\x1b[3~".to_vec(),
        KeyCode::PageUp => b"\x1b[5~".to_vec(),
        KeyCode::PageDown => b"\x1b[6~".to_vec(),
        KeyCode::Insert => b"\x1b[2~".to_vec(),
        KeyCode::F(n) => match n {
            1 => b"\x1bOP".to_vec(),
            2 => b"\x1bOQ".to_vec(),
            3 => b"\x1bOR".to_vec(),
            4 => b"\x1bOS".to_vec(),
            5 => b"\x1b[15~".to_vec(),
            6 => b"\x1b[17~".to_vec(),
            7 => b"\x1b[18~".to_vec(),
            8 => b"\x1b[19~".to_vec(),
            9 => b"\x1b[20~".to_vec(),
            10 => b"\x1b[21~".to_vec(),
            11 => b"\x1b[23~".to_vec(),
            12 => b"\x1b[24~".to_vec(),
            _ => vec![],
        },
        _ => vec![],
    }
}

/// Simple base64 encoder (no external dependency needed).
fn base64_encode(data: &[u8]) -> String {
    const CHARS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut result = String::with_capacity((data.len() + 2) / 3 * 4);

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

#[cfg(test)]
mod tests {
    use super::*;

    fn kb(modifier: &str, key: &str) -> KeyBinding {
        KeyBinding { modifier: modifier.into(), key: key.into(), action: String::new() }
    }

    fn ev(code: KeyCode, mods: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, mods)
    }

    #[test]
    fn bindings_follow_tmux_key_semantics() {
        let none = KeyModifiers::NONE;
        let alt = KeyModifiers::ALT;
        let alt_shift = KeyModifiers::ALT | KeyModifiers::SHIFT;
        let shift = KeyModifiers::SHIFT;
        let ctrl = KeyModifiers::CONTROL;
        let m = |b: &KeyBinding, e: KeyEvent, p: bool| binding_matches(b, &e, p);

        // Case matters after the prefix.
        assert!(m(&kb("prefix", "R"), ev(KeyCode::Char('R'), shift), true));
        assert!(!m(&kb("prefix", "R"), ev(KeyCode::Char('r'), none), true));
        assert!(!m(&kb("prefix", "r"), ev(KeyCode::Char('r'), none), false));
        // Alt+Shift+h, however it's spelled.
        let ash = ev(KeyCode::Char('H'), alt_shift);
        assert!(m(&kb("alt", "H"), ash, false));
        assert!(m(&kb("alt-shift", "h"), ash, false));
        assert!(m(&kb("none", "M-H"), ash, false));
        assert!(!m(&kb("alt", "h"), ash, false));
        assert!(m(&kb("alt", "h"), ev(KeyCode::Char('h'), alt), false));
        // Ctrl, embedded either way, and after the prefix.
        assert!(m(&kb("ctrl", "h"), ev(KeyCode::Char('h'), ctrl), false));
        assert!(m(&kb("none", "C-h"), ev(KeyCode::Char('h'), ctrl), false));
        assert!(m(&kb("prefix", "ctrl-c"), ev(KeyCode::Char('c'), ctrl), true));
        assert!(!m(&kb("prefix", "c"), ev(KeyCode::Char('c'), ctrl), true));
        // Named keys, tmux spellings, and Shift on named keys.
        assert!(m(&kb("alt", "Left"), ev(KeyCode::Left, alt), false));
        assert!(m(&kb("none", "M-Left"), ev(KeyCode::Left, alt), false));
        assert!(m(&kb("prefix", "PPage"), ev(KeyCode::PageUp, none), true));
        assert!(m(&kb("none", "S-Left"), ev(KeyCode::Left, shift), false));
        assert!(!m(&kb("none", "Left"), ev(KeyCode::Left, shift), false));
        assert!(m(&kb("prefix", "Space"), ev(KeyCode::Char(' '), none), true));
        assert!(m(&kb("none", "F5"), ev(KeyCode::F(5), none), false));
    }

    #[test]
    fn later_bindings_win() {
        let cfg = KeyConfig {
            prefix_key: 'a',
            bindings: vec![
                KeyBinding { modifier: "prefix".into(), key: "x".into(), action: "kill-pane".into() },
                KeyBinding { modifier: "prefix".into(), key: "x".into(), action: "detach".into() },
            ],
        };
        let action = check_user_binding(&ev(KeyCode::Char('x'), KeyModifiers::NONE), true, &cfg);
        assert!(matches!(action, Some(InputAction::Detach)));
    }

    /// H8: Ctrl+letter maps to its ASCII control code.
    #[test]
    fn ctrl_letter_maps_to_control_code() {
        let a = KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL);
        assert_eq!(key_event_to_bytes(&a), vec![1]);
        let m = KeyEvent::new(KeyCode::Char('m'), KeyModifiers::CONTROL);
        assert_eq!(key_event_to_bytes(&m), vec![13]);
    }

    /// H8: Ctrl+non-letter must not underflow `(c as u8) - b'a'`.
    #[test]
    fn ctrl_non_letter_does_not_underflow() {
        let rbracket = KeyEvent::new(KeyCode::Char(']'), KeyModifiers::CONTROL);
        assert_eq!(key_event_to_bytes(&rbracket), vec![0x1d]);
        let space = KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL);
        assert_eq!(key_event_to_bytes(&space), vec![0x00]);
    }

    /// H11: the prefix flag must be cleared after the following key, even when
    /// that key is an Alt combo (which previously returned before the reset).
    #[test]
    fn prefix_is_cleared_after_following_alt_key() {
        let cfg = KeyConfig { prefix_key: 'a', bindings: vec![] };
        let mut prefix = true;
        let alt_x = KeyEvent::new(KeyCode::Char('x'), KeyModifiers::ALT);
        let _ = process_key(alt_x, &mut prefix, &cfg);
        assert!(!prefix, "prefix must be cleared after the key following the prefix");
    }
}
