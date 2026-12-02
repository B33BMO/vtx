//! GPU-accelerated attach loop using winit + vtx-renderer-gpu.
//!
//! winit requires owning the main thread, so this module provides a
//! synchronous entry-point that blocks on the winit event loop.
//!
//! Input is translated to crossterm events (`gpu_input`) and handled by the
//! same `ClientState` as the terminal client, so key bindings, the command
//! prompt, choosers, copy mode, pastes and mouse passthrough behave alike.

use std::time::Instant;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tracing::{error, info, warn};
use winit::application::ApplicationHandler;
use winit::event::{ElementState, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::keyboard::ModifiersState;
use winit::window::WindowId;

use vtx_core::ipc::{ClientMsg, ServerMsg};
use vtx_renderer_gpu::GpuRenderer;

use crate::gpu_input::{self, KeyInput, MouseTracker};
use crate::keys::KeyConfig;
use crate::state::{ClientState, Effect};

// ── Helpers ─────────────────────────────────────────────────────────────

async fn send_msg(
    writer: &mut tokio::net::unix::OwnedWriteHalf,
    msg: &ClientMsg,
) -> vtx_core::Result<()> {
    let mut json = serde_json::to_string(msg).unwrap();
    json.push('\n');
    writer.write_all(json.as_bytes()).await?;
    Ok(())
}

/// Messages sent from the async Tokio tasks to the winit event loop via
/// an `EventLoopProxy`.
#[derive(Debug)]
enum UserEvent {
    ServerMsg(ServerMsg),
    /// The async bootstrap (connect + handshake) completed.
    Connected {
        writer: tokio::net::unix::OwnedWriteHalf,
    },
    /// A fatal error occurred in the async tasks.
    Error(String),
}

// ── Application state ───────────────────────────────────────────────────

struct GpuApp {
    socket_path: String,
    session_name: Option<String>,

    /// Runtime the socket tasks run on. The event loop never blocks on it:
    /// `vtx` calls this from inside `#[tokio::main]`, where `block_on`
    /// panics.
    rt: tokio::runtime::Handle,

    renderer: Option<GpuRenderer>,
    /// Messages for the writer task, which owns the socket's write half.
    out: Option<tokio::sync::mpsc::UnboundedSender<ClientMsg>>,
    /// Signalled when the writer task has flushed everything and ended.
    writer_done: Option<std::sync::mpsc::Receiver<()>>,
    proxy: winit::event_loop::EventLoopProxy<UserEvent>,

    /// Shared client state (prefix, prompt, choosers, copy mode, ...).
    state: ClientState,
    modifiers: ModifiersState,
    mouse: MouseTracker,
    /// System clipboard; `None` if it couldn't be opened (then copies fall
    /// back to OSC 52 on the launching terminal and paste is unavailable).
    clipboard: Option<arboard::Clipboard>,
    done: bool,
}

impl GpuApp {
    fn send(&mut self, msg: ClientMsg) {
        if let Some(out) = &self.out {
            let _ = out.send(msg);
        }
    }

    fn request_redraw(&self) {
        if let Some(ref r) = self.renderer {
            r.window().request_redraw();
        }
    }

    fn quit(&mut self, event_loop: &ActiveEventLoop) {
        self.done = true;
        event_loop.exit();
    }

    /// Carry out the effects from the shared client state.
    fn apply(&mut self, effects: Vec<Effect>, event_loop: &ActiveEventLoop) {
        for effect in effects {
            match effect {
                Effect::Send(msg) => self.send(msg),
                Effect::Detach => {
                    self.send(ClientMsg::Detach);
                    self.quit(event_loop);
                    return;
                }
                // The GPU renderer redraws the whole frame every time.
                Effect::Redraw | Effect::Repaint => self.request_redraw(),
                Effect::Clipboard(text) => self.set_clipboard(text),
                Effect::Bell => {
                    if let Some(ref r) = self.renderer {
                        r.window().request_user_attention(Some(winit::window::UserAttentionType::Informational));
                    }
                }
            }
        }
    }

    fn set_clipboard(&mut self, text: String) {
        if let Some(cb) = self.clipboard.as_mut() {
            match cb.set_text(text.clone()) {
                Ok(()) => return,
                Err(e) => warn!("Clipboard copy failed: {e}"),
            }
        }
        crate::client::copy_to_clipboard(&text);
    }

    fn paste_clipboard(&mut self, event_loop: &ActiveEventLoop) {
        let text = self.clipboard.as_mut().and_then(|cb| cb.get_text().ok());
        match text {
            Some(text) if !text.is_empty() => {
                let fx = self.state.on_paste(&text);
                self.apply(fx, event_loop);
            }
            Some(_) => {}
            None => {
                self.state.set_message("clipboard unavailable".into(), true);
                self.request_redraw();
            }
        }
    }

    fn handle_mouse(&mut self, me: MouseEvent, event_loop: &ActiveEventLoop) {
        if let Some(fx) = self.state.on_mouse(&me, false) {
            self.apply(fx, event_loop);
            return;
        }
        let fx = match me.kind {
            MouseEventKind::ScrollUp => self.state.scroll_by(3),
            MouseEventKind::ScrollDown => self.state.scroll_by(-3),
            MouseEventKind::Down(MouseButton::Left) => {
                // Click to focus a pane.
                let target = self.state.frame.as_ref().and_then(|f| {
                    crate::mouse::pane_at(&f.panes, me.column, me.row).map(|p| p.id).filter(|id| *id != f.focused)
                });
                target.map(|pane| Effect::Send(ClientMsg::FocusPane { pane })).into_iter().collect()
            }
            _ => vec![],
        };
        self.apply(fx, event_loop);
    }

    fn render(&mut self) {
        let Some(renderer) = self.renderer.as_mut() else { return };
        let (Some(f), Some(status)) = (&self.state.frame, self.state.display_status()) else { return };
        renderer.set_overlay(self.state.overlay());
        if let Err(e) = renderer.render_frame(&f.panes, f.focused, &f.borders, &status, f.total_rows, self.state.prefix_active, None) {
            error!("GPU render error: {e}");
        }
    }
}

impl ApplicationHandler<UserEvent> for GpuApp {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        // Create the renderer (and window) on first resume.
        if self.renderer.is_some() {
            return;
        }

        match GpuRenderer::new(event_loop) {
            Ok(r) => {
                info!("GPU renderer initialised");
                self.renderer = Some(r);
            }
            Err(e) => {
                error!("Failed to create GPU renderer: {e}");
                event_loop.exit();
                return;
            }
        }

        match arboard::Clipboard::new() {
            Ok(cb) => self.clipboard = Some(cb),
            Err(e) => warn!("System clipboard unavailable ({e}); copies fall back to OSC 52"),
        }

        // Kick off the async connection from the tokio runtime.
        let socket_path = self.socket_path.clone();
        let session_name = self.session_name.clone();
        let proxy = self.proxy.clone();

        self.rt.spawn(async move {
            let stream = match UnixStream::connect(&socket_path).await {
                Ok(s) => s,
                Err(e) => {
                    let _ = proxy.send_event(UserEvent::Error(format!("connect: {e}")));
                    return;
                }
            };
            let (reader, mut writer) = stream.into_split();
            let mut reader = BufReader::new(reader);

            // Handshake: NewSession
            if let Err(e) = send_msg(&mut writer, &ClientMsg::NewSession { name: session_name }).await {
                let _ = proxy.send_event(UserEvent::Error(format!("handshake send: {e}")));
                return;
            }

            let mut line = String::new();
            if let Err(e) = reader.read_line(&mut line).await {
                let _ = proxy.send_event(UserEvent::Error(format!("handshake read: {e}")));
                return;
            }

            match serde_json::from_str::<ServerMsg>(line.trim()) {
                Ok(ServerMsg::SessionReady { session, cols, rows }) => {
                    info!("GPU client attached to session {session} ({cols}x{rows})");
                }
                Ok(ServerMsg::Error { msg }) => {
                    let _ = proxy.send_event(UserEvent::Error(msg));
                    return;
                }
                Ok(_) => {}
                Err(e) => {
                    let _ = proxy.send_event(UserEvent::Error(format!("handshake parse: {e}")));
                    return;
                }
            }

            // Tell the event loop that we're connected — hand over writer.
            let _ = proxy.send_event(UserEvent::Connected { writer });

            // Dedicated server message reader — forward to event loop.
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
                                if proxy.send_event(UserEvent::ServerMsg(msg)).is_err() {
                                    break;
                                }
                            }
                            Err(e) => error!("Bad server msg: {e}"),
                        }
                    }
                    Err(e) => {
                        error!("Server read error: {e}");
                        break;
                    }
                }
            }
            let _ = proxy.send_event(UserEvent::Error("server connection closed".into()));
        });
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: UserEvent) {
        match event {
            UserEvent::Connected { mut writer } => {
                let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<ClientMsg>();
                let (done_tx, done_rx) = std::sync::mpsc::channel();
                self.rt.spawn(async move {
                    while let Some(msg) = rx.recv().await {
                        if let Err(e) = send_msg(&mut writer, &msg).await {
                            error!("Send failed: {e}");
                            break;
                        }
                    }
                    let _ = done_tx.send(());
                });
                self.out = Some(tx);
                self.writer_done = Some(done_rx);
                // Send initial resize based on the GPU window's grid size.
                if let Some(ref renderer) = self.renderer {
                    let (cols, rows) = renderer.size();
                    self.send(ClientMsg::Resize { cols, rows });
                }
            }
            UserEvent::ServerMsg(msg) => match self.state.on_server_msg(msg) {
                Ok(fx) => {
                    if let Some(renderer) = &self.renderer
                        && let Some(title) = self.state.frame.as_ref().and_then(|f| f.status.title.as_ref())
                    {
                        renderer.window().set_title(title);
                    }
                    self.apply(fx, event_loop);
                },
                Err(ServerMsg::Detached) => self.quit(event_loop),
                Err(ServerMsg::ConfigReloaded) => {
                    self.state.keys = KeyConfig::from_config(&vtx_core::config::Config::default());
                    info!("Config reloaded — prefix: ctrl-{}", self.state.keys.prefix_key);
                }
                Err(ServerMsg::ThemeList { .. }) => {
                    // The theme menu is drawn by the terminal client only.
                    self.state.set_message("theme menu is terminal-only here; use `prefix : set-theme <name>`".into(), false);
                    self.request_redraw();
                }
                Err(ServerMsg::Error { msg }) => error!("Server error: {msg}"),
                Err(_) => {}
            },
            UserEvent::Error(msg) => {
                if !self.done {
                    error!("Fatal: {msg}");
                }
                self.quit(event_loop);
            }
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        // Status-bar messages expire on a timer.
        match self.state.message_deadline() {
            Some(d) if d <= Instant::now() => {
                let fx = self.state.expire_message();
                self.apply(fx, event_loop);
                event_loop.set_control_flow(ControlFlow::Wait);
            }
            Some(d) => event_loop.set_control_flow(ControlFlow::WaitUntil(d)),
            None => event_loop.set_control_flow(ControlFlow::Wait),
        }
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        _window_id: WindowId,
        event: WindowEvent,
    ) {
        match event {
            WindowEvent::CloseRequested => {
                self.send(ClientMsg::Detach);
                self.quit(event_loop);
            }

            WindowEvent::Resized(size) => {
                if let Some(ref mut renderer) = self.renderer {
                    renderer.handle_resize(size);
                    let (cols, rows) = renderer.size();
                    self.send(ClientMsg::Resize { cols, rows });
                    self.request_redraw();
                }
            }

            WindowEvent::RedrawRequested => {
                self.render();
            }

            WindowEvent::ModifiersChanged(mods) => {
                self.modifiers = mods.state();
            }

            WindowEvent::KeyboardInput { event, .. } => {
                if event.state != ElementState::Pressed {
                    return;
                }
                if gpu_input::is_paste_shortcut(&event.logical_key, self.modifiers) {
                    self.paste_clipboard(event_loop);
                    return;
                }
                match gpu_input::translate_key(&event.logical_key, self.modifiers) {
                    Some(KeyInput::Key(key)) => {
                        let fx = self.state.on_key(key);
                        self.apply(fx, event_loop);
                    }
                    Some(KeyInput::Text(text)) => {
                        for c in text.chars() {
                            let fx = self.state.on_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
                            self.apply(fx, event_loop);
                        }
                    }
                    None => {}
                }
            }

            WindowEvent::CursorMoved { position, .. } => {
                let Some((cw, ch)) = self.renderer.as_ref().map(|r| r.cell_size()) else { return };
                if let Some(me) = self.mouse.moved(position.x, position.y, cw, ch, self.modifiers) {
                    self.handle_mouse(me, event_loop);
                }
            }

            WindowEvent::MouseInput { state, button, .. } if self.state.mouse => {
                if let Some(me) = self.mouse.button(state, button, self.modifiers) {
                    self.handle_mouse(me, event_loop);
                }
            }

            WindowEvent::MouseWheel { delta, .. } if self.state.mouse => {
                let Some((_, ch)) = self.renderer.as_ref().map(|r| r.cell_size()) else { return };
                for me in self.mouse.wheel(delta, ch, self.modifiers) {
                    self.handle_mouse(me, event_loop);
                }
            }

            _ => {}
        }
    }
}

