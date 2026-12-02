//! List overlays (the session chooser, the paste-buffer picker): the data a
//! client shows and where it goes on screen, shared by the TTY and GPU
//! renderers so both draw the same box.

use crate::cell::{Attr, Cell, Color};
use unicode_width::UnicodeWidthChar;

/// One row of a list overlay.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OverlayRow {
    pub text: String,
    /// Drawn muted (e.g. secondary rows).
    pub dim: bool,
    /// Drawn highlighted (e.g. where you are now).
    pub marked: bool,
}

/// A titled list box with one selected row and a footer of key hints.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ListOverlay {
    pub title: String,
    pub rows: Vec<OverlayRow>,
    pub selected: usize,
    pub footer: String,
}

/// Where a list overlay sits on a screen of a given size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OverlayGeometry {
    /// Top-left corner of the box (border included).
    pub x: u16,
    pub y: u16,
    /// Total width, borders included.
    pub width: usize,
    /// Number of list rows shown.
    pub body: usize,
    /// Index of the first row shown (scrolled to keep the selection visible).
    pub first: usize,
}

impl OverlayGeometry {
    /// Width inside the borders.
    pub fn inner(&self) -> usize {
        self.width - 2
    }

    /// Total height: title bar, body, separator, footer, bottom border.
    pub fn height(&self) -> usize {
        self.body + 4
    }
}

/// Terminal display width of `s`.
pub fn display_width(s: &str) -> usize {
    s.chars().map(|c| c.width().unwrap_or(0)).sum()
}

// Colours shared by both renderers.
pub const BORDER: Color = Color::Rgb(120, 160, 220);
pub const BG: Color = Color::Rgb(22, 22, 30);
pub const FG: Color = Color::Rgb(200, 200, 210);
pub const DIM: Color = Color::Rgb(120, 120, 140);
pub const MARK: Color = Color::Rgb(158, 206, 106);
pub const SEL_FG: Color = Color::Rgb(255, 255, 255);
pub const SEL_BG: Color = Color::Rgb(60, 90, 140);

impl ListOverlay {
    /// Lay the box out on a `cols` x `rows` screen: centred horizontally near
    /// the top, at most 45% of the height so the window behind stays visible
    /// (it is the chooser's preview). `None` if the screen is too small.
    pub fn geometry(&self, cols: u16, rows: u16) -> Option<OverlayGeometry> {
        let cols = cols as usize;
        let screen_rows = rows as usize;
        if cols < 12 || screen_rows < 6 {
            return None;
        }
        let longest = self.rows.iter().map(|r| display_width(&r.text)).max().unwrap_or(0);
        let width = (longest + 4).max(display_width(&self.footer) + 4).max(40).min(cols - 2).min(90);
        let max_body = ((screen_rows * 45) / 100).max(3);
        let body = self.rows.len().clamp(1, max_body);
        let first = self.selected.saturating_sub(body - 1).min(self.rows.len().saturating_sub(body));
        Some(OverlayGeometry { x: ((cols - width) / 2) as u16, y: 1, width, body, first })
    }

