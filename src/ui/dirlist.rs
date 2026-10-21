//! The cursor and the scroll position over the open directory's listing.
//!
//! The listing is a snapshot made by the engine (see [`super::listing`]);
//! a newer one of the same directory replaces it with the cursor kept on
//! its item, so moving the cursor and drawing never wait for anything.

use std::sync::Arc;

use super::listing::{Entry, Listing};
use crate::model::NodeRef;

/// A row of the listing: the `..` entry or an entry, by its index.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Row {
    Parent,
    Entry(usize),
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

#[derive(Default)]
pub struct DirView {
    listing: Option<Arc<Listing>>,
    /// Index of the cursor's row; meaningless while there are no rows.
    cursor: usize,
    /// The cursor is on the first row and the user has not moved it: it
    /// stays there while the listing changes (as it fills in during a
    /// scan), instead of following its item.
    at_top: bool,
    /// Index of the first row on screen.
    top: Option<usize>,
}

impl DirView {
    pub fn listing(&self) -> Option<&Listing> {
        self.listing.as_deref()
    }

    fn parent_rows(&self) -> usize {
        self.listing
            .as_ref()
            .map_or(0, |l| usize::from(l.parent.is_some()))
    }

    fn len(&self) -> usize {
        self.listing
            .as_ref()
            .map_or(0, |l| l.entries.len() + self.parent_rows())
    }

    fn row(&self, index: usize) -> Row {
        match index.checked_sub(self.parent_rows()) {
            Some(i) => Row::Entry(i),
            None => Row::Parent,
        }
    }

    /// The row of `node`, if it is listed.
    fn row_of(&self, node: NodeRef) -> Option<usize> {
        let l = self.listing.as_ref()?;
        l.position(node).map(|i| i + self.parent_rows())
    }

    pub fn entry(&self, row: Row) -> Option<&Entry> {
        match row {
            Row::Entry(i) => self.listing.as_ref().map(|l| &l.entries[i]),
            Row::Parent => None,
        }
    }

    /// Shows the listing of a directory just opened, with the cursor on
    /// `remembered` if it is listed, on the first row otherwise.
    pub fn open(&mut self, listing: Arc<Listing>, remembered: Option<NodeRef>) {
        self.listing = Some(listing);
        self.cursor = remembered.and_then(|n| self.row_of(n)).unwrap_or(0);
        self.at_top = self.cursor == 0;
        self.top = None;
    }

    /// Shows a newer listing of the same directory. The cursor stays on its
    /// item, or on the first row while the user has not moved it from
    /// there; if its item is gone, it goes to the first row.
    pub fn update(&mut self, listing: Arc<Listing>) {
        let old = self.selected_entry().map(|e| e.node);
        let on_parent = self.selected() == Some(Row::Parent);
        self.listing = Some(listing);
        self.cursor = if self.at_top || on_parent {
            0
        } else {
            old.and_then(|n| self.row_of(n)).unwrap_or(0)
        };
        if self.top.is_some_and(|t| t >= self.len()) {
            self.top = None;
        }
    }

    /// Forgets the listing: there is nothing to show.
    pub fn close(&mut self) {
        *self = DirView::default();
    }

    fn clamped(&self, offset: i64) -> usize {
        let last = self.len() as i64 - 1;
        (self.cursor as i64).saturating_add(offset).clamp(0, last) as usize
    }

    /// The row `offset` rows away from the cursor, stopping at the ends of
    /// the list. `None` only when there is nothing to display.
    pub fn get(&self, offset: i64) -> Option<Row> {
        if self.len() == 0 {
            return None;
        }
        Some(self.row(self.clamped(offset)))
    }

    pub fn selected(&self) -> Option<Row> {
        self.get(0)
    }

    pub fn selected_entry(&self) -> Option<&Entry> {
        self.selected().and_then(|r| self.entry(r))
    }

    /// Moves the cursor by `offset` rows, stopping at the ends.
    pub fn move_by(&mut self, offset: i64) {
        if self.len() > 0 {
            self.cursor = self.clamped(offset);
            self.at_top = false;
        }
    }

    /// Moves the cursor to `node` if it is listed; returns whether it is.
    pub fn select(&mut self, node: NodeRef) -> bool {
        match self.row_of(node) {
            Some(row) => {
                self.cursor = row;
                self.at_top = false;
                true
            }
            None => false,
        }
    }

