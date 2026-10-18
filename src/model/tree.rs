use std::collections::HashMap;
use std::ops::Index;

use super::{Ext, Flags, size_add, size_sub};

/// Handle of a node inside a [`Tree`]. Only valid for the tree that created it
/// and only until that node is removed.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, PartialOrd, Ord)]
pub struct NodeId(u32);

/// An optional [`NodeId`] in four bytes.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Link(u32);

impl Link {
    const NONE: Link = Link(u32::MAX);

    fn get(self) -> Option<NodeId> {
        (self != Link::NONE).then_some(NodeId(self.0))
    }

    fn to(id: Option<NodeId>) -> Link {
        id.map_or(Link::NONE, |n| Link(n.0))
    }
}

/// A file, directory or other filesystem object.
///
/// Siblings form a doubly linked list so that directories need no separate
/// allocation for their contents and any node can be unlinked in constant
/// time.
#[derive(Debug)]
pub struct Node {
    name: Box<[u8]>,
    size: u64,
    asize: u64,
    ino: u64,
    dev: u64,
    items: u64,
    parent: Link,
    first_child: Link,
    next: Link,
    prev: Link,
    flags: Flags,
}

// Memory use is dominated by nodes; keep them compact.
const _: () = assert!(std::mem::size_of::<Node>() <= 80);
const _: () = assert!(std::mem::size_of::<Option<Node>>() == std::mem::size_of::<Node>());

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

    pub fn parent(&self) -> Option<NodeId> {
        self.parent.get()
    }

    pub fn has_children(&self) -> bool {
        self.first_child != Link::NONE
    }

    pub fn is_dir(&self) -> bool {
        self.flags.contains(Flags::DIR)
    }
}

/// The data of a node about to be inserted. Sizes are the item's own sizes;
/// the tree maintains the cumulative values.
#[derive(Clone, Debug, Default)]
pub struct NewNode {
    pub name: Box<[u8]>,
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
///
/// Extended information is kept only in trees created as extended; it is
/// stored apart from the nodes so that other trees do not pay for it.
#[derive(Debug, Default)]
pub struct Tree {
    slots: Vec<Option<Node>>,
    /// Indexed like `slots`; empty unless the tree is extended.
    exts: Vec<Option<Ext>>,
    extended: bool,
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

/// Iterator over the children of a directory.
pub struct Children<'a> {
    tree: &'a Tree,
    next: Option<NodeId>,
}

impl Iterator for Children<'_> {
    type Item = NodeId;

    fn next(&mut self) -> Option<NodeId> {
        let id = self.next?;
        self.next = self.tree[id].next.get();
        Some(id)
    }
}

impl Tree {
    /// An empty tree; `extended` keeps the extended information of nodes.
    pub fn new(extended: bool) -> Tree {
        Tree {
            extended,
            ..Tree::default()
        }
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

    /// The extended information of a node, if the tree keeps it and the node
    /// has it.
    pub fn ext(&self, id: NodeId) -> Option<&Ext> {
        assert!(self.contains(id), "use of removed node {id:?}");
        self.exts.get(id.0 as usize).and_then(Option::as_ref)
    }

    /// The children of a directory, in no particular order.
    pub fn children(&self, id: NodeId) -> Children<'_> {
        Children {
            tree: self,
            next: self[id].first_child.get(),
        }
    }

    fn node_mut(&mut self, id: NodeId) -> &mut Node {
        self.slots[id.0 as usize]
            .as_mut()
            .unwrap_or_else(|| panic!("use of removed node {id:?}"))
    }

