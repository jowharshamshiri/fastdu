//! The file browser: drawing of the listing and handling of its keys.

use super::ViewOptions;
use super::dirlist::{DirList, Row, Sort, SortCol, TopHint};
use super::screen::{Role, Screen};
use super::term::Key;
use crate::cli::{PROGRAM, ReadOnly, VERSION};
use crate::format::{crop, display_bytes, fmt_mode, fmt_mtime, wrap_words};
use crate::model::{Flags, Node, NodeId, Tree};
use std::collections::VecDeque;

/// What the application must do after a key press in the browser.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    None,
    Quit,
    ConfirmQuit,
    Help,
    Refresh(NodeId),
    Delete {
        target: NodeId,
        /// The row to select once the target is gone.
        next: Option<NodeId>,
    },
    Shell(NodeId),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Graph {
    None,
    Bar,
    Percent,
    Both,
}

#[derive(Default)]
struct Info {
    show: bool,
    /// 0 = item information, 1 = other hard links.
    page: u8,
    /// First hard link shown on the links page.
    start: usize,
}

pub struct Browser {
    pub list: DirList,
    graph: Graph,
    show_asize: bool,
    show_items: bool,
    show_mtime: bool,
    info: Info,
    /// Messages waiting to be read, the one shown first.
    messages: VecDeque<String>,
    /// When the cache the tree was loaded from was written.
    cached_since: Option<u64>,
    /// Height of the screen last drawn on.
    screen_rows: i32,
}

impl Default for Browser {
    fn default() -> Browser {
        Browser {
            list: DirList::default(),
            graph: Graph::Bar,
            show_asize: false,
            show_items: false,
            show_mtime: false,
            info: Info::default(),
            messages: VecDeque::new(),
            cached_since: None,
            screen_rows: 0,
        }
    }
}

/// The flag character in front of an item.
fn flag_char(node: &Node) -> char {
    let f = node.flags();
    if f.contains(Flags::EXL) {
        '<'
    } else if f.contains(Flags::ERR) {
        '!'
    } else if f.contains(Flags::SERR) {
        '.'
    } else if f.contains(Flags::OTHFS) {
        '>'
    } else if f.contains(Flags::KERNFS) {
        '^'
    } else if f.contains(Flags::FRMLNK) {
        'F'
    } else if f.contains(Flags::HLNKC) {
        'H'
    } else if !f.intersects(Flags::FILE | Flags::DIR) {
        '@'
    } else if node.is_dir() && !node.has_children() {
        'e'
    } else {
        ' '
    }
}

/// Draws a size as `xxx.x UNIT`, with the number in the number color of
/// `role` and the unit in `role`. Sizes not checked yet are drawn all in
/// the stale color.
pub fn print_size(s: &mut Screen, opts: &ViewOptions, role: Role, bytes: u64) {
    let (v, unit) = opts.fmt.scale(bytes);
    s.set(match role {
        Role::Hd => Role::NumHd,
        Role::Sel => Role::NumSel,
        Role::Stale | Role::StaleSel => role,
        _ => Role::Num,
    });
    s.addstr(&format!("{v:5.1}"));
    s.set(role);
    s.addch(' ');
    s.addstr(unit);
}

impl Browser {
    /// Starts browsing `dir`.
    pub fn open(&mut self, tree: &mut Tree, dir: NodeId) {
        self.list.open(tree, dir);
    }

    /// Stops browsing: the tree is about to be emptied.
    pub fn close(&mut self) {
        self.list.close();
        self.info = Info::default();
    }

    /// Shows a message until a key is pressed (after earlier messages).
    pub fn show_message(&mut self, msg: impl Into<String>) {
        self.messages.push_back(msg.into());
    }

    /// Whether a message is shown.
    pub fn has_message(&self) -> bool {
        !self.messages.is_empty()
    }

    /// Records that the tree was loaded from a cache written at `time`.
    pub fn set_cached_since(&mut self, time: u64) {
        self.cached_since = Some(time);
    }

    /// The directories among the rows on screen (as last drawn), top to
    /// bottom.
    pub fn visible_dirs(&self, tree: &Tree) -> Vec<NodeId> {
        self.list
            .visible_rows((self.screen_rows - 3).max(0) as usize)
            .iter()
            .filter_map(|&r| match r {
                Row::Node(id) if tree[id].is_dir() => Some(id),
                _ => None,
            })
            .collect()
    }

    fn reset_info(&mut self) {
        self.info = Info::default();
    }

    fn sort_by(&mut self, tree: &mut Tree, col: SortCol, default_desc: bool, rows: i32) {
        let cur = self.list.sort();
        let desc = if cur.col == col {
            !cur.desc
        } else {
            default_desc
        };
        self.list.set_sort(tree, Sort { col, desc, ..cur }, rows);
        self.info.show = false;
    }

    /// Handles a key press. `rows` is the current screen height.
    pub fn key(&mut self, tree: &mut Tree, key: Key, rows: i32, opts: &ViewOptions) -> Action {
        if self.messages.pop_front().is_some() {
            return Action::None;
        }
        let sel = self.list.selected();
        let links = match sel {
            Some(Row::Node(id)) => tree.other_links(id).len(),
            _ => 0,
        };
        let action = if self.info.show && sel.is_some() && self.info_key(key, links) {
            Action::None
        } else {
            self.browse_key(tree, key, rows, opts, sel)
        };

        let sel = self.list.selected();
        match sel {
            Some(Row::Node(id)) if self.info.show => {
                if tree.other_links(id).is_empty() {
                    self.info.page = 0;
                    self.info.start = 0;
                }
            }
            _ => self.reset_info(),
        }
        action
    }

