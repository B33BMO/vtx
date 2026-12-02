use mlua::prelude::*;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

/// A parsed color value from a hex string like "#282828".
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Color(pub u8, pub u8, pub u8);

impl Color {
    /// Parse a hex color string like "#282828" or "282828".
    pub fn from_hex(s: &str) -> Option<Color> {
        let s = s.strip_prefix('#').unwrap_or(s);
        // Require exactly 6 ASCII bytes: `is_ascii` guarantees the byte slices
        // below fall on char boundaries (a multibyte char would panic).
        if s.len() != 6 || !s.is_ascii() {
            return None;
        }
        let r = u8::from_str_radix(&s[0..2], 16).ok()?;
        let g = u8::from_str_radix(&s[2..4], 16).ok()?;
        let b = u8::from_str_radix(&s[4..6], 16).ok()?;
        Some(Color(r, g, b))
    }

    /// Return the color as a (u8, u8, u8) tuple.
    pub fn as_tuple(self) -> (u8, u8, u8) {
        (self.0, self.1, self.2)
    }
}

/// A single keybinding parsed from Lua config.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct KeyBinding {
    pub modifier: String,
    pub key: String,
    pub action: String,
}

/// A status bar segment definition from Lua config.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct SegmentDef {
    pub text: String,
    pub fg: Color,
    pub bg: Color,
    pub bold: bool,
}

/// User-configurable status bar layout.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct StatusBarConfig {
    pub left: Vec<SegmentDef>,
    pub right: Vec<SegmentDef>,
    pub bg: Color,
    /// tmux `window-status-format` / `window-status-current-format`: when
    /// set, each window tab in `#{windows}` is this format expanded for that
    /// window.
    #[serde(default)]
    pub window_format: Option<String>,
    #[serde(default)]
    pub window_current_format: Option<String>,
}

impl Default for StatusBarConfig {
    fn default() -> Self {
        Self {
            left: vec![
                SegmentDef {
                    text: " ▶ #{session} ".into(),
                    fg: Color(0x1a, 0x1b, 0x26),
                    bg: Color(0x7a, 0xa2, 0xf7),
                    bold: true,
                },
                SegmentDef {
                    text: " #{windows} ".into(),
                    fg: Color(0xc0, 0xca, 0xf5),
                    bg: Color(0x41, 0x48, 0x68),
                    bold: false,
                },
                SegmentDef {
                    text: " #{git} ".into(),
                    fg: Color(0x1a, 0x1b, 0x26),
                    bg: Color(0x9e, 0xce, 0x6a),
                    bold: false,
                },
            ],
            right: vec![
                SegmentDef {
                    text: " #{cpu} ".into(),
                    fg: Color(0xc0, 0xca, 0xf5),
                    bg: Color(0x41, 0x48, 0x68),
                    bold: false,
                },
                SegmentDef {
                    text: " #{mem} ".into(),
                    fg: Color(0xc0, 0xca, 0xf5),
                    bg: Color(0x3b, 0x42, 0x61),
                    bold: false,
                },
                SegmentDef {
                    text: " #{time} ".into(),
                    fg: Color(0x1a, 0x1b, 0x26),
                    bg: Color(0x7a, 0xa2, 0xf7),
                    bold: true,
                },
            ],
            bg: Color(0x1a, 0x1b, 0x26),
            window_format: None,
            window_current_format: None,
        }
    }
}

/// Animation settings.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct AnimationConfig {
    pub enabled: bool,
    pub duration_ms: u64,
    pub easing: crate::animation::Easing,
}

impl Default for AnimationConfig {
    fn default() -> Self {
        AnimationConfig {
            enabled: true,
            duration_ms: 150,
            easing: crate::animation::Easing::EaseOut,
        }
    }
}

