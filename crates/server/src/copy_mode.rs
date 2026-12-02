//! Copy mode: browse a pane's history with a cursor, select, search, copy.
//!
//! Runs on the server, against the pane's full history (scrollback plus
//! screen), so selections can span any number of screens and stay attached
//! to the text while new output arrives. Positions use absolute line numbers
//! (`Grid::history_base() + index`), which don't shift when old scrollback is
//! evicted.
//!
//! Commands use tmux's `send-keys -X` names (`cursor-up`, `begin-selection`,
//! `search-forward`, ...); the server maps keys to them through the
//! `copy-mode-vi` / `copy-mode` key tables.

use unicode_width::UnicodeWidthChar;
use vtx_core::PaneId;
use vtx_core::cell::{Attr, Cell, Color};
use vtx_terminal::Grid;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Pos {
    /// Absolute history line.
    pub line: u64,
    pub col: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelKind {
    Char,
    Line,
    Rect,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    Stay,
    Exit,
    /// Copy `text` (to a buffer and the clipboard), then exit if `exit`.
    Copy { text: String, exit: bool },
    Message(String),
}

#[derive(Debug, Clone)]
pub struct CopyMode {
    pub pane: PaneId,
    /// Whether the pane was on the alternate screen when copy mode began;
    /// if that changes the history is a different buffer and we bail out.
    pub alt: bool,
    cursor: Pos,
    /// Absolute line shown in the top row.
    top: u64,
    anchor: Option<Pos>,
    kind: SelKind,
    /// Column to return to when moving vertically through shorter lines.
    want_col: usize,
    last_search: Option<(String, bool)>,
    /// `copy-mode -e`: leave when scrolled back to the bottom.
    exit_at_bottom: bool,
    rows: usize,
    cols: usize,
    /// Repeat count typed before a command (`5j`); 0 when none.
    count: u32,
}

/// Commands a repeat count applies to; anything else runs once.
const REPEATABLE: &[&str] = &[
    "cursor-left", "cursor-right", "cursor-up", "cursor-down", "next-word", "next-word-end", "previous-word",
    "scroll-up", "scroll-down", "page-up", "page-down", "halfpage-up", "halfpage-down",
    "search-forward", "search-backward", "search-again", "search-reverse",
];

/// Search-match colours (tmux's copy-mode-match-style and
/// copy-mode-current-match-style defaults).
const MATCH: (Color, Color) = (Color::Indexed(0), Color::Indexed(6));
const CURRENT_MATCH: (Color, Color) = (Color::Indexed(0), Color::Indexed(5));

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Class {
    Space,
    Word,
    Punct,
}

fn class(c: char) -> Class {
    if c.is_whitespace() || c == '\0' {
        Class::Space
    } else if c.is_alphanumeric() || c == '_' {
        Class::Word
    } else {
        Class::Punct
    }
}

/// One char per column; the spacer column after a wide char is `'\0'`.
fn columns(cells: &[Cell]) -> Vec<char> {
    let mut out = Vec::with_capacity(cells.len());
    let mut skip = false;
    for cell in cells {
        if skip {
            out.push('\0');
            skip = false;
            continue;
        }
        out.push(cell.c);
        skip = cell.c.width() == Some(2);
    }
    out
}

impl CopyMode {
    /// Start copy mode on `pane`, with the cursor where the terminal cursor is.
    pub fn new(pane: PaneId, g: &Grid, exit_at_bottom: bool) -> Self {
        let rows = g.rows.max(1) as usize;
        let cols = g.cols.max(1) as usize;
        let top = g.history_base() + (g.history_len() - rows) as u64;
        let col = (g.cursor_x as usize).min(cols - 1);
        CopyMode {
            pane,
            alt: g.using_alt_screen,
            cursor: Pos { line: top + g.cursor_y as u64, col },
            top,
            anchor: None,
            kind: SelKind::Char,
            want_col: col,
            last_search: None,
            exit_at_bottom,
            rows,
            cols,
            count: 0,
        }
    }

    /// Add a digit to the pending repeat count. A leading 0 isn't a count
    /// (it's start-of-line), so this returns false for it.
    pub fn push_count(&mut self, digit: u32) -> bool {
        if digit == 0 && self.count == 0 {
            return false;
        }
        self.count = (self.count.saturating_mul(10).saturating_add(digit)).min(99_999);
        true
    }

    pub fn has_count(&self) -> bool {
        self.count > 0
    }

    /// Take the pending repeat count (at least 1).
    pub fn take_count(&mut self) -> u32 {
        std::mem::take(&mut self.count).max(1)
    }

    /// Move the cursor to a position in the view (a mouse click).
    pub fn mouse_to(&mut self, g: &Grid, col: u16, row: u16) {
        self.sync(g);
        let row = (row as usize).min(self.rows - 1);
        self.cursor = Pos { line: self.top + row as u64, col: (col as usize).min(self.cols - 1) };
        self.want_col = self.cursor.col;
        self.clamp(g);
    }

    /// Run a command `n` times if it's a motion, otherwise once. Stops early
    /// when a run doesn't simply stay in copy mode (exit, copy, not found).
    pub fn apply_n(&mut self, g: &Grid, cmd: &str, arg: Option<&str>, n: u32) -> Result<Outcome, String> {
        let n = if REPEATABLE.contains(&cmd) { n.max(1) } else { 1 };
        let mut outcome = Outcome::Stay;
        for _ in 0..n {
            outcome = self.apply(g, cmd, arg)?;
            if outcome != Outcome::Stay {
                break;
            }
        }
        Ok(outcome)
    }

    fn first(&self, g: &Grid) -> u64 {
        g.history_base()
    }

    fn last(&self, g: &Grid) -> u64 {
        g.history_base() + g.history_len() as u64 - 1
    }

    /// Top line when scrolled all the way down.
    fn bottom_top(&self, g: &Grid) -> u64 {
        (self.last(g) + 1).saturating_sub(self.rows as u64).max(self.first(g))
    }

    fn line<'a>(&self, g: &'a Grid, abs: u64) -> &'a [Cell] {
        let i = abs.saturating_sub(g.history_base()) as usize;
        g.history_line(i.min(g.history_len() - 1))
    }

    fn wrapped(&self, g: &Grid, abs: u64) -> bool {
        let i = abs.saturating_sub(g.history_base()) as usize;
        i < g.history_len() && g.history_wrapped(i)
    }

    /// Columns of text on a line (after its last non-blank character).
    fn line_len(&self, g: &Grid, abs: u64) -> usize {
        let cols = columns(self.line(g, abs));
        cols.iter().rposition(|c| *c != ' ' && *c != '\0').map(|i| i + 1).unwrap_or(0)
    }

    /// Keep everything inside history (output may have evicted lines) and
    /// the cursor on screen.
    fn clamp(&mut self, g: &Grid) {
        let (first, last) = (self.first(g), self.last(g));
        self.cursor.line = self.cursor.line.clamp(first, last);
        self.cursor.col = self.cursor.col.min(self.cols - 1);
        if let Some(a) = &mut self.anchor {
            a.line = a.line.clamp(first, last);
        }
        self.top = self.top.clamp(first, self.bottom_top(g));
        if self.cursor.line < self.top {
            self.top = self.cursor.line;
        } else if self.cursor.line >= self.top + self.rows as u64 {
            self.top = self.cursor.line + 1 - self.rows as u64;
        }
    }

    /// After scrolling the view, pull the cursor back onto the screen.
    fn cursor_into_view(&mut self) {
        let bottom = self.top + self.rows as u64 - 1;
        self.cursor.line = self.cursor.line.clamp(self.top, bottom);
    }

    fn at_bottom(&self, g: &Grid) -> bool {
        self.top >= self.bottom_top(g)
    }

    // --- Motions --------------------------------------------------------

    fn vertical(&mut self, g: &Grid, delta: i64) {
        let line = (self.cursor.line as i64 + delta).max(self.first(g) as i64) as u64;
        self.cursor.line = line.min(self.last(g));
        self.cursor.col = self.want_col.min(self.cols - 1);
    }

    fn set_col(&mut self, col: usize) {
        self.cursor.col = col.min(self.cols - 1);
        self.want_col = self.cursor.col;
    }

    fn char_at(&self, g: &Grid, p: Pos) -> char {
        columns(self.line(g, p.line)).get(p.col).copied().unwrap_or(' ')
    }

    /// Next position in reading order, or None at the end of history.
    fn step(&self, g: &Grid, p: Pos, forward: bool) -> Option<Pos> {
        if forward {
            if p.col + 1 < self.cols.max(self.line(g, p.line).len()).min(self.cols) {
                Some(Pos { line: p.line, col: p.col + 1 })
            } else if p.line < self.last(g) {
                Some(Pos { line: p.line + 1, col: 0 })
            } else {
                None
            }
        } else if p.col > 0 {
            Some(Pos { line: p.line, col: p.col - 1 })
        } else if p.line > self.first(g) {
            Some(Pos { line: p.line - 1, col: self.cols - 1 })
        } else {
            None
        }
    }

    /// Character class at `p`, treating the end of an unwrapped line as a
    /// space so words don't run across lines.
    fn class_at(&self, g: &Grid, p: Pos) -> Class {
        if p.col >= self.line_len(g, p.line) && !self.wrapped(g, p.line) {
            Class::Space
        } else {
            class(self.char_at(g, p))
        }
    }

    /// vi `w`: start of the next word.
    fn next_word(&mut self, g: &Grid) {
        let mut p = self.cursor;
        let start = self.class_at(g, p);
        while let Some(n) = self.step(g, p, true) {
            p = n;
            let c = self.class_at(g, p);
            if c != start || n.col == 0 && !self.wrapped(g, n.line - 1) {
                break;
            }
        }
        while self.class_at(g, p) == Class::Space {
            match self.step(g, p, true) {
                Some(n) => p = n,
                None => break,
            }
        }
        self.cursor = p;
        self.want_col = p.col;
    }

    /// vi `e`: end of the current/next word.
    fn next_word_end(&mut self, g: &Grid) {
        let mut p = match self.step(g, self.cursor, true) {
            Some(n) => n,
            None => return,
        };
        while self.class_at(g, p) == Class::Space {
            match self.step(g, p, true) {
                Some(n) => p = n,
                None => break,
            }
        }
        let c = self.class_at(g, p);
        while let Some(n) = self.step(g, p, true) {
            if self.class_at(g, n) != c {
                break;
            }
            p = n;
        }
        self.cursor = p;
        self.want_col = p.col;
    }

    /// vi `b`: start of the current/previous word.
    fn previous_word(&mut self, g: &Grid) {
        let mut p = match self.step(g, self.cursor, false) {
            Some(n) => n,
            None => return,
        };
        while self.class_at(g, p) == Class::Space {
            match self.step(g, p, false) {
                Some(n) => p = n,
                None => break,
            }
        }
        let c = self.class_at(g, p);
        while let Some(n) = self.step(g, p, false) {
            if self.class_at(g, n) != c {
                break;
            }
            p = n;
        }
        self.cursor = p;
        self.want_col = p.col;
    }

    // --- Search ---------------------------------------------------------

    /// Find `query` from the cursor in the given direction, wrapping around.
    /// Case-insensitive unless the query has an uppercase letter.
    /// Matches of `query` on `line` as column ranges `[start, end)`.
    /// Case-insensitive unless the query has an uppercase letter.
    fn line_matches(&self, g: &Grid, line: u64, query: &str) -> Vec<(usize, usize)> {
        let fold = !query.chars().any(char::is_uppercase);
        let norm = |s: &str| if fold { s.to_lowercase() } else { s.to_string() };
        let needle: Vec<char> = norm(query).chars().collect();
        let cols = columns(self.line(g, line));
        // Map string positions back to columns (spacers are skipped).
        let (chars, col_of): (Vec<char>, Vec<usize>) =
            cols.iter().enumerate().filter(|(_, c)| **c != '\0').map(|(i, c)| (*c, i)).unzip();
        let hay: Vec<char> = norm(&chars.iter().collect::<String>()).chars().collect();
        if needle.is_empty() || hay.len() != chars.len() || needle.len() > hay.len() {
            return Vec::new(); // case folding changed lengths: skip
        }
        (0..=hay.len() - needle.len())
            .filter(|i| hay[*i..*i + needle.len()] == needle[..])
            .map(|i| {
                // End after the last char, including a wide char's spacer.
                let mut end = col_of[i + needle.len() - 1] + 1;
                while cols.get(end) == Some(&'\0') {
                    end += 1;
                }
                (col_of[i], end)
            })
            .collect()
    }

    fn search(&mut self, g: &Grid, query: &str, forward: bool) -> bool {
        if query.is_empty() {
            return false;
        }
        let (first, last) = (self.first(g), self.last(g));
        let total = last - first + 1;
        let find_in = |line: u64| -> Vec<usize> { self.line_matches(g, line, query).into_iter().map(|(s, _)| s).collect() };
        for step in 0..=total {
            let line = if forward {
                first + (self.cursor.line - first + step) % total
            } else {
                first + (self.cursor.line - first + total - step % total) % total
            };
            let hits = find_in(line);
            let hit = if forward {
                hits.into_iter().find(|c| step > 0 || *c > self.cursor.col)
            } else {
                hits.into_iter().rev().find(|c| step > 0 || *c < self.cursor.col)
            };
            if let Some(col) = hit {
                self.cursor = Pos { line, col };
                self.want_col = col;
                return true;
            }
        }
        false
    }

    // --- Selection ------------------------------------------------------

    fn ordered(&self) -> Option<(Pos, Pos)> {
        let a = self.anchor?;
        Some(if a <= self.cursor { (a, self.cursor) } else { (self.cursor, a) })
    }

    fn selected(&self, line: u64, col: usize) -> bool {
        let Some((s, e)) = self.ordered() else { return false };
        if line < s.line || line > e.line {
            return false;
        }
        match self.kind {
            SelKind::Line => true,
            SelKind::Rect => {
                let (l, r) = (s.col.min(e.col), s.col.max(e.col));
                (l..=r).contains(&col)
            }
            SelKind::Char => {
                let p = Pos { line, col };
                s <= p && p <= e
            }
        }
    }

    /// Text of the selection. Soft-wrapped lines are joined back together.
    pub fn selection_text(&self, g: &Grid) -> Option<String> {
        let (s, e) = self.ordered()?;
        let mut out = String::new();
        for line in s.line..=e.line {
            let cols = columns(self.line(g, line));
            let (from, to) = match self.kind {
                SelKind::Line => (0, cols.len()),
                SelKind::Rect => (s.col.min(e.col), s.col.max(e.col) + 1),
                SelKind::Char => (
                    if line == s.line { s.col } else { 0 },
                    if line == e.line { e.col + 1 } else { cols.len() },
                ),
            };
            let text: String = cols
                .iter()
                .take(to.min(cols.len()))
                .skip(from)
                .filter(|c| **c != '\0')
                .collect();
            let joined = self.kind != SelKind::Rect && line < e.line && self.wrapped(g, line);
            if joined {
                out.push_str(&text);
            } else {
                out.push_str(text.trim_end());
                if line < e.line {
                    out.push('\n');
                }
            }
        }
        Some(out)
    }

    // --- Commands -------------------------------------------------------

    /// Catch up with the pane: its size may have changed and output may
    /// have evicted history since the last command.
    pub fn sync(&mut self, g: &Grid) {
        self.rows = g.rows.max(1) as usize;
        self.cols = g.cols.max(1) as usize;
        self.clamp(g);
    }

    /// Run a `send-keys -X` copy-mode command.
    pub fn apply(&mut self, g: &Grid, cmd: &str, arg: Option<&str>) -> Result<Outcome, String> {
        self.sync(g);
        let half = (self.rows / 2).max(1) as i64;
        let page = (self.rows.saturating_sub(1)).max(1) as i64;
        let mut outcome = Outcome::Stay;
        match cmd {
            "cursor-left" => self.set_col(self.cursor.col.saturating_sub(1)),
            "cursor-right" => self.set_col(self.cursor.col + 1),
            "cursor-up" => self.vertical(g, -1),
            "cursor-down" => self.vertical(g, 1),
            "start-of-line" => self.set_col(0),
            "end-of-line" => self.set_col(self.line_len(g, self.cursor.line).saturating_sub(1)),
            "back-to-indentation" => {
                let cols = columns(self.line(g, self.cursor.line));
                self.set_col(cols.iter().position(|c| *c != ' ' && *c != '\0').unwrap_or(0));
            }
            "next-word" => self.next_word(g),
            "next-word-end" => self.next_word_end(g),
            "previous-word" => self.previous_word(g),
            "top-line" => self.cursor.line = self.top,
            "middle-line" => self.cursor.line = self.top + (self.rows as u64 - 1) / 2,
            "bottom-line" => self.cursor.line = self.top + self.rows as u64 - 1,
            "history-top" => {
                self.cursor = Pos { line: self.first(g), col: 0 };
                self.want_col = 0;
            }
            "history-bottom" => {
                self.cursor = Pos { line: self.last(g), col: 0 };
                self.want_col = 0;
            }
            "scroll-up" | "scroll-down" | "page-up" | "page-down" | "halfpage-up" | "halfpage-down" => {
                let n: i64 = match cmd {
                    "scroll-up" => -arg.and_then(|a| a.parse().ok()).unwrap_or(1),
                    "scroll-down" => arg.and_then(|a| a.parse().ok()).unwrap_or(1),
                    "page-up" => -page,
                    "page-down" => page,
                    "halfpage-up" => -half,
                    _ => half,
                };
                let top = (self.top as i64 + n).max(self.first(g) as i64) as u64;
                self.top = top.min(self.bottom_top(g));
                if cmd.starts_with("scroll") {
                    self.cursor_into_view();
                } else {
                    // Pages move the cursor with the view, like vi.
                    self.vertical(g, n);
                }
                if self.exit_at_bottom && n > 0 && self.at_bottom(g) {
                    return Ok(Outcome::Exit);
                }
            }
            "begin-selection" => {
                self.anchor = Some(self.cursor);
                self.kind = SelKind::Char;
            }
            "toggle-selection" => {
                if self.anchor.is_some() && self.kind == SelKind::Char {
                    self.anchor = None;
                } else {
                    self.anchor = Some(self.anchor.unwrap_or(self.cursor));
                    self.kind = SelKind::Char;
                }
            }
            "select-line" => {
                if self.anchor.is_some() && self.kind == SelKind::Line {
                    self.anchor = None;
                } else {
                    self.anchor = Some(self.anchor.unwrap_or(self.cursor));
                    self.kind = SelKind::Line;
                }
            }
            "rectangle-toggle" => {
                self.anchor = Some(self.anchor.unwrap_or(self.cursor));
                self.kind = if self.kind == SelKind::Rect { SelKind::Char } else { SelKind::Rect };
            }
            "other-end" => {
                if let Some(a) = self.anchor.replace(self.cursor) {
                    self.cursor = a;
                    self.want_col = a.col;
                }
            }
            "clear-selection" => self.anchor = None,
            "clear-or-cancel" => {
                if self.anchor.take().is_none() {
                    return Ok(Outcome::Exit);
                }
            }
            "cancel" => return Ok(Outcome::Exit),
            "copy-selection" | "copy-selection-and-cancel" => {
                let exit = cmd.ends_with("cancel");
                outcome = match self.selection_text(g) {
                    Some(text) => {
                        self.anchor = None;
                        Outcome::Copy { text, exit }
                    }
                    None => Outcome::Message("no selection".into()),
                };
            }
            "copy-line" => {
                let text = columns(self.line(g, self.cursor.line)).iter().filter(|c| **c != '\0').collect::<String>();
                return Ok(Outcome::Copy { text: text.trim_end().to_string(), exit: true });
            }
            "search-forward" | "search-backward" | "search-again" | "search-reverse" => {
                let (query, forward) = match cmd {
                    "search-forward" | "search-backward" => {
                        let q = arg.ok_or("search needs a string")?.to_string();
                        let fwd = cmd == "search-forward";
                        self.last_search = Some((q.clone(), fwd));
                        (q, fwd)
                    }
                    _ => {
                        let (q, fwd) = self.last_search.clone().ok_or("no previous search")?;
                        (q, if cmd == "search-again" { fwd } else { !fwd })
                    }
                };
                if !self.search(g, &query, forward) {
                    outcome = Outcome::Message(format!("not found: {query}"));
                }
            }
            other => return Err(format!("unknown copy-mode command: {other}")),
        }
        self.clamp(g);
        Ok(outcome)
    }

    // --- Display --------------------------------------------------------

    /// The visible rows, with the selection shown in reverse video.
    pub fn view(&self, g: &Grid) -> Vec<Vec<Cell>> {
        (0..self.rows)
            .map(|r| {
                let line = self.top + r as u64;
                let mut row: Vec<Cell> = if line <= self.last(g) {
                    self.line(g, line).to_vec()
                } else {
                    Vec::new()
                };
                row.resize(self.cols, Cell::default());
                if let Some((query, _)) = &self.last_search
                    && line <= self.last(g)
                {
                    for (start, end) in self.line_matches(g, line, query) {
                        let current = line == self.cursor.line && start == self.cursor.col;
                        let (fg, bg) = if current { CURRENT_MATCH } else { MATCH };
                        for cell in row.iter_mut().take(end.min(self.cols)).skip(start) {
                            cell.fg = fg;
                            cell.bg = bg;
                            cell.attr.remove(Attr::REVERSE);
                        }
                    }
                }
                if self.anchor.is_some() {
                    for (col, cell) in row.iter_mut().enumerate() {
                        if self.selected(line, col) {
                            cell.attr ^= Attr::REVERSE;
                        }
                    }
                }
                row
            })
            .collect()
    }

    /// Cursor position within the view.
    pub fn cursor_in_view(&self) -> (u16, u16) {
        (self.cursor.col as u16, self.cursor.line.saturating_sub(self.top) as u16)
    }

    /// Status-bar indicator, like tmux's `[lines-from-bottom/history-size]`.
    pub fn indicator(&self, g: &Grid) -> String {
        let up = self.bottom_top(g).saturating_sub(self.top);
        let sel = match (self.anchor.is_some(), self.kind) {
            (false, _) => "",
            (true, SelKind::Char) => " VISUAL",
            (true, SelKind::Line) => " V-LINE",
            (true, SelKind::Rect) => " V-BLOCK",
        };
        let count = if self.count > 0 { format!(" (repeat: {})", self.count) } else { String::new() };
        format!("[COPY{sel}{count} {up}/{}]", g.history_len() - g.rows as usize)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vtx_terminal::VtParser;

    /// A 10x3 pane that has printed `lines` (so most are in scrollback).
    fn pane(lines: &[&str]) -> VtParser {
        let mut p = VtParser::new(10, 3);
        let text = lines.join("\r\n");
        p.process(text.as_bytes());
        p
    }

    fn cmd(c: &mut CopyMode, g: &Grid, name: &str) -> Outcome {
        c.apply(g, name, None).unwrap()
    }

    #[test]
    fn selection_spans_screens_and_joins_wraps() {
        // "abcdefghijKLM" wraps at 10 columns into "KLM".
        let p = pane(&["one", "two", "abcdefghijKLM", "four", "five", "six"]);
        let g = &p.grid;
        let mut c = CopyMode::new(PaneId(0), g, false);
        cmd(&mut c, g, "history-top");
        cmd(&mut c, g, "begin-selection");
        for _ in 0..3 {
            cmd(&mut c, g, "cursor-down");
        }
        cmd(&mut c, g, "end-of-line");
        assert_eq!(c.selection_text(g).unwrap(), "one\ntwo\nabcdefghijKLM");
        match cmd(&mut c, g, "copy-selection-and-cancel") {
            Outcome::Copy { text, exit: true } => assert!(text.ends_with("KLM")),
            o => panic!("{o:?}"),
        }
    }

    #[test]
    fn line_and_rectangle_selection() {
        let p = pane(&["abc def", "ghi jkl", "mno pqr"]);
        let g = &p.grid;
        let mut c = CopyMode::new(PaneId(0), g, false);
        cmd(&mut c, g, "history-top");
        cmd(&mut c, g, "cursor-right");
        cmd(&mut c, g, "rectangle-toggle");
        cmd(&mut c, g, "cursor-down");
        cmd(&mut c, g, "cursor-right");
        assert_eq!(c.selection_text(g).unwrap(), "bc\nhi");
        cmd(&mut c, g, "select-line");
        assert_eq!(c.selection_text(g).unwrap(), "abc def\nghi jkl");
    }

    #[test]
    fn word_motions() {
        let p = pane(&["foo.bar baz", "qux"]);
        let g = &p.grid;
        let mut c = CopyMode::new(PaneId(0), g, false);
        cmd(&mut c, g, "history-top");
        let col = |c: &CopyMode| (c.cursor.line - g.history_base(), c.cursor.col);
        cmd(&mut c, g, "next-word");
        assert_eq!(col(&c), (0, 3)); // "."
        cmd(&mut c, g, "next-word");
        assert_eq!(col(&c), (0, 4)); // "bar"
        cmd(&mut c, g, "next-word-end");
        assert_eq!(col(&c), (0, 6));
        cmd(&mut c, g, "next-word");
        assert_eq!(col(&c), (0, 8)); // "baz" (its "z" wraps onto line 1)
        cmd(&mut c, g, "next-word-end");
        assert_eq!(col(&c), (1, 0), "a soft-wrapped word is one word");
        cmd(&mut c, g, "previous-word");
        assert_eq!(col(&c), (0, 8));
        cmd(&mut c, g, "previous-word");
        assert_eq!(col(&c), (0, 4));
    }

    #[test]
    fn search_wraps_around_and_is_smartcase() {
        let p = pane(&["error: one", "ok", "Error: two", "ok", "ok"]);
        let g = &p.grid;
        let mut c = CopyMode::new(PaneId(0), g, false);
        let line = |c: &CopyMode| c.cursor.line - g.history_base();
        c.apply(g, "search-backward", Some("error")).unwrap();
        assert_eq!(line(&c), 2);
        cmd(&mut c, g, "search-again");
        assert_eq!(line(&c), 0);
        cmd(&mut c, g, "search-again"); // wraps
        assert_eq!(line(&c), 2);
        c.apply(g, "search-forward", Some("Error")).unwrap();
        assert_eq!(line(&c), 2, "uppercase query is case-sensitive");
        assert_eq!(c.apply(g, "search-forward", Some("nope")).unwrap(), Outcome::Message("not found: nope".into()));
    }

    #[test]
    fn view_scrolls_and_highlights() {
        let p = pane(&["1", "2", "3", "4", "5", "6"]);
        let g = &p.grid;
        let mut c = CopyMode::new(PaneId(0), g, true);
        assert_eq!(c.indicator(g), "[COPY 0/3]");
        cmd(&mut c, g, "page-up");
        assert_eq!(c.view(g)[0][0].c, '2');
        assert_eq!(c.indicator(g), "[COPY 2/3]");
        cmd(&mut c, g, "begin-selection");
        assert!(c.view(g).iter().flatten().any(|cell| cell.attr.contains(Attr::REVERSE)));
        // -e: scrolling back to the bottom leaves copy mode.
        assert_eq!(cmd(&mut c, g, "page-down"), Outcome::Exit);
    }

    #[test]
    fn repeat_counts_apply_to_motions_only() {
        let p = pane(&["1", "2", "3", "4", "5", "6"]);
        let g = &p.grid;
        let mut c = CopyMode::new(PaneId(0), g, false);
        cmd(&mut c, g, "history-bottom");
        assert!(!c.push_count(0), "a leading 0 is start-of-line");
        assert!(c.push_count(1) && c.push_count(0));
        assert!(c.indicator(g).contains("(repeat: 10)"));
        assert_eq!(c.take_count(), 10);
        assert_eq!(c.take_count(), 1, "the count is used up");
        c.apply_n(g, "cursor-up", None, 4).unwrap();
        cmd(&mut c, g, "begin-selection");
        c.apply_n(g, "cursor-down", None, 2).unwrap();
        assert_eq!(c.selection_text(g).unwrap(), "2\n3\n4");
        // Non-motions run once: a second copy would report "no selection".
        assert!(matches!(c.apply_n(g, "copy-selection", None, 3).unwrap(), Outcome::Copy { .. }));
    }

    #[test]
    fn search_matches_are_highlighted() {
        let p = pane(&["foo bar", "x foo", "世界foo"]);
        let g = &p.grid;
        let mut c = CopyMode::new(PaneId(0), g, false);
        c.apply(g, "search-backward", Some("FOO".to_lowercase().as_str())).unwrap();
        let view = c.view(g);
        let marked = |row: &Vec<Cell>| row.iter().enumerate().filter(|(_, c)| c.bg != Color::Default).map(|(i, _)| i).collect::<Vec<_>>();
        assert_eq!(marked(&view[0]), [0, 1, 2]);
        assert_eq!(marked(&view[1]), [2, 3, 4]);
        // Wide chars take two columns, so the match starts at column 4.
        assert_eq!(marked(&view[2]), [4, 5, 6]);
        // The match under the cursor gets the current-match colour.
        let (cx, cy) = c.cursor_in_view();
        assert_eq!(view[cy as usize][cx as usize].bg, CURRENT_MATCH.1);
        assert_eq!(view[0][0].bg, MATCH.1);
    }

    #[test]
    fn mouse_moves_the_cursor_within_the_view() {
        let p = pane(&["abc", "def", "ghi", "jkl"]);
        let g = &p.grid;
        let mut c = CopyMode::new(PaneId(0), g, false);
        c.mouse_to(g, 1, 0);
        cmd(&mut c, g, "begin-selection");
        c.mouse_to(g, 2, 1);
        assert_eq!(c.selection_text(g).unwrap(), "ef\nghi");
        c.mouse_to(g, 99, 99);
        assert_eq!(c.cursor_in_view(), (9, 2));
    }

    #[test]
    fn wide_chars_copy_without_spacers() {
        let p = pane(&["世界 ok"]);
        let g = &p.grid;
        let mut c = CopyMode::new(PaneId(0), g, false);
        cmd(&mut c, g, "history-top");
        cmd(&mut c, g, "select-line");
        assert_eq!(c.selection_text(g).unwrap(), "世界 ok");
    }

    #[test]
    fn escape_clears_then_cancels() {
        let p = pane(&["x"]);
        let g = &p.grid;
        let mut c = CopyMode::new(PaneId(0), g, false);
        cmd(&mut c, g, "begin-selection");
        assert_eq!(cmd(&mut c, g, "clear-or-cancel"), Outcome::Stay);
        assert_eq!(cmd(&mut c, g, "clear-or-cancel"), Outcome::Exit);
        assert!(c.apply(g, "frobnicate", None).is_err());
    }
}