    /// Keys that the info window takes over. Returns whether it did.
    fn info_key(&mut self, key: Key, links: usize) -> bool {
        match key {
            Key::Char('1') => {
                self.info.page = 0;
                false
            }
            Key::Char('2') => {
                if links > 0 {
                    self.info.page = 1;
                }
                false
            }
            Key::Right | Key::Char('l') if links > 0 => {
                self.info.page = 1;
                true
            }
            Key::Left | Key::Char('h') if links > 0 => {
                self.info.page = 0;
                true
            }
            Key::Up | Key::Char('k') if links > 0 && self.info.page == 1 => {
                self.info.start = self.info.start.saturating_sub(1);
                true
            }
            Key::Down | Key::Char('j') | Key::Char(' ') if links > 0 && self.info.page == 1 => {
                if links > self.info.start + 6 {
                    self.info.start += 1;
                }
                true
            }
            _ => false,
        }
    }

    fn move_cursor(&mut self, tree: &mut Tree, offset: i64, hint: TopHint, rows: i32) {
        self.list.move_by(tree, offset);
        self.list.top(hint, rows);
        self.info.start = 0;
    }

    fn browse_key(
        &mut self,
        tree: &mut Tree,
        key: Key,
        rows: i32,
        opts: &ViewOptions,
        sel: Option<Row>,
    ) -> Action {
        let page = i64::from(rows - 3);
        match key {
            Key::Up | Key::Char('k') => self.move_cursor(tree, -1, TopHint::Up, rows),
            Key::Down | Key::Char('j') => self.move_cursor(tree, 1, TopHint::Down, rows),
            Key::Home => {
                self.list.move_by(tree, i64::MIN);
                self.list.top(TopHint::Keep, rows);
                self.info.start = 0;
            }
            Key::End => self.move_cursor(tree, 1 << 30, TopHint::Down, rows),
            Key::PageUp => self.move_cursor(tree, -page, TopHint::Up, rows),
            Key::PageDown => self.move_cursor(tree, page, TopHint::Down, rows),

            Key::Char('n') => self.sort_by(tree, SortCol::Name, false, rows),
            Key::Char('s') => {
                let col = if self.show_asize {
                    SortCol::Asize
                } else {
                    SortCol::Size
                };
                self.sort_by(tree, col, true, rows);
            }
            Key::Char('C') => self.sort_by(tree, SortCol::Items, true, rows),
            Key::Char('M') => {
                if opts.extended {
                    self.sort_by(tree, SortCol::Mtime, true, rows);
                }
            }
            Key::Char('e') => {
                let hide = !self.list.hiding();
                self.list.set_hide(tree, hide, rows);
                self.info.show = false;
            }
            Key::Char('t') => {
                let cur = self.list.sort();
                self.list.set_sort(
                    tree,
                    Sort {
                        dirs_first: !cur.dirs_first,
                        ..cur
                    },
                    rows,
                );
                self.info.show = false;
            }
            Key::Char('a') => {
                self.show_asize = !self.show_asize;
                let cur = self.list.sort();
                if matches!(cur.col, SortCol::Size | SortCol::Asize) {
                    let col = if self.show_asize {
                        SortCol::Asize
                    } else {
                        SortCol::Size
                    };
                    self.list.set_sort(tree, Sort { col, ..cur }, rows);
                }
                self.info.show = false;
            }

            Key::Enter | Key::Right | Key::Char('l') => {
                let dir = self.list.dir();
                let target = match sel {
                    Some(Row::Parent) => dir.and_then(|d| tree[d].parent()),
                    Some(Row::Node(id)) if tree[id].is_dir() => Some(id),
                    _ => None,
                };
                if let Some(t) = target {
                    self.list.open(tree, t);
                    self.list.top(TopHint::Reset, rows);
                }
                self.info.show = false;
            }
            Key::Left | Key::Backspace | Key::Char('h') | Key::Char('<') => {
                if let Some(parent) = self.list.dir().and_then(|d| tree[d].parent()) {
                    self.list.open(tree, parent);
                    self.list.top(TopHint::Reset, rows);
                }
                self.info.show = false;
            }

            Key::Char('r') => {
                if opts.imported {
                    self.show_message("Directory imported from file, won't refresh.");
                    return Action::None;
                }
                self.info.show = false;
                if let Some(dir) = self.list.dir() {
                    return Action::Refresh(dir);
                }
            }
            Key::Char('q') => {
                if self.info.show {
                    self.info.show = false;
                } else if opts.confirm_quit {
                    return Action::ConfirmQuit;
                } else {
                    return Action::Quit;
                }
            }
            Key::Char('g') => {
                self.graph = match self.graph {
                    Graph::None => Graph::Bar,
                    Graph::Bar => Graph::Percent,
                    Graph::Percent => Graph::Both,
                    Graph::Both => Graph::None,
                };
                self.info.show = false;
            }
            Key::Char('c') => self.show_items = !self.show_items,
            Key::Char('m') => {
                if opts.extended {
                    self.show_mtime = !self.show_mtime;
                }
            }
            Key::Char('i') => self.info.show = !self.info.show,
            Key::Char('?') => {
                self.info.show = false;
                return Action::Help;
            }
            Key::Char('d') => {
                if opts.read_only >= ReadOnly::NoDelete {
                    self.show_message("File deletion disabled in read-only mode.");
                    return Action::None;
                }
                if opts.imported {
                    self.show_message("File deletion not available for imported directories.");
                    return Action::None;
                }
                let Some(Row::Node(target)) = sel else {
                    return Action::None;
                };
                self.info.show = false;
                let mut next = self.list.get(1);
                if next == sel {
                    next = self.list.get(-1);
                }
                let next = match next {
                    Some(Row::Node(id)) if id != target => Some(id),
                    _ => None,
                };
                return Action::Delete { target, next };
            }
            Key::Char('b') => {
                if opts.read_only >= ReadOnly::NoShell {
                    self.show_message("Shell feature disabled in read-only mode.");
                    return Action::None;
                }
                if opts.imported {
                    self.show_message("Shell feature not available for imported directories.");
                    return Action::None;
                }
                if let Some(dir) = self.list.dir() {
                    return Action::Shell(dir);
                }
            }
            _ => {}
        }
        Action::None
    }

