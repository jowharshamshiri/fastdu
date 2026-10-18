use std::collections::HashMap;
use std::ops::Index;

use super::{Ext, Flags, size_add, size_sub};

/// Handle of a node inside a [`Tree`]. Only valid for the tree that created it
/// and only until that node is removed.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, PartialOrd, Ord)]
pub struct NodeId(u32);

/// A file, directory or other filesystem object.
#[derive(Debug)]
pub struct Node {
    name: Box<[u8]>,
    size: u64,
    asize: u64,
    ino: u64,
    dev: u64,
    items: u64,
    flags: Flags,
    ext: Option<Ext>,
    parent: Option<NodeId>,
    children: Vec<NodeId>,
}

impl Node {
    pub fn name(&self) -> &[u8] {
        &self.name
    }

    /// Disk usage in bytes; for directories this includes everything below.
    pub fn size(&self) -> u64 {
        self.size
    }

    /// Apparent size in bytes; for directories this includes everything below.
    pub fn asize(&self) -> u64 {
        self.asize
    }

    pub fn ino(&self) -> u64 {
        self.ino
    }

    pub fn dev(&self) -> u64 {
        self.dev
    }

    /// Number of items below this node (not counting the node itself).
    pub fn items(&self) -> u64 {
        self.items
    }

    pub fn flags(&self) -> Flags {
        self.flags
    }

    pub fn ext(&self) -> Option<&Ext> {
        self.ext.as_ref()
    }

    pub fn parent(&self) -> Option<NodeId> {
        self.parent
    }

    pub fn children(&self) -> &[NodeId] {
        &self.children
    }

    pub fn is_dir(&self) -> bool {
        self.flags.contains(Flags::DIR)
    }
}

/// The data of a node about to be inserted. Sizes are the item's own sizes;
/// the tree maintains the cumulative values.
#[derive(Clone, Debug, Default)]
pub struct NewNode {
    pub name: Vec<u8>,
    pub flags: Flags,
    pub size: u64,
    pub asize: u64,
    pub ino: u64,
    pub dev: u64,
    pub ext: Option<Ext>,
}

/// Where a newly inserted node goes.
#[derive(Clone, Copy, Debug)]
pub enum Attach {
    /// The single top-level node of the tree.
    Root,
    /// A regular child of the given directory.
    Child(NodeId),
    /// A node that is accounted for in the ancestors of `under` (inclusive)
    /// but not listed as anyone's child. Used to build the replacement of a
    /// subtree while the original is still in place; see
    /// [`Tree::commit_replacement`].
    Detached { under: Option<NodeId> },
}

/// Arena-allocated directory tree with hard-link aware size accounting.
///
/// Every directory's `size`/`asize` is the sum of the sizes of all unique
/// inodes below it: a hard-linked file is counted once in every directory it
/// appears in, regardless of how many links to it that directory contains.
#[derive(Debug, Default)]
pub struct Tree {
    slots: Vec<Option<Node>>,
    free: Vec<u32>,
    root: Option<NodeId>,
    links: HashMap<(u64, u64), Vec<NodeId>>,
    live: usize,
}

impl Index<NodeId> for Tree {
    type Output = Node;

    fn index(&self, id: NodeId) -> &Node {
        self.slots[id.0 as usize]
            .as_ref()
            .unwrap_or_else(|| panic!("use of removed node {id:?}"))
    }
}

impl Tree {
    pub fn new() -> Tree {
        Tree::default()
    }

    pub fn root(&self) -> Option<NodeId> {
        self.root
    }

    /// Number of live nodes, including detached ones.
    pub fn len(&self) -> usize {
        self.live
    }

    pub fn is_empty(&self) -> bool {
        self.live == 0
    }

    pub fn contains(&self, id: NodeId) -> bool {
        self.slots.get(id.0 as usize).is_some_and(Option::is_some)
    }

    fn node_mut(&mut self, id: NodeId) -> &mut Node {
        self.slots[id.0 as usize]
            .as_mut()
            .unwrap_or_else(|| panic!("use of removed node {id:?}"))
    }

