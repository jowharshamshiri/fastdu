//! The open directory as the interface shows it: a snapshot the engine
//! builds from the tree and hands to the interface thread, so that drawing
//! and moving the cursor never touch the tree.

use std::cmp::Ordering;

use crate::model::{Ext, Flags, NodeId, NodeRef, Tree};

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

impl Default for Sort {
    fn default() -> Sort {
        Sort {
            col: SortCol::Size,
            desc: true,
            dirs_first: false,
        }
    }
}

/// An item as the interface shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub node: NodeRef,
    pub name: Box<[u8]>,
    pub flags: Flags,
    pub size: u64,
    pub asize: u64,
    pub items: u64,
    pub has_children: bool,
    /// The latest modification time below it (extended information).
    pub latest_mtime: Option<u64>,
    pub ext: Option<Ext>,
    /// It has been read in this session (see [`Tree::is_current`]).
    pub current: bool,
    /// How many other links to the same file the tree has.
    pub other_links: usize,
}

impl Entry {
    pub fn of(tree: &Tree, id: NodeId) -> Entry {
        let node = &tree[id];
        Entry {
            node: tree.node_ref(id),
            name: node.name().into(),
            flags: node.flags(),
            size: node.size(),
            asize: node.asize(),
            items: node.items(),
            has_children: node.has_children(),
            latest_mtime: tree.latest_mtime(id),
            ext: tree.ext(id).copied(),
            current: tree.is_current(id),
            other_links: tree.links_of(id).len().saturating_sub(1),
        }
    }

    pub fn is_dir(&self) -> bool {
        self.flags.contains(Flags::DIR)
    }

    /// Hidden files: dot files, backups ending in `~` and excluded items.
    fn is_hidden(&self) -> bool {
        self.flags.contains(Flags::EXL)
            || self.name.first() == Some(&b'.')
            || self.name.last() == Some(&b'~')
    }
}

fn cmp_entries(sort: Sort, x: &Entry, y: &Entry) -> Ordering {
    if sort.dirs_first && x.is_dir() != y.is_dir() {
        return if x.is_dir() {
            Ordering::Less
        } else {
            Ordering::Greater
        };
    }
    let name = || x.name.cmp(&y.name);
    let size = || x.size.cmp(&y.size);
    let asize = || x.asize.cmp(&y.asize);
    let items = || x.items.cmp(&y.items);
    let mtime = || {
        x.latest_mtime
            .unwrap_or(0)
            .cmp(&y.latest_mtime.unwrap_or(0))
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

/// The open directory, sorted and filtered.
#[derive(Clone, Debug)]
pub struct Listing {
    /// The directory itself.
    pub dir: Entry,
    /// Its full path.
    pub path: Vec<u8>,
    pub parent: Option<NodeRef>,
    /// Its children as listed: sorted, without hidden ones when `hide`.
    pub entries: Vec<Entry>,
    pub sort: Sort,
    pub hide: bool,
    /// Largest disk usage and apparent size among all children.
    pub max_size: u64,
    pub max_asize: u64,
    /// The last command the engine handled before making this listing.
    pub answers: u64,
}

impl Listing {
    /// Lists directory `dir` of `tree`.
    pub fn build(tree: &Tree, dir: NodeId, sort: Sort, hide: bool, answers: u64) -> Listing {
        let all: Vec<Entry> = tree.children(dir).map(|c| Entry::of(tree, c)).collect();
        let max_size = all.iter().map(|e| e.size).max().unwrap_or(0);
        let max_asize = all.iter().map(|e| e.asize).max().unwrap_or(0);
        let mut entries: Vec<Entry> = if hide {
            all.into_iter().filter(|e| !e.is_hidden()).collect()
        } else {
            all
        };
        entries.sort_by(|a, b| cmp_entries(sort, a, b));
        Listing {
            dir: Entry::of(tree, dir),
            path: tree.path_of(dir),
            parent: tree[dir].parent().map(|p| tree.node_ref(p)),
            entries,
            sort,
            hide,
            max_size,
            max_asize,
            answers,
        }
    }

    /// Where `node` is among the entries.
    pub fn position(&self, node: NodeRef) -> Option<usize> {
        self.entries.iter().position(|e| e.node == node)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Attach, NewNode};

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

    fn tree_with(names: &[(&str, u64)]) -> (Tree, NodeId) {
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
        for &(n, s) in names {
            add(&mut t, root, n, s, false);
        }
        (t, root)
    }

    fn names(l: &Listing) -> Vec<String> {
        l.entries
            .iter()
            .map(|e| String::from_utf8_lossy(&e.name).into_owned())
            .collect()
    }

    #[test]
    fn default_sort_is_size_descending_with_tie_breaks() {
        let (t, root) = tree_with(&[("b", 10), ("a", 10), ("c", 30), ("z", 1)]);
        let l = Listing::build(&t, root, Sort::default(), false, 0);
        assert_eq!(names(&l), ["c", "b", "a", "z"]);
        assert_eq!((l.max_size, l.parent), (30, None));
        assert_eq!(l.path, b"/r");
    }

    #[test]
    fn name_sort_and_dirs_first() {
        let (mut t, root) = tree_with(&[("b", 1), ("a", 5)]);
        add(&mut t, root, "zdir", 0, true);
        let sort = Sort {
            col: SortCol::Name,
            desc: false,
            dirs_first: true,
        };
        assert_eq!(
            names(&Listing::build(&t, root, sort, false, 0)),
            ["zdir", "a", "b"]
        );
        // Directories stay first even in descending order.
        let desc = Sort { desc: true, ..sort };
        assert_eq!(
            names(&Listing::build(&t, root, desc, false, 0)),
            ["zdir", "b", "a"]
        );
    }

    #[test]
    fn mtime_sort_uses_extended_info() {
        let (mut t, root) = tree_with(&[]);
        for (n, m) in [("old", 1), ("new", 9), ("mid", 5)] {
            t.insert(
                Attach::Child(root),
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
        let sort = Sort {
            col: SortCol::Mtime,
            desc: true,
            dirs_first: false,
        };
        assert_eq!(
            names(&Listing::build(&t, root, sort, false, 0)),
            ["new", "mid", "old"]
        );
    }

    #[test]
    fn hiding_leaves_out_dotfiles_backups_and_excluded_items() {
        let (mut t, root) = tree_with(&[(".hidden", 100), ("file~", 50), ("plain", 10)]);
        t.insert(
            Attach::Child(root),
            NewNode {
                name: b"skipped".as_slice().into(),
                flags: Flags::EXL,
                ..NewNode::default()
            },
        );
        let l = Listing::build(&t, root, Sort::default(), true, 0);
        assert_eq!(names(&l), ["plain"]);
        // The largest sizes still count every child.
        assert_eq!(l.max_size, 100);
        assert_eq!(
            Listing::build(&t, root, Sort::default(), false, 0)
                .entries
                .len(),
            4
        );
    }

    #[test]
    fn entries_say_what_the_interface_needs() {
        let (mut t, root) = tree_with(&[]);
        let d = add(&mut t, root, "d", 4096, true);
        add(&mut t, d, "f", 10, false);
        let l = Listing::build(&t, d, Sort::default(), false, 7);
        assert_eq!(l.answers, 7);
        assert_eq!(l.parent, Some(t.node_ref(root)));
        assert_eq!(l.dir.name.as_ref(), b"d");
        assert!(l.dir.has_children && l.dir.is_dir() && l.dir.current);
        assert_eq!(l.position(l.entries[0].node), Some(0));
    }
}
