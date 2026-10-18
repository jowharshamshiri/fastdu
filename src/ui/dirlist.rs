//! The listing of the directory being browsed: sort order, hidden items,
//! the cursor and the scroll position.
//!
//! The cursor position of every directory is remembered in its children's
//! [`Flags::SELECTED`] bit, so returning to a directory puts the cursor back
//! where it was.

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
    max_size: u64,
    max_asize: u64,
    /// Index of the first row on screen.
    top: Option<usize>,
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
            max_size: 0,
            max_asize: 0,
            top: None,
        }
    }
}

/// Hidden files: dot files, backups ending in `~` and excluded items.
fn is_hidden_name(node: &Node) -> bool {
    node.flags().contains(Flags::EXL)
        || node.name().first() == Some(&b'.')
        || node.name().last() == Some(&b'~')
}

fn cmp_nodes(sort: Sort, x: &Node, y: &Node) -> Ordering {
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
        let m = |n: &Node| n.ext().map_or(0, |e| e.mtime);
        m(x).cmp(&m(y))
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

    fn len(&self, tree: &Tree) -> usize {
        self.dir.map_or(0, |d| tree[d].children().len()) + usize::from(self.has_parent)
    }

    fn row_at(&self, tree: &Tree, i: usize) -> Row {
        if self.has_parent && i == 0 {
            Row::Parent
        } else {
            let dir = self.dir.expect("rows exist only for an open directory");
            Row::Node(tree[dir].children()[i - usize::from(self.has_parent)])
        }
    }

    fn index_of(&self, tree: &Tree, row: Row) -> Option<usize> {
        match row {
            Row::Parent => self.has_parent.then_some(0),
            Row::Node(id) => {
                let dir = self.dir?;
                tree[dir]
                    .children()
                    .iter()
                    .position(|&c| c == id)
                    .map(|p| p + usize::from(self.has_parent))
            }
        }
    }

    fn hidden_at(&self, tree: &Tree, i: usize) -> bool {
        match self.row_at(tree, i) {
            Row::Parent => false,
            Row::Node(id) => self.hide && is_hidden_name(&tree[id]),
        }
    }

    fn selected_at(&self, tree: &Tree, i: usize) -> bool {
        match self.row_at(tree, i) {
            Row::Parent => self.parent_selected,
            Row::Node(id) => tree[id].flags().contains(Flags::SELECTED),
        }
    }

    fn set_selected_at(&mut self, tree: &mut Tree, i: usize, on: bool) {
        match self.row_at(tree, i) {
            Row::Parent => self.parent_selected = on,
            Row::Node(id) => tree.set_selected(id, on),
        }
    }

    /// The next visible row after `i`, or the first visible row.
    fn next_index(&self, tree: &Tree, i: Option<usize>) -> Option<usize> {
        let start = i.map_or(0, |i| i + 1);
        (start..self.len(tree)).find(|&j| !self.hidden_at(tree, j))
    }

    /// The previous visible row before `i`.
    fn prev_index(&self, tree: &Tree, i: usize) -> Option<usize> {
        (0..i).rev().find(|&j| !self.hidden_at(tree, j))
    }

    /// The cursor row. When the remembered row has disappeared (e.g. it was
    /// just deleted), the cursor is on the first visible row.
    fn selected_index(&self, tree: &Tree) -> Option<usize> {
        (0..self.len(tree))
            .find(|&j| !self.hidden_at(tree, j) && self.selected_at(tree, j))
            .or_else(|| self.next_index(tree, None))
    }

    /// Opens a directory: sorts it and restores its remembered cursor.
    pub fn open(&mut self, tree: &mut Tree, dir: NodeId) {
        self.dir = Some(dir);
        self.has_parent = tree[dir].parent().is_some();
        self.parent_selected = false;
        self.top = None;
        let sort = self.sort;
        tree.sort_children(dir, |a, b| cmp_nodes(sort, a, b));
        self.fixup(tree);
    }

    /// Detaches from any directory (nothing to display).
    pub fn close(&mut self) {
        self.dir = None;
        self.has_parent = false;
        self.parent_selected = false;
        self.top = None;
        self.max_size = 0;
        self.max_asize = 0;
    }

    /// Ensures exactly one visible row is selected and recomputes the
    /// largest item sizes.
    fn fixup(&mut self, tree: &mut Tree) {
        let mut found = false;
        for i in 0..self.len(tree) {
            if self.selected_at(tree, i) {
                if self.hidden_at(tree, i) || found {
                    self.set_selected_at(tree, i, false);
                } else {
                    found = true;
                }
            }
        }
        if !found && let Some(first) = self.next_index(tree, None) {
            self.set_selected_at(tree, first, true);
        }
        let dir = self.dir.expect("fixup of an open directory");
        let children = tree[dir].children();
        self.max_size = children.iter().map(|&c| tree[c].size()).max().unwrap_or(0);
        self.max_asize = children.iter().map(|&c| tree[c].asize()).max().unwrap_or(0);
    }

    /// The row `offset` visible rows away from the cursor, stopping at the
    /// ends of the list. `None` only when there is nothing to display.
    pub fn get(&self, tree: &Tree, offset: i64) -> Option<Row> {
        let sel = self.selected_index(tree)?;
        let mut i = sel;
        if offset > 0 {
            for _ in 0..offset {
                match self.next_index(tree, Some(i)) {
                    Some(n) => i = n,
                    None => break,
                }
            }
        } else {
            for _ in 0..offset.unsigned_abs() {
                match self.prev_index(tree, i) {
                    Some(p) => i = p,
                    None => break,
                }
            }
        }
        Some(self.row_at(tree, i))
    }

    pub fn selected(&self, tree: &Tree) -> Option<Row> {
        self.get(tree, 0)
    }

    /// Moves the cursor to `row` if it is a visible row of this listing.
    pub fn select(&mut self, tree: &mut Tree, row: Row) {
        let Some(i) = self.index_of(tree, row) else {
            return;
        };
        if self.hidden_at(tree, i) {
            return;
        }
        if let Some(old) = self.selected_index(tree)
            && self.selected_at(tree, old)
        {
            self.set_selected_at(tree, old, false);
        }
        self.set_selected_at(tree, i, true);
    }

    /// Updates and returns the first row shown on a screen of `rows` lines
    /// (the list area is `rows - 3` lines). The cursor always stays visible,
    /// and a list that is longer than the area fills it completely.
    pub fn top(&mut self, tree: &Tree, hint: TopHint, rows: i32) -> Option<Row> {
        let area = rows - 3;
        if hint == TopHint::Reset {
            self.top = None;
        }
        let sel = self.selected_index(tree)?;
        if self.top.is_some_and(|t| t >= self.len(tree)) {
            self.top = None;
        }

        let mut visible = false;
        if let Some(top) = self.top {
            let mut t = Some(sel);
            let mut i = area;
            while let Some(cur) = t {
                if i <= 0 {
                    break;
                }
                i -= 1;
                if cur == top {
                    visible = true;
                    break;
                }
                t = self.prev_index(tree, cur);
            }
        }
        if !visible {
            let back = match hint {
                TopHint::Up => 0,
                TopHint::Down => area - 1,
                TopHint::Keep | TopHint::Reset => area / 2,
            };
            let mut t = sel;
            for _ in 0..back.max(0) {
                match self.prev_index(tree, t) {
                    Some(p) => t = p,
                    None => break,
                }
            }
            self.top = Some(t);
        }

        // Count the rows from top to the end of the list; if they do not fill
        // the area, scroll back to fill it.
        let top = self.top.expect("set above");
        let mut free = area;
        let mut t = Some(top);
        while let Some(cur) = t {
            if free <= 0 {
                break;
            }
            free -= 1;
            t = self.next_index(tree, Some(cur));
        }
        let mut new_top = top;
        while free > 0 {
            match self.prev_index(tree, new_top) {
                Some(p) => new_top = p,
                None => break,
            }
            free -= 1;
        }
        self.top = Some(new_top);
        Some(self.row_at(tree, new_top))
    }

    /// The visible rows from the current top, at most `count` of them.
    pub fn visible_rows(&self, tree: &Tree, count: usize) -> Vec<Row> {
        let mut out = Vec::new();
        let mut t = self.top.filter(|&t| t < self.len(tree));
        while let Some(i) = t {
            if out.len() >= count {
                break;
            }
            out.push(self.row_at(tree, i));
            t = self.next_index(tree, Some(i));
        }
        out
    }

    /// Changes the sort order and re-sorts the open directory.
    pub fn set_sort(&mut self, tree: &mut Tree, sort: Sort, rows: i32) {
        self.sort = sort;
        if let Some(dir) = self.dir {
            tree.sort_children(dir, |a, b| cmp_nodes(sort, a, b));
            self.top(tree, TopHint::Reset, rows);
        }
    }

    /// Shows or hides hidden and excluded items.
    pub fn set_hide(&mut self, tree: &mut Tree, hide: bool, rows: i32) {
        self.hide = hide;
        if self.dir.is_some() {
            self.fixup(tree);
            self.top(tree, TopHint::Keep, rows);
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
                name: name.as_bytes().to_vec(),
                flags: if dir { Flags::DIR } else { Flags::FILE },
                size,
                asize: size,
                ..NewNode::default()
            },
        )
    }

    fn tree_with(names: &[(&str, u64)]) -> (Tree, NodeId, NodeId) {
        let mut t = Tree::new();
        let root = t.insert(
            Attach::Root,
            NewNode {
                name: b"/r".to_vec(),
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

    #[test]
    fn default_sort_is_size_descending_with_tie_breaks() {
        let (mut t, _, d) = tree_with(&[("b", 10), ("a", 10), ("c", 30), ("z", 1)]);
        let mut l = DirList::default();
        l.open(&mut t, d);
        l.top(&t, TopHint::Reset, 20);
        assert_eq!(
            names(&t, &l.visible_rows(&t, 10)),
            ["..", "c", "b", "a", "z"]
        );
        // The first real item is selected when nothing was remembered:
        // `..` comes first.
        assert_eq!(name_of(&t, l.selected(&t)), "..");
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
        assert_eq!(names(&t, &l.visible_rows(&t, 10)), ["..", "zdir", "a", "b"]);
        l.set_sort(&mut t, Sort { desc: true, ..sort }, 20);
        // Directories stay first even in descending order.
        assert_eq!(names(&t, &l.visible_rows(&t, 10)), ["..", "zdir", "b", "a"]);
    }

    #[test]
    fn mtime_sort_uses_extended_info() {
        let (mut t, _, d) = tree_with(&[]);
        for (n, m) in [("old", 1), ("new", 9), ("mid", 5)] {
            t.insert(
                Attach::Child(d),
                NewNode {
                    name: n.as_bytes().to_vec(),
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
        l.set_sort(
            &mut t,
            Sort {
                col: SortCol::Mtime,
                desc: true,
                dirs_first: false,
            },
            20,
        );
        assert_eq!(
            names(&t, &l.visible_rows(&t, 10)),
            ["..", "new", "mid", "old"]
        );
    }

    #[test]
    fn hiding_skips_dotfiles_backups_and_moves_cursor() {
        let (mut t, _, d) = tree_with(&[(".hidden", 100), ("file~", 50), ("plain", 10)]);
        let mut l = DirList::default();
        l.open(&mut t, d);
        let row = l.get(&t, 1).unwrap();
        l.select(&mut t, row);
        assert_eq!(name_of(&t, l.selected(&t)), ".hidden");
        l.set_hide(&mut t, true, 20);
        assert_eq!(names(&t, &l.visible_rows(&t, 10)), ["..", "plain"]);
        assert_eq!(name_of(&t, l.selected(&t)), "..");
        l.set_hide(&mut t, false, 20);
        assert_eq!(l.visible_rows(&t, 10).len(), 4);
    }

    #[test]
    fn cursor_is_remembered_per_directory() {
        let (mut t, root, d) = tree_with(&[("x", 3), ("y", 2)]);
        let mut l = DirList::default();
        l.open(&mut t, d);
        let row = l.get(&t, 2).unwrap();
        l.select(&mut t, row);
        assert_eq!(name_of(&t, l.selected(&t)), "y");
        l.open(&mut t, root);
        l.open(&mut t, d);
        assert_eq!(name_of(&t, l.selected(&t)), "y");
    }

    #[test]
    fn movement_stops_at_ends() {
        let (mut t, _, d) = tree_with(&[("a", 3), ("b", 2), ("c", 1)]);
        let mut l = DirList::default();
        l.open(&mut t, d);
        assert_eq!(name_of(&t, l.get(&t, 100)), "c");
        assert_eq!(name_of(&t, l.get(&t, -5)), "..");
    }

    #[test]
    fn top_follows_cursor_and_fills_the_screen() {
        let files: Vec<(String, u64)> = (0..30).map(|i| (format!("f{i:02}"), 100 - i)).collect();
        let refs: Vec<(&str, u64)> = files.iter().map(|(n, s)| (n.as_str(), *s)).collect();
        let (mut t, _, d) = tree_with(&refs);
        let mut l = DirList::default();
        l.open(&mut t, d);
        let rows = 13; // 10 list lines
        assert_eq!(l.top(&t, TopHint::Reset, rows), Some(Row::Parent));

        // Moving down past the bottom scrolls so the cursor is the last line.
        for _ in 0..12 {
            let next = l.get(&t, 1).unwrap();
            l.select(&mut t, next);
            l.top(&t, TopHint::Down, rows);
        }
        let shown = names(&t, &l.visible_rows(&t, 10));
        assert_eq!(shown.first().unwrap(), "f02");
        assert_eq!(shown.last().unwrap(), "f11");

        // Jumping to the end shows the last 10 rows.
        let last = l.get(&t, 1 << 30).unwrap();
        l.select(&mut t, last);
        l.top(&t, TopHint::Down, rows);
        let shown = names(&t, &l.visible_rows(&t, 10));
        assert_eq!(shown.first().unwrap(), "f20");
        assert_eq!(shown.last().unwrap(), "f29");

        // Moving up past the top scrolls so the cursor is the first line.
        for _ in 0..10 {
            let prev = l.get(&t, -1).unwrap();
            l.select(&mut t, prev);
            l.top(&t, TopHint::Up, rows);
        }
        assert_eq!(names(&t, &l.visible_rows(&t, 10))[0], "f19");

        // A reset centers the cursor.
        l.top(&t, TopHint::Reset, rows);
        assert_eq!(names(&t, &l.visible_rows(&t, 10))[0], "f14");
    }

    #[test]
    fn root_listing_has_no_parent_row_and_empty_dirs_only_parent() {
        let (mut t, root, d) = tree_with(&[]);
        let mut l = DirList::default();
        l.open(&mut t, root);
        assert_eq!(names(&t, &l.visible_rows(&t, 10)), Vec::<String>::new());
        l.top(&t, TopHint::Reset, 20);
        assert_eq!(names(&t, &l.visible_rows(&t, 10)), ["d"]);
        l.open(&mut t, d);
        l.top(&t, TopHint::Reset, 20);
        assert_eq!(names(&t, &l.visible_rows(&t, 10)), [".."]);
    }
}
