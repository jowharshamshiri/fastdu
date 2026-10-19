//! The listing of the directory being browsed: sort order, hidden items,
//! the cursor and the scroll position.
//!
//! The listing is materialized when a directory is opened (or re-sorted,
//! filtered or reloaded), so moving the cursor and drawing only touch the
//! rows on screen. The cursor position of every directory is remembered in
//! its children's [`Flags::SELECTED`] bit, so returning to a directory puts
//! the cursor back where it was.
//!
//! The rows refer to tree nodes: after the tree changes, the owner must
//! call [`DirList::reload`] (or open another directory) before using the
//! listing again.

use std::cmp::Ordering;

use crate::model::{Flags, Node, NodeId, Tree};

/// A row of the listing: the `..` entry or a child of the open directory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Row {
    Parent,
    Node(NodeId),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SortCol {
    Name,
    Size,
    Asize,
    Items,
    Mtime,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sort {
    pub col: SortCol,
    pub desc: bool,
    pub dirs_first: bool,
}

/// What just happened, which determines how the scroll position follows
/// the cursor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TopHint {
    /// Keep the scroll position if the cursor is visible, otherwise center.
    Keep,
    /// The cursor moved down: scroll just enough to show it at the bottom.
    Down,
    /// The cursor moved up: scroll just enough to show it at the top.
    Up,
    /// The list was reordered or replaced: center the cursor.
    Reset,
}

pub struct DirList {
    dir: Option<NodeId>,
    has_parent: bool,
    parent_selected: bool,
    sort: Sort,
    hide: bool,
    /// All children of the open directory, sorted.
    entries: Vec<NodeId>,
    /// The visible rows, in display order.
    rows: Vec<Row>,
    /// Index into `rows`; meaningless while `rows` is empty.
    cursor: usize,
    /// The cursor is on the first row and the user has not moved it: it
    /// stays there while the listing changes (as it fills in during a
    /// scan), instead of following its item.
    at_top: bool,
    /// Index of the first row on screen.
    top: Option<usize>,
    max_size: u64,
    max_asize: u64,
}

impl Default for DirList {
    fn default() -> DirList {
        DirList {
            dir: None,
            has_parent: false,
            parent_selected: false,
            sort: Sort {
                col: SortCol::Size,
                desc: true,
                dirs_first: false,
            },
            hide: false,
            entries: Vec::new(),
            rows: Vec::new(),
            cursor: 0,
            at_top: false,
            top: None,
            max_size: 0,
            max_asize: 0,
        }
    }
}

/// Hidden files: dot files, backups ending in `~` and excluded items.
fn is_hidden_name(node: &Node) -> bool {
    node.flags().contains(Flags::EXL)
        || node.name().first() == Some(&b'.')
        || node.name().last() == Some(&b'~')
}

fn cmp_nodes(tree: &Tree, sort: Sort, a: NodeId, b: NodeId) -> Ordering {
    let (x, y) = (&tree[a], &tree[b]);
    if sort.dirs_first && x.is_dir() != y.is_dir() {
        return if x.is_dir() {
            Ordering::Less
        } else {
            Ordering::Greater
        };
    }
    let name = || x.name().cmp(y.name());
    let size = || x.size().cmp(&y.size());
    let asize = || x.asize().cmp(&y.asize());
    let items = || x.items().cmp(&y.items());
    let mtime = || {
        let m = |id| tree.latest_mtime(id).unwrap_or(0);
        m(a).cmp(&m(b))
    };
    let r = match sort.col {
        SortCol::Name => name().then_with(size).then_with(asize).then_with(items),
        SortCol::Size => size().then_with(asize).then_with(name).then_with(items),
        SortCol::Asize => asize().then_with(size).then_with(name).then_with(items),
        SortCol::Items => items().then_with(size).then_with(asize).then_with(name),
        SortCol::Mtime => mtime().then_with(size).then_with(name).then_with(items),
    };
    if sort.desc { r.reverse() } else { r }
}

impl DirList {
    pub fn dir(&self) -> Option<NodeId> {
        self.dir
    }

    pub fn sort(&self) -> Sort {
        self.sort
    }

    pub fn hiding(&self) -> bool {
        self.hide
    }

    /// Largest disk usage and apparent size among the listed items.
    pub fn max_sizes(&self) -> (u64, u64) {
        (self.max_size, self.max_asize)
    }

