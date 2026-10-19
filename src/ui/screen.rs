//! An in-memory character grid that every view draws into. A frame is drawn
//! from scratch into a fresh [`Screen`] and then handed to the terminal, which
//! writes out only the rows that changed.

use crate::cli::ColorScheme;
use crate::format::char_width;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Color {
    #[default]
    Default,
    Black,
    Red,
    Green,
    Yellow,
    Blue,
    Magenta,
    Cyan,
    White,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Style {
    pub fg: Color,
    pub bg: Color,
    pub bold: bool,
    pub reverse: bool,
    pub dim: bool,
}

/// The semantic color roles of the interface.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Default,
    BoxTitle,
    /// Header and footer bars.
    Hd,
    /// The selected row.
    Sel,
    Num,
    NumHd,
    NumSel,
    Key,
    KeyHd,
    Dir,
    DirSel,
    Flag,
    FlagSel,
    Graph,
    GraphSel,
    /// Sizes that have not been checked yet.
    Stale,
    StaleSel,
}

impl Role {
    /// The variant of a role used on a selected row.
    pub fn selected(self, selected: bool) -> Role {
        if !selected {
            return self;
        }
        match self {
            Role::Default => Role::Sel,
            Role::Num => Role::NumSel,
            Role::Dir => Role::DirSel,
            Role::Flag => Role::FlagSel,
            Role::Graph => Role::GraphSel,
            Role::Stale => Role::StaleSel,
            other => other,
        }
    }
}

const fn st(fg: Color, bg: Color, bold: bool, reverse: bool) -> Style {
    Style {
        fg,
        bg,
        bold,
        reverse,
        dim: false,
    }
}

const fn dimmed(s: Style) -> Style {
    Style { dim: true, ..s }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Theme(ColorScheme);

impl Theme {
    pub fn new(scheme: ColorScheme) -> Theme {
        Theme(scheme)
    }

    pub fn style(&self, role: Role) -> Style {
        use Color::*;
        const D: Color = Color::Default;
        match self.0 {
            ColorScheme::Off => match role {
                Role::Default | Role::Num | Role::Dir | Role::Flag | Role::Graph => {
                    st(D, D, false, false)
                }
                Role::BoxTitle | Role::Key => st(D, D, true, false),
                Role::KeyHd => st(D, D, true, true),
                Role::Hd
                | Role::Sel
                | Role::NumHd
                | Role::NumSel
                | Role::DirSel
                | Role::FlagSel
                | Role::GraphSel => st(D, D, false, true),
                Role::Stale => dimmed(st(D, D, false, false)),
                Role::StaleSel => dimmed(st(D, D, false, true)),
            },
            ColorScheme::Dark => match role {
                Role::Default => st(D, D, false, false),
                Role::BoxTitle => st(Blue, D, true, false),
                Role::Hd => st(Black, Cyan, false, false),
                Role::Sel => st(White, Green, true, false),
                Role::Num => st(Yellow, D, true, false),
                Role::NumHd => st(Yellow, Cyan, true, false),
                Role::NumSel => st(Yellow, Green, true, false),
                Role::Key => st(Yellow, D, true, false),
                Role::KeyHd => st(Yellow, Cyan, true, false),
                Role::Dir => st(Blue, D, true, false),
                Role::DirSel => st(Blue, Green, true, false),
                Role::Flag => st(Red, D, false, false),
                Role::FlagSel => st(Red, Green, false, false),
                Role::Graph => st(Magenta, D, false, false),
                Role::GraphSel => st(Magenta, Green, false, false),
                Role::Stale => dimmed(st(D, D, false, false)),
                Role::StaleSel => dimmed(st(White, Green, false, false)),
            },
        }
    }
}

/// One character cell. A double-width character occupies its cell and the
/// following one, whose symbol is empty.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cell {
    pub sym: String,
    pub style: Style,
}

impl Cell {
    fn blank(style: Style) -> Cell {
        Cell {
            sym: " ".to_owned(),
            style,
        }
    }