    fn ancestors(&self, id: NodeId) -> impl Iterator<Item = NodeId> + '_ {
        std::iter::successors(self[id].parent, |&p| self[p].parent)
    }

    /// Inserts a node and accounts for it in all of its ancestors.
    pub fn insert(&mut self, attach: Attach, new: NewNode) -> NodeId {
        let parent = match attach {
            Attach::Root => {
                assert!(self.root.is_none(), "tree already has a root");
                None
            }
            Attach::Child(p) => {
                assert!(
                    self[p].is_dir(),
                    "children can only be added to directories"
                );
                Some(p)
            }
            Attach::Detached { under } => under,
        };
        let node = Node {
            name: new.name.into_boxed_slice(),
            size: new.size,
            asize: new.asize,
            ino: new.ino,
            dev: new.dev,
            items: 0,
            flags: new.flags,
            ext: new.ext,
            parent,
            children: Vec::new(),
        };
        let id = match self.free.pop() {
            Some(slot) => {
                self.slots[slot as usize] = Some(node);
                NodeId(slot)
            }
            None => {
                let slot = u32::try_from(self.slots.len()).expect("node arena exhausted");
                self.slots.push(Some(node));
                NodeId(slot)
            }
        };
        self.live += 1;
        match attach {
            Attach::Root => self.root = Some(id),
            Attach::Child(p) => self.node_mut(p).children.push(id),
            Attach::Detached { .. } => {}
        }

        let (flags, size, asize) = (new.flags, new.size, new.asize);
        let mtime = new.ext.map(|e| e.mtime);
        let hardlink = flags.contains(Flags::HLNKC);
        let mut cur = parent;
        while let Some(p) = cur {
            let n = self.node_mut(p);
            if !hardlink {
                n.size = size_add(n.size, size);
                n.asize = size_add(n.asize, asize);
            }
            n.items += 1;
            if let (Some(ext), Some(mtime)) = (n.ext.as_mut(), mtime) {
                ext.mtime = ext.mtime.max(mtime);
            }
            if flags.intersects(Flags::ERR | Flags::SERR) {
                n.flags.insert(Flags::SERR);
            }
            cur = n.parent;
        }

        if hardlink {
            let key = (new.dev, new.ino);
            for p in self.uncounted_ancestors(id, key) {
                let n = self.node_mut(p);
                n.size = size_add(n.size, size);
                n.asize = size_add(n.asize, asize);
            }
            self.links.entry(key).or_default().push(id);
        }
        id
    }

    /// The ancestors of hard link `id` that do not contain any other link to
    /// the same inode, nearest first. Those are exactly the directories where
    /// this link's size must be (or has been) counted.
    fn uncounted_ancestors(&self, id: NodeId, key: (u64, u64)) -> Vec<NodeId> {
        let chain: Vec<NodeId> = self.ancestors(id).collect();
        let others = match self.links.get(&key) {
            Some(group) => group.as_slice(),
            None => return chain,
        };
        let position: HashMap<NodeId, usize> =
            chain.iter().enumerate().map(|(i, &p)| (p, i)).collect();
        let mut cutoff = chain.len();
        for &other in others.iter().filter(|&&o| o != id) {
            for anc in self.ancestors(other) {
                if let Some(&pos) = position.get(&anc) {
                    cutoff = cutoff.min(pos);
                    break;
                }
            }
            if cutoff == 0 {
                break;
            }
        }
        chain[..cutoff].to_vec()
    }

    /// Removes a node and everything below it, undoing its contribution to
    /// all ancestors and recomputing their sub-error state.
    pub fn remove_subtree(&mut self, id: NodeId) {
        let mut postorder = Vec::new();
        let mut stack = vec![(id, false)];
        while let Some((n, expanded)) = stack.pop() {
            if expanded {
                postorder.push(n);
            } else {
                stack.push((n, true));
                stack.extend(self[n].children.iter().map(|&c| (c, false)));
            }
        }

        // Hard links first: each one is subtracted from the directories in
        // which it is the last remaining link to its inode. This includes
        // directories inside the removed subtree, so that `id`'s own totals
        // no longer contain them when it is subtracted below.
        for &n in &postorder {
            let node = &self[n];
            if !node.flags.contains(Flags::HLNKC) {
                continue;
            }
            let key = (node.dev, node.ino);
            let (size, asize) = (node.size, node.asize);
            for p in self.uncounted_ancestors(n, key) {
                let pn = self.node_mut(p);
                pn.size = size_sub(pn.size, size);
                pn.asize = size_sub(pn.asize, asize);
            }
            let group = self.links.get_mut(&key).expect("hard link not registered");
            group.retain(|&m| m != n);
            if group.is_empty() {
                self.links.remove(&key);
            }
        }

        let node = &self[id];
        let (size, asize) = if node.flags.contains(Flags::HLNKC) {
            (0, 0)
        } else {
            (node.size, node.asize)
        };
        let items = node.items + 1;
        let parent = node.parent;
        let mut cur = parent;
        while let Some(p) = cur {
            let n = self.node_mut(p);
            n.size = size_sub(n.size, size);
            n.asize = size_sub(n.asize, asize);
            n.items -= items;
            cur = n.parent;
        }

        if let Some(p) = parent {
            self.node_mut(p).children.retain(|&c| c != id);
        }
        if self.root == Some(id) {
            self.root = None;
        }
        for n in postorder {
            self.slots[n.0 as usize] = None;
            self.free.push(n.0);
            self.live -= 1;
        }
        self.refresh_suberr(parent);
    }

    /// Recomputes the SERR flag upwards from `start`, stopping as soon as a
    /// directory's state does not change.
    fn refresh_suberr(&mut self, start: Option<NodeId>) {
        let mut cur = start;
        while let Some(p) = cur {
            let serr = self[p]
                .children
                .iter()
                .any(|&c| self[c].flags.intersects(Flags::ERR | Flags::SERR));
            let n = self.node_mut(p);
            if n.flags.contains(Flags::SERR) == serr {
                break;
            }
            n.flags.set(Flags::SERR, serr);
            cur = n.parent;
        }
    }

    /// Swaps a detached replacement (see [`Attach::Detached`]) into the place
    /// of `orig` and removes `orig`. Both must hang under the same parent.
    pub fn commit_replacement(&mut self, orig: NodeId, new: NodeId) {
        let parent = self[orig].parent;
        assert_eq!(
            self[new].parent, parent,
            "replacement under a different parent"
        );
        match parent {
            Some(p) => {
                assert!(
                    !self[p].children.contains(&new),
                    "replacement is not detached"
                );
                let slot = self[p]
                    .children
                    .iter()
                    .position(|&c| c == orig)
                    .expect("original not listed in its parent");
                self.node_mut(p).children[slot] = new;
            }
            None => {
                assert_eq!(self.root, Some(orig), "detached original without a parent");
                self.root = Some(new);
            }
        }
        let selected = self[orig].flags.contains(Flags::SELECTED);
        self.node_mut(new).flags.set(Flags::SELECTED, selected);
        self.remove_subtree(orig);
    }

    /// All links to the same inode as `id` that are present in the tree,
    /// including `id` itself, or an empty slice for non-hard-link nodes.
    pub fn links_of(&self, id: NodeId) -> &[NodeId] {
        let node = &self[id];
        if !node.flags.contains(Flags::HLNKC) {
            return &[];
        }
        self.links
            .get(&(node.dev, node.ino))
            .map_or(&[], Vec::as_slice)
    }

    /// The other links to the same inode, starting after `id` and wrapping
    /// around.
    pub fn other_links(&self, id: NodeId) -> Vec<NodeId> {
        let group = self.links_of(id);
        match group.iter().position(|&m| m == id) {
            Some(pos) => group[pos + 1..]
                .iter()
                .chain(&group[..pos])
                .copied()
                .collect(),
            None => Vec::new(),
        }
    }

    /// Full path of a node. The root's name is an absolute path; a root named
    /// `/` does not produce a doubled slash.
    pub fn path_of(&self, id: NodeId) -> Vec<u8> {
        let mut parts: Vec<&[u8]> = vec![self[id].name()];
        parts.extend(self.ancestors(id).map(|a| self[a].name()));
        parts.reverse();
        let mut out = Vec::new();
        for (i, part) in parts.iter().enumerate() {
            if i > 0 {
                out.push(b'/');
            }
            if !(i == 0 && *part == b"/") {
                out.extend_from_slice(part);
            }
        }
        if out.is_empty() {
            out.push(b'/');
        }
        out
    }

    pub fn set_selected(&mut self, id: NodeId, on: bool) {
        self.node_mut(id).flags.set(Flags::SELECTED, on);
    }

    /// Sorts the children of a directory in place (stable).
    pub fn sort_children(
        &mut self,
        id: NodeId,
        mut cmp: impl FnMut(&Node, &Node) -> std::cmp::Ordering,
    ) {
        let mut children = std::mem::take(&mut self.node_mut(id).children);
        children.sort_by(|&a, &b| cmp(&self[a], &self[b]));
        self.node_mut(id).children = children;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(name: &str, size: u64) -> NewNode {
        NewNode {
            name: name.as_bytes().to_vec(),
            flags: Flags::DIR,
            size,
            asize: size,
            ..NewNode::default()
        }
    }

    fn file(name: &str, size: u64, asize: u64) -> NewNode {
        NewNode {
            name: name.as_bytes().to_vec(),
            flags: Flags::FILE,
            size,
            asize,
            ..NewNode::default()
        }
    }

    fn link(name: &str, ino: u64, size: u64, asize: u64) -> NewNode {
        NewNode {
            name: name.as_bytes().to_vec(),
            flags: Flags::FILE | Flags::HLNKC,
            size,
            asize,
            ino,
            dev: 1,
            ext: None,
        }
    }

    fn totals(t: &Tree, id: NodeId) -> (u64, u64, u64) {
        (t[id].size(), t[id].asize(), t[id].items())
    }

    #[test]
    fn plain_files_accumulate_in_all_ancestors() {
        let mut t = Tree::new();
        let root = t.insert(Attach::Root, dir("/r", 10));
        let a = t.insert(Attach::Child(root), dir("a", 10));
        t.insert(Attach::Child(a), file("f", 100, 90));
        t.insert(Attach::Child(root), file("g", 7, 5));
        assert_eq!(totals(&t, a), (110, 100, 1));
        assert_eq!(totals(&t, root), (127, 115, 3));
    }

    #[test]
    fn hard_link_counted_once_per_directory() {
        let mut t = Tree::new();
        let root = t.insert(Attach::Root, dir("/r", 0));
        let a = t.insert(Attach::Child(root), dir("a", 0));
        let b = t.insert(Attach::Child(root), dir("b", 0));
        t.insert(Attach::Child(a), link("x1", 42, 1000, 900));
        t.insert(Attach::Child(a), link("x2", 42, 1000, 900));
        t.insert(Attach::Child(b), link("x3", 42, 1000, 900));
        assert_eq!(totals(&t, a), (1000, 900, 2));
        assert_eq!(totals(&t, b), (1000, 900, 1));
        assert_eq!(totals(&t, root), (1000, 900, 5));
    }

    #[test]
    fn removing_a_hard_link_restores_both_size_and_apparent_size() {
        let mut t = Tree::new();
        let root = t.insert(Attach::Root, dir("/r", 0));
        let a = t.insert(Attach::Child(root), dir("a", 0));
        let b = t.insert(Attach::Child(root), dir("b", 0));
        let x1 = t.insert(Attach::Child(a), link("x1", 42, 4096, 10));
        t.insert(Attach::Child(b), link("x2", 42, 4096, 10));
        t.insert(Attach::Child(a), file("plain", 8192, 8000));

        // The other link remains under root, so root keeps counting the inode.
        t.remove_subtree(x1);
        assert_eq!(totals(&t, a), (8192, 8000, 1));
        assert_eq!(totals(&t, root), (8192 + 4096, 8000 + 10, 4));
        assert_eq!(t.links_of(t[b].children()[0]).len(), 1);
    }

    #[test]
    fn removing_last_link_subtracts_everywhere() {
        let mut t = Tree::new();
        let root = t.insert(Attach::Root, dir("/r", 0));
        let a = t.insert(Attach::Child(root), dir("a", 0));
        let x1 = t.insert(Attach::Child(a), link("x1", 7, 300, 200));
        let x2 = t.insert(Attach::Child(a), link("x2", 7, 300, 200));
        t.remove_subtree(x1);
        assert_eq!(totals(&t, a), (300, 200, 1));
        t.remove_subtree(x2);
        assert_eq!(totals(&t, a), (0, 0, 0));
        assert_eq!(totals(&t, root), (0, 0, 1));
        assert!(t.links.is_empty());
    }

    #[test]
    fn removing_directory_with_internal_and_external_links() {
        let mut t = Tree::new();
        let root = t.insert(Attach::Root, dir("/r", 0));
        let a = t.insert(Attach::Child(root), dir("a", 4));
        let sub = t.insert(Attach::Child(a), dir("sub", 4));
        t.insert(Attach::Child(a), link("x1", 9, 50, 40));
        t.insert(Attach::Child(sub), link("x2", 9, 50, 40));
        t.insert(Attach::Child(sub), link("y1", 10, 70, 60));
        t.insert(Attach::Child(root), link("x3", 9, 50, 40));
        t.insert(Attach::Child(root), file("keep", 1, 1));
        // root: own 0 + a(4) + sub(4) + inode9 (50) + inode10 (70) + keep 1
        assert_eq!(totals(&t, root), (129, 109, 7));

        t.remove_subtree(a);
        assert_eq!(totals(&t, root), (51, 41, 2));
        assert_eq!(t.len(), 3);
    }

    #[test]
    fn replacement_keeps_totals_consistent_with_shared_links() {
        let mut t = Tree::new();
        let root = t.insert(Attach::Root, dir("/r", 0));
        let a = t.insert(Attach::Child(root), dir("a", 0));
        t.insert(Attach::Child(a), link("x1", 5, 100, 100));
        t.insert(Attach::Child(a), file("old", 10, 10));
        t.insert(Attach::Child(root), link("x2", 5, 100, 100));
        t.set_selected(a, true);
        assert_eq!(totals(&t, root), (110, 110, 4));

        let new = t.insert(Attach::Detached { under: Some(root) }, dir("a", 0));
        t.insert(Attach::Child(new), link("x1", 5, 100, 100));
        t.insert(Attach::Child(new), file("fresh", 30, 30));
        t.commit_replacement(a, new);

        assert_eq!(t[root].children().len(), 2);
        assert_eq!(totals(&t, new), (130, 130, 2));
        assert_eq!(totals(&t, root), (130, 130, 4));
        assert!(t[new].flags().contains(Flags::SELECTED));
        assert_eq!(t.path_of(t[new].children()[1]), b"/r/a/fresh");
    }

    #[test]
    fn aborted_replacement_leaves_tree_unchanged() {
        let mut t = Tree::new();
        let root = t.insert(Attach::Root, dir("/r", 0));
        let a = t.insert(Attach::Child(root), dir("a", 0));
        t.insert(Attach::Child(a), file("f", 10, 10));
        let before = totals(&t, root);
        let new = t.insert(Attach::Detached { under: Some(root) }, dir("a", 0));
        let mut err = file("bad", 0, 0);
        err.flags.insert(Flags::ERR);
        t.insert(Attach::Child(new), err);
        assert!(t[root].flags().contains(Flags::SERR));
        t.remove_subtree(new);
        assert_eq!(totals(&t, root), before);
        assert!(!t[root].flags().contains(Flags::SERR));
    }

    #[test]
    fn suberror_is_cleared_when_the_failing_item_goes_away() {
        let mut t = Tree::new();
        let root = t.insert(Attach::Root, dir("/r", 0));
        let a = t.insert(Attach::Child(root), dir("a", 0));
        let mut bad = file("bad", 0, 0);
        bad.flags.insert(Flags::ERR);
        let bad = t.insert(Attach::Child(a), bad);
        let mut bad2 = file("bad2", 0, 0);
        bad2.flags.insert(Flags::ERR);
        let bad2 = t.insert(Attach::Child(root), bad2);
        assert!(t[a].flags().contains(Flags::SERR));
        t.remove_subtree(bad);
        assert!(!t[a].flags().contains(Flags::SERR));
        assert!(t[root].flags().contains(Flags::SERR));
        t.remove_subtree(bad2);
        assert!(!t[root].flags().contains(Flags::SERR));
    }

    #[test]
    fn mtime_propagates_as_maximum() {
        let mut t = Tree::new();
        let mut r = dir("/r", 0);
        r.ext = Some(Ext {
            mtime: 5,
            ..Ext::default()
        });
        let root = t.insert(Attach::Root, r);
        let mut l = link("l", 3, 1, 1);
        l.ext = Some(Ext {
            mtime: 50,
            ..Ext::default()
        });
        t.insert(Attach::Child(root), l);
        let mut f = file("f", 1, 1);
        f.ext = Some(Ext {
            mtime: 20,
            ..Ext::default()
        });
        t.insert(Attach::Child(root), f);
        assert_eq!(t[root].ext().unwrap().mtime, 50);
    }

    #[test]
    fn sizes_saturate_instead_of_overflowing() {
        let mut t = Tree::new();
        let root = t.insert(Attach::Root, dir("/r", 0));
        t.insert(Attach::Child(root), file("a", super::super::SIZE_MAX, 0));
        t.insert(Attach::Child(root), file("b", 10, 0));
        assert_eq!(t[root].size(), super::super::SIZE_MAX);
    }

    #[test]
    fn paths_of_slash_root() {
        let mut t = Tree::new();
        let root = t.insert(Attach::Root, dir("/", 0));
        let usr = t.insert(Attach::Child(root), dir("usr", 0));
        assert_eq!(t.path_of(root), b"/");
        assert_eq!(t.path_of(usr), b"/usr");
    }

    #[test]
    fn freed_slots_are_reused() {
        let mut t = Tree::new();
        let root = t.insert(Attach::Root, dir("/r", 0));
        let a = t.insert(Attach::Child(root), file("a", 1, 1));
        t.remove_subtree(a);
        assert!(!t.contains(a));
        let b = t.insert(Attach::Child(root), file("b", 1, 1));
        assert_eq!(t.len(), 2);
        assert_eq!(t[b].name(), b"b");
    }
}
