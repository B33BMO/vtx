use serde::{Deserialize, Serialize};

use crate::cell::Cell;
use crate::types::{PaneId, SessionId};

/// Saved state of a single pane for session resurrect.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SavedPane {
    pub id: u32,
    pub cwd: Option<String>,
    pub command: Option<String>,
}

fn default_escape_time() -> u64 {
    10
}

fn default_true() -> bool {
    true
}

/// Saved state of a window for session resurrect.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SavedWindow {
    pub name: String,
    /// Older saves lack this; their names were almost always automatic.
    #[serde(default = "default_true")]
    pub auto_name: bool,
    pub panes: Vec<SavedPane>,
    pub layout: String, // serialized layout JSON
    pub focused_pane: u32,
    #[serde(default)]
    pub options: crate::options::Options,
    /// Numbers skipped before this window (gaps left by closing windows
    /// with `renumber-windows off`).
    #[serde(default)]
    pub gap: usize,
}

/// Full saved session state.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SavedSession {
    pub name: String,
    pub windows: Vec<SavedWindow>,
    pub active_window: usize,
    pub saved_at: u64,
    #[serde(default)]
    pub options: crate::options::Options,
}

#[cfg(test)]
mod saved_options_tests {
    use super::*;

    #[test]
    fn options_round_trip_and_old_saves_default_to_inheritance() {
        let json = r#"{"name":"test","windows":[{"name":"first","panes":[],"layout":"","focused_pane":0}],"active_window":0,"saved_at":0}"#;
        let mut saved: SavedSession = serde_json::from_str(json).unwrap();
        assert!(saved.options.get("prefix").is_none());
        assert!(saved.windows[0].options.get("synchronize-panes").is_none());
        saved.options.set_str("prefix", Some("C-b")).unwrap();
        saved.windows[0].options.set_str("synchronize-panes", Some("on")).unwrap();
        let restored: SavedSession = serde_json::from_slice(&serde_json::to_vec(&saved).unwrap()).unwrap();
        assert_eq!(restored.options, saved.options);
        assert_eq!(restored.windows[0].options, saved.windows[0].options);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Direction {
    Up,
    Down,
    Left,
    Right,
}

/// Messages sent from client to server.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ClientMsg {
    NewSession { name: Option<String> },
    Attach { session: SessionId },
    ListSessions,
    Input { data: Vec<u8> },
    Resize { cols: u16, rows: u16 },
    Split { horizontal: bool },
    FocusDirection { dir: Direction },
    FocusPane { pane: PaneId },
    /// Resize the focused pane in a direction by `amount` cells.
    ResizePane { dir: Direction, amount: u16 },
    /// Kill the focused pane.
    KillPane,
    /// Raw input for a specific pane (e.g. mouse reports for the pane under
    /// the pointer, which may not be focused).
    PaneInput { pane: PaneId, data: Vec<u8> },
    /// Open a new pane running an SSH connection.
    SshPane {
        host: String,
        user: Option<String>,
        port: Option<u16>,
    },
    /// Request scrollback content for the focused pane.
    /// offset=0 means current view, positive means lines back.
    ScrollBack { offset: i32 },
    /// Open a widget pane (cpu, mem, disk, net, sysinfo).
    Widget { kind: String },
    /// Toggle zoom on the focused pane (fullscreen / restore).
    ZoomPane,
    /// Open a floating popup pane. If command is None, spawn default shell.
    PopupPane { command: Option<String> },
    /// Close the active popup pane.
    ClosePopup,
    /// Search the focused pane's scrollback buffer for a query string.
    SearchScrollback { query: String },
    /// Create a new window (tab) in the current session.
    NewWindow { name: Option<String> },
    /// Switch to the next window.
    NextWindow,
    /// Switch to the previous window.
    PrevWindow,
    /// Switch to a window by index.
    SelectWindow { index: usize },
    /// Rename the current window.
    RenameWindow { name: String },
    /// Cycle to the next layout preset.
    LayoutCycle,
    /// Apply a specific layout preset.
    SelectLayout { preset: LayoutPreset },
    /// Drag a border/divider to resize panes. Identified by border position.
    DragBorder {
        border_x: u16,
        border_y: u16,
        horizontal: bool,
        delta: i16,
    },
    /// Swap the focused pane with a neighbor in the given direction.
    SwapPane { dir: Direction },
    /// Kill and respawn the focused pane's shell process.
    RespawnPane,
    Detach,
    /// Save the current session to disk for later resurrection.
    SaveSession,
    /// Restore a previously saved session from disk.
    RestoreSession { name: String },
    /// List all saved sessions on disk.
    ListSavedSessions,
    /// Reload config from a file (None = default config path).
    SourceConfig { path: Option<String> },
    /// Kill a named session.
    KillSession { name: String },
    /// Switch to a named built-in theme.
    SwitchTheme { name: String },
    /// List available built-in themes.
    ListThemes,
    /// Shut down the server.
    KillServer,
    /// Run a tmux-style command line (`split-window -h ; select-pane -L`).
    Command { line: String },
    /// Ask for the session/window tree (for the chooser).
    GetTree,
    /// The client's prefix key went active or inactive, for the
    /// `client_prefix` status format. Answered with a Render.
    SetPrefix { active: bool },
    /// Ask for the paste buffers (for the buffer chooser).
    GetBuffers,
    /// A key pressed while in copy mode, in tmux key notation (`k`, `C-u`,
    /// `Escape`, `WheelUpPane`, `MouseDrag1Pane`). Mouse keys carry the
    /// pointer position inside the copy-mode pane (col, row); the cursor
    /// moves there before the key's binding runs.
    CopyKey {
        key: String,
        #[serde(default)]
        mouse: Option<(u16, u16)>,
    },
}

/// Preset layout arrangements that can be cycled through.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LayoutPreset {
    EvenHorizontal,
    EvenVertical,
    MainVertical,
    MainHorizontal,
    Tiled,
}