    pub fn is_continuation(&self) -> bool {
        self.sym.is_empty()
    }
}

/// A rectangle of the screen: its top-left corner and size.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub row: i32,
    pub col: i32,
    pub rows: i32,
    pub cols: i32,
}

pub struct Screen {
    rows: usize,
    cols: usize,
    /// Where output goes: positions are relative to it and output outside
    /// of it is clipped.
    area: Rect,
    cells: Vec<Cell>,
    theme: Theme,
    role: Role,
    bold: bool,
    reverse: bool,
    /// Drawing position (row, column); may lie outside the grid.
    pos: (i32, i32),
    /// Origin of the most recently created window.
    origin: (i32, i32),
    /// Where the (invisible) terminal cursor is left after the frame.
    cursor: (usize, usize),
}

impl Screen {
    pub fn new(rows: usize, cols: usize, theme: Theme) -> Screen {
        Screen {
            rows,
            cols,
            area: Rect {
                row: 0,
                col: 0,
                rows: rows as i32,
                cols: cols as i32,
            },
            cells: vec![Cell::blank(Style::default()); rows * cols],
            theme,
            role: Role::Default,
            bold: false,
            reverse: false,
            pos: (0, 0),
            origin: (0, 0),
            cursor: (0, 0),
        }
    }

    /// Height of the drawing area.
    pub fn rows(&self) -> i32 {
        self.area.rows
    }

    /// Width of the drawing area.
    pub fn cols(&self) -> i32 {
        self.area.cols
    }

    /// The whole screen.
    pub fn full(&self) -> Rect {
        Rect {
            row: 0,
            col: 0,
            rows: self.rows as i32,
            cols: self.cols as i32,
        }
    }

    /// Directs output to `area`, which must lie within the screen.
    pub fn set_area(&mut self, area: Rect) {
        assert!(
            area.row >= 0
                && area.col >= 0
                && area.rows >= 0
                && area.cols >= 0
                && area.row + area.rows <= self.rows as i32
                && area.col + area.cols <= self.cols as i32,
            "drawing area {area:?} outside the screen"
        );
        self.area = area;
        self.pos = (0, 0);
        self.origin = (0, 0);
    }

    pub fn cells(&self) -> &[Cell] {
        &self.cells
    }

    pub fn row_cells(&self, row: usize) -> &[Cell] {
        &self.cells[row * self.cols..(row + 1) * self.cols]
    }

    pub fn cursor(&self) -> (usize, usize) {
        self.cursor
    }

    /// The text of one row, for tests and debugging.
    pub fn row_text(&self, row: usize) -> String {
        self.row_cells(row).iter().map(|c| c.sym.as_str()).collect()
    }

    pub fn cell(&self, row: usize, col: usize) -> &Cell {
        &self.cells[row * self.cols + col]
    }

    /// Selects the color role for subsequent output.
    pub fn set(&mut self, role: Role) {
        self.role = role;
    }

    pub fn bold(&mut self, on: bool) {
        self.bold = on;
    }

    pub fn reverse(&mut self, on: bool) {
        self.reverse = on;
    }

    pub fn style(&self) -> Style {
        let mut s = self.theme.style(self.role);
        s.bold |= self.bold;
        s.reverse |= self.reverse;
        s
    }

    pub fn mv(&mut self, row: i32, col: i32) {
        self.pos = (row, col);
    }

    pub fn set_cursor(&mut self, row: i32, col: i32) {
        if (0..self.rows()).contains(&row) && (0..self.cols()).contains(&col) {
            self.cursor = (
                (self.area.row + row) as usize,
                (self.area.col + col) as usize,
            );
        }
    }