    /// Opens a directory: lists and sorts it and restores its remembered
    /// cursor.
    pub fn open(&mut self, tree: &mut Tree, dir: NodeId) {
        self.dir = Some(dir);
        self.has_parent = tree[dir].parent().is_some();
        self.parent_selected = false;
        self.top = None;
        self.at_top = false;
        self.reload(tree);
        self.at_top = self.cursor == 0;
    }

    /// Closes the open directory: its nodes are about to go away.
    pub fn close(&mut self) {
        self.dir = None;
        self.has_parent = false;
        self.parent_selected = false;
        self.entries.clear();
        self.rows.clear();
        self.top = None;
        self.max_size = 0;
        self.max_asize = 0;
    }

    /// Lists the open directory again after the tree changed, keeping the
    /// sort order, the cursor (if its item still exists) and the scroll
    /// position as far as possible.
    pub fn reload(&mut self, tree: &mut Tree) {
        let dir = self.dir.expect("reload without an open directory");
        self.entries = tree.children(dir).collect();
        self.sort_entries(tree);
        self.rebuild(tree);
    }

    fn sort_entries(&mut self, tree: &Tree) {
        let sort = self.sort;
        self.entries.sort_by(|&a, &b| cmp_nodes(tree, sort, a, b));
    }

    fn is_selected(&self, tree: &Tree, row: Row) -> bool {
        match row {
            Row::Parent => self.parent_selected,
            Row::Node(id) => tree[id].flags().contains(Flags::SELECTED),
        }
    }

    fn set_selected(&mut self, tree: &mut Tree, row: Row, on: bool) {
        match row {
            Row::Parent => self.parent_selected = on,
            Row::Node(id) => tree.set_selected(id, on),
        }
    }

    /// Recomputes the visible rows and makes exactly one of them the
    /// cursor: the remembered one if it is visible, else the first.
    fn rebuild(&mut self, tree: &mut Tree) {
        self.rows.clear();
        if self.has_parent {
            self.rows.push(Row::Parent);
        }
        let hide = self.hide;
        self.rows.extend(
            self.entries
                .iter()
                .filter(|&&id| !(hide && is_hidden_name(&tree[id])))
                .map(|&id| Row::Node(id)),
        );
        self.max_size = self
            .entries
            .iter()
            .map(|&c| tree[c].size())
            .max()
            .unwrap_or(0);
        self.max_asize = self
            .entries
            .iter()
            .map(|&c| tree[c].asize())
            .max()
            .unwrap_or(0);

        let cursor = if self.at_top {
            Some(0)
        } else {
            self.rows.iter().position(|&r| self.is_selected(tree, r))
        };
        for &id in &self.entries {
            tree.set_selected(id, false);
        }
        self.parent_selected = false;
        self.cursor = cursor.unwrap_or(0);
        if let Some(&row) = self.rows.get(self.cursor) {
            self.set_selected(tree, row, true);
        }
        if self.top.is_some_and(|t| t >= self.rows.len()) {
            self.top = None;
        }
    }

    /// Moves the cursor at the user's request.
    fn set_cursor(&mut self, tree: &mut Tree, index: usize) {
        self.at_top = false;
        if let Some(&old) = self.rows.get(self.cursor) {
            self.set_selected(tree, old, false);
        }
        self.cursor = index;
        let row = self.rows[index];
        self.set_selected(tree, row, true);
    }

    fn clamped(&self, offset: i64) -> usize {
        let last = self.rows.len() as i64 - 1;
        (self.cursor as i64).saturating_add(offset).clamp(0, last) as usize
    }

    /// The row `offset` rows away from the cursor, stopping at the ends of
    /// the list. `None` only when there is nothing to display.
    pub fn get(&self, offset: i64) -> Option<Row> {
        if self.rows.is_empty() {
            return None;
        }
        Some(self.rows[self.clamped(offset)])
    }

    pub fn selected(&self) -> Option<Row> {
        self.get(0)
    }

    /// Moves the cursor by `offset` rows, stopping at the ends.
    pub fn move_by(&mut self, tree: &mut Tree, offset: i64) {
        if !self.rows.is_empty() {
            let index = self.clamped(offset);
            self.set_cursor(tree, index);
        }
    }

