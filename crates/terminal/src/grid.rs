use std::collections::VecDeque;
use vtx_core::cell::{Attr, Cell, Color};

/// A fixed-size grid of terminal cells with a cursor.
#[derive(Debug, Clone)]
pub struct Grid {
    pub cols: u16,
    pub rows: u16,
    cells: Vec<Cell>,
    pub cursor_x: u16,
    pub cursor_y: u16,
    /// Current drawing attributes
    pub attr: Attr,
    pub fg: Color,
    pub bg: Color,
    /// Track if any cell changed since last `clear_dirty()`
    dirty: bool,

    // Cursor save/restore (DECSC/DECRC)
    saved_cursor_x: u16,
    saved_cursor_y: u16,
    saved_fg: Color,
    saved_bg: Color,
    saved_attr: Attr,

    // Scroll region (DECSTBM)
    pub scroll_top: u16,
    pub scroll_bottom: u16,

    // Mode flags
    pub cursor_visible: bool,
    pub auto_wrap: bool,
    pub bracketed_paste: bool,
    pub origin_mode: bool,
    pub application_cursor_keys: bool,
    pub mouse_mode: vtx_core::ipc::MouseMode,
    pub mouse_sgr: bool,

    // Alternate screen buffer
    alt_cells: Vec<Cell>,
    alt_cursor_x: u16,
    alt_cursor_y: u16,
    pub using_alt_screen: bool,

    // Tab stops
    tab_stops: Vec<bool>,

    // Window title (set via OSC)
    pub title: String,

    /// Set when the program rings the bell (BEL); the server takes it.
    pub bell: bool,

    // Pending responses to write back to PTY (e.g. cursor position report)
    pub pending_responses: Vec<Vec<u8>>,

    // Scrollback buffer — stores lines that scrolled off the top
    scrollback: VecDeque<Vec<Cell>>,
    pub scrollback_limit: usize,

    // Soft-wrap flags: true when a row's text continues on the next row
    // because it hit the right margin (not because of a newline). Lets copy
    // mode join wrapped lines back together. Kept parallel to `cells` rows,
    // `alt_cells` rows, and `scrollback`.
    wrapped: Vec<bool>,
    alt_wrapped: Vec<bool>,
    scrollback_wrapped: VecDeque<bool>,
    /// Lines dropped from the front of the scrollback so far, so positions
    /// can be expressed in a stable, absolute line numbering.
    scrollback_evicted: u64,
}

impl Grid {
    pub fn new(cols: u16, rows: u16) -> Self {
        let size = cols as usize * rows as usize;
        Grid {
            cols,
            rows,
            cells: vec![Cell::default(); size],
            cursor_x: 0,
            cursor_y: 0,
            attr: Attr::empty(),
            fg: Color::Default,
            bg: Color::Default,
            dirty: true,
            saved_cursor_x: 0,
            saved_cursor_y: 0,
            saved_fg: Color::Default,
            saved_bg: Color::Default,
            saved_attr: Attr::empty(),
            scroll_top: 0,
            scroll_bottom: rows.saturating_sub(1),
            cursor_visible: true,
            auto_wrap: true,
            bracketed_paste: false,
            origin_mode: false,
            application_cursor_keys: false,
            mouse_mode: vtx_core::ipc::MouseMode::Off,
            mouse_sgr: false,
            alt_cells: vec![Cell::default(); size],
            alt_cursor_x: 0,
            alt_cursor_y: 0,
            bell: false,
            using_alt_screen: false,
            tab_stops: Self::default_tab_stops(cols),
            title: String::new(),
            pending_responses: Vec::new(),
            scrollback: VecDeque::new(),
            scrollback_limit: 100_000,
            wrapped: vec![false; rows as usize],
            alt_wrapped: vec![false; rows as usize],
            scrollback_wrapped: VecDeque::new(),
            scrollback_evicted: 0,
        }
    }

    /// Input-encoding modes the client needs to talk to this pane's program.
    pub fn input_modes(&self) -> vtx_core::ipc::InputModes {
        vtx_core::ipc::InputModes {
            mouse: self.mouse_mode,
            mouse_sgr: self.mouse_sgr,
            app_cursor: self.application_cursor_keys,
            alt_screen: self.using_alt_screen,
            bracketed_paste: self.bracketed_paste,
        }
    }

