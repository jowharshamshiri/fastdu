//! The help window: key bindings, flag legend and about page.

use super::screen::{Role, Screen};
use super::term::Key;
use crate::cli::{PROGRAM, VERSION};

const KEYS: [(&str, &str); 19] = [
    ("up, k", "Move cursor up"),
    ("down, j", "Move cursor down"),
    ("right/enter", "Open selected directory"),
    ("left, <, h", "Open parent directory"),
    ("n", "Sort by name (ascending/descending)"),
    ("s", "Sort by size (ascending/descending)"),
    ("C", "Sort by items (ascending/descending)"),
    ("M", "Sort by mtime (-e flag)"),
    ("d", "Delete selected file or directory"),
    ("t", "Toggle dirs before files when sorting"),
    ("g", "Show percentage and/or graph"),
    ("a", "Toggle between apparent size and disk usage"),
    ("c", "Toggle display of child item counts"),
    ("m", "Toggle display of latest mtime (-e flag)"),
    ("e", "Show/hide hidden or excluded files"),
    ("i", "Show information about selected item"),
    ("r", "Check the current directory again"),
    ("b", "Spawn shell in current directory"),
    ("q", "Quit"),
];

const FLAGS: [(&str, &str); 10] = [
    ("!", "An error occurred while reading this directory"),
    (".", "An error occurred while reading a subdirectory"),
    ("<", "File or directory is excluded from the statistics"),
    ("e", "Empty directory"),
    (">", "Directory was on another filesystem"),
    ("@", "This is not a file nor a dir (symlink, socket, ...)"),
    ("^", "Excluded Linux pseudo-filesystem"),
    ("H", "Same file was already counted (hard link)"),
    ("F", "Excluded firmlink"),
    ("~", "Not checked yet: the size may be out of date"),
];

/// What the status panel says.
const PANEL: [(&str, &str); 9] = [
    ("Loading", "a cache or an imported file is being read"),
    ("Scanning", "directories are read for the first time"),
    ("Checking", "cached data or reported changes are read"),
    ("Up to date", "everything was read in this session"),
    ("Imported", "data from a file; nothing is read"),
    ("Stopped", "the directory can no longer be read"),
    ("Reading", "the directory read last"),
    ("Here", "directories left below this one (read first)"),
    ("Disk", "its file system's free space and size"),
];

const KEY_LINES: usize = 10;
const FLAG_LINES: usize = 7;

pub struct Help {
    /// 1 = keys, 2 = format, 3 = panel, 4 = about.
    page: u8,
    start: usize,
}

impl Default for Help {
    fn default() -> Help {
        Help { page: 1, start: 0 }
    }
}

impl Help {
    /// Handles a key; returns `true` when the help window should close.
    pub fn key(&mut self, key: Key) -> bool {
        match key {
            Key::Char(c @ '1'..='4') => {
                self.page = c as u8 - b'0';
                self.start = 0;
            }
            Key::Right | Key::PageDown | Key::Char('l') => {
                self.page = (self.page + 1).min(4);
                self.start = 0;
            }
            Key::Left | Key::PageUp | Key::Char('h') => {
                self.page = (self.page - 1).max(1);
                self.start = 0;
            }
            Key::Down | Key::Char(' ') | Key::Char('j') => {
                let max = match self.page {
                    1 => KEYS.len() - KEY_LINES,
                    2 => FLAGS.len() - FLAG_LINES,
                    _ => 0,
                };
                if self.start < max {
                    self.start += 1;
                }
            }
            Key::Up | Key::Char('k') => self.start = self.start.saturating_sub(1),
            _ => return true,
        }
        false
    }