    /// Writes a symbol of the given width at (row, col) of the area,
    /// clearing any wide character it partially overwrites.
    fn put(&mut self, row: i32, col: i32, sym: String, width: usize) {
        let style = self.style();
        let (r, c) = (
            (self.area.row + row) as usize,
            (self.area.col + col) as usize,
        );
        let idx = r * self.cols + c;
        if self.cells[idx].is_continuation() && c > 0 {
            self.cells[idx - 1] = Cell::blank(self.cells[idx - 1].style);
        }
        let end = c + width;
        if end < self.cols && self.cells[r * self.cols + end].is_continuation() {
            let s = self.cells[r * self.cols + end].style;
            self.cells[r * self.cols + end] = Cell::blank(s);
        }
        self.cells[idx] = Cell { sym, style };
        if width == 2 {
            self.cells[idx + 1] = Cell {
                sym: String::new(),
                style,
            };
        }
    }

    /// Writes text at the drawing position and advances it. Output beyond the
    /// right edge is clipped. Control characters are shown as `?`.
    pub fn addstr(&mut self, s: &str) {
        let (row, mut col) = self.pos;
        let row_visible = (0..self.rows()).contains(&row);
        for ch in s.chars() {
            let width = char_width(ch);
            if width == 0 {
                // Combining mark: attach to the preceding cell.
                if row_visible && col > 0 && col <= self.cols() {
                    let line = (self.area.row + row) as usize * self.cols;
                    let mut i = line + (self.area.col + col) as usize - 1;
                    while self.cells[i].is_continuation() && i > line {
                        i -= 1;
                    }
                    self.cells[i].sym.push(ch);
                }
                continue;
            }
            if row_visible && col >= 0 && col + width as i32 <= self.cols() {
                let sym = if ch.is_control() {
                    "?".to_owned()
                } else {
                    ch.to_string()
                };
                self.put(row, col, sym, width);
            }
            col += width as i32;
        }
        self.pos = (row, col);
    }

    pub fn addch(&mut self, ch: char) {
        let mut buf = [0u8; 4];
        self.addstr(ch.encode_utf8(&mut buf));
    }

    pub fn mvaddstr(&mut self, row: i32, col: i32, s: &str) {
        self.mv(row, col);
        self.addstr(s);
    }

    /// Draws `n` copies of `ch` rightwards from (row, col); the drawing
    /// position stays at (row, col).
    pub fn hline(&mut self, row: i32, col: i32, ch: char, n: i32) {
        for i in 0..n.max(0) {
            self.mv(row, col + i);
            self.addch(ch);
        }
        self.mv(row, col);
    }

    /// Draws `n` copies of `ch` downwards from (row, col).
    pub fn vline(&mut self, row: i32, col: i32, ch: char, n: i32) {
        for i in 0..n.max(0) {
            self.mv(row + i, col);
            self.addch(ch);
        }
        self.mv(row, col);
    }

    /// Clears a centered box of the given size, draws its border and title,
    /// and makes it the reference for the `w*` functions.
    pub fn window(&mut self, height: i32, width: i32, title: &str) {
        self.set(Role::Default);
        self.bold(false);
        self.reverse(false);
        let r = self.rows() / 2 - height / 2;
        let c = self.cols() / 2 - width / 2;
        self.origin = (r, c);
        for i in 0..height {
            self.hline(r + i, c, ' ', width);
        }
        self.mv(r, c);
        self.addch('┌');
        for _ in 0..width - 2 {
            self.addch('─');
        }
        self.addch('┐');
        self.mv(r + height - 1, c);
        self.addch('└');
        for _ in 0..width - 2 {
            self.addch('─');
        }
        self.addch('┘');
        self.vline(r + 1, c, '│', height - 2);
        self.vline(r + 1, c + width - 1, '│', height - 2);
        self.set(Role::BoxTitle);
        self.mvaddstr(r, c + 4, title);
        self.set(Role::Default);
    }

    /// Moves to a position relative to the current window.
    pub fn wmv(&mut self, row: i32, col: i32) {
        self.mv(self.origin.0 + row, self.origin.1 + col);
    }

