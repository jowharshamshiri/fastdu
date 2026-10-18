//! Small windows drawn on top of the browser, and the scan feedback.

use super::ViewOptions;
use super::browser::print_size;
use super::screen::{Role, Screen};
use super::term::Key;
use crate::cli::PROGRAM;
use crate::format::{NumberFormat, crop, display_bytes, pad_right};

/// Minimum terminal size; smaller terminals get a warning first.
pub const MIN_ROWS: usize = 17;
pub const MIN_COLS: usize = 60;

pub fn draw_quit(s: &mut Screen) {
    s.window(4, 30, &format!("{PROGRAM} confirm quit"));
    s.waddstr(2, 2, "Really quit? (y/N)");
}

pub fn draw_too_small(s: &mut Screen) {
    s.mvaddstr(0, 0, "Warning: terminal too small,");
    s.mvaddstr(1, 1, "please either resize your terminal,");
    s.mvaddstr(2, 1, "press i to ignore, or press q to quit.");
}

/// Plain text lines on an otherwise empty screen (shell errors).
pub fn draw_text(s: &mut Screen, lines: &[String]) {
    for (i, line) in lines.iter().enumerate() {
        s.mvaddstr(i as i32, 0, line);
    }
}

/// A row of options, the selected one in reverse video.
fn draw_options(s: &mut Screen, line: i32, options: &[(i32, &str)], selected: usize) {
    for (i, &(col, label)) in options.iter().enumerate() {
        s.reverse(i == selected);
        s.waddstr(line, col, label);
        s.reverse(false);
    }
}

/// The state of a three-option selection after a key press.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Choice {
    /// Still choosing.
    Pending,
    /// Enter was pressed on this option.
    Chosen(usize),
    /// `q` was pressed.
    Cancelled,
}

/// Left/right selection among three options.
pub fn choose(selected: &mut usize, key: Key) -> Choice {
    match key {
        Key::Left | Key::Char('h') => *selected = selected.saturating_sub(1),
        Key::Right | Key::Char('l') => *selected = (*selected + 1).min(2),
        Key::Enter => return Choice::Chosen(*selected),
        Key::Char('q') => return Choice::Cancelled,
        _ => {}
    }
    Choice::Pending
}

pub const CONFIRM_YES: usize = 0;
pub const CONFIRM_NO: usize = 1;
pub const CONFIRM_DONT_ASK: usize = 2;

pub fn draw_delete_confirm(
    s: &mut Screen,
    name: &[u8],
    is_dir_with_contents: bool,
    selected: usize,
) {
    s.window(6, 60, "Confirm delete");
    let name = display_bytes(name);
    let end = if is_dir_with_contents { ' ' } else { '?' };
    s.waddstr(
        1,
        2,
        &format!(
            "Are you sure you want to delete \"{}\"{end}",
            crop(&name, 21)
        ),
    );
    if is_dir_with_contents {
        s.waddstr(2, 18, "and all of its contents?");
    }
    draw_options(
        s,
        4,
        &[(15, "yes"), (24, "no"), (31, "don't ask me again")],
        selected,
    );
    let col = [15, 24, 31][selected];
    let (r, c) = s.wpos(4, col);
    s.set_cursor(r, c);
}

pub fn draw_delete_progress(s: &mut Screen, path: &[u8]) {
    s.window(6, 60, "Deleting...");
    s.waddstr(1, 2, &crop(&display_bytes(path), 47));
    s.waddstr(4, 41, "Press ");
    s.set(Role::Key);
    s.addch('q');
    s.set(Role::Default);
    s.addstr(" to abort");
}

pub const FAILED_ABORT: usize = 0;
pub const FAILED_IGNORE: usize = 1;
pub const FAILED_IGNORE_ALL: usize = 2;

pub fn draw_delete_error(s: &mut Screen, path: &[u8], error: &str, selected: usize) {
    s.window(6, 60, "Error!");
    s.waddstr(
        1,
        2,
        &format!("Can't delete {}:", crop(&display_bytes(path), 42)),
    );
    s.waddstr(2, 4, error);
    draw_options(
        s,
        4,
        &[(14, "abort"), (23, "ignore"), (33, "ignore all")],
        selected,
    );
}

/// State of the scan/import feedback.
#[derive(Debug, Default)]
pub struct ScanView {
    /// Importing a file rather than scanning.
    pub loading: bool,
    pub current: Vec<u8>,
    pub last_error: Option<Vec<u8>>,
    pub items: u64,
    /// Total size so far, or 0 when not tracked (exports).
    pub size: u64,
    /// The first `q` was pressed with `--confirm-quit`.
    pub confirm_abort: bool,
    anim: usize,
}