    fn default_tab_stops(cols: u16) -> Vec<bool> {
        (0..cols).map(|i| i % 8 == 0).collect()
    }

    pub fn resize(&mut self, cols: u16, rows: u16) {
        let mut new_cells = vec![Cell::default(); cols as usize * rows as usize];
        let copy_cols = self.cols.min(cols) as usize;
        let copy_rows = self.rows.min(rows) as usize;

        for y in 0..copy_rows {
            let src_start = y * self.cols as usize;
            let dst_start = y * cols as usize;
            new_cells[dst_start..dst_start + copy_cols]
                .clone_from_slice(&self.cells[src_start..src_start + copy_cols]);
        }

        self.wrapped.resize(rows as usize, false);
        self.alt_wrapped = vec![false; rows as usize];
        self.cols = cols;
        self.rows = rows;
        self.cells = new_cells;
        self.alt_cells = vec![Cell::default(); cols as usize * rows as usize];
        self.cursor_x = self.cursor_x.min(cols.saturating_sub(1));
        self.cursor_y = self.cursor_y.min(rows.saturating_sub(1));
        self.scroll_top = 0;
        self.scroll_bottom = rows.saturating_sub(1);
        self.tab_stops = Self::default_tab_stops(cols);
        self.dirty = true;
    }

    /// Move wrap flags of rows `top..=bottom` up (or down) by one, matching
    /// a scroll of those rows; the row scrolled in starts unwrapped.
    fn shift_wrapped(&mut self, top: usize, bottom: usize, up: bool) {
        if top > bottom || bottom >= self.wrapped.len() {
            return;
        }
        let region = &mut self.wrapped[top..=bottom];
        if up {
            region.rotate_left(1);
            region[region.len() - 1] = false;
        } else {
            region.rotate_right(1);
            region[0] = false;
        }
    }

    #[inline]
    fn idx(&self, x: u16, y: u16) -> usize {
        y as usize * self.cols as usize + x as usize
    }

    pub fn cell(&self, x: u16, y: u16) -> &Cell {
        &self.cells[self.idx(x, y)]
    }

    pub fn cell_mut(&mut self, x: u16, y: u16) -> &mut Cell {
        self.dirty = true;
        let idx = self.idx(x, y);
        &mut self.cells[idx]
    }

    /// Write a character at the cursor position and advance.
    pub fn put_char(&mut self, c: char) {
        use unicode_width::UnicodeWidthChar;

        if self.cols == 0 {
            return;
        }

        let w = UnicodeWidthChar::width(c).unwrap_or(0);
        if w == 0 {
            // Zero-width (combining marks, control chars): don't advance the
            // cursor or overwrite the following cell.
            return;
        }

        // Deferred wrap: a previous char filled the last column.
        if self.cursor_x >= self.cols {
            if self.auto_wrap {
                if let Some(w) = self.wrapped.get_mut(self.cursor_y as usize) {
                    *w = true;
                }
                self.cursor_x = 0;
                self.newline();
            } else {
                self.cursor_x = self.cols - 1;
            }
        }

        // A double-width char that can't fit in the final column wraps first.
        if w == 2 && self.cursor_x + 1 >= self.cols && self.auto_wrap {
            if let Some(w) = self.wrapped.get_mut(self.cursor_y as usize) {
                *w = true;
            }
            self.cursor_x = 0;
            self.newline();
        }

        let fg = self.fg;
        let bg = self.bg;
        let attr = self.attr;
        let x = self.cursor_x;
        let y = self.cursor_y;

        let cell = self.cell_mut(x, y);
        cell.c = c;
        cell.fg = fg;
        cell.bg = bg;
        cell.attr = attr;

        // For a wide char, blank the continuation cell so stale content doesn't
        // leak through; the renderer skips it based on the lead char's width.
        if w == 2 && x + 1 < self.cols {
            let spacer = self.cell_mut(x + 1, y);
            spacer.c = ' ';
            spacer.fg = fg;
            spacer.bg = bg;
            spacer.attr = attr;
        }

        self.cursor_x += w as u16;
    }