/// Configuration values parsed from a Lua config file.
#[derive(Debug, Clone)]
pub struct LuaConfig {
    pub prefix: String,
    pub shell: String,
    pub scrollback: usize,
    pub status_bg: Color,
    pub status_fg: Color,
    pub bindings: Vec<KeyBinding>,
    pub tables: crate::bindings::Tables,
    pub status_bar: StatusBarConfig,
    pub animations: AnimationConfig,
    /// Number of the first window / first pane (tmux base-index,
    /// pane-base-index).
    pub base_index: usize,
    pub pane_base_index: usize,
    /// Global option values (`vtx.set_option`, tmux.conf `set -g`).
    pub options: crate::options::Options,
}

impl Default for LuaConfig {
    fn default() -> Self {
        Self {
            prefix: "ctrl-a".into(),
            shell: std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".into()),
            scrollback: 50_000,
            status_bg: Color(0x1a, 0x1b, 0x26),  // Tokyo Night bg
            status_fg: Color(0x7a, 0xa2, 0xf7),  // Tokyo Night blue
            bindings: default_bindings(),
            tables: {
                let mut tables = crate::bindings::defaults();
                for binding in default_bindings() { crate::bindings::insert_lua(&mut tables, &binding); }
                tables
            },
            status_bar: StatusBarConfig::default(),
            animations: AnimationConfig::default(),
            base_index: 0,
            pane_base_index: 0,
            options: Default::default(),
        }
    }
}

/// Sensible default keybindings shipped out of the box.
fn default_bindings() -> Vec<KeyBinding> {
    vec![
        // Intuitive splits
        KeyBinding { modifier: "prefix".into(), key: "|".into(), action: "split-horizontal".into() },
        KeyBinding { modifier: "prefix".into(), key: "-".into(), action: "split-vertical".into() },
        // Vim-style pane navigation (no prefix needed)
        KeyBinding { modifier: "alt".into(), key: "h".into(), action: "focus-left".into() },
        KeyBinding { modifier: "alt".into(), key: "j".into(), action: "focus-down".into() },
        KeyBinding { modifier: "alt".into(), key: "k".into(), action: "focus-up".into() },
        KeyBinding { modifier: "alt".into(), key: "l".into(), action: "focus-right".into() },
        // Resize with Alt+Shift
        KeyBinding { modifier: "alt".into(), key: "H".into(), action: "resize-left".into() },
        KeyBinding { modifier: "alt".into(), key: "J".into(), action: "resize-down".into() },
        KeyBinding { modifier: "alt".into(), key: "K".into(), action: "resize-up".into() },
        KeyBinding { modifier: "alt".into(), key: "L".into(), action: "resize-right".into() },
        // Quick layout access
        KeyBinding { modifier: "prefix".into(), key: "m".into(), action: "layout-main-v".into() },
        KeyBinding { modifier: "prefix".into(), key: "t".into(), action: "layout-tiled".into() },
        KeyBinding { modifier: "prefix".into(), key: "e".into(), action: "layout-even-h".into() },
    ]
}

/// Determine the path to the Lua config file.
fn config_path() -> PathBuf {
    let config_dir = std::env::var("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            let home = std::env::var("HOME").unwrap_or_else(|_| "/root".into());
            PathBuf::from(home).join(".config")
        });
    config_dir.join("vtx").join("config.lua")
}

fn home() -> PathBuf {
    PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| "/root".into()))
}

/// Expand a leading `~/` to the home directory.
fn expand_tilde(path: &str) -> PathBuf {
    match path.strip_prefix("~/") {
        Some(rest) => home().join(rest),
        None => PathBuf::from(path),
    }
}