    fn ancestors(&self, id: NodeId) -> impl Iterator<Item = NodeId> + '_ {
        std::iter::successors(self[id].parent(), |&p| self[p].parent())
    }

    /// Whether a node is part of its parent's list of children (the root and
    /// detached nodes are not).
    fn is_listed(&self, id: NodeId) -> bool {
        let node = &self[id];
        node.prev != Link::NONE
            || node
                .parent()
                .is_some_and(|p| self[p].first_child.get() == Some(id))
    }

    /// Removes a listed node from its parent's list of children.
    fn unlink(&mut self, id: NodeId) {
        let (parent, prev, next) = {
            let n = &self[id];
            (n.parent(), n.prev, n.next)
        };
        match prev.get() {
            Some(p) => self.node_mut(p).next = next,
            None => {
                let parent = parent.expect("listed node has a parent");
                self.node_mut(parent).first_child = next;
            }
        }
        if let Some(n) = next.get() {
            self.node_mut(n).prev = prev;
        }
        let n = self.node_mut(id);
        n.prev = Link::NONE;
        n.next = Link::NONE;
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
            name: new.name,
            size: new.size,
            asize: new.asize,
            ino: new.ino,
            dev: new.dev,
            items: 0,
            parent: Link::to(parent),
            first_child: Link::NONE,
            next: Link::NONE,
            prev: Link::NONE,
            flags: new.flags,
        };
        let id = match self.free.pop() {
            Some(slot) => {
                self.slots[slot as usize] = Some(node);
                NodeId(slot)
            }
            None => {
                let slot = u32::try_from(self.slots.len())
                    .ok()
                    .filter(|&s| s != u32::MAX)
                    .expect("node arena exhausted");
                self.slots.push(Some(node));
                NodeId(slot)
            }
        };
        self.live += 1;
        if self.extended {
            let slot = id.0 as usize;
            if self.exts.len() <= slot {
                self.exts.resize(slot + 1, None);
            }
            self.exts[slot] = new.ext;
        }
        match attach {
            Attach::Root => self.root = Some(id),
            Attach::Child(p) => {
                let first = self[p].first_child;
                if let Some(f) = first.get() {
                    self.node_mut(f).prev = Link::to(Some(id));
                }
                self.node_mut(id).next = first;
                self.node_mut(p).first_child = Link::to(Some(id));
            }
            Attach::Detached { .. } => {}
        }

        let (flags, size, asize) = (new.flags, new.size, new.asize);
        let mtime = new.ext.map(|e| e.mtime).filter(|_| self.extended);
        let hardlink = flags.contains(Flags::HLNKC);
        let mut cur = parent;
        while let Some(p) = cur {
            let n = self.node_mut(p);
            if !hardlink {
                n.size = size_add(n.size, size);
                n.asize = size_add(n.asize, asize);
            }
            n.items += 1;
            if flags.intersects(Flags::ERR | Flags::SERR) {
                n.flags.insert(Flags::SERR);
            }
            cur = n.parent();
            if let Some(mtime) = mtime
                && let Some(ext) = self.exts[p.0 as usize].as_mut()
            {
                ext.mtime = ext.mtime.max(mtime);
            }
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
                stack.extend(self.children(n).map(|c| (c, false)));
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
        let parent = node.parent();
        let mut cur = parent;
        while let Some(p) = cur {
            let n = self.node_mut(p);
            n.size = size_sub(n.size, size);
            n.asize = size_sub(n.asize, asize);
            n.items -= items;
            cur = n.parent();
        }

        if self.is_listed(id) {
            self.unlink(id);
        }
        if self.root == Some(id) {
            self.root = None;
        }
        for n in postorder {
            self.slots[n.0 as usize] = None;
            if let Some(ext) = self.exts.get_mut(n.0 as usize) {
                *ext = None;
            }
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
            let serr = self
                .children(p)
                .any(|c| self[c].flags.intersects(Flags::ERR | Flags::SERR));
            let n = self.node_mut(p);
            if n.flags.contains(Flags::SERR) == serr {
                break;
            }
            n.flags.set(Flags::SERR, serr);
            cur = n.parent();
        }
    }

    /// Swaps a detached replacement (see [`Attach::Detached`]) into the place
    /// of `orig` and removes `orig`. Both must hang under the same parent.
    pub fn commit_replacement(&mut self, orig: NodeId, new: NodeId) {
        let parent = self[orig].parent();
        assert_eq!(
            self[new].parent(),
            parent,
            "replacement under a different parent"
        );
        assert!(!self.is_listed(new), "replacement is not detached");
        match parent {
            Some(p) => {
                assert!(self.is_listed(orig), "original not listed in its parent");
                let (prev, next) = (self[orig].prev, self[orig].next);
                match prev.get() {
                    Some(pr) => self.node_mut(pr).next = Link::to(Some(new)),
                    None => self.node_mut(p).first_child = Link::to(Some(new)),
                }
                if let Some(nx) = next.get() {
                    self.node_mut(nx).prev = Link::to(Some(new));
                }
                let n = self.node_mut(new);
                n.prev = prev;
                n.next = next;
                let o = self.node_mut(orig);
                o.prev = Link::NONE;
                o.next = Link::NONE;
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
}

#[cfg(test)]
mod tests {
    use super::*;

    fn named(name: &str, flags: Flags, size: u64, asize: u64) -> NewNode {
        NewNode {
            name: name.as_bytes().into(),
            flags,
            size,
            asize,
            ..NewNode::default()
        }
    }

    fn dir(name: &str, size: u64) -> NewNode {
        named(name, Flags::DIR, size, size)
    }

    fn file(name: &str, size: u64, asize: u64) -> NewNode {
        named(name, Flags::FILE, size, asize)
    }

    fn link(name: &str, ino: u64, size: u64, asize: u64) -> NewNode {
        NewNode {
            ino,
            dev: 1,
            ..named(name, Flags::FILE | Flags::HLNKC, size, asize)
        }
    }

    fn totals(t: &Tree, id: NodeId) -> (u64, u64, u64) {
        (t[id].size(), t[id].asize(), t[id].items())
    }

    fn names(t: &Tree, id: NodeId) -> Vec<String> {
        let mut v: Vec<String> = t
            .children(id)
            .map(|c| String::from_utf8_lossy(t[c].name()).into_owned())
            .collect();
        v.sort();
        v
    }

    fn child(t: &Tree, id: NodeId, name: &str) -> NodeId {
        t.children(id)
            .find(|&c| t[c].name() == name.as_bytes())
            .unwrap()
    }

    #[test]
    fn plain_files_accumulate_in_all_ancestors() {
        let mut t = Tree::new(false);
        let root = t.insert(Attach::Root, dir("/r", 10));
        let a = t.insert(Attach::Child(root), dir("a", 10));
        t.insert(Attach::Child(a), file("f", 100, 90));
        t.insert(Attach::Child(root), file("g", 7, 5));
        assert_eq!(totals(&t, a), (110, 100, 1));
        assert_eq!(totals(&t, root), (127, 115, 3));
        assert_eq!(names(&t, root), ["a", "g"]);
    }

    #[test]
    fn hard_link_counted_once_per_directory() {
        let mut t = Tree::new(false);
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
        let mut t = Tree::new(false);
        let root = t.insert(Attach::Root, dir("/r", 0));
        let a = t.insert(Attach::Child(root), dir("a", 0));
        let b = t.insert(Attach::Child(root), dir("b", 0));
        let x1 = t.insert(Attach::Child(a), link("x1", 42, 4096, 10));
        let x2 = t.insert(Attach::Child(b), link("x2", 42, 4096, 10));
        t.insert(Attach::Child(a), file("plain", 8192, 8000));

        // The other link remains under root, so root keeps counting the inode.
        t.remove_subtree(x1);
        assert_eq!(totals(&t, a), (8192, 8000, 1));
        assert_eq!(totals(&t, root), (8192 + 4096, 8000 + 10, 4));
        assert_eq!(t.links_of(x2), [x2]);
        assert_eq!(names(&t, a), ["plain"]);
    }

    #[test]
    fn removing_last_link_subtracts_everywhere() {
        let mut t = Tree::new(false);
        let root = t.insert(Attach::Root, dir("/r", 0));
        let a = t.insert(Attach::Child(root), dir("a", 0));
        let x1 = t.insert(Attach::Child(a), link("x1", 7, 300, 200));
        let x2 = t.insert(Attach::Child(a), link("x2", 7, 300, 200));
        t.remove_subtree(x1);
        assert_eq!(totals(&t, a), (300, 200, 1));
        t.remove_subtree(x2);
        assert_eq!(totals(&t, a), (0, 0, 0));
        assert_eq!(totals(&t, root), (0, 0, 1));
        assert!(!t[a].has_children());
        assert!(t.links.is_empty());
    }

    #[test]
    fn removing_directory_with_internal_and_external_links() {
        let mut t = Tree::new(false);
        let root = t.insert(Attach::Root, dir("/r", 0));
        let a = t.insert(Attach::Child(root), dir("a", 4));
        let sub = t.insert(Attach::Child(a), dir("sub", 4));
        t.insert(Attach::Child(a), link("x1", 9, 50, 40));
        t.insert(Attach::Child(sub), link("x2", 9, 50, 40));
        t.insert(Attach::Child(sub), link("y1", 10, 70, 60));
        t.insert(Attach::Child(root), link("x3", 9, 50, 40));
        t.insert(Attach::Child(root), file("keep", 1, 1));
        assert_eq!(totals(&t, root), (129, 109, 7));

        t.remove_subtree(a);
        assert_eq!(totals(&t, root), (51, 41, 2));
        assert_eq!(t.len(), 3);
        assert_eq!(names(&t, root), ["keep", "x3"]);
    }

    #[test]
    fn unlinking_keeps_sibling_lists_consistent() {
        let mut t = Tree::new(false);
        let root = t.insert(Attach::Root, dir("/r", 0));
        let ids: Vec<NodeId> = (0..5)
            .map(|i| t.insert(Attach::Child(root), file(&format!("f{i}"), 1, 1)))
            .collect();
        // First, middle and last positions of the list.
        for &i in &[ids[4], ids[2], ids[0]] {
            t.remove_subtree(i);
        }
        assert_eq!(names(&t, root), ["f1", "f3"]);
        assert_eq!(t[root].items(), 2);
        let again = t.insert(Attach::Child(root), file("f5", 1, 1));
        assert_eq!(names(&t, root), ["f1", "f3", "f5"]);
        t.remove_subtree(again);
        t.remove_subtree(ids[1]);
        t.remove_subtree(ids[3]);
        assert!(!t[root].has_children());
    }

    #[test]
    fn replacement_keeps_totals_consistent_with_shared_links() {
        let mut t = Tree::new(false);
        let root = t.insert(Attach::Root, dir("/r", 0));
        let before = t.insert(Attach::Child(root), file("before", 1, 1));
        let a = t.insert(Attach::Child(root), dir("a", 0));
        t.insert(Attach::Child(a), link("x1", 5, 100, 100));
        t.insert(Attach::Child(a), file("old", 10, 10));
        t.insert(Attach::Child(root), link("x2", 5, 100, 100));
        t.set_selected(a, true);
        assert_eq!(totals(&t, root), (111, 111, 5));

        let new = t.insert(Attach::Detached { under: Some(root) }, dir("a", 0));
        // A detached node is not listed and does not disturb its siblings.
        assert_eq!(names(&t, root), ["a", "before", "x2"]);
        t.insert(Attach::Child(new), link("x1", 5, 100, 100));
        t.insert(Attach::Child(new), file("fresh", 30, 30));
        t.commit_replacement(a, new);

        assert_eq!(names(&t, root), ["a", "before", "x2"]);
        assert_eq!(child(&t, root, "a"), new);
        assert_eq!(totals(&t, new), (130, 130, 2));
        assert_eq!(totals(&t, root), (131, 131, 5));
        assert!(t[new].flags().contains(Flags::SELECTED));
        assert_eq!(t.path_of(child(&t, new, "fresh")), b"/r/a/fresh");
        // The sibling links around the replaced node still work.
        t.remove_subtree(before);
        t.remove_subtree(new);
        assert_eq!(names(&t, root), ["x2"]);
    }

    #[test]
    fn aborted_replacement_leaves_tree_unchanged() {
        let mut t = Tree::new(false);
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
        assert_eq!(names(&t, root), ["a"]);
    }

    #[test]
    fn replacing_the_root() {
        let mut t = Tree::new(false);
        let root = t.insert(Attach::Root, dir("/r", 0));
        t.insert(Attach::Child(root), file("old", 1, 1));
        let new = t.insert(Attach::Detached { under: None }, dir("/r", 0));
        t.insert(Attach::Child(new), file("new", 2, 2));
        t.commit_replacement(root, new);
        assert_eq!(t.root(), Some(new));
        assert_eq!(names(&t, new), ["new"]);
        assert_eq!(t.len(), 2);
    }

    #[test]
    fn suberror_is_cleared_when_the_failing_item_goes_away() {
        let mut t = Tree::new(false);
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
    fn extended_information_only_in_extended_trees() {
        let ext = |mtime| {
            Some(Ext {
                mtime,
                ..Ext::default()
            })
        };
        let mut t = Tree::new(true);
        let root = t.insert(
            Attach::Root,
            NewNode {
                ext: ext(5),
                ..dir("/r", 0)
            },
        );
        t.insert(
            Attach::Child(root),
            NewNode {
                ext: ext(50),
                ..link("l", 3, 1, 1)
            },
        );
        let f = t.insert(
            Attach::Child(root),
            NewNode {
                ext: ext(20),
                ..file("f", 1, 1)
            },
        );
        let plain = t.insert(Attach::Child(root), file("noext", 1, 1));
        assert_eq!(t.ext(root).unwrap().mtime, 50);
        assert_eq!(t.ext(f).unwrap().mtime, 20);
        assert_eq!(t.ext(plain), None);
        // A freed slot does not leak its information to the next node.
        t.remove_subtree(f);
        let reused = t.insert(Attach::Child(root), file("reused", 1, 1));
        assert_eq!(t.ext(reused), None);

        let mut t = Tree::new(false);
        let root = t.insert(
            Attach::Root,
            NewNode {
                ext: ext(5),
                ..dir("/r", 0)
            },
        );
        assert_eq!(t.ext(root), None);
    }

    #[test]
    fn sizes_saturate_instead_of_overflowing() {
        let mut t = Tree::new(false);
        let root = t.insert(Attach::Root, dir("/r", 0));
        t.insert(Attach::Child(root), file("a", super::super::SIZE_MAX, 0));
        t.insert(Attach::Child(root), file("b", 10, 0));
        assert_eq!(t[root].size(), super::super::SIZE_MAX);
    }

    #[test]
    fn paths_of_slash_root() {
        let mut t = Tree::new(false);
        let root = t.insert(Attach::Root, dir("/", 0));
        let usr = t.insert(Attach::Child(root), dir("usr", 0));
        assert_eq!(t.path_of(root), b"/");
        assert_eq!(t.path_of(usr), b"/usr");
    }

    #[test]
    fn freed_slots_are_reused() {
        let mut t = Tree::new(false);
        let root = t.insert(Attach::Root, dir("/r", 0));
        let a = t.insert(Attach::Child(root), file("a", 1, 1));
        t.remove_subtree(a);
        assert!(!t.contains(a));
        let b = t.insert(Attach::Child(root), file("b", 1, 1));
        assert_eq!(t.len(), 2);
        assert_eq!(t[b].name(), b"b");
    }
}