    /// Moves the cursor to the item `id` if it is a visible row.
    pub fn select_node(&mut self, tree: &mut Tree, id: NodeId) {
        if let Some(index) = self.rows.iter().position(|&r| r == Row::Node(id)) {
            self.set_cursor(tree, index);
        }
    }

    /// Updates and returns the first row shown on a screen of `rows` lines
    /// (the list area is `rows - 3` lines). The cursor always stays visible,
    /// and a list that is longer than the area fills it completely.
    pub fn top(&mut self, hint: TopHint, rows: i32) -> Option<Row> {
        if self.rows.is_empty() {
            self.top = None;
            return None;
        }
        let area = i64::from(rows - 3);
        if hint == TopHint::Reset {
            self.top = None;
        }
        let cursor = self.cursor as i64;
        let mut top = match self.top.map(|t| t as i64) {
            Some(t) if t <= cursor && cursor - t < area => t,
            _ => {
                let back = match hint {
                    TopHint::Up => 0,
                    TopHint::Down => area - 1,
                    TopHint::Keep | TopHint::Reset => area / 2,
                };
                (cursor - back.max(0)).max(0)
            }
        };
        // A list that does not reach the bottom of the area is scrolled back
        // to fill it.
        let len = self.rows.len() as i64;
        if len - top < area {
            top = (len - area).max(0);
        }
        self.top = Some(top as usize);
        Some(self.rows[top as usize])
    }

    /// The rows on screen: at most `count` rows from the current top.
    pub fn visible_rows(&self, count: usize) -> &[Row] {
        match self.top {
            Some(top) => &self.rows[top..self.rows.len().min(top + count)],
            None => &[],
        }
    }

    /// Changes the sort order; the cursor stays on its item.
    pub fn set_sort(&mut self, tree: &mut Tree, sort: Sort, rows: i32) {
        self.sort = sort;
        if self.dir.is_some() {
            self.sort_entries(tree);
            self.rebuild(tree);
            self.top(TopHint::Reset, rows);
        }
    }