    /// Move cursor to the next line, scrolling if at the bottom of the scroll region.
    pub fn newline(&mut self) {
        if self.cursor_y == self.scroll_bottom {
            self.scroll_up_in_region();
        } else if self.cursor_y < self.rows - 1 {
            self.cursor_y += 1;
        }
    }

    /// Reverse index — move cursor up, scrolling down if at top of scroll region.
    pub fn reverse_index(&mut self) {
        if self.cursor_y == self.scroll_top {
            self.scroll_down_in_region();
        } else if self.cursor_y > 0 {
            self.cursor_y -= 1;
        }
    }

    /// Scroll the scroll region up by one line.
    pub fn scroll_up_in_region(&mut self) {
        let cols = self.cols as usize;
        let top = self.scroll_top as usize;
        let bottom = self.scroll_bottom as usize;

        // If scrolling the full screen (top == 0), save the top line to scrollback
        if top == 0 && !self.using_alt_screen {
            let top_row: Vec<Cell> = (0..cols)
                .map(|x| self.cells[x].clone())
                .collect();
            self.scrollback.push_back(top_row);
            self.scrollback_wrapped.push_back(self.wrapped.first().copied().unwrap_or(false));
            if self.scrollback.len() > self.scrollback_limit {
                self.scrollback.pop_front(); // O(1) eviction (was O(n) Vec::remove(0))
                self.scrollback_wrapped.pop_front();
                self.scrollback_evicted += 1;
            }
        }
        self.shift_wrapped(top, bottom, true);

        // Shift rows up within the region
        for y in top..bottom {
            let src_start = (y + 1) * cols;
            let dst_start = y * cols;
            for x in 0..cols {
                self.cells[dst_start + x] = self.cells[src_start + x].clone();
            }
        }
        // Clear the bottom row
        let bot_start = bottom * cols;
        for x in 0..cols {
            self.cells[bot_start + x] = Cell::default();
        }
        self.dirty = true;
    }

    /// Scroll the scroll region down by one line.
    pub fn scroll_down_in_region(&mut self) {
        let cols = self.cols as usize;
        let top = self.scroll_top as usize;
        let bottom = self.scroll_bottom as usize;

        self.shift_wrapped(top, bottom, false);
        // Shift rows down within the region
        for y in (top + 1..=bottom).rev() {
            let src_start = (y - 1) * cols;
            let dst_start = y * cols;
            for x in 0..cols {
                self.cells[dst_start + x] = self.cells[src_start + x].clone();
            }
        }
        // Clear the top row
        let top_start = top * cols;
        for x in 0..cols {
            self.cells[top_start + x] = Cell::default();
        }
        self.dirty = true;
    }

    /// Insert n blank lines at cursor row, pushing lines down within scroll region.
    pub fn insert_lines(&mut self, n: u16) {
        let cols = self.cols as usize;
        let y = self.cursor_y as usize;
        let bottom = self.scroll_bottom as usize;

        for _ in 0..n {
            if y > bottom {
                break;
            }
            self.shift_wrapped(y, bottom, false);
            // Shift rows down
            for row in (y + 1..=bottom).rev() {
                let src = (row - 1) * cols;
                let dst = row * cols;
                for x in 0..cols {
                    self.cells[dst + x] = self.cells[src + x].clone();
                }
            }
            // Clear the inserted row
            let start = y * cols;
            for x in 0..cols {
                self.cells[start + x] = Cell::default();
            }
        }
        self.dirty = true;
    }

    /// Delete n lines at cursor row, shifting lines up within scroll region.
    pub fn delete_lines(&mut self, n: u16) {
        let cols = self.cols as usize;
        let y = self.cursor_y as usize;
        let bottom = self.scroll_bottom as usize;

        for _ in 0..n {
            if y > bottom {
                break;
            }
            self.shift_wrapped(y, bottom, true);
            // Shift rows up
            for row in y..bottom {
                let src = (row + 1) * cols;
                let dst = row * cols;
                for x in 0..cols {
                    self.cells[dst + x] = self.cells[src + x].clone();
                }
            }
            // Clear the bottom row
            let start = bottom * cols;
            for x in 0..cols {
                self.cells[start + x] = Cell::default();
            }
        }
        self.dirty = true;
    }