// ── Public entry point ──────────────────────────────────────────────────

/// Run the GPU-accelerated attach loop.  This blocks the calling thread
/// because winit's event loop takes ownership of the main thread.
pub fn run_gpu_attach(socket_path: String, session_name: Option<String>, keys: KeyConfig) -> vtx_core::Result<()> {
    let event_loop = EventLoop::<UserEvent>::with_user_event()
        .build()
        .map_err(|e| vtx_core::VtxError::Other(format!("Failed to create event loop: {e}")))?;

    event_loop.set_control_flow(ControlFlow::Wait);

    let proxy = event_loop.create_proxy();

    // Use the caller's runtime if there is one (the CLI runs under
    // `#[tokio::main]`), otherwise start our own.
    let own_rt = match tokio::runtime::Handle::try_current() {
        Ok(_) => None,
        Err(_) => Some(
            tokio::runtime::Runtime::new()
                .map_err(|e| vtx_core::VtxError::Other(format!("Failed to create runtime: {e}")))?,
        ),
    };
    let rt = own_rt.as_ref().map(|r| r.handle().clone()).unwrap_or_else(tokio::runtime::Handle::current);

    let mut app = GpuApp {
        socket_path,
        session_name,
        rt,
        renderer: None,
        out: None,
        writer_done: None,
        proxy,
        state: ClientState::new(keys),
        modifiers: ModifiersState::empty(),
        mouse: MouseTracker::default(),
        clipboard: None,
        done: false,
    };

    let result = event_loop
        .run_app(&mut app)
        .map_err(|e| vtx_core::VtxError::Other(format!("Event loop error: {e}")));

    // Let the writer flush what's queued (the Detach) before returning.
    app.out = None;
    if let Some(done) = app.writer_done.take() {
        let _ = done.recv_timeout(std::time::Duration::from_millis(500));
    }
    drop(app);
    if let Some(rt) = own_rt {
        rt.shutdown_background();
    }
    result
}
