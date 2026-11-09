//! The status panel next to the browser: what is going on (loading,
//! scanning, checking, up to date), the directory read last, how much is
//! left below the directory on screen (which is read first), how changes
//! are watched, and the size and free space of the file system holding the
//! directory on screen.

use super::ViewOptions;
use super::screen::{Rect, Role, Screen};
use crate::cli::PanelSide;
use crate::format::{char_width, crop, display_bytes, str_width, wrap_words};

/// Height of the panel at the top or bottom: four lines and a rule.
pub const BAR_ROWS: i32 = 5;

/// Width of the panel at a side of a screen `cols` wide, rule included.
fn side_width(cols: i32) -> i32 {
    (cols / 4).clamp(24, 40).min(cols / 2)
}

/// Splits the screen into the browser's area and the panel's.
pub fn layout(full: Rect, side: PanelSide) -> (Rect, Rect) {
    let Rect { rows, cols, .. } = full;
    match side {
        PanelSide::Top | PanelSide::Bottom => {
            let bar = BAR_ROWS.min(rows);
            let browser_rows = rows - bar;
            let (browser_row, bar_row) = match side {
                PanelSide::Top => (bar, 0),
                _ => (0, browser_rows),
            };
            (
                Rect {
                    row: browser_row,
                    col: 0,
                    rows: browser_rows,
                    cols,
                },
                Rect {
                    row: bar_row,
                    col: 0,
                    rows: bar,
                    cols,
                },
            )
        }
        PanelSide::Left | PanelSide::Right => {
            let width = side_width(cols);
            let browser_cols = cols - width;
            let (browser_col, panel_col) = match side {
                PanelSide::Left => (width, 0),
                _ => (0, browser_cols),
            };
            (
                Rect {
                    row: 0,
                    col: browser_col,
                    rows,
                    cols: browser_cols,
                },
                Rect {
                    row: 0,
                    col: panel_col,
                    rows,
                    cols: width,
                },
            )
        }
    }
}

/// What is happening to the tree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Activity {
    /// Data is being loaded from `source` (the cache, or a file).
    Loading { source: String },
    /// Directories are being read for the first time.
    Scanning,
    /// Cached data or reported changes are being checked.
    Checking,
    /// Everything has been read in this session.
    Current,
    /// The data came from `source`; nothing is read.
    Imported { source: String },
    /// Reading stopped for the given reason.
    Stopped(String),
}

/// The file system holding the directory on screen.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Disk {
    /// Nothing to tell: the data is imported (it may not be of this
    /// system), or the file system is still being asked.
    Unknown,
    /// Its size and the space available to the user, in bytes.
    Space { size: u64, free: u64 },
    /// Asking failed, for this reason.
    Failed(String),
}

impl Disk {
    fn text(&self, opts: &ViewOptions) -> String {
        let size = |bytes| {
            let (v, unit) = opts.fmt.scale(bytes);
            format!("{v:.1} {}", unit.trim_start())
        };
        match self {
            Disk::Unknown => "-".to_owned(),
            Disk::Space { size: total, free } => {
                format!("{} free of {}", size(*free), size(*total))
            }
            Disk::Failed(why) => format!("unknown: {why}"),
        }
    }
}

/// Everything the panel shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Status {
    pub activity: Activity,
    /// Items in the tree.
    pub items: u64,
    /// Directories still to read.
    pub pending: u32,
    /// Of those, the ones below the directory on screen.
    pub here: u32,
    /// The directory (or, while loading, the item) handled last.
    pub current: Option<Vec<u8>>,
    /// How changes are noticed.
    pub watching: String,
    pub disk: Disk,
}