/// The user's tmux config, if they have one (tmux's own search order).
fn tmux_conf_path() -> Option<PathBuf> {
    let xdg = std::env::var("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|_| home().join(".config"));
    [home().join(".tmux.conf"), xdg.join("tmux").join("tmux.conf")]
        .into_iter()
        .find(|p| p.exists())
}

/// Import a tmux.conf on top of `cfg`, logging lines that couldn't be used.
fn import_tmux_conf(path: &std::path::Path, cfg: &mut LuaConfig) -> Result<(), String> {
    let source = std::fs::read_to_string(path)
        .map_err(|e| format!("Failed to read {}: {e}", path.display()))?;
    let tc = crate::tmux_compat::parse_tmux_conf_str(&source);
    for w in tc.apply_to(cfg) {
        tracing::warn!("{}: {w}", path.display());
    }
    Ok(())
}

/// Load the Lua configuration, returning defaults if the file doesn't exist
/// or if any error occurs during parsing. With no `config.lua` but an
/// existing tmux.conf, the tmux.conf is imported so tmux users start with
/// their own prefix and bindings.
pub fn load() -> LuaConfig {
    let path = config_path();
    if !path.exists() {
        let mut cfg = LuaConfig::default();
        if let Some(tmux) = tmux_conf_path() {
            let _ = import_tmux_conf(&tmux, &mut cfg);
        }
        return cfg;
    }

    let source = match std::fs::read_to_string(&path) {
        Ok(s) => s,
        Err(_) => return LuaConfig::default(),
    };

    match eval_lua(&source) {
        Ok(cfg) => cfg,
        Err(e) => {
            eprintln!("vtx: error loading {}: {e}", path.display());
            LuaConfig::default()
        }
    }
}

/// Load config from an explicit file path. Anything not ending in `.lua` is
/// read as a tmux.conf (so `source-file ~/.tmux.conf` works).
pub fn load_from_path(path: &std::path::Path) -> Result<LuaConfig, String> {
    let path = &expand_tilde(&path.to_string_lossy());
    if !path.exists() {
        return Err(format!("Config file not found: {}", path.display()));
    }
    if path.extension().is_none_or(|e| e != "lua") {
        let mut cfg = LuaConfig::default();
        import_tmux_conf(path, &mut cfg)?;
        return Ok(cfg);
    }
    let source = std::fs::read_to_string(path)
        .map_err(|e| format!("Failed to read {}: {e}", path.display()))?;
    eval_lua(&source).map_err(|e| format!("Error in {}: {e}", path.display()))
}

/// Load from an explicit Lua source string (useful for testing).
pub fn load_from_str(source: &str) -> Result<LuaConfig, String> {
    eval_lua(source).map_err(|e| e.to_string())
}

/// Evaluate a Lua source string and extract the config values.
fn eval_lua(source: &str) -> LuaResult<LuaConfig> {
    let lua = Lua::new();
    let cfg = Arc::new(Mutex::new(LuaConfig::default()));

    // Build the `vtx` table that the Lua script will interact with.
    let vtx = lua.create_table()?;

    // vtx.bind(modifier, key, action)
    let bindings_ref = Arc::clone(&cfg);
    let bind_fn = lua.create_function(move |_lua, (modifier, key, action): (String, String, String)| {
        let mut c = bindings_ref.lock().unwrap();
        let binding = KeyBinding { modifier, key, action };
        crate::bindings::insert_lua(&mut c.tables, &binding);
        c.bindings.push(binding);
        Ok(())
    })?;
    vtx.set("bind", bind_fn)?;

    // vtx.tmux_conf(path): import a tmux.conf's prefix, shell, history
    // limit, and bindings, e.g. `vtx.tmux_conf("~/.tmux.conf")`.
    let tmux_ref = Arc::clone(&cfg);
    let tmux_fn = lua.create_function(move |_lua, path: String| {
        let mut c = tmux_ref.lock().unwrap();
        import_tmux_conf(&expand_tilde(&path), &mut c).map_err(mlua::Error::external)
    })?;
    vtx.set("tmux_conf", tmux_fn)?;

    // vtx.set_option(name, value): a global tmux-style option, e.g.
    // `vtx.set_option("monitor-activity", "on")`. Booleans and numbers are
    // accepted as well as strings.
    let opt_ref = Arc::clone(&cfg);
    let opt_fn = lua.create_function(move |_lua, (name, value): (String, LuaValue)| {
        let value = match value {
            LuaValue::Boolean(b) => Some(if b { "on".to_string() } else { "off".to_string() }),
            LuaValue::Integer(n) => Some(n.to_string()),
            LuaValue::Number(n) => Some((n as i64).to_string()),
            LuaValue::String(s) => Some(s.to_string_lossy().to_string()),
            _ => None,
        };
        let mut c = opt_ref.lock().unwrap();
        c.options.set_str(&name, value.as_deref()).map_err(mlua::Error::external)
    })?;
    vtx.set("set_option", opt_fn)?;

    // Use a metatable so that `vtx.prefix = "ctrl-a"` etc. are captured.
    let cfg_for_newindex = Arc::clone(&cfg);
    let meta = lua.create_table()?;
    let newindex = lua.create_function(
        move |_lua, (_table, key, value): (LuaTable, String, LuaValue)| {
            let mut c = cfg_for_newindex.lock().unwrap();
            match key.as_str() {
                "prefix" => {
                    if let LuaValue::String(s) = value {
                        c.prefix = s.to_string_lossy().to_string();
                        c.options.unset("prefix");
                    }
                }
                "shell" => {
                    if let LuaValue::String(s) = value {
                        c.shell = s.to_string_lossy().to_string();
                        c.options.unset("default-shell");
                    }
                }
                "scrollback" => {
                    if let LuaValue::Integer(n) = value {
                        if (0..=1_000_000).contains(&n) {
                            c.scrollback = n as usize;
                            c.options.unset("history-limit");
                        }
                    }
                }
                "status_bg" => {
                    if let LuaValue::String(s) = value {
                        let s = s.to_string_lossy();
                        if let Some(color) = Color::from_hex(&s) {
                            c.status_bg = color;
                        }
                    }
                }
                "status_fg" => {
                    if let LuaValue::String(s) = value {
                        let s = s.to_string_lossy();
                        if let Some(color) = Color::from_hex(&s) {
                            c.status_fg = color;
                        }
                    }
                }
                "status_left" => {
                    if let LuaValue::Table(tbl) = value {
                        if let Ok(segments) = parse_segment_defs(&tbl) {
                            c.status_bar.left = segments;
                        }
                    }
                }
                "status_right" => {
                    if let LuaValue::Table(tbl) = value {
                        if let Ok(segments) = parse_segment_defs(&tbl) {
                            c.status_bar.right = segments;
                        }
                    }
                }
                "window_status_format" | "window_status_current_format" => {
                    if let LuaValue::String(s) = value {
                        let s = Some(s.to_string_lossy().to_string());
                        if key == "window_status_format" {
                            c.status_bar.window_format = s;
                        } else {
                            c.status_bar.window_current_format = s;
                        }
                    }
                }
                "base_index" | "pane_base_index" => {
                    if let LuaValue::Integer(n) = value
                        && (0..=1000).contains(&n)
                    {
                        if key == "base_index" {
                            c.base_index = n as usize;
                        } else {
                            c.pane_base_index = n as usize;
                        }
                    }
                }
                "animations" => {
                    if let LuaValue::Table(tbl) = value {
                        if let Ok(enabled) = tbl.get::<bool>("enabled") {
                            c.animations.enabled = enabled;
                        }
                        if let Ok(ms) = tbl.get::<i64>("duration_ms") {
                            if ms >= 0 {
                                c.animations.duration_ms = ms as u64;
                            }
                        }
                        if let Ok(name) = tbl.get::<String>("easing") {
                            c.animations.easing = crate::animation::Easing::from_name(&name);
                        }
                    }
                }
                _ => {
                    // Unknown keys are silently ignored.
                }
            }
            Ok(())
        },
    )?;
    meta.set("__newindex", newindex)?;

    // __index so that `vtx.bind` still works even though we override __newindex.
    // Store the raw table as a backing store for reads.
    let raw_vtx = vtx.clone();
    let index_fn = lua.create_function(move |_lua, (_table, key): (LuaTable, String)| {
        let val: LuaValue = raw_vtx.raw_get(key)?;
        Ok(val)
    })?;
    meta.set("__index", index_fn)?;

    vtx.set_metatable(Some(meta));

    lua.globals().set("vtx", vtx)?;

    lua.load(source).exec()?;

    let result = cfg.lock().unwrap().clone();
    Ok(result)
}

fn parse_segment_defs(tbl: &LuaTable) -> LuaResult<Vec<SegmentDef>> {
    let mut defs = Vec::new();
    let len = tbl.raw_len();
    for i in 1..=len {
        let entry: LuaTable = tbl.raw_get(i)?;
        let text: String = entry.get::<String>("text").unwrap_or_default();
        if text.is_empty() {
            continue;
        }
        let fg = entry
            .get::<String>("fg")
            .ok()
            .and_then(|s| Color::from_hex(&s))
            .unwrap_or(Color(0xc0, 0xca, 0xf5));
        let bg = entry
            .get::<String>("bg")
            .ok()
            .and_then(|s| Color::from_hex(&s))
            .unwrap_or(Color(0x1a, 0x1b, 0x26));
        let bold: bool = entry.get::<bool>("bold").unwrap_or(false);
        defs.push(SegmentDef { text, fg, bg, bold });
    }
    Ok(defs)
}

/// A built-in theme definition with full status bar colors.
#[derive(Debug, Clone)]
pub struct Theme {
    pub name: &'static str,
    pub status_bg: Color,
    pub status_fg: Color,
    pub bar: StatusBarConfig,
}

/// All built-in themes.
pub fn builtin_themes() -> Vec<Theme> {
    vec![
        Theme {
            name: "Tokyo Night",
            status_bg: Color(0x1a, 0x1b, 0x26),
            status_fg: Color(0x7a, 0xa2, 0xf7),
            bar: StatusBarConfig::default(),
        },
        Theme {
            name: "Catppuccin",
            status_bg: Color(0x1e, 0x1e, 0x2e),
            status_fg: Color(0x89, 0xb4, 0xfa),
            bar: StatusBarConfig {
                left: vec![
                    SegmentDef { text: " ▶ #{session} ".into(), fg: Color(0x1e, 0x1e, 0x2e), bg: Color(0x89, 0xb4, 0xfa), bold: true },
                    SegmentDef { text: " #{windows} ".into(), fg: Color(0xcd, 0xd6, 0xf4), bg: Color(0x45, 0x47, 0x5a), bold: false },
                    SegmentDef { text: " #{git} ".into(), fg: Color(0x1e, 0x1e, 0x2e), bg: Color(0xa6, 0xe3, 0xa1), bold: false },
                ],
                right: vec![
                    SegmentDef { text: " #{cpu} ".into(), fg: Color(0xcd, 0xd6, 0xf4), bg: Color(0x45, 0x47, 0x5a), bold: false },
                    SegmentDef { text: " #{mem} ".into(), fg: Color(0xcd, 0xd6, 0xf4), bg: Color(0x31, 0x32, 0x44), bold: false },
                    SegmentDef { text: " #{time} ".into(), fg: Color(0x1e, 0x1e, 0x2e), bg: Color(0x89, 0xb4, 0xfa), bold: true },
                ],
                bg: Color(0x1e, 0x1e, 0x2e),
                window_format: None,
                window_current_format: None,
            },
        },
        Theme {
            name: "Gruvbox",
            status_bg: Color(0x28, 0x28, 0x28),
            status_fg: Color(0xfe, 0x80, 0x19),
            bar: StatusBarConfig {
                left: vec![
                    SegmentDef { text: " ▶ #{session} ".into(), fg: Color(0x28, 0x28, 0x28), bg: Color(0xfe, 0x80, 0x19), bold: true },
                    SegmentDef { text: " #{windows} ".into(), fg: Color(0xeb, 0xdb, 0xb2), bg: Color(0x3c, 0x38, 0x36), bold: false },
                    SegmentDef { text: " #{git} ".into(), fg: Color(0x28, 0x28, 0x28), bg: Color(0xb8, 0xbb, 0x26), bold: false },
                ],
                right: vec![
                    SegmentDef { text: " #{cpu} ".into(), fg: Color(0xeb, 0xdb, 0xb2), bg: Color(0x3c, 0x38, 0x36), bold: false },
                    SegmentDef { text: " #{mem} ".into(), fg: Color(0xeb, 0xdb, 0xb2), bg: Color(0x50, 0x49, 0x45), bold: false },
                    SegmentDef { text: " #{time} ".into(), fg: Color(0x28, 0x28, 0x28), bg: Color(0xfe, 0x80, 0x19), bold: true },
                ],
                bg: Color(0x28, 0x28, 0x28),
                window_format: None,
                window_current_format: None,
            },
        },
        Theme {
            name: "Dracula",
            status_bg: Color(0x28, 0x2a, 0x36),
            status_fg: Color(0xbd, 0x93, 0xf9),
            bar: StatusBarConfig {
                left: vec![
                    SegmentDef { text: " ▶ #{session} ".into(), fg: Color(0x28, 0x2a, 0x36), bg: Color(0xbd, 0x93, 0xf9), bold: true },
                    SegmentDef { text: " #{windows} ".into(), fg: Color(0xf8, 0xf8, 0xf2), bg: Color(0x44, 0x47, 0x5a), bold: false },
                    SegmentDef { text: " #{git} ".into(), fg: Color(0x28, 0x2a, 0x36), bg: Color(0x50, 0xfa, 0x7b), bold: false },
                ],
                right: vec![
                    SegmentDef { text: " #{cpu} ".into(), fg: Color(0xf8, 0xf8, 0xf2), bg: Color(0x44, 0x47, 0x5a), bold: false },
                    SegmentDef { text: " #{mem} ".into(), fg: Color(0xf8, 0xf8, 0xf2), bg: Color(0x38, 0x3a, 0x4c), bold: false },
                    SegmentDef { text: " #{time} ".into(), fg: Color(0x28, 0x2a, 0x36), bg: Color(0xbd, 0x93, 0xf9), bold: true },
                ],
                bg: Color(0x28, 0x2a, 0x36),
                window_format: None,
                window_current_format: None,
            },
        },
        Theme {
            name: "Nord",
            status_bg: Color(0x2e, 0x34, 0x40),
            status_fg: Color(0x88, 0xc0, 0xd0),
            bar: StatusBarConfig {
                left: vec![
                    SegmentDef { text: " ▶ #{session} ".into(), fg: Color(0x2e, 0x34, 0x40), bg: Color(0x88, 0xc0, 0xd0), bold: true },
                    SegmentDef { text: " #{windows} ".into(), fg: Color(0xec, 0xef, 0xf4), bg: Color(0x43, 0x4c, 0x5e), bold: false },
                    SegmentDef { text: " #{git} ".into(), fg: Color(0x2e, 0x34, 0x40), bg: Color(0xa3, 0xbe, 0x8c), bold: false },
                ],
                right: vec![
                    SegmentDef { text: " #{cpu} ".into(), fg: Color(0xec, 0xef, 0xf4), bg: Color(0x43, 0x4c, 0x5e), bold: false },
                    SegmentDef { text: " #{mem} ".into(), fg: Color(0xec, 0xef, 0xf4), bg: Color(0x3b, 0x42, 0x52), bold: false },
                    SegmentDef { text: " #{time} ".into(), fg: Color(0x2e, 0x34, 0x40), bg: Color(0x88, 0xc0, 0xd0), bold: true },
                ],
                bg: Color(0x2e, 0x34, 0x40),
                window_format: None,
                window_current_format: None,
            },
        },
        Theme {
            name: "Rose Pine",
            status_bg: Color(0x19, 0x17, 0x24),
            status_fg: Color(0xc4, 0xa7, 0xe7),
            bar: StatusBarConfig {
                left: vec![
                    SegmentDef { text: " ▶ #{session} ".into(), fg: Color(0x19, 0x17, 0x24), bg: Color(0xc4, 0xa7, 0xe7), bold: true },
                    SegmentDef { text: " #{windows} ".into(), fg: Color(0xe0, 0xde, 0xf4), bg: Color(0x26, 0x23, 0x3a), bold: false },
                    SegmentDef { text: " #{git} ".into(), fg: Color(0x19, 0x17, 0x24), bg: Color(0x9c, 0xcf, 0xd8), bold: false },
                ],
                right: vec![
                    SegmentDef { text: " #{cpu} ".into(), fg: Color(0xe0, 0xde, 0xf4), bg: Color(0x26, 0x23, 0x3a), bold: false },
                    SegmentDef { text: " #{mem} ".into(), fg: Color(0xe0, 0xde, 0xf4), bg: Color(0x1f, 0x1d, 0x2e), bold: false },
                    SegmentDef { text: " #{time} ".into(), fg: Color(0x19, 0x17, 0x24), bg: Color(0xc4, 0xa7, 0xe7), bold: true },
                ],
                bg: Color(0x19, 0x17, 0x24),
                window_format: None,
                window_current_format: None,
            },
        },
        Theme {
            name: "Minimal",
            status_bg: Color(0x18, 0x18, 0x18),
            status_fg: Color(0xa0, 0xa0, 0xa0),
            bar: StatusBarConfig {
                left: vec![
                    SegmentDef { text: " #{session} ".into(), fg: Color(0xff, 0xff, 0xff), bg: Color(0x33, 0x33, 0x33), bold: true },
                    SegmentDef { text: " #{windows} ".into(), fg: Color(0xcc, 0xcc, 0xcc), bg: Color(0x22, 0x22, 0x22), bold: false },
                ],
                right: vec![
                    SegmentDef { text: " #{time} ".into(), fg: Color(0xff, 0xff, 0xff), bg: Color(0x33, 0x33, 0x33), bold: false },
                ],
                bg: Color(0x18, 0x18, 0x18),
                window_format: None,
                window_current_format: None,
            },
        },
        Theme {
            name: "Solarized Dark",
            status_bg: Color(0x00, 0x2b, 0x36),
            status_fg: Color(0x26, 0x8b, 0xd2),
            bar: StatusBarConfig {
                left: vec![
                    SegmentDef { text: " ▶ #{session} ".into(), fg: Color(0x00, 0x2b, 0x36), bg: Color(0x26, 0x8b, 0xd2), bold: true },
                    SegmentDef { text: " #{windows} ".into(), fg: Color(0x93, 0xa1, 0xa1), bg: Color(0x07, 0x36, 0x42), bold: false },
                    SegmentDef { text: " #{git} ".into(), fg: Color(0x00, 0x2b, 0x36), bg: Color(0x85, 0x99, 0x00), bold: false },
                ],
                right: vec![
                    SegmentDef { text: " #{cpu} ".into(), fg: Color(0x93, 0xa1, 0xa1), bg: Color(0x07, 0x36, 0x42), bold: false },
                    SegmentDef { text: " #{mem} ".into(), fg: Color(0x93, 0xa1, 0xa1), bg: Color(0x00, 0x2b, 0x36), bold: false },
                    SegmentDef { text: " #{time} ".into(), fg: Color(0x00, 0x2b, 0x36), bg: Color(0x26, 0x8b, 0xd2), bold: true },
                ],
                bg: Color(0x00, 0x2b, 0x36),
                window_format: None,
                window_current_format: None,
            },
        },
    ]
}

/// Find a built-in theme by name (case-insensitive).
pub fn find_theme(name: &str) -> Option<Theme> {
    builtin_themes().into_iter().find(|t| t.name.eq_ignore_ascii_case(name))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_color_from_hex() {
        assert_eq!(Color::from_hex("#282828"), Some(Color(0x28, 0x28, 0x28)));
        assert_eq!(Color::from_hex("b4d2ff"), Some(Color(0xb4, 0xd2, 0xff)));
        assert_eq!(Color::from_hex("#ff0000"), Some(Color(255, 0, 0)));
        assert_eq!(Color::from_hex("nope"), None);
        assert_eq!(Color::from_hex("#gg0000"), None);
    }

    /// H6: a 6-byte string containing a multibyte char must not panic on a
    /// non-char-boundary byte slice; it should simply be rejected.
    #[test]
    fn from_hex_rejects_non_ascii_without_panicking() {
        assert_eq!(Color::from_hex("a\u{20ac}bc"), None); // 'a' + '€'(3 bytes) + 'b' + 'c' = 6 bytes
    }

    #[test]
    fn test_defaults() {
        let cfg = LuaConfig::default();
        assert_eq!(cfg.prefix, "ctrl-a");
        assert_eq!(cfg.scrollback, 50_000);
        assert!(!cfg.bindings.is_empty()); // ships with default bindings
    }

    #[test]
    fn test_load_from_str_basic() {
        let lua_src = r###"
            vtx.prefix = "ctrl-a"
            vtx.shell = "/bin/zsh"
            vtx.scrollback = 100000
            vtx.status_bg = "#282828"
            vtx.status_fg = "#b4d2ff"
        "###;
        let cfg = load_from_str(lua_src).unwrap();
        assert_eq!(cfg.prefix, "ctrl-a");
        assert_eq!(cfg.shell, "/bin/zsh");
        assert_eq!(cfg.scrollback, 100_000);
        assert_eq!(cfg.status_bg, Color(0x28, 0x28, 0x28));
        assert_eq!(cfg.status_fg, Color(0xb4, 0xd2, 0xff));
    }

    #[test]
    fn test_load_from_str_bindings() {
        let lua_src = r#"
            vtx.bind("prefix", "|", "split-horizontal")
            vtx.bind("alt", "h", "focus-left")
        "#;
        let cfg = load_from_str(lua_src).unwrap();
        // Default bindings + 2 user bindings
        let defaults = default_bindings().len();
        assert_eq!(cfg.bindings.len(), defaults + 2);
        // User bindings are appended after defaults
        assert_eq!(cfg.bindings[defaults], KeyBinding {
            modifier: "prefix".into(),
            key: "|".into(),
            action: "split-horizontal".into(),
        });
        assert_eq!(cfg.bindings[defaults + 1], KeyBinding {
            modifier: "alt".into(),
            key: "h".into(),
            action: "focus-left".into(),
        });
    }

    #[test]
    fn animations_config_has_defaults() {
        let cfg = LuaConfig::default();
        assert!(cfg.animations.enabled);
        assert_eq!(cfg.animations.duration_ms, 150);
        assert_eq!(cfg.animations.easing, crate::animation::Easing::EaseOut);
    }

    #[test]
    fn test_load_from_str_invalid_returns_error() {
        let result = load_from_str("this is not valid lua {{{");
        assert!(result.is_err());
    }

    #[test]
    fn test_load_from_str_empty() {
        let cfg = load_from_str("").unwrap();
        assert_eq!(cfg.prefix, "ctrl-a");
    }

    #[test]
    fn lua_can_import_a_tmux_conf() {
        let dir = std::env::temp_dir().join(format!("vtx-tmuxconf-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let conf = dir.join("tmux.conf");
        std::fs::write(&conf, "set -g prefix C-b\nbind g new-window -n git lazygit\n").unwrap();

        let cfg = load_from_str(&format!("vtx.tmux_conf({:?})\nvtx.shell = '/bin/fish'", conf.to_str().unwrap())).unwrap();
        assert_eq!(cfg.options.get("prefix").unwrap().to_string(), "C-b");
        assert_eq!(cfg.shell, "/bin/fish");
        assert_eq!(cfg.tables["prefix"]["g"].line, "new-window -n git lazygit");

        // source-file on a non-.lua path reads it as tmux.conf.
        let cfg = load_from_path(&conf).unwrap();
        assert_eq!(cfg.options.get("prefix").unwrap().to_string(), "C-b");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