impl ScanView {
    pub fn new(loading: bool) -> ScanView {
        ScanView {
            loading,
            ..ScanView::default()
        }
    }

    fn title(&self) -> &'static str {
        if self.loading {
            "Loading..."
        } else {
            "Scanning..."
        }
    }

    /// Handles a key while scanning; returns whether to abort.
    pub fn key(&mut self, key: Key, confirm_quit: bool) -> bool {
        if confirm_quit && self.confirm_abort {
            if matches!(key, Key::Char('y' | 'Y')) {
                return true;
            }
            self.confirm_abort = false;
            return false;
        }
        if key == Key::Char('q') {
            if confirm_quit {
                self.confirm_abort = true;
                return false;
            }
            return true;
        }
        false
    }

    /// The progress window. Each call advances the animation when the
    /// screen is updated at least once a second.
    pub fn draw(&mut self, s: &mut Screen, opts: &ViewOptions) {
        let width = s.cols() - 5;
        let title = self.title();
        s.window(10, width, title);
        s.waddstr(2, 2, "Total items: ");
        s.set(Role::Num);
        s.addstr(&format!("{:<9}", self.items));
        if self.size != 0 {
            s.set(Role::Default);
            s.waddstr(2, 24, "size: ");
            print_size(s, opts, Role::Default, self.size);
        }
        s.set(Role::Default);
        let current = display_bytes(&self.current);
        s.waddstr(
            3,
            2,
            &format!(
                "Current item: {}",
                crop(&current, (width - 18).max(0) as usize)
            ),
        );
        if self.confirm_abort {
            s.waddstr(8, width - 26, "Press ");
            s.set(Role::Key);
            s.addch('y');
            s.set(Role::Default);
            s.addstr(" to confirm abort");
        } else {
            s.waddstr(8, width - 18, "Press ");
            s.set(Role::Key);
            s.addch('q');
            s.set(Role::Default);
            s.addstr(" to abort");
        }

        if let Some(err) = &self.last_error {
            s.bold(true);
            s.waddstr(5, 2, "Warning:");
            s.bold(false);
            let err = display_bytes(err);
            let shown = crop(&err, (width - 28).max(0) as usize);
            s.waddstr(5, 11, &format!("error scanning {}", pad_right(&shown, 32)));
            s.waddstr(6, 3, "some directory sizes may not be correct");
        }

        let len = title.len();
        let text = if opts.update_delay.as_millis() <= 1000 {
            self.anim += 1;
            if self.anim == len * 2 {
                self.anim = 0;
            }
            title
                .char_indices()
                .map(|(i, c)| {
                    let shown = if self.anim < len {
                        i <= self.anim
                    } else {
                        i > self.anim - len
                    };
                    if shown { c } else { ' ' }
                })
                .collect()
        } else {
            title.to_owned()
        };
        s.waddstr(8, 3, &text);
    }

    /// The single status line of `-1`, without the leading carriage return.
    pub fn status_line(&self, fmt: &NumberFormat) -> String {
        let current = display_bytes(&self.current);
        if self.size != 0 {
            let (v, unit) = fmt.scale(self.size);
            format!(
                "{} {:>8} files /{v:5.1} {unit}",
                pad_right(&crop(&current, 55), 55),
                self.items
            )
        } else {
            format!(
                "{} {:>8} files",
                pad_right(&crop(&current, 65), 65),
                self.items
            )
        }
    }
}