    /// Insert n blank characters at cursor, shifting chars right.
    pub fn insert_chars(&mut self, n: u16) {
        if self.cols == 0 {
            return;
        }
        let y = self.cursor_y;
        let cols = self.cols;
        // Clamp the cursor to the last column: after writing the final column
        // the cursor sits at `cols` (deferred wrap), which would index OOB.
        let x = self.cursor_x.min(cols - 1);

        for _ in 0..n {
            // Shift right
            for col in (x + 1..cols).rev() {
                let prev = self.cell(col - 1, y).clone();
                *self.cell_mut(col, y) = prev;
            }
            *self.cell_mut(x, y) = Cell::default();
        }
    }

    /// Delete n characters at cursor, shifting chars left.
    pub fn delete_chars(&mut self, n: u16) {
        if self.cols == 0 {
            return;
        }
        let y = self.cursor_y;
        let cols = self.cols;
        let x = self.cursor_x.min(cols - 1);

        for _ in 0..n {
            for col in x..cols.saturating_sub(1) {
                let next = self.cell(col + 1, y).clone();
                *self.cell_mut(col, y) = next;
            }
            *self.cell_mut(cols - 1, y) = Cell::default();
        }
    }

    /// Erase n characters starting at cursor (replace with blanks, don't shift).
    pub fn erase_chars(&mut self, n: u16) {
        for i in 0..n {
            let x = self.cursor_x + i;
            if x >= self.cols {
                break;
            }
            *self.cell_mut(x, self.cursor_y) = Cell::default();
        }
    }

    /// Clear from cursor to end of line.
    pub fn clear_to_eol(&mut self) {
        // The row no longer runs on into the next one.
        if let Some(w) = self.wrapped.get_mut(self.cursor_y as usize) {
            *w = false;
        }
        for x in self.cursor_x..self.cols {
            *self.cell_mut(x, self.cursor_y) = Cell::default();
        }
    }

    /// Clear from start of line to cursor (inclusive).
    pub fn clear_to_start_of_line(&mut self) {
        for x in 0..=self.cursor_x.min(self.cols - 1) {
            *self.cell_mut(x, self.cursor_y) = Cell::default();
        }
    }

    /// Clear entire line.
    pub fn clear_line(&mut self) {
        if let Some(w) = self.wrapped.get_mut(self.cursor_y as usize) {
            *w = false;
        }
        for x in 0..self.cols {
            *self.cell_mut(x, self.cursor_y) = Cell::default();
        }
    }

    /// Clear the entire screen.
    pub fn clear(&mut self) {
        self.cells.fill(Cell::default());
        self.wrapped.fill(false);
        self.cursor_x = 0;
        self.cursor_y = 0;
        self.dirty = true;
    }

    /// Erase from cursor to end of display.
    pub fn clear_to_end(&mut self) {
        self.clear_to_eol();
        for w in self.wrapped.iter_mut().skip(self.cursor_y as usize + 1) {
            *w = false;
        }
        for y in (self.cursor_y + 1)..self.rows {
            for x in 0..self.cols {
                *self.cell_mut(x, y) = Cell::default();
            }
        }
    }

    /// Erase from start of display to cursor (inclusive).
    pub fn clear_to_start(&mut self) {
        for w in self.wrapped.iter_mut().take(self.cursor_y as usize) {
            *w = false;
        }
        for y in 0..self.cursor_y {
            for x in 0..self.cols {
                *self.cell_mut(x, y) = Cell::default();
            }
        }
        self.clear_to_start_of_line();
    }

    // --- Cursor save/restore ---

    pub fn save_cursor(&mut self) {
        self.saved_cursor_x = self.cursor_x;
        self.saved_cursor_y = self.cursor_y;
        self.saved_fg = self.fg;
        self.saved_bg = self.bg;
        self.saved_attr = self.attr;
    }

    pub fn restore_cursor(&mut self) {
        self.cursor_x = self.saved_cursor_x.min(self.cols.saturating_sub(1));
        self.cursor_y = self.saved_cursor_y.min(self.rows.saturating_sub(1));
        self.fg = self.saved_fg;
        self.bg = self.saved_bg;
        self.attr = self.saved_attr;
    }

