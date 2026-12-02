pub mod animation;
pub mod cell;
pub mod command;
pub mod bindings;
pub mod config;
pub mod error;
pub mod ipc;
pub mod lua_config;
pub mod options;
pub mod overlay;
pub mod tmux_compat;
pub mod types;

pub use cell::{Attr, Cell};
pub use config::Config;
pub use error::{VtxError, Result};
pub use types::{PaneId, SessionId, WindowId};