    /// The box as positioned cells, for renderers that compose a cell grid.
    pub fn cells(&self, cols: u16, rows: u16) -> Vec<(u16, u16, Cell)> {
        let Some(g) = self.geometry(cols, rows) else { return Vec::new() };
        let inner = g.inner();
        let mut out = Vec::with_capacity(g.width * g.height());
        let mut line = |y: u16, l: char, text: &str, r: char, fg: Color, bg: Color, bold: bool| {
            let attr = if bold { Attr::BOLD } else { Attr::empty() };
            out.push((g.x, y, Cell { c: l, fg: BORDER, bg: BG, attr: Attr::empty() }));
            let mut x = g.x + 1;
            let end = g.x + 1 + inner as u16;
            for c in text.chars() {
                let w = c.width().unwrap_or(0) as u16;
                if w == 0 {
                    continue;
                }
                if x + w > end {
                    break;
                }
                out.push((x, y, Cell { c, fg, bg, attr }));
                for pad in 1..w {
                    out.push((x + pad, y, Cell { c: ' ', fg, bg, attr }));
                }
                x += w;
            }
            while x < end {
                out.push((x, y, Cell { c: ' ', fg, bg, attr }));
                x += 1;
            }
            out.push((end, y, Cell { c: r, fg: BORDER, bg: BG, attr: Attr::empty() }));
        };

        let rule = |n: usize| "─".repeat(n);
        let title = format!(" {} ", self.title);
        let title_bar = format!("{title}{}", rule(inner.saturating_sub(display_width(&title))));
        line(g.y, '╭', &title_bar, '╮', BORDER, BG, true);
        for i in 0..g.body {
            let y = g.y + 1 + i as u16;
            match self.rows.get(g.first + i) {
                Some(row) => {
                    let selected = g.first + i == self.selected;
                    let (fg, bg) = if selected {
                        (SEL_FG, SEL_BG)
                    } else if row.marked {
                        (MARK, BG)
                    } else if row.dim {
                        (DIM, BG)
                    } else {
                        (FG, BG)
                    };
                    line(y, '│', &format!(" {}", row.text), '│', fg, bg, selected);
                }
                None => line(y, '│', "", '│', FG, BG, false),
            }
        }
        let y = g.y + 1 + g.body as u16;
        line(y, '├', &rule(inner), '┤', BORDER, BG, false);
        line(y + 1, '│', &format!(" {}", self.footer), '│', DIM, BG, false);
        line(y + 2, '╰', &rule(inner), '╯', BORDER, BG, false);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn overlay(n: usize, selected: usize) -> ListOverlay {
        ListOverlay {
            title: "sessions".into(),
            rows: (0..n).map(|i| OverlayRow { text: format!("row {i}"), ..Default::default() }).collect(),
            selected,
            footer: "esc cancel".into(),
        }
    }

    #[test]
    fn geometry_centres_and_scrolls_to_selection() {
        let g = overlay(3, 0).geometry(100, 40).unwrap();
        assert_eq!((g.width, g.x, g.y, g.body, g.first), (40, 30, 1, 3, 0));
        // 40 rows on a 20-line screen: 9 shown, scrolled so row 30 is last.
        let g = overlay(40, 30).geometry(100, 20).unwrap();
        assert_eq!((g.body, g.first), (9, 22));
        assert!(overlay(3, 0).geometry(10, 40).is_none());
    }

    #[test]
    fn cells_fill_the_box_exactly() {
        let o = overlay(2, 1);
        let g = o.geometry(80, 24).unwrap();
        let cells = o.cells(80, 24);
        assert_eq!(cells.len(), g.width * g.height());
        let at = |x: u16, y: u16| cells.iter().find(|(cx, cy, _)| (*cx, *cy) == (x, y)).map(|c| c.2.clone()).unwrap();
        assert_eq!(at(g.x, g.y).c, '╭');
        assert_eq!(at(g.x + g.width as u16 - 1, g.y + g.height() as u16 - 1).c, '╯');
        // Row 1 is selected: " row 1" starts after the border and a space.
        let sel = at(g.x + 2, g.y + 2);
        assert_eq!((sel.c, sel.bg), ('r', SEL_BG));
        assert_eq!(at(g.x + 2, g.y + 1).bg, BG);
    }

    #[test]
    fn long_text_is_clipped_inside_the_border() {
        let mut o = overlay(1, 0);
        o.rows[0].text = "x".repeat(200);
        let cells = o.cells(60, 24);
        let g = o.geometry(60, 24).unwrap();
        let right = g.x + g.width as u16 - 1;
        assert!(cells.iter().all(|(x, _, _)| *x <= right));
        assert_eq!(cells.iter().find(|(x, y, _)| *x == right && *y == g.y + 1).unwrap().2.c, '│');
    }
}