    // --- Scroll region ---

    pub fn set_scroll_region(&mut self, top: u16, bottom: u16) {
        let top = top.min(self.rows.saturating_sub(1));
        let bottom = bottom.min(self.rows.saturating_sub(1));
        if top < bottom {
            self.scroll_top = top;
            self.scroll_bottom = bottom;
        }
    }

    // --- Alternate screen buffer ---

    pub fn enter_alt_screen(&mut self) {
        if self.using_alt_screen {
            return;
        }
        self.save_cursor();
        // Swap to alt buffer
        std::mem::swap(&mut self.cells, &mut self.alt_cells);
        std::mem::swap(&mut self.wrapped, &mut self.alt_wrapped);
        self.wrapped.fill(false);
        self.alt_cursor_x = self.cursor_x;
        self.alt_cursor_y = self.cursor_y;
        // Clear the alt screen
        self.cells.fill(Cell::default());
        self.cursor_x = 0;
        self.cursor_y = 0;
        self.using_alt_screen = true;
        self.dirty = true;
    }

    pub fn leave_alt_screen(&mut self) {
        if !self.using_alt_screen {
            return;
        }
        // Swap back to primary buffer
        std::mem::swap(&mut self.cells, &mut self.alt_cells);
        std::mem::swap(&mut self.wrapped, &mut self.alt_wrapped);
        self.cursor_x = self.alt_cursor_x;
        self.cursor_y = self.alt_cursor_y;
        self.restore_cursor();
        self.using_alt_screen = false;
        self.dirty = true;
    }

    // --- Tab stops ---

    pub fn advance_to_tab_stop(&mut self) {
        let mut x = self.cursor_x + 1;
        while (x as usize) < self.tab_stops.len() && !self.tab_stops[x as usize] {
            x += 1;
        }
        self.cursor_x = x.min(self.cols - 1);
    }

    pub fn set_tab_stop(&mut self) {
        if (self.cursor_x as usize) < self.tab_stops.len() {
            self.tab_stops[self.cursor_x as usize] = true;
        }
    }

    pub fn clear_tab_stop(&mut self) {
        if (self.cursor_x as usize) < self.tab_stops.len() {
            self.tab_stops[self.cursor_x as usize] = false;
        }
    }

    pub fn clear_all_tab_stops(&mut self) {
        self.tab_stops.fill(false);
    }

    // --- Cursor position report ---

    pub fn report_cursor_position(&mut self) {
        // ESC [ row ; col R (1-based)
        let response = format!("\x1b[{};{}R", self.cursor_y + 1, self.cursor_x + 1);
        self.pending_responses.push(response.into_bytes());
    }

    // --- Query helpers ---

    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    pub fn clear_dirty(&mut self) {
        self.dirty = false;
    }

    /// Extract content as rows of chars (for simple rendering).
    pub fn content_chars(&self) -> Vec<Vec<char>> {
        (0..self.rows)
            .map(|y| (0..self.cols).map(|x| self.cell(x, y).c).collect())
            .collect()
    }

    /// Extract content as rows of full Cells (for rich rendering with colors/attrs).
    pub fn content_cells(&self) -> Vec<Vec<Cell>> {
        (0..self.rows)
            .map(|y| {
                (0..self.cols)
                    .map(|x| self.cell(x, y).clone())
                    .collect()
            })
            .collect()
    }