impl LayoutPreset {
    /// Cycle to the next preset.
    pub fn next(self) -> Self {
        match self {
            LayoutPreset::EvenHorizontal => LayoutPreset::EvenVertical,
            LayoutPreset::EvenVertical => LayoutPreset::MainVertical,
            LayoutPreset::MainVertical => LayoutPreset::MainHorizontal,
            LayoutPreset::MainHorizontal => LayoutPreset::Tiled,
            LayoutPreset::Tiled => LayoutPreset::EvenHorizontal,
        }
    }
}

/// Messages sent from server to client.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ServerMsg {
    Bindings {
        tables: crate::bindings::Tables,
        prefix: String,
        prefix2: String,
        repeat_time: u64,
        mouse: bool,
        /// tmux `escape-time` in ms: how long a lone Escape waits for a
        /// following key before the pair is read as Meta+key.
        #[serde(default = "default_escape_time")]
        escape_time: u64,
    },
    KeyTable { table: String },
    CopySearch { backward: bool },
    SessionReady {
        session: SessionId,
        cols: u16,
        rows: u16,
    },
    Render {
        panes: Vec<PaneRender>,
        focused: PaneId,
        borders: Vec<(u16, u16, u16, bool)>,
        status: StyledStatus,
        total_rows: u16,
        /// This client is in copy mode (keys should go to `CopyKey`).
        #[serde(default)]
        copy_mode: bool,
        /// Text just copied, for the client to put on the system clipboard.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        clipboard: Option<String>,
        /// A bell rang that the client should pass on to its terminal.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        bell: bool,
    },
    Sessions { list: Vec<SessionInfo> },
    /// Result of a scrollback search.
    SearchResult { offset: i32, matches: usize },
    Error { msg: String },
    Detached,
    /// Confirmation that a session was saved.
    SessionSaved,
    /// List of saved session names on disk.
    SavedSessions { list: Vec<String> },
    /// Confirmation that config was reloaded.
    ConfigReloaded,
    /// List of available theme names.
    ThemeList { themes: Vec<String>, active: String },
    /// Confirmation before server exits.
    ServerShutdown,
    /// Confirmation that a session was killed.
    SessionKilled { name: String },
    /// Result of a `Command`: output lines (`list-windows`,
    /// `display-message -p`) and/or an error.
    CommandResult { output: Vec<String>, error: Option<String> },
    /// Paste buffers, newest first.
    Buffers { list: Vec<BufferInfo> },
    /// Every session and its windows, sorted by session id.
    Tree {
        sessions: Vec<TreeSession>,
        attached: Option<SessionId>,
        /// Number of the first window (tmux base-index), for display and targets.
        #[serde(default)]
        base_index: usize,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BufferInfo {
    pub name: String,
    pub size: usize,
    /// First line or so, with control characters made visible.
    pub preview: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TreeSession {
    pub id: SessionId,
    pub name: String,
    pub active_window: usize,
    pub windows: Vec<TreeWindow>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TreeWindow {
    pub name: String,
    pub panes: usize,
    /// Foreground command of the window's focused pane.
    pub command: String,
    /// The window's number (index plus base-index, or a pinned number when
    /// `renumber-windows` is off). Older servers omit it.
    #[serde(default)]
    pub number: Option<usize>,
}

/// A single styled segment of the status bar.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StatusSegment {
    pub text: String,
    pub fg: (u8, u8, u8),
    pub bg: (u8, u8, u8),
    pub bold: bool,
    /// Optional click action (e.g., "new-window", "next-window").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub click: Option<String>,
}

/// Styled status bar with independently colored left/right segments.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StyledStatus {
    #[serde(default)]
    pub top: bool,
    #[serde(default)]
    pub hidden: bool,
    #[serde(default)]
    pub title: Option<String>,
    pub left: Vec<StatusSegment>,
    pub right: Vec<StatusSegment>,
    pub bg: (u8, u8, u8),
}

impl StyledStatus {
    pub fn row(&self, rows: u16) -> Option<u16> {
        (!self.hidden && rows > 0).then(|| if self.top { 0 } else { rows - 1 })
    }

    /// Flatten all segments into a plain string (for backward-compatible rendering).
    pub fn to_plain_text(&self) -> String {
        let left: String = self.left.iter().map(|s| s.text.as_str()).collect();
        let right: String = self.right.iter().map(|s| s.text.as_str()).collect();
        if right.is_empty() {
            left
        } else {
            format!("{left}  {right}")
        }
    }

    /// Create a simple single-segment status (for search mode, scroll indicators, etc.)
    pub fn simple(text: &str, fg: (u8, u8, u8), bg: (u8, u8, u8)) -> Self {
        StyledStatus {
            top: false,
            hidden: false,
            title: None,
            left: vec![StatusSegment {
                text: text.to_string(),
                fg,
                bg,
                bold: false,
                click: None,
            }],
            right: vec![],
            bg,
        }
    }
}

/// Which mouse events the program in a pane asked to receive (DECSET 9,
/// 1000, 1002, 1003). Later modes include everything earlier ones report.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum MouseMode {
    #[default]
    Off,
    /// X10 compatibility: button presses only.
    Press,
    /// Presses, releases, and wheel.
    Normal,
    /// Normal plus motion while a button is held.
    ButtonMotion,
    /// Normal plus all motion.
    AnyMotion,
}

/// Terminal modes set by the program in a pane that change how the client
/// should encode input destined for it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputModes {
    pub mouse: MouseMode,
    /// SGR extended mouse encoding (DECSET 1006).
    pub mouse_sgr: bool,
    /// Application cursor keys (DECCKM): arrows send `ESC O x`, not `ESC [ x`.
    pub app_cursor: bool,
    pub alt_screen: bool,
    pub bracketed_paste: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PaneRender {
    pub id: PaneId,
    pub x: u16,
    pub y: u16,
    pub cols: u16,
    pub rows: u16,
    pub content: Vec<Vec<Cell>>,
    pub cursor_x: u16,
    pub cursor_y: u16,
    pub cursor_visible: bool,
    /// Whether this pane is a floating overlay (popup).
    #[serde(default)]
    pub floating: bool,
    #[serde(default)]
    pub modes: InputModes,
}

/// Dimensions and position of a floating popup pane.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct PopupRect {
    pub x: u16,
    pub y: u16,
    pub cols: u16,
    pub rows: u16,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionInfo {
    pub id: SessionId,
    pub name: String,
    pub pane_count: usize,
    pub created: u64,
}