    /// Draws the browser on the whole screen.
    pub fn draw(&mut self, s: &mut Screen, tree: &Tree, opts: &ViewOptions) {
        let (rows, cols) = (s.rows(), s.cols());
        self.screen_rows = rows;
        let sel = self.list.selected();

        s.set(Role::Hd);
        s.hline(0, 0, ' ', cols);
        s.mvaddstr(
            0,
            0,
            &format!("{PROGRAM} {VERSION} ~ Use the arrow keys to navigate, press "),
        );
        s.set(Role::KeyHd);
        s.addch('?');
        s.set(Role::Hd);
        s.addstr(" for help");
        if opts.imported {
            s.mvaddstr(0, cols - 10, "[imported]");
        } else if opts.read_only >= ReadOnly::NoDelete {
            s.mvaddstr(0, cols - 11, "[read-only]");
        }

        s.set(Role::Default);
        s.hline(1, 0, '-', cols);
        if let Some(dir) = self.list.dir() {
            let path = tree.path_of(dir);
            let path = display_bytes(&path);
            let shown = crop(&path, (cols - 8).max(0) as usize);
            s.mvaddstr(1, 3, " ");
            s.set(Role::Dir);
            s.mvaddstr(1, 4, &shown);
            s.set(Role::Default);
            s.addch(' ');
        }

        s.set(Role::Hd);
        s.hline(rows - 1, 0, ' ', cols);
        match self.list.dir().filter(|_| sel.is_some()) {
            Some(dir) => {
                let d = &tree[dir];
                let mark = if tree.is_current(dir) { " " } else { "~" };
                s.mvaddstr(rows - 1, 0, mark);
                s.addstr("Total disk usage: ");
                print_size(s, opts, Role::Hd, d.size());
                s.addstr("  Apparent size: ");
                print_size(s, opts, Role::Hd, d.asize());
                s.addstr("  Items: ");
                s.set(Role::NumHd);
                s.addstr(&d.items().to_string());
            }
            None => s.mvaddstr(rows - 1, 0, " No items to display."),
        }
        s.set(Role::Default);
        if sel.is_none() {
            return;
        }

        self.list.top(TopHint::Keep, rows);
        let mut cursor_row = 0;
        let on_screen = self.list.visible_rows((rows - 3).max(0) as usize).to_vec();
        for (i, row) in on_screen.into_iter().enumerate() {
            let selected = Some(row) == sel;
            self.draw_row(s, tree, opts, row, 2 + i as i32, selected);
            if selected {
                cursor_row = i as i32;
            }
        }

        s.set_cursor(cursor_row + 2, 0);
    }

    /// Draws the message or the info window over the screen's current
    /// area (usually all of it, not just the browser's).
    pub fn draw_popup(&self, s: &mut Screen, tree: &Tree, opts: &ViewOptions) {
        if let Some(msg) = self.messages.front() {
            let lines = wrap_words(msg, 56, 6);
            let height = lines.len() as i32 + 5;
            s.window(height, 60, "Message");
            for (i, line) in lines.iter().enumerate() {
                s.waddstr(2 + i as i32, 2, line);
            }
            s.waddstr(height - 2, 33, "Press any key to continue");
        } else if let (true, Some(Row::Node(id))) = (self.info.show, self.list.selected()) {
            self.draw_info(s, tree, opts, id);
        }
    }

