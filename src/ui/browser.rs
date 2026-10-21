//! The file browser: drawing of the open directory's listing and handling
//! of its keys. It works on the listing snapshot alone; what needs the tree
//! (opening a directory, sorting, deleting) it asks for with an [`Action`].

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

use super::ViewOptions;
use super::dirlist::{DirView, Row, TopHint};
use super::listing::{Entry, Listing, Sort, SortCol};
use super::screen::{Role, Screen};
use super::term::Key;
use crate::cli::{PROGRAM, ReadOnly, VERSION};
use crate::format::{crop, display_bytes, fmt_mode, fmt_mtime, wrap_words};
use crate::model::{Flags, NodeRef};

/// What the application must do after a key press in the browser.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    None,
    Quit,
    ConfirmQuit,
    Help,
    /// Show this directory (a child of the open one, or its parent).
    Open(NodeRef),
    /// List the open directory in this order.
    Sort(Sort),
    /// List the open directory with or without hidden items.
    Hide(bool),
    Refresh(NodeRef),
    Delete {
        target: Entry,
        /// The row to select once the target is gone.
        next: Option<NodeRef>,
    },
    /// Run a shell in the open directory.
    Shell,
    /// The info window shows the other links of this file: their paths
    /// are needed (see [`Browser::set_links`]).
    Links(NodeRef),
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
    pub view: DirView,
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
    /// Where the cursor was in each directory left, to put it back there.
    remembered: HashMap<NodeRef, NodeRef>,
    /// After a deletion: the deleted item, and the row to select once it is
    /// gone from the listing.
    after_delete: Option<(NodeRef, Option<NodeRef>)>,
    /// The paths of a file's other links, once asked for and known.
    links: Option<(NodeRef, Vec<Vec<u8>>)>,
}

impl Default for Browser {
    fn default() -> Browser {
        Browser {
            view: DirView::default(),
            graph: Graph::Bar,
            show_asize: false,
            show_items: false,
            show_mtime: false,
            info: Info::default(),
            messages: VecDeque::new(),
            cached_since: None,
            screen_rows: 0,
            remembered: HashMap::new(),
            after_delete: None,
            links: None,
        }
    }
}