impl Status {
    fn title(&self) -> &'static str {
        match self.activity {
            Activity::Loading { .. } => "Loading",
            Activity::Scanning => "Scanning",
            Activity::Checking => "Checking",
            Activity::Current => "Up to date",
            Activity::Imported { .. } => "Imported",
            Activity::Stopped(_) => "Stopped",
        }
    }

    fn summary(&self, opts: &ViewOptions) -> String {
        let items = count(opts, self.items, "item", "items");
        let dirs = count(opts, u64::from(self.pending), "directory", "directories");
        match &self.activity {
            Activity::Loading { source } | Activity::Imported { source } => {
                format!("{source}, {items}")
            }
            Activity::Scanning => format!("{items}, {dirs} to read"),
            Activity::Checking => format!("{dirs} to check, {items}"),
            Activity::Current => items,
            Activity::Stopped(why) => why.clone(),
        }
    }

    fn reading(&self) -> String {
        match &self.current {
            Some(path) => display_bytes(path).into_owned(),
            None => "-".to_owned(),
        }
    }

    fn here(&self, opts: &ViewOptions) -> String {
        match self.activity {
            Activity::Scanning | Activity::Checking if self.here > 0 => format!(
                "{} to go, read first",
                count(opts, u64::from(self.here), "directory", "directories")
            ),
            Activity::Scanning | Activity::Checking | Activity::Current => {
                "everything below is read".to_owned()
            }
            Activity::Loading { .. } => "loading".to_owned(),
            Activity::Imported { .. } | Activity::Stopped(_) => "-".to_owned(),
        }
    }
}

/// `n` and the noun that goes with it.
fn count(opts: &ViewOptions, n: u64, one: &str, more: &str) -> String {
    format!("{} {}", opts.fmt.full(n), if n == 1 { one } else { more })
}

/// Splits `text` into lines of at most `width` columns. Text longer than
/// `max` lines loses its start (the end of a path says most), which is
/// marked with `...`.
fn wrap(text: &str, width: usize, max: usize) -> Vec<String> {
    let width = width.max(4);
    let room = width * max;
    let text = if str_width(text) > room {
        let mut tail: Vec<char> = Vec::new();
        let mut used = 3;
        for c in text.chars().rev() {
            if used + char_width(c) > room {
                break;
            }
            used += char_width(c);
            tail.push(c);
        }
        format!("...{}", tail.into_iter().rev().collect::<String>())
    } else {
        text.to_owned()
    };
    let mut lines = vec![String::new()];
    let mut used = 0;
    for c in text.chars() {
        let w = char_width(c);
        if used + w > width {
            lines.push(String::new());
            used = 0;
        }
        lines.last_mut().expect("never empty").push(c);
        used += w;
    }
    lines
}

