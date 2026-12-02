use serde::{Deserialize, Serialize};

use crate::lua_config::{self, KeyBinding};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    /// Prefix key chord, e.g. "ctrl-a" or "ctrl-b"
    pub prefix: String,
    /// Default shell to spawn
    pub default_shell: String,
    /// Socket path for IPC
    pub socket_path: String,
    /// Scrollback buffer size in lines
    pub scrollback: usize,
    /// Status bar background color (r, g, b)
    pub status_bg: (u8, u8, u8),
    /// Status bar foreground color (r, g, b)
    pub status_fg: (u8, u8, u8),
    /// User-defined keybindings from Lua config
    pub bindings: Vec<KeyBinding>,
    #[serde(default = "crate::bindings::defaults")]
    pub tables: crate::bindings::Tables,
    /// Structured status bar configuration
    pub status_bar: lua_config::StatusBarConfig,
    /// Animation settings
    #[serde(default)]
    pub animations: lua_config::AnimationConfig,
    #[serde(default)]
    pub base_index: usize,
    #[serde(default)]
    pub pane_base_index: usize,
    /// Global option values (`set -g` in tmux.conf, `vtx.set_option`).
    #[serde(default)]
    pub options: crate::options::Options,
}

impl Default for Config {
    fn default() -> Self {
        let socket_path = dirs_socket_path();
        let lua_cfg = lua_config::load();

        Config {
            prefix: lua_cfg.prefix,
            default_shell: lua_cfg.shell,
            socket_path,
            scrollback: lua_cfg.scrollback,
            status_bg: lua_cfg.status_bg.as_tuple(),
            status_fg: lua_cfg.status_fg.as_tuple(),
            bindings: lua_cfg.bindings,
            tables: lua_cfg.tables,
            status_bar: lua_cfg.status_bar,
            animations: lua_cfg.animations,
            base_index: lua_cfg.base_index,
            pane_base_index: lua_cfg.pane_base_index,
            options: lua_cfg.options,
        }
    }
}

impl Config {
    /// Read a typed option, falling back to the equivalent legacy Lua setting.
    pub fn option(&self, local: Option<&crate::options::Options>, name: &str) -> Option<crate::options::OptionValue> {
        use crate::options::OptionValue::{Number, String};
        if let Some(value) = local.and_then(|o| o.get(name)).or_else(|| self.options.get(name)) {
            return Some(value.clone());
        }
        match name {
            "prefix" => Some(String(crate::bindings::normalize(&self.prefix))),
            "default-shell" => Some(String(self.default_shell.clone())),
            "history-limit" => Some(Number(self.scrollback as i64)),
            "base-index" => Some(Number(self.base_index as i64)),
            "pane-base-index" => Some(Number(self.pane_base_index as i64)),
            "window-status-format" => self.status_bar.window_format.clone().map(String).or_else(|| crate::options::lookup(&[], name)),
            "window-status-current-format" => self.status_bar.window_current_format.clone().map(String).or_else(|| crate::options::lookup(&[], name)),
            _ => crate::options::lookup(&[], name),
        }
    }

    pub fn string(&self, local: Option<&crate::options::Options>, name: &str) -> String {
        self.option(local, name).map_or_else(String::new, |v| v.to_string())
    }

    pub fn number(&self, local: Option<&crate::options::Options>, name: &str) -> usize {
        match self.option(local, name) { Some(crate::options::OptionValue::Number(n)) => n as usize, _ => 0 }
    }

    /// Reload config values from a Lua config, preserving the socket path.
    pub fn reload_from_lua(&mut self, lua_cfg: lua_config::LuaConfig) {
        self.prefix = lua_cfg.prefix;
        self.default_shell = lua_cfg.shell;
        self.scrollback = lua_cfg.scrollback;
        self.status_bg = lua_cfg.status_bg.as_tuple();
        self.status_fg = lua_cfg.status_fg.as_tuple();
        self.bindings = lua_cfg.bindings;
        self.tables = lua_cfg.tables;
        self.status_bar = lua_cfg.status_bar;
        self.animations = lua_cfg.animations;
        self.base_index = lua_cfg.base_index;
        self.pane_base_index = lua_cfg.pane_base_index;
        self.options = lua_cfg.options;
    }
}

fn dirs_socket_path() -> String {
    let runtime_dir = std::env::var("XDG_RUNTIME_DIR")
        .unwrap_or_else(|_| format!("/tmp/vtx-{}", unsafe { libc::getuid() }));
    format!("{runtime_dir}/vtx.sock")
}