/// The flag character in front of an item.
fn flag_char(e: &Entry) -> char {
    let f = e.flags;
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
    } else if e.is_dir() && !e.has_children {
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
    /// Shows a listing made by the engine: a newer one of the open
    /// directory, or the one of a directory opened.
    pub fn show(&mut self, listing: Arc<Listing>) {
        let same = self
            .view
            .listing()
            .is_some_and(|l| l.dir.node == listing.dir.node);
        if same {
            self.view.update(listing);
        } else {
            let remembered = self.remembered.get(&listing.dir.node).copied();
            self.view.open(listing, remembered);
            self.info = Info::default();
        }
        // Once the deleted item is no longer listed, the cursor goes to the
        // item chosen for after it.
        if let Some((target, next)) = self.after_delete
            && self
                .view
                .listing()
                .is_some_and(|l| l.position(target).is_none())
        {
            if let Some(next) = next {
                self.view.select(next);
            }
            self.after_delete = None;
        }
        if self.view.selected_entry().is_none() {
            self.info = Info::default();
        }
    }

    /// Forgets the listing: the tree was emptied.
    pub fn close(&mut self) {
        self.view.close();
        self.info = Info::default();
    }

    /// After deleting `target`, the cursor goes to `next` once the target
    /// is no longer listed.
    pub fn select_after_delete(&mut self, target: NodeRef, next: Option<NodeRef>) {
        self.after_delete = Some((target, next));
    }

    /// The paths of `node`'s other links, as asked for with
    /// [`Action::Links`].
    pub fn set_links(&mut self, node: NodeRef, paths: Vec<Vec<u8>>) {
        self.links = Some((node, paths));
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
    pub fn visible_dirs(&self) -> Vec<NodeRef> {
        self.view
            .visible_rows((self.screen_rows - 3).max(0) as usize)
            .into_iter()
            .filter_map(|r| self.view.entry(r))
            .filter(|e| e.is_dir())
            .map(|e| e.node)
            .collect()
    }

    fn links_of(&self, node: NodeRef) -> Option<&[Vec<u8>]> {
        match &self.links {
            Some((n, paths)) if *n == node => Some(paths),
            _ => None,
        }
    }

    fn sort_by(&mut self, col: SortCol, default_desc: bool) -> Action {
        self.info.show = false;
        let Some(cur) = self.view.listing().map(|l| l.sort) else {
            return Action::None;
        };
        let desc = if cur.col == col {
            !cur.desc
        } else {
            default_desc
        };
        Action::Sort(Sort { col, desc, ..cur })
    }

    /// Handles a key press. `rows` is the browser's height on screen.
    pub fn key(&mut self, key: Key, rows: i32, opts: &ViewOptions) -> Action {
        if self.messages.pop_front().is_some() {
            return Action::None;
        }
        let links = self.view.selected_entry().map_or(0, |e| e.other_links);
        let action = if self.info.show
            && self.view.selected_entry().is_some()
            && self.info_key(key, links)
        {
            Action::None
        } else {
            self.browse_key(key, rows, opts)
        };

        match self.view.selected_entry() {
            Some(e) if self.info.show => {
                if e.other_links == 0 {
                    self.info.page = 0;
                    self.info.start = 0;
                } else if self.info.page == 1
                    && action == Action::None
                    && self.links_of(e.node).is_none()
                {
                    return Action::Links(e.node);
                }
            }
            _ => self.info = Info::default(),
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

    fn move_cursor(&mut self, offset: i64, hint: TopHint, rows: i32) {
        self.view.move_by(offset);
        self.view.top(hint, rows);
        self.info.start = 0;
    }

    /// Opens `dir`, remembering where the cursor is in the directory left.
    fn open(&mut self, dir: NodeRef) -> Action {
        self.info.show = false;
        if let Some(l) = self.view.listing() {
            let here = l.dir.node;
            if let Some(e) = self.view.selected_entry() {
                self.remembered.insert(here, e.node);
            }
            // Going up, the cursor lands on the directory left.
            if l.parent == Some(dir) {
                self.remembered.insert(dir, here);
            }
        }
        Action::Open(dir)
    }

    fn browse_key(&mut self, key: Key, rows: i32, opts: &ViewOptions) -> Action {
        let page = i64::from(rows - 3);
        let Some(l) = self.view.listing() else {
            return match key {
                Key::Char('q') if opts.confirm_quit => Action::ConfirmQuit,
                Key::Char('q') => Action::Quit,
                Key::Char('?') => Action::Help,
                _ => Action::None,
            };
        };
        let (sort, hide, dir, parent) = (l.sort, l.hide, l.dir.node, l.parent);
        match key {
            Key::Up | Key::Char('k') => self.move_cursor(-1, TopHint::Up, rows),
            Key::Down | Key::Char('j') => self.move_cursor(1, TopHint::Down, rows),
            Key::Home => {
                self.view.move_by(i64::MIN);
                self.view.top(TopHint::Keep, rows);
                self.info.start = 0;
            }
            Key::End => self.move_cursor(1 << 30, TopHint::Down, rows),
            Key::PageUp => self.move_cursor(-page, TopHint::Up, rows),
            Key::PageDown => self.move_cursor(page, TopHint::Down, rows),

            Key::Char('n') => return self.sort_by(SortCol::Name, false),
            Key::Char('s') => {
                let col = if self.show_asize {
                    SortCol::Asize
                } else {
                    SortCol::Size
                };
                return self.sort_by(col, true);
            }
            Key::Char('C') => return self.sort_by(SortCol::Items, true),
            Key::Char('M') => {
                if opts.extended {
                    return self.sort_by(SortCol::Mtime, true);
                }
            }
            Key::Char('e') => {
                self.info.show = false;
                return Action::Hide(!hide);
            }
            Key::Char('t') => {
                self.info.show = false;
                return Action::Sort(Sort {
                    dirs_first: !sort.dirs_first,
                    ..sort
                });
            }
            Key::Char('a') => {
                self.show_asize = !self.show_asize;
                self.info.show = false;
                if matches!(sort.col, SortCol::Size | SortCol::Asize) {
                    let col = if self.show_asize {
                        SortCol::Asize
                    } else {
                        SortCol::Size
                    };
                    return Action::Sort(Sort { col, ..sort });
                }
            }

            Key::Enter | Key::Right | Key::Char('l') => {
                let target = match self.view.selected() {
                    Some(Row::Parent) => parent,
                    Some(row) => self.view.entry(row).filter(|e| e.is_dir()).map(|e| e.node),
                    None => None,
                };
                self.info.show = false;
                if let Some(t) = target {
                    return self.open(t);
                }
            }
            Key::Left | Key::Backspace | Key::Char('h') | Key::Char('<') => {
                self.info.show = false;
                if let Some(p) = parent {
                    return self.open(p);
                }
            }

            Key::Char('r') => {
                if opts.imported {
                    self.show_message("Directory imported from file, won't refresh.");
                    return Action::None;
                }
                self.info.show = false;
                return Action::Refresh(dir);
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
                let Some(target) = self.view.selected_entry().cloned() else {
                    return Action::None;
                };
                self.info.show = false;
                let mut next = self.view.get(1);
                if next == self.view.selected() {
                    next = self.view.get(-1);
                }
                let next = next
                    .and_then(|r| self.view.entry(r))
                    .map(|e| e.node)
                    .filter(|&n| n != target.node);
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
                return Action::Shell;
            }
            _ => {}
        }
        Action::None
    }

    /// Draws the browser into the screen's current area.
    pub fn draw(&mut self, s: &mut Screen, opts: &ViewOptions) {
        let (rows, cols) = (s.rows(), s.cols());
        self.screen_rows = rows;
        let sel = self.view.selected();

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
        if let Some(l) = self.view.listing() {
            let path = display_bytes(&l.path);
            let shown = crop(&path, (cols - 8).max(0) as usize);
            s.mvaddstr(1, 3, " ");
            s.set(Role::Dir);
            s.mvaddstr(1, 4, &shown);
            s.set(Role::Default);
            s.addch(' ');
        }

        s.set(Role::Hd);
        s.hline(rows - 1, 0, ' ', cols);
        match self.view.listing().filter(|_| sel.is_some()) {
            Some(l) => {
                let d = &l.dir;
                let mark = if d.current { " " } else { "~" };
                s.mvaddstr(rows - 1, 0, mark);
                s.addstr("Total disk usage: ");
                print_size(s, opts, Role::Hd, d.size);
                s.addstr("  Apparent size: ");
                print_size(s, opts, Role::Hd, d.asize);
                s.addstr("  Items: ");
                s.set(Role::NumHd);
                s.addstr(&d.items.to_string());
            }
            None => s.mvaddstr(rows - 1, 0, " No items to display."),
        }
        s.set(Role::Default);
        if sel.is_none() {
            return;
        }

        self.view.top(TopHint::Keep, rows);
        let mut cursor_row = 0;
        for (i, row) in self
            .view
            .visible_rows((rows - 3).max(0) as usize)
            .into_iter()
            .enumerate()
        {
            let selected = Some(row) == sel;
            self.draw_row(s, opts, row, 2 + i as i32, selected);
            if selected {
                cursor_row = i as i32;
            }
        }

        s.set_cursor(cursor_row + 2, 0);
    }

    /// Draws the message or the info window over the screen's current
    /// area (usually all of it, not just the browser's).
    pub fn draw_popup(&self, s: &mut Screen, opts: &ViewOptions) {
        if let Some(msg) = self.messages.front() {
            let lines = wrap_words(msg, 56, 6);
            let height = lines.len() as i32 + 5;
            s.window(height, 60, "Message");
            for (i, line) in lines.iter().enumerate() {
                s.waddstr(2 + i as i32, 2, line);
            }
            s.waddstr(height - 2, 33, "Press any key to continue");
        } else if let (true, Some(e)) = (self.info.show, self.view.selected_entry()) {
            self.draw_info(s, opts, e);
        }
    }

    fn draw_row(&self, s: &mut Screen, opts: &ViewOptions, row: Row, line: i32, selected: bool) {
        let cols = s.cols();
        let base = Role::Default.selected(selected);
        s.set(base);
        s.hline(line, 0, ' ', cols);
        let l = self.view.listing().expect("rows belong to a listing");
        let entry = self.view.entry(row);

        s.set(Role::Flag.selected(selected));
        s.mvaddstr(line, 0, &entry.map_or(' ', flag_char).to_string());
        let stale = entry.is_some_and(|e| !e.current);
        if stale {
            s.set(Role::Stale.selected(selected));
            s.addch('~');
        }
        let mut x = 2;

        let pick = |e: &Entry| if self.show_asize { e.asize } else { e.size };
        if let Some(e) = entry {
            s.mv(line, x);
            let role = if stale {
                Role::Stale.selected(selected)
            } else {
                base
            };
            print_size(s, opts, role, pick(e));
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
            if let Some(e) = entry {
                s.set(base);
                s.addch('[');
                if matches!(self.graph, Graph::Percent | Graph::Both) {
                    let total = (pick(&l.dir) as f32).max(1.0);
                    s.set(Role::Num.selected(selected));
                    s.addstr(&format!("{:5.1}", pick(e) as f32 / total * 100.0));
                    s.set(base);
                    s.addch('%');
                }
                if self.graph == Graph::Both {
                    s.addch(' ');
                }
                if matches!(self.graph, Graph::Bar | Graph::Both) {
                    let max = if self.show_asize {
                        l.max_asize
                    } else {
                        l.max_size
                    };
                    let filled = if max == 0 {
                        0
                    } else {
                        (bar as f32 * pick(e) as f32 / max as f32) as i32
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
            let items = entry.map_or(0, |e| e.items);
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
            let latest = entry.unwrap_or(&l.dir).latest_mtime;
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
        let is_dir = entry.is_none_or(Entry::is_dir);
        s.set(if is_dir { Role::Dir } else { Role::Default }.selected(selected));
        s.addch(if is_dir { '/' } else { ' ' });
        let name = entry.map_or("..".into(), |e| display_bytes(&e.name));
        s.addstr(&crop(&name, (cols - x - 1).max(0) as usize));
    }

    fn draw_info(&self, s: &mut Screen, opts: &ViewOptions, e: &Entry) {
        let path = self.view.listing().map_or(&[][..], |l| &l.path);
        s.window(11, 60, "Item info");
        if e.other_links > 0 {
            s.tab(41, self.info.page == 0, 1, "Info");
            s.tab(50, self.info.page == 1, 2, "Links");
        }

        if self.info.page == 0 {
            s.bold(true);
            s.waddstr(2, 3, "Name:");
            s.waddstr(3, 3, "Path:");
            match e.ext {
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

            s.waddstr(2, 9, &crop(&display_bytes(&e.name), 49));
            s.waddstr(3, 9, &crop(&display_bytes(path), 49));
            match e.ext {
                None => {
                    let kind = if e.is_dir() {
                        "Directory"
                    } else if e.flags.contains(Flags::FILE) {
                        "File"
                    } else {
                        "Other"
                    };
                    s.waddstr(4, 9, kind);
                }
                Some(x) => {
                    s.waddstr(4, 9, &fmt_mode(x.mode));
                    s.waddstr(4, 26, &x.uid.to_string());
                    s.waddstr(4, 38, &x.gid.to_string());
                    let time = fmt_mtime(x.mtime).unwrap_or_else(|| "invalid mtime".to_owned());
                    s.waddstr(5, 18, &time);
                }
            }
            for (line, bytes) in [(6, e.size), (7, e.asize)] {
                s.wmv(line, 18);
                print_size(s, opts, Role::Default, bytes);
                s.set(Role::Default);
                s.addstr(" (");
                s.set(Role::Num);
                s.addstr(&opts.fmt.full(bytes));
                s.set(Role::Default);
                s.addstr(" B)");
            }
            let checked = if e.current {
                "yes".to_owned()
            } else {
                match self.cached_since.and_then(fmt_mtime) {
                    Some(time) => format!("no, cached {time}"),
                    None => "no".to_owned(),
                }
            };
            s.waddstr(8, 18, &checked);
        } else {
            match self.links_of(e.node) {
                None => s.waddstr(2, 3, "..."),
                Some(links) => {
                    for (i, path) in links.iter().enumerate().skip(self.info.start).take(6) {
                        s.waddstr(
                            2 + (i - self.info.start) as i32,
                            3,
                            &crop(&display_bytes(path), 54),
                        );
                    }
                    if links.len() > self.info.start + 6 {
                        s.waddstr(8, 25, "-- more --");
                    }
                }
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
    use crate::model::{Attach, Ext, NewNode, NodeId, Tree};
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

    /// Answers the browser's requests the way the engine does, from a tree.
    struct Engine {
        tree: Tree,
        dir: NodeId,
        sort: Sort,
        hide: bool,
    }

    impl Engine {
        fn new(tree: Tree, dir: NodeId) -> Engine {
            Engine {
                tree,
                dir,
                sort: Sort::default(),
                hide: false,
            }
        }

        /// Sends the listing of the open directory.
        fn list(&self, b: &mut Browser) {
            b.show(Arc::new(Listing::build(
                &self.tree, self.dir, self.sort, self.hide, 0,
            )));
        }

        /// Presses a key and answers what it asks for.
        fn press(&mut self, b: &mut Browser, key: Key, o: &ViewOptions) -> Action {
            let action = b.key(key, 24, o);
            match &action {
                Action::Open(dir) => self.dir = self.tree.resolve(*dir).unwrap(),
                Action::Sort(sort) => self.sort = *sort,
                Action::Hide(hide) => self.hide = *hide,
                Action::Links(node) => {
                    let id = self.tree.resolve(*node).unwrap();
                    let paths = self
                        .tree
                        .other_links(id)
                        .into_iter()
                        .map(|o| self.tree.path_of(o))
                        .collect();
                    b.set_links(*node, paths);
                    return action;
                }
                _ => return action,
            }
            self.list(b);
            action
        }

        fn child(&self, name: &str) -> NodeRef {
            let id = self
                .tree
                .children(self.dir)
                .find(|&c| self.tree[c].name() == name.as_bytes())
                .unwrap();
            self.tree.node_ref(id)
        }
    }

    /// /data containing: big (dir, 3 files), small file, link (symlink),
    /// excluded, error dir, hard links.
    fn sample() -> (Engine, Browser) {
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
        let e = Engine::new(t, root);
        let mut b = Browser::default();
        e.list(&mut b);
        (e, b)
    }

    fn render(b: &mut Browser, o: &ViewOptions, rows: usize, cols: usize) -> Screen {
        let mut s = Screen::new(rows, cols, Theme::new(ColorScheme::Off));
        b.draw(&mut s, o);
        b.draw_popup(&mut s, o);
        s
    }

    #[test]
    fn layout_of_the_listing() {
        let (_, mut b) = sample();
        let o = opts();
        let s = render(&mut b, &o, 24, 80);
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
        let (mut e, mut b) = sample();
        let o = opts();
        e.press(&mut b, Key::Char('g'), &o);
        let s = render(&mut b, &o, 24, 80);
        assert_eq!(trimmed(&s, 2), "    3.0 MiB [ 99.7%] /big");
        e.press(&mut b, Key::Char('g'), &o);
        let s = render(&mut b, &o, 24, 80);
        assert_eq!(trimmed(&s, 2), "    3.0 MiB [ 99.7% ###########] /big");
        e.press(&mut b, Key::Char('g'), &o);
        let s = render(&mut b, &o, 24, 80);
        assert_eq!(trimmed(&s, 2), "    3.0 MiB /big");
    }

    #[test]
    fn apparent_size_and_item_counts() {
        let (mut e, mut b) = sample();
        let o = opts();
        e.press(&mut b, Key::Char('a'), &o);
        e.press(&mut b, Key::Char('c'), &o);
        let s = render(&mut b, &o, 24, 80);
        assert_eq!(trimmed(&s, 2), "    1.5 MiB [###########]      4 /big");
        assert_eq!(trimmed(&s, 3), "H   4.0 KiB [           ]         hl");
    }

    #[test]
    fn navigation_into_directories_and_back() {
        let (mut e, mut b) = sample();
        let o = opts();
        let big = e.child("big");
        assert_eq!(e.press(&mut b, Key::Enter, &o), Action::Open(big));
        let s = render(&mut b, &o, 24, 80);
        assert_eq!(trimmed(&s, 1), format!("--- /data/big {}", "-".repeat(66)));
        assert_eq!(trimmed(&s, 2), format!("{}/..", " ".repeat(26)));
        // `..` and Enter goes back up, with the cursor on `big` again.
        e.press(&mut b, Key::Enter, &o);
        let s = render(&mut b, &o, 24, 80);
        assert_eq!(trimmed(&s, 1), format!("--- /data {}", "-".repeat(70)));
        assert!(s.cell(2, 20).style.reverse);
        // Left at the root does nothing.
        assert_eq!(e.press(&mut b, Key::Left, &o), Action::None);
        // Entering a file does nothing.
        e.press(&mut b, Key::Down, &o);
        assert_eq!(e.press(&mut b, Key::Right, &o), Action::None);
    }

    #[test]
    fn the_cursor_is_remembered_per_directory() {
        let (mut e, mut b) = sample();
        let o = opts();
        e.press(&mut b, Key::Enter, &o);
        e.press(&mut b, Key::Down, &o);
        e.press(&mut b, Key::Down, &o);
        let in_big = b.view.selected_entry().unwrap().node;
        e.press(&mut b, Key::Left, &o);
        e.press(&mut b, Key::Down, &o);
        assert_ne!(b.view.selected_entry().unwrap().node, e.child("big"));
        e.press(&mut b, Key::Up, &o);
        e.press(&mut b, Key::Enter, &o);
        assert_eq!(b.view.selected_entry().unwrap().node, in_big);
    }

    #[test]
    fn sort_keys_toggle_direction() {
        let (mut e, mut b) = sample();
        let o = opts();
        e.press(&mut b, Key::Char('n'), &o);
        let s = render(&mut b, &o, 24, 80);
        assert!(trimmed(&s, 2).ends_with("/big"));
        assert!(trimmed(&s, 7).ends_with(" small"));
        e.press(&mut b, Key::Char('n'), &o);
        let s = render(&mut b, &o, 24, 80);
        assert!(trimmed(&s, 2).ends_with(" small"));
        e.press(&mut b, Key::Char('s'), &o);
        let s = render(&mut b, &o, 24, 80);
        assert!(trimmed(&s, 2).ends_with("/big"));
    }

    #[test]
    fn hidden_toggle_hides_excluded() {
        let (mut e, mut b) = sample();
        let o = opts();
        assert_eq!(e.press(&mut b, Key::Char('e'), &o), Action::Hide(true));
        let s = render(&mut b, &o, 24, 80);
        assert!((2..24).all(|r| !s.row_text(r).contains("skipped")));
    }

    #[test]
    fn read_only_and_import_messages() {
        let (mut e, mut b) = sample();
        let mut o = opts();
        o.read_only = ReadOnly::NoDelete;
        assert_eq!(e.press(&mut b, Key::Char('d'), &o), Action::None);
        let s = render(&mut b, &o, 24, 80);
        assert!(trimmed(&s, 0).ends_with("[read-only]"));
        assert!(
            s.row_text(11)
                .contains("File deletion disabled in read-only mode.")
        );
        // Any key dismisses the message without acting.
        assert_eq!(e.press(&mut b, Key::Char('q'), &o), Action::None);
        let s = render(&mut b, &o, 24, 80);
        assert!(!s.row_text(11).contains("disabled"));
        // Shell is still available with a single -r.
        assert_eq!(e.press(&mut b, Key::Char('b'), &o), Action::Shell);
        o.read_only = ReadOnly::NoShell;
        assert_eq!(e.press(&mut b, Key::Char('b'), &o), Action::None);
        e.press(&mut b, Key::Char('x'), &o);
        o.imported = true;
        o.read_only = ReadOnly::Off;
        assert_eq!(e.press(&mut b, Key::Char('r'), &o), Action::None);
        let s = render(&mut b, &o, 24, 80);
        assert!(trimmed(&s, 0).ends_with("[imported]"));
        assert!(
            s.row_text(11)
                .contains("Directory imported from file, won't refresh.")
        );
    }

    #[test]
    fn delete_picks_the_next_item() {
        let (mut e, mut b) = sample();
        let o = opts();
        // Listed by size: big, hl, small, empty, skipped, link.
        match e.press(&mut b, Key::Char('d'), &o) {
            Action::Delete { target, next } => {
                assert_eq!(target.node, e.child("big"));
                assert_eq!(next, Some(e.child("hl")));
            }
            other => panic!("{other:?}"),
        }
        e.press(&mut b, Key::End, &o);
        match e.press(&mut b, Key::Char('d'), &o) {
            Action::Delete { target, next } => {
                assert_eq!(target.node, e.child("link"));
                assert_eq!(next, Some(e.child("skipped")));
                // Once the engine no longer lists it, the next is selected.
                b.select_after_delete(target.node, next);
                let id = e.tree.resolve(target.node).unwrap();
                e.tree.remove_subtree(id);
                e.list(&mut b);
                assert_eq!(b.view.selected_entry().unwrap().node, e.child("skipped"));
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn quit_with_and_without_confirmation() {
        let (mut e, mut b) = sample();
        let mut o = opts();
        assert_eq!(e.press(&mut b, Key::Char('q'), &o), Action::Quit);
        o.confirm_quit = true;
        assert_eq!(e.press(&mut b, Key::Char('q'), &o), Action::ConfirmQuit);
        // With the info window open, q only closes it.
        e.press(&mut b, Key::Char('i'), &o);
        assert_eq!(e.press(&mut b, Key::Char('q'), &o), Action::None);
        assert_eq!(e.press(&mut b, Key::Char('q'), &o), Action::ConfirmQuit);
        // Before anything is listed, q still quits.
        let mut empty = Browser::default();
        assert_eq!(empty.key(Key::Char('q'), 24, &o), Action::ConfirmQuit);
    }

    #[test]
    fn info_window_with_links_page() {
        let (mut e, mut b) = sample();
        let o = opts();
        e.press(&mut b, Key::Down, &o);
        e.press(&mut b, Key::Char('i'), &o);
        let s = render(&mut b, &o, 24, 80);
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

        // Right switches to the links page instead of opening anything (and
        // asks for the paths), and Up scrolls the link list instead of
        // moving the cursor.
        let hl = e.child("hl");
        assert_eq!(e.press(&mut b, Key::Right, &o), Action::Links(hl));
        e.press(&mut b, Key::Up, &o);
        let s = render(&mut b, &o, 24, 80);
        assert!(s.row_text(9).contains("/data/big/hl2"));
        assert_eq!(b.view.selected_entry().unwrap().node, hl);
        // Back on the first page, Up moves the cursor; an item without other
        // links has no tabs.
        e.press(&mut b, Key::Char('1'), &o);
        e.press(&mut b, Key::Up, &o);
        let s = render(&mut b, &o, 24, 80);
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
        let mut e = Engine::new(t, root);
        let mut b = Browser::default();
        e.list(&mut b);
        let mut o = opts();
        // m does nothing without -e.
        e.press(&mut b, Key::Char('m'), &o);
        let s = render(&mut b, &o, 24, 80);
        assert!(!s.row_text(2).contains("1970"));
        o.extended = true;
        // SAFETY: tests touching TZ do not run concurrently with readers.
        unsafe { std::env::set_var("TZ", "UTC") };
        crate::format::init_timezone();
        e.press(&mut b, Key::Char('m'), &o);
        let s = render(&mut b, &o, 24, 80);
        assert_eq!(
            trimmed(&s, 2),
            "   10.0   B [###########]  1970-01-02 00:00:00 +0000  f"
        );
        e.press(&mut b, Key::Char('i'), &o);
        let s = render(&mut b, &o, 24, 80);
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
        let e = Engine::new(t, root);
        let mut b = Browser::default();
        e.list(&mut b);
        let s = render(&mut b, &opts(), 20, 60);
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
        let mut e = Engine::new(t, root);
        let mut b = Browser::default();
        b.set_cached_since(86400);
        e.list(&mut b);
        let o = opts();
        let s = render(&mut b, &o, 24, 80);
        assert_eq!(trimmed(&s, 2), " ~  1.0 MiB [###########] /big");
        // A directory read on its own is current; the files of an
        // unchecked directory are not.
        assert_eq!(trimmed(&s, 3), "e   2.0 KiB [           ] /empty");
        assert_eq!(trimmed(&s, 4), " ~  1.0 KiB [           ]  small");
        assert!(s.cell(4, 5).style.dim && !s.cell(4, 20).style.dim && !s.cell(3, 5).style.dim);
        assert!(trimmed(&s, 23).starts_with("~Total disk usage:"));

        // The top level is read: its files are current, `big` is not.
        e.tree.set_verified(root, true);
        e.list(&mut b);
        let s = render(&mut b, &o, 24, 80);
        assert_eq!(trimmed(&s, 2), " ~  1.0 MiB [###########] /big");
        assert_eq!(trimmed(&s, 3), "e   2.0 KiB [           ] /empty");
        assert_eq!(trimmed(&s, 4), "    1.0 KiB [           ]  small");
        e.press(&mut b, Key::Char('i'), &o);
        let s = render(&mut b, &o, 24, 80);
        assert!(
            s.row_text(15).contains("Checked: no, cached 1970-01-02"),
            "{}",
            s.row_text(15)
        );

        e.tree.set_verified(big, true);
        e.list(&mut b);
        let s = render(&mut b, &o, 24, 80);
        assert!(s.row_text(15).contains("Checked: yes"));
        assert!(trimmed(&s, 23).starts_with(" Total disk usage:"));
    }

    #[test]
    fn messages_wrap_and_queue() {
        let (mut e, mut b) = sample();
        let o = opts();
        let before = b.view.selected();
        b.show_message("first ".repeat(15).trim_end().to_owned());
        b.show_message("second");
        let s = render(&mut b, &o, 24, 80);
        let text: Vec<String> = (0..24).map(|r| s.row_text(r)).collect();
        assert!(text.iter().any(|r| r.contains("Message")));
        // 15 words of 6 columns do not fit in one line of 56.
        assert_eq!(text.iter().filter(|r| r.contains("first first")).count(), 2);
        assert_eq!(e.press(&mut b, Key::Down, &o), Action::None);
        let s = render(&mut b, &o, 24, 80);
        assert!((0..24).any(|r| s.row_text(r).contains("second")));
        // The cursor did not move while messages were shown.
        e.press(&mut b, Key::Char('x'), &o);
        assert!(!b.has_message());
        assert_eq!(b.view.selected(), before);
        assert_eq!(wrap_words("a bb ccc", 4, 5), ["a bb", "ccc"]);
        assert_eq!(wrap_words("one two three four", 9, 1), ["one t ..."]);
    }

    #[test]
    fn nothing_to_display() {
        let mut b = Browser::default();
        let s = render(&mut b, &opts(), 20, 60);
        assert_eq!(trimmed(&s, 19), " No items to display.");
        assert_eq!(trimmed(&s, 1), "-".repeat(60));
    }
}