    fn draw_row(
        &self,
        s: &mut Screen,
        tree: &Tree,
        opts: &ViewOptions,
        row: Row,
        line: i32,
        selected: bool,
    ) {
        let cols = s.cols();
        let base = Role::Default.selected(selected);
        s.set(base);
        s.hline(line, 0, ' ', cols);
        let dir = self.list.dir().expect("rows belong to an open directory");
        let node = match row {
            Row::Parent => None,
            Row::Node(id) => Some(&tree[id]),
        };

        s.set(Role::Flag.selected(selected));
        s.mvaddstr(line, 0, &node.map_or(' ', flag_char).to_string());
        let stale = match row {
            Row::Node(id) => !tree.is_current(id),
            Row::Parent => false,
        };
        if stale {
            s.set(Role::Stale.selected(selected));
            s.addch('~');
        }
        let mut x = 2;

        if let Some(n) = node {
            s.mv(line, x);
            let size = if self.show_asize { n.asize() } else { n.size() };
            let role = if stale {
                Role::Stale.selected(selected)
            } else {
                base
            };
            print_size(s, opts, role, size);
        }
        x += 10;

        let bar = (cols / 7).max(10);
        if self.graph != Graph::None {
            s.mv(line, x);
            x += match self.graph {
                Graph::Bar => bar + 3,
                Graph::Percent => 9,
                Graph::Both | Graph::None => bar + 10,
            };
            if let Some(n) = node {
                let pick = |n: &Node| if self.show_asize { n.asize() } else { n.size() };
                s.set(base);
                s.addch('[');
                if matches!(self.graph, Graph::Percent | Graph::Both) {
                    let total = (pick(&tree[dir]) as f32).max(1.0);
                    s.set(Role::Num.selected(selected));
                    s.addstr(&format!("{:5.1}", pick(n) as f32 / total * 100.0));
                    s.set(base);
                    s.addch('%');
                }
                if self.graph == Graph::Both {
                    s.addch(' ');
                }
                if matches!(self.graph, Graph::Bar | Graph::Both) {
                    let (max_s, max_a) = self.list.max_sizes();
                    let max = if self.show_asize { max_a } else { max_s };
                    let filled = if max == 0 {
                        0
                    } else {
                        (bar as f32 * pick(n) as f32 / max as f32) as i32
                    };
                    s.set(Role::Graph.selected(selected));
                    for i in 0..bar {
                        s.addch(if i < filled { '#' } else { ' ' });
                    }
                }
                s.set(base);
                s.addch(']');
            }
        }

        if self.show_items {
            s.mv(line, x);
            x += 7;
            let items = node.map_or(0, Node::items);
            let num = Role::Num.selected(selected);
            if items == 0 {
            } else if items < 100_000 {
                s.set(num);
                s.addstr(&format!("{:>6}", opts.fmt.full(items)));
            } else if items < 1_000_000 {
                s.set(num);
                s.addstr(&format!("{:5.1}", items as f64 / 1000.0));
                s.set(base);
                s.addch('k');
            } else if items < 1_000_000_000 {
                s.set(num);
                s.addstr(&format!("{:5.1}", items as f64 / 1e6));
                s.set(base);
                s.addch('M');
            } else {
                s.set(base);
                s.addstr("  > ");
                s.set(num);
                s.addch('1');
                s.set(base);
                s.addch('B');
            }
        }

        if opts.extended && self.show_mtime {
            s.mv(line, x);
            x += 27;
            // The latest modification below each item; `..` shows the open
            // directory's.
            let latest = tree.latest_mtime(match row {
                Row::Parent => dir,
                Row::Node(id) => id,
            });
            match latest.map(fmt_mtime) {
                Some(Some(text)) => {
                    s.set(Role::Num.selected(selected));
                    s.addstr(&format!("{text:>26}"));
                }
                Some(None) => {
                    s.set(base);
                    s.addstr(&format!("{:>26}", "invalid mtime"));
                }
                None => {
                    s.set(base);
                    s.addstr(&format!("{:>26}", "no mtime"));
                }
            }
        }

        s.mv(line, x);
        let is_dir = node.is_none_or(Node::is_dir);
        s.set(if is_dir { Role::Dir } else { Role::Default }.selected(selected));
        s.addch(if is_dir { '/' } else { ' ' });
        let name = node.map_or("..".into(), |n| display_bytes(n.name()));
        s.addstr(&crop(&name, (cols - x - 1).max(0) as usize));
    }