    /// Updates and returns the first row shown on a screen of `rows` lines
    /// (the list area is `rows - 3` lines). The cursor always stays visible,
    /// and a list that is longer than the area fills it completely.
    pub fn top(&mut self, hint: TopHint, rows: i32) -> Option<Row> {
        let len = self.len() as i64;
        if len == 0 {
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
        if len - top < area {
            top = (len - area).max(0);
        }
        self.top = Some(top as usize);
        Some(self.row(top as usize))
    }

    /// The rows on screen: at most `count` rows from the current top.
    pub fn visible_rows(&self, count: usize) -> Vec<Row> {
        match self.top {
            Some(top) => (top..self.len().min(top + count))
                .map(|i| self.row(i))
                .collect(),
            None => Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Attach, Flags, NewNode, NodeId, Tree};
    use crate::ui::listing::Sort;

    fn add(t: &mut Tree, parent: NodeId, name: &str, size: u64, dir: bool) -> NodeId {
        t.insert(
            Attach::Child(parent),
            NewNode {
                name: name.as_bytes().into(),
                flags: if dir { Flags::DIR } else { Flags::FILE },
                size,
                asize: size,
                verified: true,
                ..NewNode::default()
            },
        )
    }

    /// /r containing directory d with files `names`.
    fn tree_with(names: &[(&str, u64)]) -> (Tree, NodeId, NodeId) {
        let mut t = Tree::new(true);
        let root = t.insert(
            Attach::Root,
            NewNode {
                name: b"/r".as_slice().into(),
                flags: Flags::DIR,
                verified: true,
                ..NewNode::default()
            },
        );
        let d = add(&mut t, root, "d", 0, true);
        for &(n, s) in names {
            add(&mut t, d, n, s, false);
        }
        (t, root, d)
    }

    fn listing(t: &Tree, dir: NodeId) -> Arc<Listing> {
        Arc::new(Listing::build(t, dir, Sort::default(), false, 0))
    }

    fn child(t: &Tree, dir: NodeId, name: &str) -> NodeId {
        t.children(dir)
            .find(|&c| t[c].name() == name.as_bytes())
            .unwrap()
    }

    fn names(v: &DirView, rows: &[Row]) -> Vec<String> {
        rows.iter()
            .map(|&r| match v.entry(r) {
                None => "..".to_owned(),
                Some(e) => String::from_utf8_lossy(&e.name).into_owned(),
            })
            .collect()
    }

    fn selected(v: &DirView) -> String {
        names(v, &[v.selected().unwrap()]).remove(0)
    }

    #[test]
    fn the_parent_row_comes_first_and_is_selected_at_first() {
        let (t, _, d) = tree_with(&[("b", 10), ("c", 30)]);
        let mut v = DirView::default();
        v.open(listing(&t, d), None);
        v.top(TopHint::Reset, 20);
        assert_eq!(names(&v, &v.visible_rows(10)), ["..", "c", "b"]);
        assert_eq!(selected(&v), "..");
    }

    #[test]
    fn opening_puts_the_cursor_on_the_remembered_item() {
        let (t, _, d) = tree_with(&[("x", 3), ("y", 2)]);
        let mut v = DirView::default();
        v.open(listing(&t, d), Some(t.node_ref(child(&t, d, "y"))));
        assert_eq!(selected(&v), "y");
        // A remembered item that is not listed leaves the cursor at the top.
        let mut v = DirView::default();
        v.open(listing(&t, d), Some(t.node_ref(d)));
        assert_eq!(selected(&v), "..");
    }

    #[test]
    fn a_newer_listing_keeps_the_cursor_on_its_item() {
        let (mut t, _, d) = tree_with(&[("a", 1), ("b", 2), ("c", 3)]);
        let mut v = DirView::default();
        v.open(listing(&t, d), None);
        v.move_by(1);
        assert_eq!(selected(&v), "c");
        // A new largest item comes first: the cursor follows `c`.
        add(&mut t, d, "big", 100, false);
        v.update(listing(&t, d));
        assert_eq!(selected(&v), "c");
        assert_eq!(v.selected(), Some(Row::Entry(1)));
        // When it is gone, the cursor goes to the first row.
        let c = child(&t, d, "c");
        t.remove_subtree(c);
        v.update(listing(&t, d));
        assert_eq!(selected(&v), "..");
    }

    #[test]
    fn a_cursor_left_at_the_top_stays_there_while_the_listing_changes() {
        let (mut t, root, _) = tree_with(&[]);
        let mut v = DirView::default();
        v.open(listing(&t, root), None);
        assert_eq!(selected(&v), "d");
        add(&mut t, root, "huge", 1000, false);
        v.update(listing(&t, root));
        assert_eq!(selected(&v), "huge");
        // Once moved, it follows its item.
        v.move_by(1);
        add(&mut t, root, "huger", 2000, false);
        v.update(listing(&t, root));
        assert_eq!(selected(&v), "d");
    }

    #[test]
    fn movement_stops_at_ends() {
        let (t, _, d) = tree_with(&[("a", 3), ("b", 2), ("c", 1)]);
        let mut v = DirView::default();
        v.open(listing(&t, d), None);
        assert_eq!(names(&v, &[v.get(100).unwrap()]), ["c"]);
        assert_eq!(names(&v, &[v.get(i64::MIN).unwrap()]), [".."]);
        v.move_by(i64::MAX);
        assert_eq!(selected(&v), "c");
        assert!(v.select(t.node_ref(child(&t, d, "b"))));
        assert_eq!(selected(&v), "b");
        assert!(!v.select(t.node_ref(d)));
    }

    #[test]
    fn top_follows_cursor_and_fills_the_screen() {
        let files: Vec<(String, u64)> = (0..30).map(|i| (format!("f{i:02}"), 100 - i)).collect();
        let refs: Vec<(&str, u64)> = files.iter().map(|(n, s)| (n.as_str(), *s)).collect();
        let (t, _, d) = tree_with(&refs);
        let mut v = DirView::default();
        v.open(listing(&t, d), None);
        let rows = 13; // 10 list lines
        assert_eq!(v.top(TopHint::Reset, rows), Some(Row::Parent));

        // Moving down past the bottom scrolls so the cursor is the last line.
        for _ in 0..12 {
            v.move_by(1);
            v.top(TopHint::Down, rows);
        }
        let shown = names(&v, &v.visible_rows(10));
        assert_eq!(shown.first().unwrap(), "f02");
        assert_eq!(shown.last().unwrap(), "f11");

        // Jumping to the end shows the last 10 rows.
        v.move_by(1 << 30);
        v.top(TopHint::Down, rows);
        let shown = names(&v, &v.visible_rows(10));
        assert_eq!(shown.first().unwrap(), "f20");
        assert_eq!(shown.last().unwrap(), "f29");

        // Moving up past the top scrolls so the cursor is the first line.
        for _ in 0..10 {
            v.move_by(-1);
            v.top(TopHint::Up, rows);
        }
        assert_eq!(names(&v, &v.visible_rows(10))[0], "f19");

        // A reset centers the cursor.
        v.top(TopHint::Reset, rows);
        assert_eq!(names(&v, &v.visible_rows(10))[0], "f14");
    }

    #[test]
    fn large_directories_page_through_all_rows() {
        let (mut t, _, d) = tree_with(&[]);
        for i in 0..200_000u64 {
            add(&mut t, d, &format!("f{i:06}"), 1_000_000 - i, false);
        }
        let mut v = DirView::default();
        v.open(listing(&t, d), None);
        let rows = 50;
        for _ in 0..1000 {
            v.move_by(47);
            v.top(TopHint::Down, rows);
        }
        assert_eq!(selected(&v), "f046999");
        assert_eq!(names(&v, &v.visible_rows(47)).last().unwrap(), "f046999");
    }

    #[test]
    fn root_listing_has_no_parent_row_and_empty_dirs_only_parent() {
        let (t, root, d) = tree_with(&[]);
        let mut v = DirView::default();
        assert!(v.selected().is_none());
        v.open(listing(&t, root), None);
        v.top(TopHint::Reset, 20);
        assert_eq!(names(&v, &v.visible_rows(10)), ["d"]);
        v.open(listing(&t, d), None);
        v.top(TopHint::Reset, 20);
        assert_eq!(names(&v, &v.visible_rows(10)), [".."]);
        v.close();
        assert!(v.listing().is_none() && v.selected().is_none());
    }
}