    /// Shows or hides hidden and excluded items.
    pub fn set_hide(&mut self, tree: &mut Tree, hide: bool, rows: i32) {
        self.hide = hide;
        if self.dir.is_some() {
            self.rebuild(tree);
            self.top(TopHint::Keep, rows);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Attach, Ext, NewNode};

    fn add(t: &mut Tree, parent: NodeId, name: &str, size: u64, dir: bool) -> NodeId {
        t.insert(
            Attach::Child(parent),
            NewNode {
                name: name.as_bytes().into(),
                flags: if dir { Flags::DIR } else { Flags::FILE },
                size,
                asize: size,
                ..NewNode::default()
            },
        )
    }

    fn tree_with(names: &[(&str, u64)]) -> (Tree, NodeId, NodeId) {
        let mut t = Tree::new(true);
        let root = t.insert(
            Attach::Root,
            NewNode {
                name: b"/r".as_slice().into(),
                flags: Flags::DIR,
                ..NewNode::default()
            },
        );
        let d = add(&mut t, root, "d", 0, true);
        for &(n, s) in names {
            add(&mut t, d, n, s, false);
        }
        (t, root, d)
    }

    fn names(t: &Tree, rows: &[Row]) -> Vec<String> {
        rows.iter()
            .map(|r| match r {
                Row::Parent => "..".to_owned(),
                Row::Node(id) => String::from_utf8_lossy(t[*id].name()).into_owned(),
            })
            .collect()
    }

    fn name_of(t: &Tree, row: Option<Row>) -> String {
        names(t, &[row.unwrap()]).remove(0)
    }

    fn flagged(t: &Tree, dir: NodeId) -> usize {
        t.children(dir)
            .filter(|&c| t[c].flags().contains(Flags::SELECTED))
            .count()
    }

    #[test]
    fn default_sort_is_size_descending_with_tie_breaks() {
        let (mut t, _, d) = tree_with(&[("b", 10), ("a", 10), ("c", 30), ("z", 1)]);
        let mut l = DirList::default();
        l.open(&mut t, d);
        l.top(TopHint::Reset, 20);
        assert_eq!(names(&t, l.visible_rows(10)), ["..", "c", "b", "a", "z"]);
        // Without a remembered cursor, the first row (`..`) is selected.
        assert_eq!(name_of(&t, l.selected()), "..");
    }

    #[test]
    fn name_sort_and_dirs_first() {
        let (mut t, _, d) = tree_with(&[("b", 1), ("a", 5)]);
        add(&mut t, d, "zdir", 0, true);
        let mut l = DirList::default();
        l.open(&mut t, d);
        let sort = Sort {
            col: SortCol::Name,
            desc: false,
            dirs_first: true,
        };
        l.set_sort(&mut t, sort, 20);
        assert_eq!(names(&t, l.visible_rows(10)), ["..", "zdir", "a", "b"]);
        l.set_sort(&mut t, Sort { desc: true, ..sort }, 20);
        // Directories stay first even in descending order.
        assert_eq!(names(&t, l.visible_rows(10)), ["..", "zdir", "b", "a"]);
    }

    #[test]
    fn mtime_sort_uses_extended_info() {
        let (mut t, _, d) = tree_with(&[]);
        for (n, m) in [("old", 1), ("new", 9), ("mid", 5)] {
            t.insert(
                Attach::Child(d),
                NewNode {
                    name: n.as_bytes().into(),
                    flags: Flags::FILE,
                    ext: Some(Ext {
                        mtime: m,
                        ..Ext::default()
                    }),
                    ..NewNode::default()
                },
            );
        }
        let mut l = DirList::default();
        l.open(&mut t, d);
        let sort = Sort {
            col: SortCol::Mtime,
            desc: true,
            dirs_first: false,
        };
        l.set_sort(&mut t, sort, 20);
        assert_eq!(names(&t, l.visible_rows(10)), ["..", "new", "mid", "old"]);
    }

    #[test]
    fn sorting_keeps_the_cursor_on_its_item() {
        let (mut t, _, d) = tree_with(&[("a", 1), ("b", 2), ("c", 3)]);
        let mut l = DirList::default();
        l.open(&mut t, d);
        l.move_by(&mut t, 1);
        assert_eq!(name_of(&t, l.selected()), "c");
        let sort = Sort {
            col: SortCol::Name,
            desc: false,
            dirs_first: false,
        };
        l.set_sort(&mut t, sort, 20);
        assert_eq!(names(&t, l.visible_rows(10)), ["..", "a", "b", "c"]);
        assert_eq!(name_of(&t, l.selected()), "c");
    }

    #[test]
    fn hiding_skips_dotfiles_backups_and_moves_cursor() {
        let (mut t, _, d) = tree_with(&[(".hidden", 100), ("file~", 50), ("plain", 10)]);
        let mut l = DirList::default();
        l.open(&mut t, d);
        l.move_by(&mut t, 1);
        assert_eq!(name_of(&t, l.selected()), ".hidden");
        l.set_hide(&mut t, true, 20);
        assert_eq!(names(&t, l.visible_rows(10)), ["..", "plain"]);
        assert_eq!(name_of(&t, l.selected()), "..");
        // The hidden item no longer holds the remembered cursor.
        assert_eq!(flagged(&t, d), 0);
        l.set_hide(&mut t, false, 20);
        assert_eq!(l.visible_rows(10).len(), 4);
        assert_eq!(name_of(&t, l.selected()), "..");
    }

    #[test]
    fn cursor_is_remembered_per_directory() {
        let (mut t, root, d) = tree_with(&[("x", 3), ("y", 2)]);
        let mut l = DirList::default();
        l.open(&mut t, d);
        l.move_by(&mut t, 2);
        assert_eq!(name_of(&t, l.selected()), "y");
        l.open(&mut t, root);
        l.open(&mut t, d);
        assert_eq!(name_of(&t, l.selected()), "y");
        assert_eq!(flagged(&t, d), 1);
    }

    #[test]
    fn movement_stops_at_ends() {
        let (mut t, _, d) = tree_with(&[("a", 3), ("b", 2), ("c", 1)]);
        let mut l = DirList::default();
        l.open(&mut t, d);
        assert_eq!(name_of(&t, l.get(100)), "c");
        assert_eq!(name_of(&t, l.get(i64::MIN)), "..");
        l.move_by(&mut t, i64::MAX);
        assert_eq!(name_of(&t, l.selected()), "c");
    }

    #[test]
    fn reload_after_removal_falls_back_to_the_first_row() {
        let (mut t, _, d) = tree_with(&[("a", 3), ("b", 2), ("c", 1)]);
        let mut l = DirList::default();
        l.open(&mut t, d);
        l.move_by(&mut t, 2);
        let Some(Row::Node(b)) = l.selected() else {
            panic!("b is selected")
        };
        t.remove_subtree(b);
        l.reload(&mut t);
        l.top(TopHint::Keep, 20);
        assert_eq!(names(&t, l.visible_rows(10)), ["..", "a", "c"]);
        assert_eq!(name_of(&t, l.selected()), "..");
        let Some(Row::Node(c)) = l.get(2) else {
            panic!("c is listed")
        };
        l.select_node(&mut t, c);
        assert_eq!(name_of(&t, l.selected()), "c");
        assert_eq!(flagged(&t, d), 1);
    }

    #[test]
    fn a_cursor_left_at_the_top_stays_there_while_the_listing_changes() {
        let (mut t, _, d) = tree_with(&[("a", 1), ("b", 2)]);
        // A new largest item comes first; the untouched cursor stays on the
        // first row.
        let root = t[d].parent().unwrap();
        let mut l = DirList::default();
        l.open(&mut t, root);
        assert_eq!(name_of(&t, l.selected()), "d");
        add(&mut t, root, "huge", 1000, false);
        l.reload(&mut t);
        assert_eq!(name_of(&t, l.selected()), "huge");
        // Once moved, it follows its item.
        l.move_by(&mut t, 1);
        add(&mut t, root, "huger", 2000, false);
        l.reload(&mut t);
        assert_eq!(name_of(&t, l.selected()), "d");
    }

    #[test]
    fn top_follows_cursor_and_fills_the_screen() {
        let files: Vec<(String, u64)> = (0..30).map(|i| (format!("f{i:02}"), 100 - i)).collect();
        let refs: Vec<(&str, u64)> = files.iter().map(|(n, s)| (n.as_str(), *s)).collect();
        let (mut t, _, d) = tree_with(&refs);
        let mut l = DirList::default();
        l.open(&mut t, d);
        let rows = 13; // 10 list lines
        assert_eq!(l.top(TopHint::Reset, rows), Some(Row::Parent));

        // Moving down past the bottom scrolls so the cursor is the last line.
        for _ in 0..12 {
            l.move_by(&mut t, 1);
            l.top(TopHint::Down, rows);
        }
        let shown = names(&t, l.visible_rows(10));
        assert_eq!(shown.first().unwrap(), "f02");
        assert_eq!(shown.last().unwrap(), "f11");

        // Jumping to the end shows the last 10 rows.
        l.move_by(&mut t, 1 << 30);
        l.top(TopHint::Down, rows);
        let shown = names(&t, l.visible_rows(10));
        assert_eq!(shown.first().unwrap(), "f20");
        assert_eq!(shown.last().unwrap(), "f29");

        // Moving up past the top scrolls so the cursor is the first line.
        for _ in 0..10 {
            l.move_by(&mut t, -1);
            l.top(TopHint::Up, rows);
        }
        assert_eq!(names(&t, l.visible_rows(10))[0], "f19");

        // A reset centers the cursor.
        l.top(TopHint::Reset, rows);
        assert_eq!(names(&t, l.visible_rows(10))[0], "f14");
    }

    #[test]
    fn large_directories_page_through_all_rows() {
        let (mut t, _, d) = tree_with(&[]);
        for i in 0..200_000u64 {
            add(&mut t, d, &format!("f{i:06}"), 1_000_000 - i, false);
        }
        let mut l = DirList::default();
        l.open(&mut t, d);
        let rows = 50;
        for _ in 0..1000 {
            l.move_by(&mut t, 47);
            l.top(TopHint::Down, rows);
        }
        assert_eq!(name_of(&t, l.selected()), "f046999");
        assert_eq!(names(&t, l.visible_rows(47)).last().unwrap(), "f046999");
        assert_eq!(flagged(&t, d), 1);
    }

    #[test]
    fn root_listing_has_no_parent_row_and_empty_dirs_only_parent() {
        let (mut t, root, d) = tree_with(&[]);
        let mut l = DirList::default();
        l.open(&mut t, root);
        assert!(l.visible_rows(10).is_empty());
        l.top(TopHint::Reset, 20);
        assert_eq!(names(&t, l.visible_rows(10)), ["d"]);
        l.open(&mut t, d);
        l.top(TopHint::Reset, 20);
        assert_eq!(names(&t, l.visible_rows(10)), [".."]);
    }
}