    /// Get content with scrollback offset. offset=0 is current view,
    /// positive values scroll back into history.
    ///
    /// Think of it as a virtual buffer:
    ///   [ scrollback line 0 ]     <- oldest
    ///   [ scrollback line 1 ]
    ///   [ ...                ]
    ///   [ scrollback line N  ]    <- most recent scrollback
    ///   [ screen row 0       ]    <- current visible screen
    ///   [ screen row 1       ]
    ///   [ ...                ]
    ///   [ screen row M       ]    <- bottom of screen
    ///
    /// offset=0 means the viewport is at the bottom (showing the screen).
    /// offset=5 shifts the viewport up by 5 lines.
    pub fn content_cells_scrolled(&self, offset: usize) -> Vec<Vec<Cell>> {
        if offset == 0 {
            return self.content_cells();
        }

        let view_rows = self.rows as usize;
        let cols = self.cols as usize;
        let sb_len = self.scrollback.len();

        // Total virtual lines = scrollback + screen
        let total = sb_len + view_rows;
        // The viewport bottom is at (total - offset), clamped
        let offset = offset.min(sb_len); // can't scroll past all scrollback
        let viewport_end = total - offset;
        let viewport_start = viewport_end.saturating_sub(view_rows);

        let mut result = Vec::with_capacity(view_rows);

        for i in viewport_start..viewport_end {
            if i < sb_len {
                // This line comes from scrollback
                let mut row = self.scrollback[i].clone();
                row.resize(cols, Cell::default());
                result.push(row);
            } else {
                // This line comes from the current screen
                let screen_row = (i - sb_len) as u16;
                if screen_row < self.rows {
                    result.push(
                        (0..self.cols)
                            .map(|x| self.cell(x, screen_row).clone())
                            .collect(),
                    );
                } else {
                    result.push(vec![Cell::default(); cols]);
                }
            }
        }

        result
    }

    pub fn set_scrollback_limit(&mut self, limit: usize) {
        self.scrollback_limit = limit;
        let excess = self.scrollback.len().saturating_sub(limit);
        self.scrollback.drain(..excess);
        self.scrollback_wrapped.drain(..excess);
        self.scrollback_evicted += excess as u64;
    }

    /// How many scrollback lines are available.
    pub fn scrollback_len(&self) -> usize {
        self.scrollback.len()
    }

    // --- History: scrollback followed by the screen, as one list of lines ---
    //
    // On the alternate screen there's no scrollback (full-screen programs
    // own the screen), so history is just the screen, as in tmux.

    /// Number of history lines (scrollback + screen rows).
    pub fn history_len(&self) -> usize {
        self.history_scrollback() + self.rows as usize
    }

    fn history_scrollback(&self) -> usize {
        if self.using_alt_screen { 0 } else { self.scrollback.len() }
    }

    /// Absolute number of history line 0: how many lines have been dropped
    /// from the front of the scrollback. `history_base() + i` names a line
    /// stably even as new output pushes old lines out.
    pub fn history_base(&self) -> u64 {
        self.scrollback_evicted
    }

    /// History line `i` (0 = oldest). Scrollback lines keep the width they
    /// had when they scrolled off.
    pub fn history_line(&self, i: usize) -> &[Cell] {
        let sb = self.history_scrollback();
        if i < sb {
            &self.scrollback[i]
        } else {
            let y = (i - sb).min(self.rows as usize - 1);
            let cols = self.cols as usize;
            &self.cells[y * cols..(y + 1) * cols]
        }
    }

    /// Whether history line `i` soft-wraps into the next.
    pub fn history_wrapped(&self, i: usize) -> bool {
        let sb = self.history_scrollback();
        if i < sb {
            self.scrollback_wrapped[i]
        } else {
            self.wrapped.get(i - sb).copied().unwrap_or(false)
        }
    }