/// The window shown when a scan or import failed fatally.
pub fn draw_scan_error(s: &mut Screen, path: &[u8], message: &str) {
    let width = s.cols() - 5;
    s.window(7, width, "Error!");
    s.bold(true);
    s.waddstr(2, 2, "Error:");
    s.bold(false);
    let path = display_bytes(path);
    s.waddstr(
        2,
        9,
        &format!(
            "could not open {}",
            crop(&path, (width - 26).max(0) as usize)
        ),
    );
    s.waddstr(3, 4, &crop(message, (width - 8).max(0) as usize));
    s.waddstr(5, width - 30, "press any key to continue...");
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::{ColorScheme, ReadOnly};
    use crate::ui::screen::Theme;
    use std::time::Duration;

    fn opts(delay: u64) -> ViewOptions {
        ViewOptions {
            fmt: NumberFormat {
                si: false,
                thousands_sep: '.',
            },
            extended: false,
            read_only: ReadOnly::Off,
            imported: false,
            confirm_quit: false,
            update_delay: Duration::from_millis(delay),
        }
    }

    fn screen() -> Screen {
        Screen::new(24, 80, Theme::new(ColorScheme::Off))
    }

    #[test]
    fn progress_window_contents() {
        let mut v = ScanView::new(false);
        v.items = 1234;
        v.size = 5 * 1024 * 1024;
        v.current = b"/home/user/some/file".to_vec();
        v.last_error = Some(b"/home/user/locked".to_vec());
        let mut s = screen();
        v.draw(&mut s, &opts(100));
        let rows: Vec<String> = (0..24).map(|r| s.row_text(r)).collect();
        assert!(rows[7].contains("Scanning..."));
        assert!(rows[9].contains("Total items: 1234     size:   5.0 MiB"));
        assert!(rows[10].contains("Current item: /home/user/some/file"));
        assert!(rows[12].contains("Warning: error scanning /home/user/locked"));
        assert!(rows[13].contains("some directory sizes may not be correct"));
        assert!(rows[15].contains("Press q to abort"));
        // First frame of the animation shows two letters.
        assert!(rows[15].contains("│  Sc "));
    }

    #[test]
    fn animation_cycles_and_quiet_mode_is_static() {
        let mut v = ScanView::new(true);
        let mut s = screen();
        let o = opts(100);
        let frames: Vec<String> = (0..20)
            .map(|_| {
                v.draw(&mut s, &o);
                s.row_text(15)[3..20].to_owned()
            })
            .collect();
        assert!(frames[0].contains("Lo        "));
        assert!(frames[8].contains("Loading..."));
        assert!(frames[9].contains(" oading..."));
        assert!(frames[18].contains("          "));
        assert!(frames[19].contains("L         "));
        let mut s = screen();
        ScanView::new(true).draw(&mut s, &opts(2000));
        assert!(s.row_text(15).contains("Loading..."));
    }

    #[test]
    fn abort_keys_with_confirmation() {
        let mut v = ScanView::new(false);
        assert!(v.key(Key::Char('q'), false));
        assert!(!v.key(Key::Char('q'), true));
        assert!(v.confirm_abort);
        assert!(!v.key(Key::Char('n'), true));
        assert!(!v.confirm_abort);
        assert!(!v.key(Key::Char('q'), true));
        assert!(v.key(Key::Char('Y'), true));
    }

    #[test]
    fn status_line_formats() {
        let mut v = ScanView::new(false);
        v.current = b"/x".to_vec();
        v.items = 42;
        let fmt = NumberFormat {
            si: false,
            thousands_sep: '.',
        };
        assert_eq!(
            v.status_line(&fmt),
            format!("/x{} {:>8} files", " ".repeat(63), 42)
        );
        v.size = 2048;
        assert_eq!(
            v.status_line(&fmt),
            format!("/x{} {:>8} files /  2.0 KiB", " ".repeat(53), 42)
        );
    }

    #[test]
    fn delete_dialogs() {
        let mut s = screen();
        draw_delete_confirm(&mut s, b"photos", true, CONFIRM_NO);
        let row = s.row_text(10);
        assert!(row.contains("Are you sure you want to delete \"photos\" "));
        assert!(s.row_text(11).contains("and all of its contents?"));
        let (r, c) = s.cursor();
        assert_eq!(r, 13);
        let chars: Vec<char> = s.row_text(13).chars().collect();
        assert_eq!(chars[c..c + 2].iter().collect::<String>(), "no");
        assert!(s.cell(13, c).style.reverse);

        let mut s = screen();
        draw_delete_confirm(&mut s, b"file.txt", false, CONFIRM_YES);
        assert!(s.row_text(10).contains("delete \"file.txt\"?"));

        let mut s = screen();
        draw_delete_error(&mut s, b"/a/b", "Permission denied", FAILED_IGNORE);
        assert!(s.row_text(10).contains("Can't delete /a/b:"));
        assert!(s.row_text(11).contains("Permission denied"));
    }

    #[test]
    fn option_selection() {
        let mut sel = CONFIRM_NO;
        assert_eq!(choose(&mut sel, Key::Right), Choice::Pending);
        assert_eq!(choose(&mut sel, Key::Right), Choice::Pending);
        assert_eq!(sel, 2);
        assert_eq!(choose(&mut sel, Key::Char('h')), Choice::Pending);
        assert_eq!(choose(&mut sel, Key::Char('x')), Choice::Pending);
        assert_eq!(choose(&mut sel, Key::Enter), Choice::Chosen(1));
        assert_eq!(choose(&mut sel, Key::Char('q')), Choice::Cancelled);
    }
}