    pub fn draw(&self, s: &mut Screen) {
        s.window(15, 60, &format!("{PROGRAM} help"));
        s.waddstr(13, 42, "Press ");
        s.set(Role::Key);
        s.addch('q');
        s.set(Role::Default);
        s.addstr(" to close");

        s.tab(22, self.page == 1, 1, "Keys");
        s.tab(30, self.page == 2, 2, "Format");
        s.tab(40, self.page == 3, 3, "Panel");
        s.tab(49, self.page == 4, 4, "About");

        match self.page {
            1 => {
                for (i, (key, desc)) in KEYS.iter().skip(self.start).take(KEY_LINES).enumerate() {
                    let line = 2 + i as i32;
                    s.set(Role::Key);
                    s.waddstr(line, 13 - key.len() as i32, key);
                    s.set(Role::Default);
                    s.waddstr(line, 15, desc);
                }
                if self.start != KEYS.len() - KEY_LINES {
                    s.waddstr(12, 25, "-- more --");
                }
            }
            2 => {
                s.bold(true);
                s.waddstr(2, 3, "X~ [size] [graph] [file or directory]");
                s.bold(false);
                s.waddstr(3, 4, "X and ~ are only present in the following cases:");
                for (i, (flag, desc)) in FLAGS.iter().skip(self.start).take(FLAG_LINES).enumerate()
                {
                    let line = 5 + i as i32;
                    s.set(Role::Flag);
                    s.waddstr(line, 4, flag);
                    s.set(Role::Default);
                    s.waddstr(line, 7, desc);
                }
                if self.start != FLAGS.len() - FLAG_LINES {
                    s.waddstr(12, 25, "-- more --");
                }
            }
            3 => {
                s.waddstr(2, 3, "The status panel (--panel top/bottom/left/right):");
                for (i, (word, desc)) in PANEL.iter().enumerate() {
                    let line = 4 + i as i32;
                    s.bold(true);
                    s.waddstr(line, 3, word);
                    s.bold(false);
                    s.waddstr(line, 15, desc);
                }
            }
            _ => draw_about(s),
        }
    }
}

/// Block letters spelling FDU, as (row, column, width) runs.
const LOGO: [(i32, i32, usize); 22] = [
    // F
    (0, 0, 6),
    (1, 0, 2),
    (2, 0, 5),
    (3, 0, 2),
    (4, 0, 2),
    // D
    (0, 8, 5),
    (1, 8, 2),
    (1, 13, 2),
    (2, 8, 2),
    (2, 13, 2),
    (3, 8, 2),
    (3, 13, 2),
    (4, 8, 5),
    // U
    (0, 17, 2),
    (0, 21, 2),
    (1, 17, 2),
    (1, 21, 2),
    (2, 17, 2),
    (2, 21, 2),
    (3, 17, 2),
    (3, 21, 2),
    (4, 17, 6),
];

fn draw_about(s: &mut Screen) {
    let (x, y) = (12, 3);
    s.reverse(true);
    for (r, c, w) in LOGO {
        s.waddstr(y + r, x + c, &" ".repeat(w));
    }
    s.reverse(false);
    s.waddstr(y, x + 30, "Fast");
    s.waddstr(y + 1, x + 30, "Disk");
    s.waddstr(y + 2, x + 30, "Usage");
    s.waddstr(y + 4, x + 30, VERSION);
    s.waddstr(9, 13, "An interactive disk usage analyzer");
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::ColorScheme;
    use crate::ui::screen::Theme;

    fn render(h: &Help) -> Vec<String> {
        let mut s = Screen::new(24, 80, Theme::new(ColorScheme::Off));
        h.draw(&mut s);
        (0..24).map(|r| s.row_text(r)).collect()
    }

    #[test]
    fn keys_page_scrolls_to_the_end() {
        let mut h = Help::default();
        let text = render(&h);
        assert!(text[5].contains("1:Keys") && text[5].contains("4:About"));
        assert!(text[7].contains("       up, k  Move cursor up"));
        assert!(text[17].contains("-- more --"));
        for _ in 0..20 {
            assert!(!h.key(Key::Down));
        }
        let text = render(&h);
        assert!(text[7].contains("t  Toggle dirs before files when sorting"));
        assert!(text[16].contains("q  Quit"));
        assert!(!text[17].contains("-- more --"));
    }

    #[test]
    fn page_switching_and_closing() {
        let mut h = Help::default();
        assert!(!h.key(Key::Right));
        assert!(render(&h)[10].contains("!  An error occurred while reading this directory"));
        assert!(!h.key(Key::Char('3')));
        let text = render(&h);
        assert!(text[7].contains("The status panel (--panel top/bottom/left/right):"));
        assert!(text[9].contains("Loading     a cache or an imported file is being read"));
        assert!(text[16].contains("Here        directories left below this one (read first)"));
        assert!(text[17].contains("Disk        its file system's free space and size"));
        assert!(!h.key(Key::Char('4')));
        assert!(render(&h)[8].contains("Fast"));
        assert!(!h.key(Key::Right));
        assert_eq!(h.page, 4);
        assert!(!h.key(Key::Char('h')));
        assert_eq!(h.page, 3);
        assert!(h.key(Key::Char('q')));
        assert!(h.key(Key::Other));
    }
}
