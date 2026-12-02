<p align="center">
  <h1 align="center">vtx</h1>
  <p align="center">A modern terminal multiplexer built in Rust.<br>Drop-in tmux alternative with GPU rendering, Lua scripting, clickable status bars, and a plugin system.</p>
</p>

<p align="center">
  <a href="#installation">Installation</a> &bull;
  <a href="#quick-start">Quick Start</a> &bull;
  <a href="#configuration">Configuration</a> &bull;
  <a href="#keybindings">Keybindings</a> &bull;
  <a href="#status-bar">Status Bar</a> &bull;
  <a href="#plugins">Plugins</a> &bull;
  <a href="#architecture">Architecture</a>
</p>

---

## Why vtx?

tmux is powerful but showing its age. vtx takes the session/window/pane model you already know and rebuilds it with:

- **Lua-native config** instead of a bespoke DSL. Your config is a real programming language.
- **Composable, clickable status bars** with per-segment colors, live template variables, and mouse interaction. Click tabs to switch windows. Click [+] to create one.
- **GPU-accelerated rendering** via wgpu/winit as an optional backend.
- **A plugin system** (Lua + WASM) with hooks for session, window, and pane lifecycle events.
- **First-class mouse support** everywhere: click to focus, drag to select, drag dividers to resize, right-click context menus.
- **Hot-reloadable everything**. Change your theme, keybindings, or status bar layout and apply it instantly without restarting.

If you're comfortable with tmux, you'll feel at home. If you've been frustrated by tmux's limitations, vtx gives you the escape hatch.

---

## Features

| Category | Features |
|----------|----------|
| **Pane Management** | Horizontal/vertical splits, resize by keyboard or mouse-drag dividers, swap panes, zoom (fullscreen toggle), kill & respawn |
| **Windows & Sessions** | Multiple windows (tabs) per session, named sessions, detach/reattach, clickable tab bar, synchronize-panes, activity/bell/silence alerts |
| **Status Bar** | Fully composable Lua-driven segments with per-segment fg/bg/bold, powerline separators, template variables (git, cpu, mem, time, cwd), tmux formats and `#[...]` styles, clickable regions |
| **Configuration** | Lua config (`~/.config/vtx/config.lua`), hot-reload (prefix+R or `vtx source`), tmux.conf import, 8 built-in themes |
| **Rendering** | Double-buffered diff-only TTY renderer, optional GPU renderer (wgpu + winit), truecolor, unicode |
| **Copy & Search** | Vim- or emacs-style copy mode over the full history: word motions, repeat counts (`5j`), char/line/rectangle selection, mouse drag-select, `/` `?` `n` `N` search with every match highlighted, wrapped lines rejoined, copies to paste buffers and the system clipboard |
| **Plugins** | Lua and WASM plugins, auto-loaded from `~/.config/vtx/plugins/`, hook system for lifecycle events, custom commands |
| **Session Persistence** | Auto-save on detach, manual save/restore (`vtx resurrect`), preserves window layout and pane working directories |
| **SSH Panes** | `vtx ssh user@host` opens SSH directly in a pane |
| **Widgets** | Built-in system monitoring panes: cpu, mem, disk, net, sysinfo |
| **Floating Popups** | Overlay panes with box-drawing borders for quick tasks |
| **Layout Presets** | Even-horizontal, even-vertical, main-vertical, main-horizontal, tiled (prefix+Space to cycle) |
| **Mouse** | Click to focus, drag to select/copy, scroll wheel, drag dividers, right-click context menu, clickable status bar |

---

## Installation

### Requirements

- Rust 1.85+ (edition 2024)
- Linux (uses `/proc` for system stats, PTY management via `nix`)

### From source

```bash
git clone https://github.com/bmo/vtx.git
cd vtx
cargo build --release
cp target/release/vtx ~/.local/bin/
```

With GPU renderer support:

```bash
cargo build --release --features gpu
```

### Install script

```bash
chmod +x install.sh
./install.sh
```

The install script:
- Checks for Rust 1.85+
- Builds the release binary (set `ENABLE_GPU=1` for GPU support)
- Installs to `~/.local/bin/` (override with `INSTALL_DIR`)
- Creates `~/.config/vtx/plugins/`
- Writes an example config if none exists
- Warns if the install directory isn't in your `PATH`

```bash
# Examples
ENABLE_GPU=1 ./install.sh              # Build with GPU renderer
INSTALL_DIR=$HOME/bin ./install.sh      # Custom install path
```

---

## Quick Start

```bash
# Start a new session (auto-starts server in background)
vtx

# Start a named session
vtx new --name work

# List active sessions
vtx list

# Attach to a session by name
vtx attach work

# Detach from inside a session
# Press Ctrl-a d

# Kill a session
vtx kill session work

# Kill the server (all sessions)
vtx kill server
```

### GPU Mode

```bash
# Attach with the GPU-accelerated renderer (requires --features gpu build)
vtx --gpu
vtx --gpu new --name dev
```

The GPU window shares its input handling with the terminal client, so the prefix key, every default prefix binding, your `vtx.bind` bindings, the command prompt (`prefix :`, with history and prompt templates), `choose-tree` (`prefix s` / `prefix w`), the paste-buffer picker (`prefix =`), copy mode (including `/` and `?` search), and mouse reporting to programs in panes all work the same in both. Arrow keys follow each pane's cursor-key mode (DECCKM) in both clients.

GPU-specific behaviour:

- **Clipboard**: copy-mode yanks go to the system clipboard. If the clipboard can't be opened, vtx falls back to OSC 52 on the terminal it was started from. To paste, press `Ctrl+Shift+V` or `Shift+Insert`. The paste is bracketed when the program in the pane asked for it (DECSET 2004).
- **Mouse**: the wheel scrolls back through history. Click a pane to focus it. Hold Shift to stop mouse events reaching a program that asked for them.
- **Terminal-only for now**: the right-click pane menu, the theme menu (`prefix S`; use `set-theme <name>` from the prompt instead), drag-to-select, clickable status-bar segments, and dragging pane borders.
- The built-in bitmap font covers printable ASCII only. Box-drawing characters and arrows are drawn as their closest ASCII shape, and other characters show as blanks.
- On X11, winit needs `libxkbcommon-x11` (Debian/Ubuntu package `libxkbcommon-x11-0`).