/// Draws the panel into the screen's current area, which `layout` gave it.
pub fn draw(s: &mut Screen, side: PanelSide, status: &Status, opts: &ViewOptions) {
    let (rows, cols) = (s.rows(), s.cols());
    s.set(Role::Default);
    for r in 0..rows {
        s.hline(r, 0, ' ', cols);
    }
    match side {
        PanelSide::Top | PanelSide::Bottom => {
            let (rule, first) = match side {
                PanelSide::Top => (rows - 1, 0),
                _ => (0, 1),
            };
            s.hline(rule, 0, '─', cols);
            let label_width = 12;
            let value_width = (cols - label_width - 2).max(0) as usize;

            // The activity and its summary.
            s.set(Role::BoxTitle);
            s.mvaddstr(first, 1, status.title());
            s.set(Role::Default);
            s.mvaddstr(
                first,
                label_width + 1,
                &crop(&status.summary(opts), value_width),
            );

            // The directory read last; paths keep their end.
            s.bold(true);
            s.mvaddstr(first + 1, 1, "Reading");
            s.bold(false);
            let reading = wrap(&status.reading(), value_width, 1).remove(0);
            s.mvaddstr(first + 1, label_width + 1, &reading);

            // The directory on screen and, at the right, the watching.
            let here = status.here(opts);
            let watching = format!("watching: {}", status.watching);
            s.bold(true);
            s.mvaddstr(first + 2, 1, "Here");
            s.bold(false);
            s.mvaddstr(first + 2, label_width + 1, &crop(&here, value_width));
            let right = cols - 1 - str_width(&watching) as i32;
            if right > label_width + 1 + str_width(&here) as i32 + 2 {
                s.mvaddstr(first + 2, right, &watching);
            }

            // The file system of the directory on screen.
            s.bold(true);
            s.mvaddstr(first + 3, 1, "Disk");
            s.bold(false);
            s.mvaddstr(
                first + 3,
                label_width + 1,
                &crop(&status.disk.text(opts), value_width),
            );
        }
        PanelSide::Left | PanelSide::Right => {
            let (rule, left) = match side {
                PanelSide::Left => (cols - 1, 1),
                _ => (0, 2),
            };
            s.vline(0, rule, '│', rows);
            let width = (cols - 3).max(0) as usize;
            let mut row = 0;
            s.set(Role::BoxTitle);
            s.mvaddstr(row, left, status.title());
            s.set(Role::Default);
            row += 1;
            for line in wrap_words(&status.summary(opts), width, 3) {
                s.mvaddstr(row, left, &line);
                row += 1;
            }
            // Paths wrap anywhere and keep their end, text wraps at words.
            let sections = [
                ("Reading", wrap(&status.reading(), width, 4)),
                ("Here", wrap_words(&status.here(opts), width, 2)),
                ("Disk", wrap_words(&status.disk.text(opts), width, 2)),
                ("Watching", wrap_words(&status.watching, width, 2)),
            ];
            for (label, lines) in sections {
                row += 1;
                s.bold(true);
                s.mvaddstr(row, left, label);
                s.bold(false);
                row += 1;
                for line in lines {
                    s.mvaddstr(row, left, &line);
                    row += 1;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::{ColorScheme, ReadOnly};
    use crate::format::NumberFormat;
    use crate::ui::screen::Theme;
    use std::time::Duration;

    fn opts() -> ViewOptions {
        ViewOptions {
            fmt: NumberFormat {
                si: false,
                thousands_sep: ',',
            },
            extended: false,
            read_only: ReadOnly::Off,
            imported: false,
            confirm_quit: false,
            update_delay: Duration::from_millis(100),
        }
    }

    fn status() -> Status {
        Status {
            activity: Activity::Scanning,
            items: 12_345,
            pending: 678,
            here: 9,
            current: Some(b"/home/user/projects/fastdu/target/debug/deps".to_vec()),
            watching: "whole file system".to_owned(),
            disk: Disk::Space {
                size: 500 << 30,
                free: 123_456 << 20,
            },
        }
    }

    fn render(side: PanelSide, status: &Status, rows: usize, cols: usize) -> Vec<String> {
        let mut s = Screen::new(rows, cols, Theme::new(ColorScheme::Off));
        let (_, area) = layout(s.full(), side);
        s.set_area(area);
        draw(&mut s, side, status, &opts());
        (0..rows)
            .map(|r| s.row_text(r).trim_end().to_owned())
            .collect()
    }

    #[test]
    fn layout_puts_the_panel_on_the_chosen_side() {
        let full = Rect {
            row: 0,
            col: 0,
            rows: 24,
            cols: 80,
        };
        let r = |row, col, rows, cols| Rect {
            row,
            col,
            rows,
            cols,
        };
        assert_eq!(
            layout(full, PanelSide::Bottom),
            (r(0, 0, 19, 80), r(19, 0, 5, 80))
        );
        assert_eq!(
            layout(full, PanelSide::Top),
            (r(5, 0, 19, 80), r(0, 0, 5, 80))
        );
        assert_eq!(
            layout(full, PanelSide::Left),
            (r(0, 24, 24, 56), r(0, 0, 24, 24))
        );
        assert_eq!(
            layout(full, PanelSide::Right),
            (r(0, 0, 24, 56), r(0, 56, 24, 24))
        );
        // Wide screens give the side panel more room, up to a limit.
        let wide = Rect { cols: 200, ..full };
        assert_eq!(layout(wide, PanelSide::Right).1.cols, 40);
    }

    #[test]
    fn bottom_panel_lines() {
        let rows = render(PanelSide::Bottom, &status(), 24, 80);
        assert_eq!(rows[19], "─".repeat(80));
        assert_eq!(
            rows[20],
            " Scanning    12,345 items, 678 directories to read"
        );
        assert_eq!(
            rows[21],
            " Reading     /home/user/projects/fastdu/target/debug/deps"
        );
        assert!(rows[22].starts_with(" Here        9 directories to go, read first"));
        assert!(rows[22].ends_with("watching: whole file system"));
        assert_eq!(rows[23], " Disk        120.6 GiB free of 500.0 GiB");
        // At the top, the rule is below the text.
        let rows = render(PanelSide::Top, &status(), 24, 80);
        assert!(rows[0].starts_with(" Scanning"));
        assert_eq!(rows[3], " Disk        120.6 GiB free of 500.0 GiB");
        assert_eq!(rows[4], "─".repeat(80));
    }

    #[test]
    fn long_paths_keep_their_end() {
        let mut st = status();
        st.current = Some(format!("/{}/end", "x".repeat(100)).into_bytes());
        let rows = render(PanelSide::Bottom, &st, 24, 60);
        assert!(rows[21].starts_with(" Reading     ..."));
        assert!(rows[21].ends_with("xxx/end"));
        assert_eq!(str_width(&rows[21]), 59);
    }

    #[test]
    fn side_panel_stacks_the_sections() {
        let rows = render(PanelSide::Left, &status(), 24, 80);
        let col: Vec<String> = rows.iter().map(|r| r.chars().take(24).collect()).collect();
        assert_eq!(col[0].trim_end(), " Scanning              │");
        assert!(col[1].starts_with(" 12,345 items, 678"));
        assert!(col.iter().any(|l| l.starts_with(" Reading")));
        // The wrapped path, read back in one piece.
        let text: String = col
            .iter()
            .map(|l| l.trim_end_matches(['│', ' ']).trim_start())
            .collect();
        assert!(text.contains("projects/fastdu/target/debug/deps"), "{text}");
        assert!(col.iter().any(|l| l.starts_with(" Watching")));
        let disk = col.iter().position(|l| l.starts_with(" Disk ")).unwrap();
        assert_eq!(col[disk + 1].trim_end(), " 120.6 GiB free of     │");
        assert_eq!(col[disk + 2].trim_end(), " 500.0 GiB             │");
        // The rule faces the browser.
        let rows = render(PanelSide::Right, &status(), 24, 80);
        assert!(rows.iter().all(|r| r.chars().nth(56) == Some('│')));
    }

    #[test]
    fn activities_read_naturally() {
        let mut st = status();
        st.activity = Activity::Current;
        st.pending = 0;
        st.here = 0;
        let rows = render(PanelSide::Bottom, &st, 24, 80);
        assert!(rows[20].starts_with(" Up to date  12,345 items"));
        assert!(rows[22].starts_with(" Here        everything below is read  "));
        st.activity = Activity::Loading {
            source: "cache".to_owned(),
        };
        let rows = render(PanelSide::Bottom, &st, 24, 80);
        assert!(rows[20].starts_with(" Loading     cache, 12,345 items"));
    }

    #[test]
    fn the_disk_line_says_what_is_known() {
        let mut st = status();
        // Sizes follow the number format.
        let rows = render(PanelSide::Bottom, &st, 24, 80);
        assert_eq!(rows[23], " Disk        120.6 GiB free of 500.0 GiB");
        st.disk = Disk::Space {
            size: 4096 * 1000,
            free: 0,
        };
        let rows = render(PanelSide::Bottom, &st, 24, 80);
        assert_eq!(rows[23], " Disk        0.0 B free of 3.9 MiB");
        st.disk = Disk::Unknown;
        let rows = render(PanelSide::Bottom, &st, 24, 80);
        assert_eq!(rows[23], " Disk        -");
        st.disk = Disk::Failed("No such file or directory".to_owned());
        let rows = render(PanelSide::Bottom, &st, 24, 80);
        assert_eq!(rows[23], " Disk        unknown: No such file or directory");
    }

    #[test]
    fn wrapping() {
        assert_eq!(wrap("abcdefgh", 4, 3), ["abcd", "efgh"]);
        assert_eq!(wrap("abcdefghijkl", 4, 2), ["...h", "ijkl"]);
        assert_eq!(wrap("", 10, 2), [""]);
    }
}