    fn draw_info(&self, s: &mut Screen, tree: &Tree, opts: &ViewOptions, id: NodeId) {
        let node = &tree[id];
        let links = tree.other_links(id);
        s.window(11, 60, "Item info");
        if !links.is_empty() {
            s.tab(41, self.info.page == 0, 1, "Info");
            s.tab(50, self.info.page == 1, 2, "Links");
        }

        if self.info.page == 0 {
            s.bold(true);
            s.waddstr(2, 3, "Name:");
            s.waddstr(3, 3, "Path:");
            match tree.ext(id) {
                None => s.waddstr(4, 3, "Type:"),
                Some(_) => {
                    s.waddstr(4, 3, "Mode:");
                    s.waddstr(4, 21, "UID:");
                    s.waddstr(4, 33, "GID:");
                    s.waddstr(5, 3, "Last modified:");
                }
            }
            s.waddstr(6, 3, "   Disk usage:");
            s.waddstr(7, 3, "Apparent size:");
            s.waddstr(8, 3, "      Checked:");
            s.bold(false);

            s.waddstr(2, 9, &crop(&display_bytes(node.name()), 49));
            let parent = node.parent().expect("info is shown for listed items");
            s.waddstr(3, 9, &crop(&display_bytes(&tree.path_of(parent)), 49));
            match tree.ext(id) {
                None => {
                    let kind = if node.is_dir() {
                        "Directory"
                    } else if node.flags().contains(Flags::FILE) {
                        "File"
                    } else {
                        "Other"
                    };
                    s.waddstr(4, 9, kind);
                }
                Some(e) => {
                    s.waddstr(4, 9, &fmt_mode(e.mode));
                    s.waddstr(4, 26, &e.uid.to_string());
                    s.waddstr(4, 38, &e.gid.to_string());
                    let time = fmt_mtime(e.mtime).unwrap_or_else(|| "invalid mtime".to_owned());
                    s.waddstr(5, 18, &time);
                }
            }
            for (line, bytes) in [(6, node.size()), (7, node.asize())] {
                s.wmv(line, 18);
                print_size(s, opts, Role::Default, bytes);
                s.set(Role::Default);
                s.addstr(" (");
                s.set(Role::Num);
                s.addstr(&opts.fmt.full(bytes));
                s.set(Role::Default);
                s.addstr(" B)");
            }
            let checked = if tree.is_current(id) {
                "yes".to_owned()
            } else {
                match self.cached_since.and_then(fmt_mtime) {
                    Some(time) => format!("no, cached {time}"),
                    None => "no".to_owned(),
                }
            };
            s.waddstr(8, 18, &checked);
        } else {
            for (i, &other) in links.iter().enumerate().skip(self.info.start).take(6) {
                let path = tree.path_of(other);
                s.waddstr(
                    2 + (i - self.info.start) as i32,
                    3,
                    &crop(&display_bytes(&path), 54),
                );
            }
            if links.len() > self.info.start + 6 {
                s.waddstr(8, 25, "-- more --");
            }
        }
        s.waddstr(9, 31, "Press ");
        s.set(Role::Key);
        s.addch('i');
        s.set(Role::Default);
        s.addstr(" to hide this window");
    }
}