---

## CLI Reference

```
vtx [OPTIONS] [COMMAND]
```

### Global Options

| Flag | Description |
|------|-------------|
| `--gpu` | Use GPU-accelerated renderer (requires `gpu` feature) |

### Commands

| Command | Description |
|---------|-------------|
| `vtx` / `vtx new` | Create a new session and attach |
| `vtx new --name <name>` | Create a named session |
| `vtx attach <target>` | Attach to an existing session (name or ID) |
| `vtx list` / `vtx ls` | List active sessions |
| `vtx server` | Start the server daemon (usually auto-started) |
| `vtx ssh <destination>` | Open an SSH pane (`[user@]host`, optional `--port`) |
| `vtx widget <kind>` | Open a system widget (`cpu`, `mem`, `disk`, `net`, `sysinfo`) |
| `vtx source` | Reload config from default path |
| `vtx source --file <path>` | Reload config from a specific Lua file |
| `vtx kill session <name>` | Kill a named session |
| `vtx kill server` | Shut down the server and all sessions |
| `vtx resurrect save` | Save current session state to disk |
| `vtx resurrect restore <name>` | Restore a previously saved session |
| `vtx resurrect list` | List all saved sessions |
| `vtx <command> [args]` | Run any [command](#commands), e.g. `vtx split-window -h` |

---

## Commands

vtx speaks tmux's command language. The same commands work from the **prompt** (`prefix + :`), from **key bindings**, and from a **shell** (`vtx <command>`), so tmux muscle memory and scripts carry over. Separate several commands with `;`.

```bash
vtx split-window -h -c '#{pane_current_path}' htop
vtx send-keys -t %3 'make test' Enter
vtx new-window -n logs 'tail -f /var/log/syslog' \; select-window -t 0
vtx display -p '#S:#I.#P #{pane_current_command}'
vtx list-commands
```

When you run `vtx <command>` from inside a pane, vtx works out which pane you typed it in (by walking your shell's process tree), so `vtx split-window` splits *that* pane. From outside vtx, commands act on the newest session.

| Command (alias) | Flags |
|---|---|
| `split-window` (`splitw`) | `-h` side by side, `-v` stacked, `-d` don't focus, `-c dir`, `-t pane`, `[command]` |
| `new-window` (`neww`) | `-n name`, `-d`, `-c dir`, `[command]` |
| `kill-pane` (`killp`) / `kill-window` (`killw`) / `kill-session` / `kill-server` | `-t target` |
| `select-pane` (`selectp`) | `-L/-R/-U/-D`, `-l` last pane, `-t pane` |
| `select-window` (`selectw`) | `-t window`, `-n` / `-p` / `-l` |
| `next-window` / `previous-window` / `last-window` | |
| `rename-window` (`renamew`) / `rename-session` (`rename`) | `-t target`, `name` |
| `resize-pane` (`resizep`) | `-L/-R/-U/-D [amount]`, `-Z` zoom, `-t pane` |
| `swap-pane` (`swapp`) | `-U/-D/-L/-R` |
| `select-layout` (`selectl`) / `next-layout` | `even-horizontal`, `even-vertical`, `main-vertical`, `main-horizontal`, `tiled` |
| `send-keys` (`send`) | `-t pane`, `-l` literal, keys like `Enter`, `C-c`, `M-x`, `Up`, `F5`; `-X cmd` runs a copy-mode command, `-N count` repeats it |
| `display-message` (`display`) | `-p` print instead of showing in the status bar, `-t pane` |
| `run-shell` (`run`) | `-b` background; last line of output shows in the status bar |
| `display-popup` (`popup`) | `[command]`, `-C` close |
| `respawn-pane` (`respawnp`) | `-t pane` |
| `break-pane` (`breakp`) | `-d`, `-n name`, `-s pane`: move a pane into its own window |
| `join-pane` (`joinp`, `move-pane`) | `-h/-v`, `-d`, `-s pane`, `-t pane`: move a pane next to another, across windows or sessions |
| `move-window` (`movew`) / `swap-window` (`swapw`) | `-s window`, `-t window` (`-t other:` moves to another session); `move-window -r` closes numbering gaps |
| `new-session` (`new`) | `-d`, `-s name`, `-n window-name`, `-c dir`, `[command]` |
| `switch-client` (`switchc`) | `-t session[:window]`, `-n` / `-p` / `-l`, `-T key-table` |
| `send-prefix` | send the prefix key to the pane |
| `list-sessions` (`ls`) / `list-windows` (`lsw`) / `list-panes` (`lsp`) / `list-commands` | |
| `source-file` (`source`) | `[path]` (Lua config) |
| `command-prompt` | `-p prompt`, `-I initial`, `[template]` (`%%` is replaced by what you type) |
| `set-buffer` (`setb`) | `-b name`, `-a` append, `-n new-name`, `data` |
| `set-option` (`set`) / `set-window-option` (`setw`) | `-g` global, `-s` server, `-w` window, `-u` unset, `-a` append string, `-o` only if unset at this scope, `-q` quiet, `-t target`, `option [value]` |
| `show-options` (`show`) / `show-window-options` (`showw`) | `-g` global, `-s` server, `-w` window, `-v` values only, `-t target`, `[option]` |
| `bind-key` (`bind`) / `unbind-key` (`unbind`) | `-T table`, `-n` root, `-r` repeatable (bind), `-a` clear the table (unbind) |
| `list-keys` (`lsk`) | `-T table` to filter; otherwise shows every table |
| `paste-buffer` (`pasteb`) | `-b name`, `-t pane`, `-d` delete after, `-p` bracketed, `-r` keep LF |
| `list-buffers` (`lsb`) / `show-buffer` (`showb`) / `delete-buffer` (`deleteb`) | `-b name` |
| `save-buffer` (`saveb`) / `load-buffer` (`loadb`) | `-b name`, `path` (`-a` appends on save) |
| `choose-tree` | `-s` sessions, `-w` windows |
| `choose-buffer` | pick a buffer: `enter` pastes, `d` deletes |
| `copy-mode` | `-u` start a page up, `-e` leave when scrolled to the bottom |
| `detach-client` (`detach`), `find`, `show-settings` | client-only: bindings and prompt |
| `widget`, `set-theme` | vtx extras: `widget cpu`, `set-theme Dracula` |

**The chooser** (`prefix s` / `prefix w`, or `choose-tree`) lists every session and window over the current screen. As you move through it, vtx switches to the highlighted window for real, so the screen behind the list *is* the preview, at full size and live. `Enter` keeps it, and `Esc` puts every session back exactly as it was. Keys: `j/k` or arrows to move, `h/l` to fold/unfold, `0`-`9` to jump straight to a row, `x` to kill the selected window or session.

**Paste buffers** work like tmux's: everything you copy (copy-mode yank, mouse selection) goes on a stack of buffers shared by all sessions, as well as to your system clipboard. `prefix ]` pastes the newest, and `prefix =` picks one. Pasting sends newlines as Enter, and wraps the text in bracketed-paste markers when the program asked for them. Pasting from your own terminal (Ctrl-Shift-V, Cmd-V) is bracketed the same way, so editors don't auto-indent a pasted block.

**Targets** (`-t`) use tmux syntax: `%3` (pane id), `2` (window index or, for panes, pane index), `name` (window or session name), `session:window.pane`, and `+` / `-` / `!` for next / previous / last.

**Formats** expand in `display-message`, `-c`, `rename-*`, `run-shell` and the [status bar](#tmux-formats-in-the-status-bar):

- Variables: `#{session_name}`, `#{session_id}`, `#{session_windows}`, `#{session_alerts}`, `#{window_index}`, `#{window_name}`, `#{window_panes}`, `#{window_active}`, `#{window_flags}`, `#{window_activity_flag}`, `#{window_bell_flag}`, `#{window_silence_flag}`, `#{window_last_flag}`, `#{window_zoomed_flag}`, `#{pane_id}`, `#{pane_index}`, `#{pane_active}`, `#{pane_synchronized}`, `#{pane_current_path}`, `#{pane_current_command}`, `#{pane_width}`, `#{pane_height}`, `#{pane_title}`, `#{pane_pid}`, `#{pane_dead}`, `#{client_prefix}`, `#{host}`, `#{host_short}`, and any [option](#options) by name (`#{synchronize-panes}`).
- Short forms: `#S #W #I #F #P #D #T #H #h ##`, and `#,` for a literal comma inside a conditional.
- Conditionals: `#{?window_zoomed_flag,[Z],}`; the condition can be a format itself: `#{?#{==:#S,main},home,away}`.
- Comparisons and logic: `#{==:a,b}`, `#{!=:a,b}`, `#{<:a,b}`, `#{>:a,b}`, `#{<=:a,b}`, `#{>=:a,b}` (numeric when both sides are numbers), `#{||:a,b}`, `#{&&:a,b}`. They expand to `1` or `0`.
- Truncation: `#{=10:pane_title}` keeps the first 10 characters, `#{=-10:...}` the last 10.

### Options

Options are set with `set-option` / `set-window-option` (`set` / `setw`), from the prompt, a binding, a shell or tmux.conf. A window option applies to the target window (default: the current one); `-g` sets the global default that windows without their own value use; `-u` removes a value so the global one applies again. A flag option given no value toggles. `vtx.set_option(name, value)` in `config.lua` sets a global value.

| Option | Scope | Default | Meaning |
|---|---|---|---|
| `synchronize-panes` | window | `off` | Input typed into the active pane also goes to every other live pane in the window, including pastes (`paste-buffer`, bracketed paste from your terminal) and `send-keys`. The status bar shows `[SYNC]`. Toggle with `prefix Ctrl-s`. |
| `monitor-activity` | window | `off` | Flag the window with `#` when it produces output while it isn't the current window. |
| `monitor-bell` | window | `on` | Flag the window with `!` when a program in it rings the bell (BEL) while it isn't the current window, and pass the bell on to your terminal. |
| `monitor-silence` | window | `0` | Seconds of no output after which the window is flagged with `~` (`0` is off). |
| `visual-bell` | session | `off` | Show `Bell in window N` in the status line instead of ringing your terminal. |
| `prefix` / `prefix2` | session | `C-a` / `None` | Primary and secondary prefix key. Use tmux names such as `C-b`. |
| `repeat-time` | session | `500` | Repeat window in milliseconds after a repeatable prefix binding; `0` disables repeat. |
| `base-index` / `pane-base-index` | session / window | `0` | First displayed window / pane number. |
| `status` / `status-position` | session | `on` / `bottom` | Show the status bar; use `top` or `bottom`. |
| `status-interval` | session | `15` | Periodic status refresh in seconds; `0` disables periodic refresh, not event-driven updates. |
| `history-limit` | session | `50000` | Maximum retained scrollback lines per pane. |
| `mouse` | session | `on` | Capture mouse input for vtx and its panes. |
| `default-shell` / `default-command` | session | `$SHELL` or `/bin/sh` / empty | Shell and optional command for new panes. |
| `automatic-rename` / `allow-rename` | window | `on` / `off` | Follow the running program or allow a pane's OSC title to name the tab. |
| `set-titles` | session | `off` | Set the outer terminal or window title to `session: window`. |
| `mode-keys` | window | `vi` | `vi` uses the `copy-mode-vi` key table, `emacs` the `copy-mode` table (emacs defaults: `C-f` `C-b` `C-n` `C-p`, `M-f` `M-b`, `C-v` `M-v`, `M-<` `M->`, `C-Space` to select, `M-w` to copy, `C-s` `C-r` to search, `q` to leave). |
| `status-left` / `status-right` | session | theme | Replace the theme's status segments on either side with a tmux format string. |
| `window-status-format` / `window-status-current-format` | window | theme | Format a tab or the current tab. |
| `status-style` | session | theme | Status bar colors and weight, e.g. `fg=white,bg=red,bold`. |
| `window-status-style` / `window-status-current-style` | window | theme | Style normal and selected tabs. |
| `window-status-activity-style` / `window-status-bell-style` | window | theme | Override alert tab colors. |
| `escape-time` | server | `10` | Milliseconds a lone Escape waits for another key; within that window the pair is read as Meta+key (how terminals send Alt). `0` never joins them. Applies to the terminal client. |
| `renumber-windows` | session | `on` | Renumber windows to close the gap when one closes. With `off`, the remaining windows keep their numbers, and targets and the status bar use them. |

Session and window overrides are included in session saves; global options are not.

```bash
vtx setw synchronize-panes          # toggle for the current window
vtx setw -t 2 monitor-activity on   # watch window 2 for output
vtx setw -g monitor-silence 30      # flag any window quiet for 30s
vtx set visual-bell on
```

Alerts behave like tmux's: they're only raised on windows you aren't looking at, flagged windows stand out in the status bar (bell red, activity amber, silence purple), and selecting a window clears its flags. A bell in any window (with `monitor-bell` on) is passed through to your terminal as BEL, so your terminal's own bell or urgency hint fires.

**Window names** follow the program running in the window's focused pane (`vim`, `htop`, `ssh`), like tmux's automatic-rename. Renaming a window (`prefix ,`, `rename-window`, `new-window -n`) fixes its name; renaming it to an empty name turns automatic naming back on.

Panes get `VTX=1` in their environment so shells and scripts can tell they're inside vtx.

---

## Keybindings

The default prefix key is **Ctrl-a** (like GNU screen). Press the prefix, release, then press the action key.

### Runtime bindings

The server shares key tables across clients. Changes take effect without reattaching and last until server restart or config reload. `prefix` is the default table; `root` (`-n`) handles direct keys. `unbind -a` clears the selected table, including defaults. `-r` lets another repeatable prefix key run within `repeat-time` without another prefix press. `switch-client -T name` selects a custom table for the next key on the attached client.

```sh
vtx bind -n M-x display-message hi
vtx bind -r n next-window
vtx bind -T copy-mode-vi y send-keys -X copy-selection-and-cancel
vtx bind -T menu w new-window
vtx bind m switch-client -T menu
vtx list-keys -T prefix
vtx unbind -n M-x
```

### Prefix Keys (Ctrl-a + key)

| Key | Action |
|-----|--------|
| `:` | Command prompt (Up/Down for history, Ctrl-U clears, Esc cancels) |
| `"` | Split vertical |
| `%` | Split horizontal |
| `s` | Choose a session (live preview, see below) |
| `w` | Choose a window across all sessions |
| `!` | Break the pane out into its own window |
| `,` | Rename window |
| `$` | Rename session |
| `&` | Kill window |
| `0`-`9` | Select window by index |
| `L` | Last window |
| `;` | Last pane |
| `o` | Next pane |
| `{` / `}` | Swap pane up / down |
| `S` | Settings (theme picker) |
| `Ctrl-s` | Toggle `synchronize-panes` for the window |
| `]` | Paste the newest buffer |
| `=` | Choose a buffer to paste |
| `#` | List buffers |
| `\|` | Split horizontal (vim-style default) |
| `-` | Split vertical (vim-style default) |
| `x` | Kill pane |
| `d` | Detach from session |
| `z` | Toggle zoom (fullscreen) |
| `[` | Enter copy mode |
| `/` | Search history (copy mode) |
| `c` | New window (tab) |
| `n` | Next window |
| `p` | Previous window |
| `Space` | Cycle layout preset |
| `P` | Toggle floating popup |
| `R` | Reload config (hot-reload) |
| `m` | Main-vertical layout |
| `t` | Tiled layout |
| `e` | Even-horizontal layout |

### Direct Keys (no prefix needed)

| Key | Action |
|-----|--------|
| `Alt+h` / `Alt+j` / `Alt+k` / `Alt+l` | Focus pane left / down / up / right |
| `Alt+Shift+H` / `J` / `K` / `L` | Resize pane left / down / up / right |
| `Alt+1` through `Alt+9` | Switch to window by number |

### Copy Mode (prefix + [)

Copy mode browses the focused pane's whole history (scrollback and screen) with a cursor. It runs on the server, so a selection can span any number of screens and stays put while new output arrives. Lines that wrapped because they were too long are copied back as one line.

| Key | Action |
|-----|--------|
| `h` `j` `k` `l` / arrows | Move |
| `w` / `b` / `e` | Next word / previous word / end of word |
| `0` / `^` / `$` | Start of line / first non-blank / end of line |
| `g` / `G` | Top / bottom of history |
| `H` / `M` / `L` | Top / middle / bottom of the screen |
| `Ctrl-U` / `Ctrl-D`, `Ctrl-B` / `Ctrl-F`, PgUp / PgDn | Half page / page up and down |
| `Ctrl-Y` / `Ctrl-E`, mouse wheel | Scroll without moving the cursor |
| `v` / `Space` | Start (or with `v`, cancel) a selection |
| `V` | Select whole lines |
| `Ctrl-V` | Rectangle selection |
| `o` | Jump to the other end of the selection |
| `y` / `Enter` | Copy the selection and leave copy mode |
| `Y` | Copy the current line |
| `/` / `?` | Search down / up (case-insensitive unless you type a capital) |
| `n` / `N` | Repeat the search / repeat it the other way |
| `Esc` | Clear the selection, or leave if there isn't one |
| `q` | Leave copy mode |
| `1`-`9` | Repeat count for the next motion or search (`5j`, `3w`, `2n`); the status bar shows it |
| Mouse | Drag to select; releasing copies and leaves. Dragging past the top or bottom edge scrolls |

Copies go to a [paste buffer](#commands) and to your system clipboard (OSC 52, which also works over SSH). `prefix /` jumps straight into a search. After a search, every match on screen is highlighted (the one under the cursor in a second colour) until you leave copy mode. The status bar shows `[COPY lines-up/history]`, plus `VISUAL` / `V-LINE` / `V-BLOCK` while selecting. With `mode-keys emacs` the `copy-mode` table's emacs keys apply instead (see [options](#options)). The mouse keys are bindable like any other (`MouseDown1Pane`, `MouseDrag1Pane`, `MouseDragEnd1Pane`, `MouseUp1Pane`). Every action is also a command (`send-keys -X cursor-up`, `send-keys -X search-backward error`), and `copy-mode -u` starts a page up.

### Mouse

| Action | Effect |
|--------|--------|
| Left click on pane | Focus that pane |
| Left click on status bar tab | Switch to that window |
| Left click on `[+]` | Create a new window |
| Left drag | Select text (auto-copies to clipboard on release via OSC 52) |
| Right click | Context menu (split, swap, kill, respawn, zoom) |
| Scroll wheel | Scroll through scrollback buffer (auto-snaps back on new output) |
| Drag a divider | Resize panes by moving the border |

Programs that turn on mouse reporting (vim, htop, lazygit, fzf, ...) receive clicks, drags, and the wheel directly. Hold **Shift** to use vtx's own selection and context menu over them instead. Full-screen programs without mouse support (less, man) scroll with the wheel via arrow keys.

---

## Configuration

vtx is configured with Lua at `~/.config/vtx/config.lua`. The config is a real Lua script with access to the `vtx` table.

### Minimal Config

```lua
vtx.prefix = "ctrl-a"
vtx.shell = "/bin/zsh"
vtx.scrollback = 50000
```

### Full Example

```lua
-- ~/.config/vtx/config.lua

-- ── Core Settings ─────────────────────────────────────────
vtx.prefix = "ctrl-a"           -- Prefix key (ctrl-a, ctrl-b, ctrl-space, etc.)
vtx.shell = "/bin/zsh"          -- Default shell for new panes
vtx.scrollback = 50000          -- Scrollback buffer (lines)

-- ── Status Bar ────────────────────────────────────────────
-- Each segment: { text, fg, bg, bold }
-- Template variables are resolved live every render cycle.

vtx.status_left = {
    { text = " ▶ #{session} ",  fg = "#1a1b26", bg = "#7aa2f7", bold = true },
    { text = " #{windows} ",    fg = "#c0caf5", bg = "#414868" },
    { text = " #{git} ",        fg = "#1a1b26", bg = "#9ece6a" },
}

vtx.status_right = {
    { text = " #{cpu} ",   fg = "#c0caf5", bg = "#414868" },
    { text = " #{mem} ",   fg = "#c0caf5", bg = "#3b4261" },
    { text = " #{time} ",  fg = "#1a1b26", bg = "#7aa2f7", bold = true },
}

vtx.status_bg = "#1a1b26"       -- Fill color between left and right sides

-- ── Keybindings ───────────────────────────────────────────
-- vtx.bind(modifier, key, action)
-- Modifiers: "prefix", "alt", "ctrl"

vtx.bind("prefix", "|", "split-horizontal")
vtx.bind("prefix", "-", "split-vertical")
vtx.bind("prefix", "x", "kill-pane")

vtx.bind("alt", "h", "focus-left")
vtx.bind("alt", "j", "focus-down")
vtx.bind("alt", "k", "focus-up")
vtx.bind("alt", "l", "focus-right")

vtx.bind("alt", "H", "resize-left")
vtx.bind("alt", "J", "resize-down")
vtx.bind("alt", "K", "resize-up")
vtx.bind("alt", "L", "resize-right")

vtx.bind("prefix", "m", "layout-main-v")
vtx.bind("prefix", "t", "layout-tiled")
vtx.bind("prefix", "e", "layout-even-h")

vtx.bind("prefix", "f", "zoom")
vtx.bind("prefix", "p", "popup")
vtx.bind("prefix", "/", "search")
vtx.bind("prefix", "[", "copy-mode")
vtx.bind("prefix", "r", "source-config")
```

### Configurable Settings

| Setting | Type | Default | Description |
|---------|------|---------|-------------|
| `vtx.prefix` | string | `"ctrl-a"` | Prefix key combo |
| `vtx.shell` | string | `"/bin/zsh"` | Default shell for new panes |
| `vtx.scrollback` | number | `50000` | Scrollback buffer size in lines |
| `vtx.status_bg` | hex string | `"#1a1b26"` | Status bar background fill color |
| `vtx.status_fg` | hex string | `"#7aa2f7"` | Status bar default foreground |
| `vtx.status_left` | table | Tokyo Night theme | Left status bar segments |
| `vtx.status_right` | table | Tokyo Night theme | Right status bar segments |
| `vtx.base_index` | number | `0` | Number of the first window (tmux `base-index`) |
| `vtx.pane_base_index` | number | `0` | Number of the first pane (tmux `pane-base-index`) |
| `vtx.window_status_format` | string | none | tmux format for each window tab in `#{windows}` |
| `vtx.window_status_current_format` | string | none | tmux format for the current window's tab |
| `vtx.set_option(name, value)` | function | | Global value for an [option](#options), e.g. `vtx.set_option("monitor-activity", true)` |

### Available Binding Actions

| Action | Description |
|--------|-------------|
| `split-horizontal` | Split pane horizontally (side by side) |
| `split-vertical` | Split pane vertically (top/bottom) |
| `kill-pane` | Kill the focused pane |
| `detach` | Detach from the session |
| `focus-left` / `focus-right` / `focus-up` / `focus-down` | Move focus to adjacent pane |
| `resize-left` / `resize-right` / `resize-up` / `resize-down` | Resize focused pane (5 cells) |
| `scroll-up` / `scroll-down` | Scroll scrollback buffer |
| `zoom` | Toggle pane zoom (fullscreen) |
| `copy-mode` | Enter vim-style copy mode |
| `search` | Enter incremental scrollback search |
| `new-window` | Create a new window (tab) |
| `next-window` / `prev-window` | Switch to next/previous window |
| `layout-cycle` | Cycle through layout presets |
| `layout-even-h` | Even-horizontal layout |
| `layout-even-v` | Even-vertical layout |
| `layout-main-v` | Main-vertical layout (65% left, stacked right) |
| `layout-main-h` | Main-horizontal layout (65% top, side-by-side bottom) |
| `layout-tiled` | Tiled grid layout |
| `popup` / `close-popup` | Open/close floating popup pane |
| `source-config` | Reload config from disk |

Any other action string is run as a [command](#commands), so bindings can do anything a command can:

```lua
vtx.bind("prefix", "S", "split-window -h -c '#{pane_current_path}'")
vtx.bind("prefix", "g", "new-window -n git lazygit")
vtx.bind("prefix", "y", "send-keys -t :.+ 'make' Enter")
```

### Hot Reload

Change your config and apply it without restarting:

```bash
# From the CLI
vtx source
vtx source --file ~/themes/gruvbox.lua

# From inside vtx
# Press Ctrl-a R
```

Hot reload updates: prefix key, keybindings, status bar segments, and colors. Active sessions and panes are not affected.

### tmux.conf Compatibility

vtx reads tmux configs. If you have a `~/.tmux.conf` (or `~/.config/tmux/tmux.conf`) and no `~/.config/vtx/config.lua`, vtx imports it automatically, so you start with your own prefix and bindings. With a Lua config, import it explicitly and layer vtx settings on top:

```lua
vtx.tmux_conf("~/.tmux.conf")
vtx.status_bg = "#1a1b26"
```

`source-file` (and `vtx source --file`) also reads any non-`.lua` file as a tmux config.

`set` / `setw`, `bind` and `unbind` use the same grammar as live commands. Imported options provide global defaults. All key tables, including `copy-mode-vi` and custom tables, are supported. Use `\;` to chain commands within a binding and `\` for a line continuation. Unsupported directives such as `run-shell` at config load time are skipped and logged.

Key matching follows tmux: `bind R` and `bind r` are different keys, and `M-H`, `M-S-h` and `vtx.bind("alt", "H", ...)` all mean Alt+Shift+h. When two bindings use the same key, the later one wins.

---

## Status Bar

The status bar is fully composable. Each side (left and right) is an array of segments, and each segment has its own text, foreground color, background color, and bold flag. Segments are joined with powerline arrow separators automatically.

### Template Variables

Variables are written as `#{name}` inside segment text and resolved live on every render:

| Variable | Description | Example Output |
|----------|-------------|----------------|
| `#{session}` | Current session name | `work` |
| `#{windows}` | Clickable window tab list with tmux window flags | `0:zsh* \| 1:vim#- \| 2:htop!` |
| `#{git}` | Git branch, dirty flag, ahead/behind counts | ` main*↑2` |
| `#{cpu}` | CPU usage percentage | `cpu 23%` |
| `#{mem}` | Memory used / total | `3.2G/16G` |
| `#{time}` | Local time | `14:30` |
| `#{pane}` | Focused pane ID | `3` |
| `#{cwd}` | Working directory of focused pane | `~/projects/vtx` |

- `#{git}` is automatically hidden when the focused pane isn't inside a git repository.
- `#{windows}` is special: when used as the sole content of a segment (`" #{windows} "`), it expands into individual clickable tab segments per window. The active window is highlighted; inactive windows are dimmed. Clicking a tab switches to that window.
- Each tab shows tmux's window flags: `*` current, `-` last, `#` activity, `!` bell, `~` silence, `Z` zoomed. Windows with an alert are highlighted (see [Options](#options)).
- A clickable **[+]** button is automatically appended after the left segments for creating new windows. `[Z]`, `[POPUP]` and `[SYNC]` markers follow it when the current window is zoomed, has a popup open, or has synchronize-panes on.

### tmux Formats in the Status Bar

Segment text also takes everything in [Formats](#commands) (`#S`, `#I`, `#{?client_prefix,...}`, `#{==:a,b}`, ...), tmux style directives, and strftime time codes, so a tmux status line works unchanged:

```lua
vtx.status_right = {
  { text = " #{?client_prefix,#[bg=#f7768e]PREFIX ,}#{?pane_synchronized,SYNC ,}%H:%M #h ", fg = "#c0caf5", bg = "#414868" },
}
vtx.window_status_format = " #I:#W#F "
vtx.window_status_current_format = " #[bold]#I:#W#F "
```

- **Styles**: `#[fg=red,bg=colour235,bold]` changes the colours for the rest of the segment; `#[default]` goes back to the segment's own. Colours can be names (`red`, `brightblue`), `colourN`/`colorN` (0-255) or `#rrggbb`; attributes `bold`/`nobold`, `reverse`, `none`.
- **Time**: `%H:%M`, `%d %b` etc. are expanded by strftime (write `%%` for a literal `%`).
- **Window tabs**: with `window_status_format` / `window_status_current_format` set (tmux's `window-status-format` / `window-status-current-format`), each tab in `#{windows}` is that format expanded for its window; tabs stay clickable.
- `#{client_prefix}` is `1` while your prefix key is pressed.

From tmux.conf, `status-left` and `status-right` each become one segment in the bar's own colours, with their `#[...]` styles applied.

### System Stats

CPU and memory stats are read directly from `/proc/stat` and `/proc/meminfo` (no external dependencies). Stats are cached and refreshed every 2 seconds. Git information is gathered by shelling out to `git` from the focused pane's working directory.

### Segment Anatomy

```lua
{ text = " ▶ #{session} ", fg = "#1a1b26", bg = "#7aa2f7", bold = true }
--  ^                        ^               ^               ^
--  |                        |               |               |
--  Template text            Foreground      Background      Bold flag
--  (resolved live)          (hex color)     (hex color)     (optional)
```

Colors are specified as hex strings (`"#rrggbb"`). The renderer converts them to truecolor escape sequences.

---

## Themes

vtx ships with 8 ready-to-use themes in the `examples/` directory:

| Theme | File | Description |
|-------|------|-------------|
| **Tokyo Night** | (default) | Dark blue theme with vibrant accents |
| **Catppuccin Mocha** | `catppuccin.lua` | Warm pastel palette |
| **Gruvbox Dark** | `gruvbox.lua` | Retro earthy tones |
| **Dracula** | `dracula.lua` | Dark theme with purple accents |
| **Nord** | `nord.lua` | Arctic blue palette |
| **Rose Pine** | `rose-pine.lua` | Romantic dark palette |
| **DevOps** | `devops.lua` | SRE-focused with heavy system monitoring, 200k scrollback |
| **Minimal** | `minimal.lua` | Clean and simple, no powerline glyphs |

### Switching Themes

```bash
# Copy a theme to your config
cp examples/dracula.lua ~/.config/vtx/config.lua

# Hot-reload (no restart needed)
vtx source

# Or from inside vtx: Ctrl-a R
```

### Writing Your Own Theme

A theme is just a Lua config file. At minimum, define `status_left`, `status_right`, and `status_bg`:

```lua
vtx.prefix = "ctrl-a"
vtx.shell = "/bin/zsh"
vtx.scrollback = 50000

vtx.status_left = {
    { text = " #{session} ", fg = "#ffffff", bg = "#5f00af", bold = true },
    { text = " #{windows} ", fg = "#d0d0d0", bg = "#303030" },
}

vtx.status_right = {
    { text = " #{time} ", fg = "#ffffff", bg = "#5f00af", bold = true },
}

vtx.status_bg = "#1c1c1c"
```

---

## Session Resurrect

vtx can save and restore your session state, including window names, pane layout, and working directories.

```bash
# Save the current session
vtx resurrect save

# List saved sessions
vtx resurrect list

# Restore a session by name
vtx resurrect restore work
```

Sessions auto-save when you detach. Saved state is stored as JSON in `~/.config/vtx/sessions/`.

### What Gets Saved

- Session name
- Window names and order
- Active window index
- Pane layout tree (split directions and ratios)
- Each pane's working directory (read from `/proc/<pid>/cwd`)
- Focused pane per window

### What Gets Restored

- Windows are recreated with their original names
- Panes are spawned in their saved working directories
- Layout structure is rebuilt
- The previously active window is selected

---

## Plugins

Plugins extend vtx with custom behavior. They're auto-loaded from `~/.config/vtx/plugins/` on server start. Both Lua (`.lua`) and WASM (`.wasm`) plugins are supported.

### Example: IDE Layout Plugin

```lua
-- ~/.config/vtx/plugins/ide.lua

vtx.register_hook("on_session_create", function(ctx)
    vtx.split(true)                    -- horizontal split
    vtx.set_layout("main-vertical")    -- 65% main + stacked right
    vtx.notify("[ide] Dev layout ready")
end)
```

### Example: Custom Command Plugin

```lua
-- ~/.config/vtx/plugins/devtools.lua

vtx.register_command("dashboard", function(args)
    vtx.new_window("dashboard")
    vtx.run("htop")
    vtx.split(true)
    vtx.run("watch -n1 df -h")
    vtx.set_layout("main-vertical")
end)

vtx.register_command("git-view", function(args)
    vtx.new_window("git")
    vtx.run("git log --oneline --graph --all")
    vtx.split(false)
    vtx.run("git status")
end)
```

### Example: Auto-Save Plugin

```lua
-- ~/.config/vtx/plugins/resurrect.lua

vtx.register_hook("on_session_detach", function(ctx)
    vtx.notify("[resurrect] Session auto-saved")
end)
```

### Plugin API Reference

#### Action Functions

| Function | Description |
|----------|-------------|
| `vtx.split(horizontal)` | Split the focused pane. `true` = side-by-side, `false` = top/bottom |
| `vtx.new_window(name)` | Create a new window. Name is optional (`nil` for default) |
| `vtx.run(command)` | Split and run a shell command in the new pane |
| `vtx.command(line[, callback])` | Queue a vtx server command. Returns `true` if queued or `nil, error` on submission failure. After the hook returns, `callback(output, error)` receives a Lua array of output lines and an error string or `nil`. |

For example, `vtx.command("list-windows", function(lines, err) if not err then vtx.notify(table.concat(lines, ", ")) end end)`. This runs through the same server executor as the CLI; client-only UI commands still need the client. WASM plugins can submit commands with `env.vtx_command(ptr, len) -> i32` (`0` queued, `-1` rejected); the WASM ABI does not return deferred output.
| `vtx.set_layout(preset)` | Apply a layout preset: `"main-vertical"`, `"main-horizontal"`, `"tiled"`, `"even-h"`, `"even-v"` |
| `vtx.rename_window(name)` | Rename the active window |
| `vtx.zoom()` | Toggle zoom on the focused pane |
| `vtx.select_window(index)` | Switch to a window by index (0-based) |
| `vtx.kill_pane()` | Kill the focused pane |
| `vtx.popup(command)` | Open a floating popup pane. Command is optional |
| `vtx.send_keys(pane_id, data)` | Send raw keystrokes to a specific pane |
| `vtx.notify(message)` | Log a notification message |

#### Registration Functions

| Function | Description |
|----------|-------------|
| `vtx.register_hook(event, fn)` | Register a callback for a lifecycle event |
| `vtx.register_command(name, fn)` | Register a named command callable from other plugins |

#### Hook Events

| Event | Triggered When | Context Fields |
|-------|---------------|----------------|
| `on_session_create` | A new session is created | `session_id` |
| `on_session_close` | A session is destroyed | `session_id` |
| `on_session_detach` | A client detaches | `session_id` |
| `on_window_create` | A new window is created | `session_id` |
| `on_pane_create` | A new pane is spawned | `pane_id`, `session_id` |
| `on_pane_close` | A pane is killed | `pane_id`, `session_id` |
| `on_key` | A key is pressed | `key` |
| `on_pre_render` | Before a frame renders | `session_id` |
| `on_post_render` | After a frame renders | `session_id` |
| `on_command` | A custom command is invoked | `command`, `args` |

---

## Layout Engine

vtx uses a binary split tree for pane layout. Each split has a direction (horizontal or vertical) and a ratio (0.0-1.0) controlling how space is divided between children.

### Layout Presets

Cycle through presets with `prefix + Space` or apply directly:

| Preset | Description |
|--------|-------------|
| **Even Horizontal** | All panes side by side, equal width |
| **Even Vertical** | All panes stacked, equal height |
| **Main Vertical** | First pane gets ~65% width on the left, remaining panes stacked on the right |
| **Main Horizontal** | First pane gets ~65% height on top, remaining panes side by side below |
| **Tiled** | Grid layout based on `ceil(sqrt(n))` columns |

### Mouse-Driven Resize

Drag any border/divider between panes to resize. The layout tree's split ratios update in real time.

---

## SSH Panes

Open a pane with an SSH connection directly:

```bash
vtx ssh user@host
vtx ssh host --port 2222
```

The SSH pane behaves like any other pane: you can split it, resize it, zoom it, or include it in layout presets.

---

## System Widgets

Built-in monitoring panes that display live system information:

```bash
vtx widget cpu       # CPU usage graph
vtx widget mem       # Memory usage
vtx widget disk      # Disk usage
vtx widget net       # Network I/O
vtx widget sysinfo   # Combined system overview
```

Widgets run as regular panes and can be split, moved, or closed like any other pane.

---

## Architecture

vtx uses a client-server architecture over Unix domain sockets (`$XDG_RUNTIME_DIR/vtx.sock`).

```
                              Unix Socket
vtx (client) ◄──────────────────────────────────────► vtx-server
  │                                                       │
  ├── vtx-renderer-tty (double-buffered crossterm)        ├── Session management
  ├── vtx-renderer-gpu (wgpu + winit, optional)           ├── PTY orchestration
  ├── Input handling (keyboard, mouse)                    ├── Plugin dispatch
  └── Keybinding processing                               └── Status bar composition
```

The server runs as a background daemon and manages all sessions. Clients connect to render a session's output and send input. Multiple clients can connect simultaneously.

### Crates

| Crate | Description |
|-------|-------------|
| **vtx** (cli) | Binary entry point, CLI parsing with clap |
| **vtx-core** | Shared types (`PaneId`, `SessionId`), IPC message protocol, config, Lua/tmux config parsing |
| **vtx-server** | Session/window/pane lifecycle, PTY spawning, plugin hook dispatch, status bar template resolution |
| **vtx-client** | Terminal event capture, prefix key state machine, keybinding dispatch, server IPC |
| **vtx-terminal** | VT100/xterm escape sequence parser (via vte), terminal grid with 100k-line scrollback, alternate screen buffer |
| **vtx-renderer-tty** | Double-buffered differential TTY renderer via crossterm. Only writes cells that changed between frames. |
| **vtx-renderer-gpu** | GPU-accelerated renderer using wgpu + winit. Behind the `gpu` cargo feature flag. |
| **vtx-layout** | Binary split tree with ratio-based sizing. Resolves layout trees to screen-coordinate rects. Builds preset layouts. |
| **vtx-plugin** | Plugin manager, Lua runtime (mlua 0.10, Lua 5.4), WASM runtime (wasmtime). Handles hook dispatch and action collection. |

### IPC Protocol

Client and server communicate via newline-delimited JSON messages over the Unix socket. The protocol is defined in `vtx-core/src/ipc.rs`.

**Client -> Server messages** include: `NewSession`, `Attach`, `Input`, `Resize`, `Split`, `FocusDirection`, `KillPane`, `NewWindow`, `SelectWindow`, `ScrollBack`, `SearchScrollback`, `SaveSession`, `SourceConfig`, `KillServer`, and more.

**Server -> Client messages** include: `SessionReady`, `Render` (full frame: pane contents, borders, styled status bar), `Sessions` (list), `SearchResult`, `Error`, `Detached`, `ConfigReloaded`, `ServerShutdown`.

### Key Design Decisions

- **Cancel-safe IPC**: Tokio's `select!` can cancel a future mid-execution. Using `read_line` inside `select!` would corrupt the read buffer on cancellation. Both client and server use dedicated reader tasks that own the read half of the socket, forwarding complete messages through channels. The `select!` only receives from channels, which is always cancel-safe.

- **Double-buffered rendering**: The renderer maintains two cell buffers (front = what's on screen, back = what we want). Each frame, it fills the back buffer, diffs against front, and only emits escape sequences for changed cells. This minimizes terminal I/O. Sentinel cells (impossible values) in the initial front buffer guarantee a full draw on the first frame.

- **Dedicated PTY threads**: PTY reads are blocking syscalls. Rather than using async wrappers (which add complexity and overhead), each pane gets a dedicated `std::thread` that reads in a tight loop and sends data through an `mpsc` channel. The server's async event loop drains these channels with `try_recv()`.

- **Session hierarchy**: Session > Windows > Panes, matching tmux's model. This makes the mental model familiar to tmux users and enables features like window tabs, per-window layouts, and per-window zoom state.

- **Binary split tree layout**: Each window's pane layout is a binary tree where leaves are panes and internal nodes are splits with a direction and ratio. This naturally supports recursive splitting, and layout presets can be built by constructing the tree programmatically.

### Terminal Compatibility

The terminal parser handles:
- CSI sequences (cursor movement, erase, scroll regions, SGR attributes)
- OSC sequences (window title, OSC 52 clipboard)
- Full SGR: bold, dim, italic, underline, blink, reverse, hidden, strikethrough
- 256-color and truecolor (24-bit RGB)
- Alternate screen buffer (for vim, htop, etc.)
- Bracketed paste mode
- Application cursor key mode
- Scroll regions (DECSTBM)
- Cursor save/restore (DECSC/DECRC)
- Tab stops (8-column default)
- Compatible with oh-my-zsh, starship, and modern shell prompts

### Dependencies

| Dependency | Purpose |
|------------|---------|
| tokio | Async runtime (server, IPC) |
| crossterm | Terminal input/output, raw mode |
| vte | VT100/xterm escape sequence parsing |
| portable-pty | Cross-platform PTY creation |
| clap | CLI argument parsing |
| serde / serde_json | IPC message serialization |
| mlua | Lua 5.4 runtime for config and plugins |
| nix | Unix signal handling, PTY management |
| bitflags | Text attribute flags |
| unicode-width | Character width calculation |
| tracing | Structured logging |
| winit / wgpu | GPU renderer (optional) |

---

## Troubleshooting

### Server won't start
The server socket is at `$XDG_RUNTIME_DIR/vtx.sock` (usually `/run/user/<uid>/vtx.sock`). If a stale socket exists from a crashed server, remove it:
```bash
rm $XDG_RUNTIME_DIR/vtx.sock
```

### Powerline separators look wrong
vtx uses powerline glyphs (U+E0B0, U+E0B2) in the status bar. Install a Nerd Font or powerline-patched font and configure your terminal to use it. The **Minimal** theme (`examples/minimal.lua`) avoids powerline glyphs entirely.

### Colors look off
vtx uses truecolor (24-bit) escape sequences. Make sure your terminal supports truecolor:
```bash
echo $COLORTERM    # Should be "truecolor" or "24bit"
```

### Mouse not working
Mouse support requires a terminal that supports SGR mouse reporting. Most modern terminals (kitty, alacritty, wezterm, iTerm2, Windows Terminal) support this.

### GPU renderer issues
The GPU renderer requires a working Vulkan, Metal, or DX12 backend. Check that your system has GPU drivers installed. The GPU feature is behind a cargo feature flag and not built by default.

---

## License

MIT