    /// Search the scrollback + screen buffer for `query`, returning line indices
    /// (in the virtual buffer coordinate space) where matches occur.
    /// Results are ordered from bottom (most recent) to top (oldest).
    pub fn search(&self, query: &str) -> Vec<usize> {
        if query.is_empty() {
            return Vec::new();
        }

        let query_lower = query.to_lowercase();
        let sb_len = self.scrollback.len();
        let total = sb_len + self.rows as usize;
        let mut results = Vec::new();

        // Search backwards from the bottom (most recent first)
        for i in (0..total).rev() {
            let line_text: String = if i < sb_len {
                // Line from scrollback
                self.scrollback[i].iter().map(|c| c.c).collect()
            } else {
                // Line from current screen
                let screen_row = (i - sb_len) as u16;
                (0..self.cols).map(|x| self.cell(x, screen_row).c).collect()
            };

            if line_text.to_lowercase().contains(&query_lower) {
                results.push(i);
            }
        }

        results
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// C2: writing into the last column leaves the cursor at `cursor_x == cols`
    /// (deferred wrap). A subsequent CSI @ (insert chars) must not index out of
    /// bounds. On the last row this previously panicked (`idx == cells.len()`).
    #[test]
    fn insert_chars_at_deferred_wrap_column_does_not_panic() {
        let mut grid = Grid::new(4, 2);
        grid.cursor_y = 1;
        grid.cursor_x = 3;
        grid.put_char('x'); // cursor_x advances to 4 == cols (deferred wrap)
        assert_eq!(grid.cursor_x, grid.cols);

        grid.insert_chars(1); // must not panic
    }

    /// H4: a double-width char (CJK/emoji) must advance the cursor by 2 and
    /// leave a blank spacer in the second cell, so following cells aren't
    /// shifted left.
    #[test]
    fn soft_wraps_are_tracked_into_scrollback() {
        let mut g = Grid::new(4, 2);
        for c in "abcdefg".chars() {
            g.put_char(c);
        }
        // "abcd" wrapped into "efg".
        assert!(g.history_wrapped(0));
        assert!(!g.history_wrapped(1));
        g.cursor_x = 0;
        g.newline(); // scroll: "abcd" goes to scrollback with its flag
        assert_eq!(g.history_len(), 3);
        assert!(g.history_wrapped(0));
        assert_eq!(g.history_line(0).iter().map(|c| c.c).collect::<String>(), "abcd");
        assert!(!g.history_wrapped(1));
        // Clearing a row drops its wrap flag.
        g.cursor_y = 0;
        g.clear_line();
        assert!(!g.history_wrapped(1));
    }

    #[test]
    fn eviction_advances_history_base() {
        let mut g = Grid::new(2, 1);
        g.scrollback_limit = 2;
        for _ in 0..5 {
            g.newline();
        }
        assert_eq!(g.scrollback_len(), 2);
        assert_eq!(g.history_base(), 3);
        // The alternate screen has no history beyond itself.
        g.enter_alt_screen();
        assert_eq!(g.history_len(), 1);
    }

    #[test]
    fn put_wide_char_advances_two_columns() {
        let mut grid = Grid::new(6, 1);
        grid.put_char('世'); // East Asian wide, display width 2
        assert_eq!(grid.cursor_x, 2, "wide char should advance the cursor by 2");
        assert_eq!(grid.cell(0, 0).c, '世');
        assert_eq!(grid.cell(1, 0).c, ' ', "second cell should be a blank spacer");
        grid.put_char('x');
        assert_eq!(grid.cell(2, 0).c, 'x', "next char lands after the wide char");
    }

    /// H4: a zero-width char (combining mark) must not advance the cursor or
    /// overwrite the following cell.
    #[test]
    fn put_zero_width_char_is_ignored() {
        let mut grid = Grid::new(4, 1);
        grid.put_char('a');
        grid.put_char('\u{0301}'); // combining acute accent, width 0
        assert_eq!(grid.cursor_x, 1, "combining mark must not advance the cursor");
        assert_eq!(grid.cell(0, 0).c, 'a');
        assert_eq!(grid.cell(1, 0).c, ' ', "combining mark must not overwrite the next cell");
    }

    /// H5: scrollback must stay capped at the limit, evicting the oldest lines
    /// and keeping the most recent. (Characterizes behavior across the
    /// Vec→VecDeque change that removes the O(n) `remove(0)` eviction.)
    #[test]
    fn scrollback_is_capped_and_keeps_most_recent() {
        let mut grid = Grid::new(2, 1);
        grid.scrollback_limit = 3;
        for i in 0..6u8 {
            grid.cursor_x = 0;
            grid.put_char((b'a' + i) as char);
            grid.newline(); // 1-row grid: scrolls the row into scrollback
        }
        assert_eq!(grid.scrollback_len(), 3, "scrollback must be capped at the limit");
        assert!(grid.search("a").is_empty(), "oldest line should be evicted");
        assert!(!grid.search("f").is_empty(), "most recent line should be retained");
    }

    /// C2/M6: char ops on a zero-width grid (e.g. a pane collapsed to 0 cols)
    /// must not underflow `cols - 1` and index out of bounds.
    #[test]
    fn char_ops_on_zero_width_grid_do_not_panic() {
        let mut grid = Grid::new(0, 1);
        grid.insert_chars(1);
        grid.delete_chars(1);
        grid.erase_chars(1);
    }
}