/// Width-padding helper used by tests to compare rows.
#[cfg(test)]
fn trimmed(s: &Screen, row: usize) -> String {
    s.row_text(row).trim_end().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::ColorScheme;
    use crate::format::NumberFormat;
    use crate::format::str_width;
    use crate::model::{Attach, Ext, NewNode};
    use crate::ui::screen::Theme;
    use std::time::Duration;

    fn opts() -> ViewOptions {
        ViewOptions {
            fmt: NumberFormat {
                si: false,
                thousands_sep: '.',
            },
            extended: false,
            read_only: ReadOnly::Off,
            imported: false,
            confirm_quit: false,
            update_delay: Duration::from_millis(100),
        }
    }

    /// A freshly scanned item.
    fn node(name: &str, flags: Flags, size: u64) -> NewNode {
        NewNode {
            name: name.as_bytes().into(),
            flags,
            size,
            asize: size / 2,
            verified: true,
            ..NewNode::default()
        }
    }

    /// /data containing: big (dir, 3 files), small file, link (symlink),
    /// excluded, error dir, hard links.
    fn sample() -> (Tree, NodeId) {
        let mut t = Tree::new(false);
        let root = t.insert(Attach::Root, node("/data", Flags::DIR, 0));
        let big = t.insert(Attach::Child(root), node("big", Flags::DIR, 4096));
        for i in 0..3 {
            t.insert(
                Attach::Child(big),
                node(&format!("f{i}"), Flags::FILE, 1024 * 1024),
            );
        }
        t.insert(Attach::Child(root), node("small", Flags::FILE, 4096));
        t.insert(Attach::Child(root), node("link", Flags::NONE, 0));
        t.insert(Attach::Child(root), node("skipped", Flags::EXL, 0));
        t.insert(Attach::Child(root), node("empty", Flags::DIR, 4096));
        let mut h = node("hl", Flags::FILE | Flags::HLNKC, 8192);
        h.ino = 9;
        t.insert(Attach::Child(root), h.clone());
        h.name = b"hl2".as_slice().into();
        t.insert(Attach::Child(big), h);
        (t, root)
    }

    fn render(b: &mut Browser, t: &Tree, o: &ViewOptions, rows: usize, cols: usize) -> Screen {
        let mut s = Screen::new(rows, cols, Theme::new(ColorScheme::Off));
        b.draw(&mut s, t, o);
        b.draw_popup(&mut s, t, o);
        s
    }

    #[test]
    fn layout_of_the_listing() {
        let (mut t, root) = sample();
        let mut b = Browser::default();
        b.open(&mut t, root);
        let o = opts();
        let s = render(&mut b, &t, &o, 24, 80);
        assert_eq!(
            trimmed(&s, 0),
            format!("{PROGRAM} {VERSION} ~ Use the arrow keys to navigate, press ? for help")
        );
        assert_eq!(trimmed(&s, 1), format!("--- /data {}", "-".repeat(70)));
        assert_eq!(trimmed(&s, 2), "    3.0 MiB [###########] /big");
        assert_eq!(trimmed(&s, 3), "H   8.0 KiB [           ]  hl");
        // Equal sizes fall back to the name, in the same (descending) order.
        assert_eq!(trimmed(&s, 4), "    4.0 KiB [           ]  small");
        assert_eq!(trimmed(&s, 5), "e   4.0 KiB [           ] /empty");
        assert_eq!(trimmed(&s, 6), "<   0.0   B [           ]  skipped");
        assert_eq!(trimmed(&s, 7), "@   0.0   B [           ]  link");
        assert_eq!(
            trimmed(&s, 23),
            " Total disk usage:   3.0 MiB  Apparent size:   1.5 MiB  Items: 10"
        );
        // The first row is selected and drawn in reverse video.
        assert!(s.cell(2, 5).style.reverse);
        assert!(!s.cell(3, 5).style.reverse);
        assert_eq!(s.cursor(), (2, 0));
    }

    #[test]
    fn graph_modes_cycle() {
        let (mut t, root) = sample();
        let mut b = Browser::default();
        b.open(&mut t, root);
        let o = opts();
        b.key(&mut t, Key::Char('g'), 24, &o);
        let s = render(&mut b, &t, &o, 24, 80);
        assert_eq!(trimmed(&s, 2), "    3.0 MiB [ 99.7%] /big");
        b.key(&mut t, Key::Char('g'), 24, &o);
        let s = render(&mut b, &t, &o, 24, 80);
        assert_eq!(trimmed(&s, 2), "    3.0 MiB [ 99.7% ###########] /big");
        b.key(&mut t, Key::Char('g'), 24, &o);
        let s = render(&mut b, &t, &o, 24, 80);
        assert_eq!(trimmed(&s, 2), "    3.0 MiB /big");
    }

    #[test]
    fn apparent_size_and_item_counts() {
        let (mut t, root) = sample();
        let mut b = Browser::default();
        b.open(&mut t, root);
        let o = opts();
        b.key(&mut t, Key::Char('a'), 24, &o);
        b.key(&mut t, Key::Char('c'), 24, &o);
        let s = render(&mut b, &t, &o, 24, 80);
        assert_eq!(trimmed(&s, 2), "    1.5 MiB [###########]      4 /big");
        assert_eq!(trimmed(&s, 3), "H   4.0 KiB [           ]         hl");
    }

    #[test]
    fn navigation_into_directories_and_back() {
        let (mut t, root) = sample();
        let mut b = Browser::default();
        b.open(&mut t, root);
        let o = opts();
        assert_eq!(b.key(&mut t, Key::Enter, 24, &o), Action::None);
        let s = render(&mut b, &t, &o, 24, 80);
        assert_eq!(trimmed(&s, 1), format!("--- /data/big {}", "-".repeat(66)));
        assert_eq!(trimmed(&s, 2), format!("{}/..", " ".repeat(26)));
        // `..` and Enter goes back up, with the cursor on `big` again.
        b.key(&mut t, Key::Enter, 24, &o);
        let s = render(&mut b, &t, &o, 24, 80);
        assert_eq!(trimmed(&s, 1), format!("--- /data {}", "-".repeat(70)));
        assert!(s.cell(2, 20).style.reverse);
        // Left at the root does nothing.
        b.key(&mut t, Key::Left, 24, &o);
        assert_eq!(b.list.dir(), Some(root));
        // Entering a file does nothing.
        b.key(&mut t, Key::Down, 24, &o);
        b.key(&mut t, Key::Right, 24, &o);
        assert_eq!(b.list.dir(), Some(root));
    }

    #[test]
    fn sort_keys_toggle_direction() {
        let (mut t, root) = sample();
        let mut b = Browser::default();
        b.open(&mut t, root);
        let o = opts();
        b.key(&mut t, Key::Char('n'), 24, &o);
        let s = render(&mut b, &t, &o, 24, 80);
        assert!(trimmed(&s, 2).ends_with("/big"));
        assert!(trimmed(&s, 7).ends_with(" small"));
        b.key(&mut t, Key::Char('n'), 24, &o);
        let s = render(&mut b, &t, &o, 24, 80);
        assert!(trimmed(&s, 2).ends_with(" small"));
        b.key(&mut t, Key::Char('s'), 24, &o);
        let s = render(&mut b, &t, &o, 24, 80);
        assert!(trimmed(&s, 2).ends_with("/big"));
    }

    #[test]
    fn hidden_toggle_hides_excluded() {
        let (mut t, root) = sample();
        let mut b = Browser::default();
        b.open(&mut t, root);
        let o = opts();
        b.key(&mut t, Key::Char('e'), 24, &o);
        let s = render(&mut b, &t, &o, 24, 80);
        assert!((2..24).all(|r| !s.row_text(r).contains("skipped")));
    }

    #[test]
    fn read_only_and_import_messages() {
        let (mut t, root) = sample();
        let mut b = Browser::default();
        b.open(&mut t, root);
        let mut o = opts();
        o.read_only = ReadOnly::NoDelete;
        assert_eq!(b.key(&mut t, Key::Char('d'), 24, &o), Action::None);
        let s = render(&mut b, &t, &o, 24, 80);
        assert!(trimmed(&s, 0).ends_with("[read-only]"));
        assert!(
            s.row_text(11)
                .contains("File deletion disabled in read-only mode.")
        );
        // Any key dismisses the message without acting.
        assert_eq!(b.key(&mut t, Key::Char('q'), 24, &o), Action::None);
        let s = render(&mut b, &t, &o, 24, 80);
        assert!(!s.row_text(11).contains("disabled"));
        // Shell is still available with a single -r.
        assert_eq!(b.key(&mut t, Key::Char('b'), 24, &o), Action::Shell(root));
        o.read_only = ReadOnly::NoShell;
        assert_eq!(b.key(&mut t, Key::Char('b'), 24, &o), Action::None);
        b.key(&mut t, Key::Char('x'), 24, &o);
        o.imported = true;
        o.read_only = ReadOnly::Off;
        assert_eq!(b.key(&mut t, Key::Char('r'), 24, &o), Action::None);
        let s = render(&mut b, &t, &o, 24, 80);
        assert!(trimmed(&s, 0).ends_with("[imported]"));
        assert!(
            s.row_text(11)
                .contains("Directory imported from file, won't refresh.")
        );
    }

    #[test]
    fn delete_picks_the_next_item() {
        let (mut t, root) = sample();
        let mut b = Browser::default();
        b.open(&mut t, root);
        let o = opts();
        let by_name = |t: &Tree, name: &str| {
            t.children(root)
                .find(|&c| t[c].name() == name.as_bytes())
                .unwrap()
        };
        // Listed by size: big, hl, small, empty, skipped, link.
        match b.key(&mut t, Key::Char('d'), 24, &o) {
            Action::Delete { target, next } => {
                assert_eq!(target, by_name(&t, "big"));
                assert_eq!(next, Some(by_name(&t, "hl")));
            }
            other => panic!("{other:?}"),
        }
        b.key(&mut t, Key::End, 24, &o);
        match b.key(&mut t, Key::Char('d'), 24, &o) {
            Action::Delete { target, next } => {
                assert_eq!(target, by_name(&t, "link"));
                assert_eq!(next, Some(by_name(&t, "skipped")));
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn quit_with_and_without_confirmation() {
        let (mut t, root) = sample();
        let mut b = Browser::default();
        b.open(&mut t, root);
        let mut o = opts();
        assert_eq!(b.key(&mut t, Key::Char('q'), 24, &o), Action::Quit);
        o.confirm_quit = true;
        assert_eq!(b.key(&mut t, Key::Char('q'), 24, &o), Action::ConfirmQuit);
        // With the info window open, q only closes it.
        b.key(&mut t, Key::Char('i'), 24, &o);
        assert_eq!(b.key(&mut t, Key::Char('q'), 24, &o), Action::None);
        assert_eq!(b.key(&mut t, Key::Char('q'), 24, &o), Action::ConfirmQuit);
    }

    #[test]
    fn info_window_with_links_page() {
        let (mut t, root) = sample();
        let mut b = Browser::default();
        b.open(&mut t, root);
        let o = opts();
        b.key(&mut t, Key::Down, 24, &o);
        b.key(&mut t, Key::Char('i'), 24, &o);
        let s = render(&mut b, &t, &o, 24, 80);
        let text: Vec<String> = (0..24).map(|r| s.row_text(r)).collect();
        assert!(
            text[7].contains("Item info")
                && text[7].contains("1:Info")
                && text[7].contains("2:Links")
        );
        assert!(text[9].contains("Name: hl"));
        assert!(text[10].contains("Path: /data"));
        assert!(text[11].contains("Type: File"));
        assert!(text[13].contains("   Disk usage:   8.0 KiB (8.192 B)"));
        assert!(text[14].contains("Apparent size:   4.0 KiB (4.096 B)"));
        assert!(text[16].contains("Press i to hide this window"));

        // Right switches to the links page instead of opening anything, and
        // Up scrolls the link list instead of moving the cursor.
        b.key(&mut t, Key::Right, 24, &o);
        b.key(&mut t, Key::Up, 24, &o);
        let s = render(&mut b, &t, &o, 24, 80);
        assert!(s.row_text(9).contains("/data/big/hl2"));
        assert_eq!(b.list.dir(), Some(root));
        // Back on the first page, Up moves the cursor; an item without other
        // links has no tabs.
        b.key(&mut t, Key::Char('1'), 24, &o);
        b.key(&mut t, Key::Up, 24, &o);
        let s = render(&mut b, &t, &o, 24, 80);
        assert!(s.row_text(9).contains("Name: big"));
        assert!(!s.row_text(7).contains("Links"));
    }

    #[test]
    fn extended_info_window_and_mtime_column() {
        let mut t = Tree::new(true);
        let mut r = node("/x", Flags::DIR, 0);
        r.ext = Some(Ext {
            mtime: 0,
            uid: 0,
            gid: 0,
            mode: 0o40755,
        });
        let root = t.insert(Attach::Root, r);
        let mut f = node("f", Flags::FILE, 10);
        f.ext = Some(Ext {
            mtime: 86400,
            uid: 1000,
            gid: 100,
            mode: 0o100644,
        });
        t.insert(Attach::Child(root), f);
        let mut b = Browser::default();
        b.open(&mut t, root);
        let mut o = opts();
        // m does nothing without -e.
        b.key(&mut t, Key::Char('m'), 24, &o);
        let s = render(&mut b, &t, &o, 24, 80);
        assert!(!s.row_text(2).contains("1970"));
        o.extended = true;
        // SAFETY: tests touching TZ do not run concurrently with readers.
        unsafe { std::env::set_var("TZ", "UTC") };
        crate::format::init_timezone();
        b.key(&mut t, Key::Char('m'), 24, &o);
        let s = render(&mut b, &t, &o, 24, 80);
        assert_eq!(
            trimmed(&s, 2),
            "   10.0   B [###########]  1970-01-02 00:00:00 +0000  f"
        );
        b.key(&mut t, Key::Char('i'), 24, &o);
        let s = render(&mut b, &t, &o, 24, 80);
        let text: Vec<String> = (0..24).map(|r| s.row_text(r)).collect();
        assert!(
            text[11].contains("Mode: -rw-r--r--  UID: 1000   GID: 100"),
            "{}",
            text[11]
        );
        assert!(text[12].contains("Last modified: 1970-01-02 00:00:00 +0000"));
    }

    #[test]
    fn long_names_are_cropped_to_the_screen() {
        let mut t = Tree::new(false);
        let root = t.insert(Attach::Root, node("/x", Flags::DIR, 0));
        let long = "a".repeat(100) + "END";
        t.insert(Attach::Child(root), node(&long, Flags::FILE, 1));
        let mut b = Browser::default();
        b.open(&mut t, root);
        let s = render(&mut b, &t, &opts(), 20, 60);
        let row = s.row_text(2);
        assert_eq!(str_width(&row), 60);
        assert!(row.trim_end().ends_with("aaEND"));
        assert!(row.contains("..."));
    }

    #[test]
    fn unchecked_sizes_are_marked() {
        // /data from a cache: `big` and the top level are not checked yet,
        // `empty` is.
        let mut t = Tree::new(false);
        let cached = |name: &str, flags, size| NewNode {
            verified: false,
            ..node(name, flags, size)
        };
        let root = t.insert(Attach::Root, cached("/data", Flags::DIR, 0));
        let big = t.insert(Attach::Child(root), cached("big", Flags::DIR, 4096));
        t.insert(Attach::Child(big), node("f", Flags::FILE, 1 << 20));
        t.insert(Attach::Child(root), node("empty", Flags::DIR, 2048));
        t.insert(Attach::Child(root), node("small", Flags::FILE, 1024));
        let mut b = Browser::default();
        b.set_cached_since(86400);
        b.open(&mut t, root);
        let o = opts();
        let s = render(&mut b, &t, &o, 24, 80);
        assert_eq!(trimmed(&s, 2), " ~  1.0 MiB [###########] /big");
        // A directory read on its own is current; the files of an
        // unchecked directory are not.
        assert_eq!(trimmed(&s, 3), "e   2.0 KiB [           ] /empty");
        assert_eq!(trimmed(&s, 4), " ~  1.0 KiB [           ]  small");
        assert!(s.cell(4, 5).style.dim && !s.cell(4, 20).style.dim && !s.cell(3, 5).style.dim);
        assert!(trimmed(&s, 23).starts_with("~Total disk usage:"));

        // The top level is read: its files are current, `big` is not.
        t.set_verified(root, true);
        let s = render(&mut b, &t, &o, 24, 80);
        assert_eq!(trimmed(&s, 2), " ~  1.0 MiB [###########] /big");
        assert_eq!(trimmed(&s, 3), "e   2.0 KiB [           ] /empty");
        assert_eq!(trimmed(&s, 4), "    1.0 KiB [           ]  small");
        b.key(&mut t, Key::Char('i'), 24, &o);
        let s = render(&mut b, &t, &o, 24, 80);
        assert!(
            s.row_text(15).contains("Checked: no, cached 1970-01-02"),
            "{}",
            s.row_text(15)
        );

        t.set_verified(big, true);
        let s = render(&mut b, &t, &o, 24, 80);
        assert!(s.row_text(15).contains("Checked: yes"));
        assert!(trimmed(&s, 23).starts_with(" Total disk usage:"));
    }

    #[test]
    fn messages_wrap_and_queue() {
        let (mut t, root) = sample();
        let mut b = Browser::default();
        b.open(&mut t, root);
        let o = opts();
        let before = b.list.selected();
        b.show_message("first ".repeat(15).trim_end().to_owned());
        b.show_message("second");
        let s = render(&mut b, &t, &o, 24, 80);
        let text: Vec<String> = (0..24).map(|r| s.row_text(r)).collect();
        assert!(text.iter().any(|r| r.contains("Message")));
        // 15 words of 6 columns do not fit in one line of 56.
        assert_eq!(text.iter().filter(|r| r.contains("first first")).count(), 2);
        assert_eq!(b.key(&mut t, Key::Down, 24, &o), Action::None);
        let s = render(&mut b, &t, &o, 24, 80);
        assert!((0..24).any(|r| s.row_text(r).contains("second")));
        // The cursor did not move while messages were shown.
        b.key(&mut t, Key::Char('x'), 24, &o);
        assert!(!b.has_message());
        assert_eq!(b.list.selected(), before);
        assert_eq!(wrap_words("a bb ccc", 4, 5), ["a bb", "ccc"]);
        assert_eq!(wrap_words("one two three four", 9, 1), ["one t ..."]);
    }

    #[test]
    fn nothing_to_display() {
        let t = Tree::new(false);
        let mut b = Browser::default();
        let s = render(&mut b, &t, &opts(), 20, 60);
        assert_eq!(trimmed(&s, 19), " No items to display.");
        assert_eq!(trimmed(&s, 1), "-".repeat(60));
    }
}