    /// Writes text at a position relative to the current window.
    pub fn waddstr(&mut self, row: i32, col: i32, s: &str) {
        self.wmv(row, col);
        self.addstr(s);
    }

    /// Absolute coordinates of a window-relative position.
    pub fn wpos(&self, row: i32, col: i32) -> (i32, i32) {
        (self.origin.0 + row, self.origin.1 + col)
    }

    /// Draws a numbered tab label in the top border of the current window.
    pub fn tab(&mut self, col: i32, selected: bool, num: u32, label: &str) {
        self.set(if selected { Role::KeyHd } else { Role::Key });
        self.waddstr(0, col, &num.to_string());
        self.set(if selected { Role::Hd } else { Role::Default });
        self.addch(':');
        self.addstr(label);
        self.set(Role::Default);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn screen(rows: usize, cols: usize) -> Screen {
        Screen::new(rows, cols, Theme::new(ColorScheme::Off))
    }

    #[test]
    fn output_stays_inside_the_drawing_area() {
        let mut s = screen(4, 10);
        s.set_area(Rect {
            row: 1,
            col: 2,
            rows: 2,
            cols: 5,
        });
        assert_eq!((s.rows(), s.cols()), (2, 5));
        s.mvaddstr(0, 0, "abcdefgh");
        s.mvaddstr(1, 3, "xyz");
        s.mvaddstr(2, 0, "below");
        s.set_cursor(1, 1);
        assert_eq!(s.row_text(0), " ".repeat(10));
        assert_eq!(s.row_text(1), "  abcde   ");
        assert_eq!(s.row_text(2), "     xy   ");
        assert_eq!(s.row_text(3), " ".repeat(10));
        assert_eq!(s.cursor(), (2, 3));
        s.set_area(s.full());
        s.mvaddstr(3, 0, "full");
        assert_eq!(s.row_text(3), "full      ");
    }

    #[test]
    fn text_is_clipped_at_the_right_edge() {
        let mut s = screen(2, 5);
        s.mvaddstr(0, 3, "abcdef");
        assert_eq!(s.row_text(0), "   ab");
        s.mvaddstr(1, -2, "xyzw");
        assert_eq!(s.row_text(1), "zw   ");
    }

    #[test]
    fn wide_characters_take_two_cells() {
        let mut s = screen(1, 6);
        s.mvaddstr(0, 0, "日本語");
        assert_eq!(s.row_text(0), "日本語");
        assert!(s.cell(0, 1).is_continuation());
        // Overwriting the second half of a wide character blanks the first.
        s.mvaddstr(0, 1, "x");
        assert_eq!(s.row_text(0), " x本語");
        // A wide character that does not fit is not drawn.
        let mut s = screen(1, 3);
        s.mvaddstr(0, 0, "ab日");
        assert_eq!(s.row_text(0), "ab ");
    }

    #[test]
    fn control_and_combining_characters() {
        let mut s = screen(1, 6);
        s.mvaddstr(0, 0, "a\nb\u{301}c");
        assert_eq!(s.row_text(0), "a?b\u{301}c  ");
    }

    #[test]
    fn window_border_and_relative_output() {
        let mut s = screen(7, 20);
        s.window(5, 10, "T");
        s.waddstr(2, 2, "hi");
        assert_eq!(s.row_text(1), "     ┌───T────┐     ");
        assert_eq!(s.row_text(3), "     │ hi     │     ");
        assert_eq!(s.row_text(5), "     └────────┘     ");
    }

    #[test]
    fn roles_map_to_styles() {
        let mut s = Screen::new(1, 2, Theme::new(ColorScheme::Dark));
        s.set(Role::Sel);
        s.addstr("x");
        assert_eq!(s.cell(0, 0).style.bg, Color::Green);
        let mut s = screen(1, 2);
        s.set(Role::Hd);
        s.bold(true);
        s.addstr("x");
        assert!(s.cell(0, 0).style.reverse && s.cell(0, 0).style.bold);
    }
}
