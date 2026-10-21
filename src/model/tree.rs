use std::collections::HashMap;
use std::ops::Index;
use std::time::{Duration, Instant};

use super::{Ext, Flags, Stamp, size_add, size_sub};

/// Handle of a node inside a [`Tree`]. Only valid for the tree that created it
/// and only until that node is removed.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, PartialOrd, Ord)]
pub struct NodeId(u32);

/// A handle that stays recognizable after its node is removed: a slot that is
/// reused for another node gets a new generation. For references kept while
/// the tree changes (background work in flight).
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct NodeRef {
    id: NodeId,
    generation: u32,
}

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
    /// Unverified directories in this subtree, including itself.
    pending: u32,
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

    /// Number of directories in this subtree (itself included) whose
    /// contents were not verified in this session.
    pub fn pending(&self) -> u32 {
        self.pending
    }
}

/// The data of a node about to be inserted. Sizes are the item's own sizes;
/// the tree maintains the cumulative values.
#[derive(Clone, Debug, Default)]
pub struct NewNode {
    pub name: Box<[u8]>,
    /// Only the flags in [`Flags::ITEM`].
    pub flags: Flags,
    pub size: u64,
    pub asize: u64,
    pub ino: u64,
    pub dev: u64,
    pub ext: Option<Ext>,
    /// For directories: their stamp when they were read.
    pub stamp: Option<Stamp>,
    /// For directories: whether their contents are known to be current
    /// (just scanned) rather than taken from a cache.
    pub verified: bool,
}

/// Where a newly inserted node goes.
#[derive(Clone, Copy, Debug)]
pub enum Attach {
    /// The single top-level node of the tree.
    Root,
    /// A regular child of the given directory.
    Child(NodeId),
}

/// What only directories have: their own sizes (the node holds the totals)
/// and their stamp.
#[derive(Clone, Copy, Debug)]
struct DirInfo {
    size: u64,
    asize: u64,
    stamp: Option<Stamp>,
}

/// Extended information of a node and, for directories, the latest
/// modification time below them.
#[derive(Clone, Copy, Debug)]
struct ExtSlot {
    own: Ext,
    latest: u64,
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
    /// Generation of each slot, increased when its node is removed.
    generations: Vec<u32>,
    /// Indexed like `slots`; empty unless the tree is extended.
    exts: Vec<Option<ExtSlot>>,
    dirs: HashMap<NodeId, DirInfo>,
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

/// A walk over the directories of a subtree that are not excluded, parents
/// first, done in steps of bounded length. The tree may change between
/// steps: directories removed meanwhile are skipped with everything below
/// them. Each directory gets a value made from its parent's.
pub struct DirWalk<T> {
    stack: Vec<(NodeRef, T)>,
}

/// How many directories are visited between looks at the clock.
const WALK_CHECK: u32 = 64;

impl<T: Clone> DirWalk<T> {
    /// A walk from `root`, which gets `value`.
    pub fn new(tree: &Tree, root: NodeId, value: T) -> DirWalk<T> {
        DirWalk {
            stack: vec![(tree.node_ref(root), value)],
        }
    }

    /// Visits directories for about `budget`; `visit` gets each one with
    /// its parent's value and returns the value for its children. Returns
    /// whether the walk is complete.
    pub fn step<E>(
        &mut self,
        tree: &Tree,
        budget: Duration,
        mut visit: impl FnMut(NodeId, T) -> Result<T, E>,
    ) -> Result<bool, E> {
        let start = Instant::now();
        let mut visited = 0u32;
        while let Some((node, value)) = self.stack.pop() {
            let Some(id) = tree.resolve(node) else {
                continue;
            };
            let below = visit(id, value)?;
            self.stack.extend(
                tree.children(id)
                    .filter(|&c| tree[c].flags.is_walkable_dir())
                    .map(|c| (tree.node_ref(c), below.clone())),
            );
            visited += 1;
            if visited.is_multiple_of(WALK_CHECK) && start.elapsed() >= budget {
                break;
            }
        }
        Ok(self.stack.is_empty())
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

    pub fn is_extended(&self) -> bool {
        self.extended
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

    /// A handle to `id` that can later tell whether it still refers to the
    /// same node.
    pub fn node_ref(&self, id: NodeId) -> NodeRef {
        assert!(self.contains(id), "use of removed node {id:?}");
        NodeRef {
            id,
            generation: self.generations[id.0 as usize],
        }
    }

    /// The node a handle refers to, unless it has been removed since.
    pub fn resolve(&self, r: NodeRef) -> Option<NodeId> {
        (self.contains(r.id) && self.generations[r.id.0 as usize] == r.generation).then_some(r.id)
    }

    /// The extended information of a node, if the tree keeps it and the node
    /// has it.
    pub fn ext(&self, id: NodeId) -> Option<&Ext> {
        assert!(self.contains(id), "use of removed node {id:?}");
        self.exts
            .get(id.0 as usize)
            .and_then(Option::as_ref)
            .map(|e| &e.own)
    }

    /// The latest modification time of a node or anything below it.
    pub fn latest_mtime(&self, id: NodeId) -> Option<u64> {
        assert!(self.contains(id), "use of removed node {id:?}");
        self.exts
            .get(id.0 as usize)
            .and_then(Option::as_ref)
            .map(|e| e.latest)
    }

    /// The node's own disk usage and apparent size (for directories, without
    /// their contents).
    pub fn own_sizes(&self, id: NodeId) -> (u64, u64) {
        match self.dirs.get(&id) {
            Some(d) => (d.size, d.asize),
            None => (self[id].size, self[id].asize),
        }
    }

    /// The stamp of a directory when it was read.
    pub fn stamp(&self, id: NodeId) -> Option<Stamp> {
        self.dirs.get(&id).and_then(|d| d.stamp)
    }

    /// Whether the node's size is known to be current: a directory when its
    /// whole subtree was verified, anything else (including excluded
    /// directories) when its directory was.
    pub fn is_current(&self, id: NodeId) -> bool {
        let node = &self[id];
        if node.flags.is_walkable_dir() {
            node.pending == 0
        } else {
            node.parent()
                .is_none_or(|p| self[p].flags.contains(Flags::VERIFIED))
        }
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

    /// Removes a node from its parent's list of children.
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

    /// Adds `pending` unverified directories to the counts of all ancestors
    /// of `id` (negative to remove them).
    fn add_pending_above(&mut self, id: NodeId, delta: i64) {
        let mut cur = self[id].parent();
        while let Some(p) = cur {
            let n = self.node_mut(p);
            n.pending =
                u32::try_from(i64::from(n.pending) + delta).expect("pending count in range");
            cur = n.parent();
        }
    }

    /// Inserts a node and accounts for it in all of its ancestors.
    pub fn insert(&mut self, attach: Attach, new: NewNode) -> NodeId {
        assert!(
            Flags::ITEM.contains(new.flags),
            "only item flags can be given: {:?}",
            new.flags
        );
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
        };
        let is_dir = new.flags.contains(Flags::DIR);
        // Excluded directories have no contents to verify.
        let unverified = new.flags.is_walkable_dir() && !new.verified;
        let mut flags = new.flags;
        if is_dir && !unverified {
            flags.insert(Flags::VERIFIED);
        }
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
            pending: u32::from(unverified),
            flags,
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
                self.generations.push(0);
                NodeId(slot)
            }
        };
        self.live += 1;
        if is_dir {
            self.dirs.insert(
                id,
                DirInfo {
                    size: new.size,
                    asize: new.asize,
                    stamp: new.stamp,
                },
            );
        }
        let mtime = if self.extended {
            let slot = id.0 as usize;
            if self.exts.len() <= slot {
                self.exts.resize(slot + 1, None);
            }
            self.exts[slot] = new.ext.map(|own| ExtSlot {
                own,
                latest: own.mtime,
            });
            new.ext.map(|e| e.mtime)
        } else {
            None
        };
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
        }

        let (size, asize) = (new.size, new.asize);
        let hardlink = flags.contains(Flags::HLNKC);
        let mut cur = parent;
        while let Some(p) = cur {
            let n = self.node_mut(p);
            if !hardlink {
                n.size = size_add(n.size, size);
                n.asize = size_add(n.asize, asize);
            }
            n.items += 1;
            n.pending += u32::from(unverified);
            if flags.intersects(Flags::ERR | Flags::SERR) {
                n.flags.insert(Flags::SERR);
            }
            cur = n.parent();
            if let Some(mtime) = mtime
                && let Some(ext) = self.exts[p.0 as usize].as_mut()
            {
                ext.latest = ext.latest.max(mtime);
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
    /// all ancestors and recomputing their sub-error state and latest
    /// modification time.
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
            if self[n].flags.contains(Flags::HLNKC) {
                self.unlink_hardlink(n);
            }
        }

        let node = &self[id];
        let (size, asize) = if node.flags.contains(Flags::HLNKC) {
            (0, 0)
        } else {
            (node.size, node.asize)
        };
        let items = node.items + 1;
        let pending = node.pending;
        let parent = node.parent();
        let mut cur = parent;
        while let Some(p) = cur {
            let n = self.node_mut(p);
            n.size = size_sub(n.size, size);
            n.asize = size_sub(n.asize, asize);
            n.items -= items;
            n.pending -= pending;
            cur = n.parent();
        }

        if parent.is_some() {
            self.unlink(id);
        } else {
            self.root = None;
        }
        for n in postorder {
            let slot = n.0 as usize;
            self.slots[slot] = None;
            self.generations[slot] = self.generations[slot].wrapping_add(1);
            if let Some(ext) = self.exts.get_mut(slot) {
                *ext = None;
            }
            self.dirs.remove(&n);
            self.free.push(n.0);
            self.live -= 1;
        }
        self.refresh_suberr(parent);
        self.refresh_latest(parent);
    }

    /// Subtracts hard link `n` from the directories where it is the last
    /// link to its inode and forgets it.
    fn unlink_hardlink(&mut self, n: NodeId) {
        let node = &self[n];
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

    /// Recomputes the latest modification time upwards from `start`,
    /// stopping as soon as a directory's value does not change.
    fn refresh_latest(&mut self, start: Option<NodeId>) {
        if !self.extended {
            return;
        }
        let mut cur = start;
        while let Some(p) = cur {
            let Some(own) = self.exts[p.0 as usize].map(|e| e.own.mtime) else {
                return;
            };
            let latest = self
                .children(p)
                .filter_map(|c| self.exts[c.0 as usize].map(|e| e.latest))
                .fold(own, u64::max);
            let slot = self.exts[p.0 as usize].as_mut().expect("checked above");
            if slot.latest == latest {
                return;
            }
            slot.latest = latest;
            cur = self[p].parent();
        }
    }

    /// Replaces the data of a file (or other non-directory) with a newer
    /// reading of it. Returns the node that now represents the item: the
    /// same one, unless its hard-link identity changed, in which case it is
    /// re-inserted.
    pub fn update_leaf(&mut self, id: NodeId, new: NewNode) -> NodeId {
        let node = &self[id];
        assert!(
            !node.is_dir() && !new.flags.contains(Flags::DIR),
            "update_leaf is for non-directories"
        );
        let parent = node.parent().expect("files have a parent");
        let in_place = !node.flags.contains(Flags::HLNKC) && !new.flags.contains(Flags::HLNKC);
        if !in_place {
            self.remove_subtree(id);
            return self.insert(Attach::Child(parent), new);
        }
        let (old_size, old_asize, old_err) =
            (node.size, node.asize, node.flags.contains(Flags::ERR));
        let mut cur = Some(parent);
        while let Some(p) = cur {
            let n = self.node_mut(p);
            n.size = size_add(size_sub(n.size, old_size), new.size);
            n.asize = size_add(size_sub(n.asize, old_asize), new.asize);
            cur = n.parent();
        }
        let n = self.node_mut(id);
        n.size = new.size;
        n.asize = new.asize;
        n.ino = new.ino;
        n.dev = new.dev;
        n.flags = new.flags;
        self.set_ext(id, new.ext);
        self.after_flags_change(id, old_err);
        self.refresh_latest(Some(parent));
        id
    }

    /// Replaces a directory's own data (not its contents) with a newer
    /// reading. Its verification state is kept.
    pub fn update_dir(&mut self, id: NodeId, new: NewNode) {
        let node = &self[id];
        assert!(
            node.is_dir() && new.flags.contains(Flags::DIR),
            "update_dir is for directories"
        );
        let old_err = node.flags.contains(Flags::ERR);
        let info = self.dirs.get(&id).copied().expect("directories have info");
        let mut cur = Some(id);
        while let Some(p) = cur {
            let n = self.node_mut(p);
            n.size = size_add(size_sub(n.size, info.size), new.size);
            n.asize = size_add(size_sub(n.asize, info.asize), new.asize);
            cur = n.parent();
        }
        self.dirs.insert(
            id,
            DirInfo {
                size: new.size,
                asize: new.asize,
                stamp: new.stamp,
            },
        );
        let n = self.node_mut(id);
        let kept = n.flags & (Flags::SERR | Flags::VERIFIED);
        n.flags = new.flags | kept;
        n.ino = new.ino;
        n.dev = new.dev;
        self.set_ext(id, new.ext);
        self.after_flags_change(id, old_err);
        self.refresh_latest(Some(id));
    }

    /// Sets the own extended information; for directories, callers
    /// recompute `latest` from the contents afterwards.
    fn set_ext(&mut self, id: NodeId, ext: Option<Ext>) {
        if self.extended {
            self.exts[id.0 as usize] = ext.map(|own| ExtSlot {
                own,
                latest: own.mtime,
            });
        }
    }

    /// Updates the ancestors' sub-error state after `id`'s ERR flag may have
    /// changed from `old_err`.
    fn after_flags_change(&mut self, id: NodeId, old_err: bool) {
        let err = self[id].flags.intersects(Flags::ERR | Flags::SERR);
        if err && !old_err {
            let mut cur = self[id].parent();
            while let Some(p) = cur {
                let n = self.node_mut(p);
                n.flags.insert(Flags::SERR);
                cur = n.parent();
            }
        } else if !err && old_err {
            let parent = self[id].parent();
            self.refresh_suberr(parent);
        }
    }

    /// Marks a directory's contents as verified (or not) in this session.
    pub fn set_verified(&mut self, id: NodeId, verified: bool) {
        let node = &self[id];
        assert!(
            node.flags.is_walkable_dir(),
            "only directories with contents are verified"
        );
        if node.flags.contains(Flags::VERIFIED) == verified {
            return;
        }
        let delta: i64 = if verified { -1 } else { 1 };
        let n = self.node_mut(id);
        n.flags.set(Flags::VERIFIED, verified);
        n.pending = u32::try_from(i64::from(n.pending) + delta).expect("pending count in range");
        self.add_pending_above(id, delta);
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
        let mut out = Vec::with_capacity(parts.iter().map(|p| p.len() + 1).sum());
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

    #[test]
    fn directory_walks_go_in_steps_and_skip_what_was_removed() {
        let mut t = Tree::new(false);
        let root = t.insert(Attach::Root, dir("/r", 0));
        for i in 0..300 {
            let d = t.insert(Attach::Child(root), dir(&format!("d{i}"), 0));
            let below = t.insert(Attach::Child(d), dir("below", 0));
            t.insert(Attach::Child(below), file("f", 1, 1));
        }
        t.insert(
            Attach::Child(root),
            named("skipped", Flags::DIR | Flags::EXL, 0, 0),
        );
        let mut walk = DirWalk::new(&t, root, 0u32);
        let mut seen: Vec<(String, u32)> = Vec::new();
        let mut visit = |t: &Tree| {
            let mut seen = std::mem::take(&mut seen);
            let done = walk
                .step(t, Duration::ZERO, |id, depth| {
                    seen.push((String::from_utf8_lossy(&t.path_of(id)).into_owned(), depth));
                    Ok::<_, ()>(depth + 1)
                })
                .unwrap();
            (done, seen)
        };
        // A step with no time left still makes progress, but not all of it.
        let (done, first) = visit(&t);
        assert!(!done && !first.is_empty());
        // A directory removed before the walk reaches it is skipped.
        let gone = t
            .children(root)
            .filter(|&c| t[c].flags.is_walkable_dir())
            .find(|&c| {
                let path = String::from_utf8_lossy(&t.path_of(c)).into_owned();
                !first.iter().any(|(p, _)| p.starts_with(&path))
            })
            .unwrap();
        let gone_path = String::from_utf8_lossy(&t.path_of(gone)).into_owned() + "/";
        t.remove_subtree(gone);
        let mut all = first;
        loop {
            let (done, more) = visit(&t);
            all.extend(more);
            if done {
                break;
            }
        }
        // Every other directory once, with its depth, parents first.
        assert_eq!(all.len(), 1 + 299 * 2);
        assert_eq!(all[0], ("/r".to_owned(), 0));
        for (i, (path, depth)) in all.iter().enumerate() {
            assert_eq!(*depth as usize, path.matches('/').count() - 1, "{path}");
            if let Some(parent) = path
                .rsplit_once('/')
                .map(|(p, _)| p)
                .filter(|p| !p.is_empty())
            {
                assert!(all[..i].iter().any(|(p, _)| p == parent), "{path}");
            }
        }
        let gone_dir = gone_path.trim_end_matches('/');
        assert!(
            !all.iter()
                .any(|(p, _)| p.contains("skipped") || p == gone_dir || p.starts_with(&gone_path))
        );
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
        let l = t.insert(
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
        // The directory keeps its own time; the latest time covers its
        // contents, and goes down again when the newest item goes away.
        assert_eq!(t.ext(root).unwrap().mtime, 5);
        assert_eq!(t.latest_mtime(root), Some(50));
        t.remove_subtree(l);
        assert_eq!(t.latest_mtime(root), Some(20));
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

    #[test]
    fn pending_counts_unverified_directories() {
        let mut t = Tree::new(false);
        let root = t.insert(Attach::Root, dir("/r", 0));
        let a = t.insert(Attach::Child(root), dir("a", 0));
        let b = t.insert(Attach::Child(a), dir("b", 0));
        t.insert(Attach::Child(b), file("f", 1, 1));
        let fresh = t.insert(
            Attach::Child(root),
            NewNode {
                verified: true,
                ..dir("fresh", 0)
            },
        );
        assert_eq!(t[root].pending(), 3);
        assert_eq!(t[a].pending(), 2);
        assert_eq!(t[fresh].pending(), 0);
        assert!(t.is_current(fresh));
        assert!(!t.is_current(a));

        t.set_verified(b, true);
        assert_eq!(
            (t[root].pending(), t[a].pending(), t[b].pending()),
            (2, 1, 0)
        );
        assert!(t.is_current(b));
        // A file is current when its directory is.
        let f = t.children(b).next().unwrap();
        assert!(t.is_current(f));
        t.set_verified(b, true);
        assert_eq!(t[root].pending(), 2);
        t.set_verified(root, true);
        t.set_verified(a, true);
        assert_eq!(t[root].pending(), 0);
        t.set_verified(a, false);
        assert_eq!(t[root].pending(), 1);
        t.remove_subtree(a);
        assert_eq!(t[root].pending(), 0);
    }

    #[test]
    fn leaves_are_updated_in_place() {
        let mut t = Tree::new(false);
        let root = t.insert(Attach::Root, dir("/r", 10));
        let a = t.insert(Attach::Child(root), dir("a", 10));
        let f = t.insert(Attach::Child(a), file("f", 100, 90));
        let r = t.node_ref(f);
        let same = t.update_leaf(f, file("f", 4000, 3500));
        assert_eq!(same, f);
        assert_eq!(t.resolve(r), Some(f));
        assert_eq!(totals(&t, a), (4010, 3510, 1));
        assert_eq!(totals(&t, root), (4020, 3520, 2));
        // An unreadable item marks its ancestors, and the mark goes away
        // when it is readable again.
        let mut bad = file("f", 0, 0);
        bad.flags.insert(Flags::ERR);
        t.update_leaf(f, bad);
        assert!(t[root].flags().contains(Flags::SERR));
        t.update_leaf(f, file("f", 1, 1));
        assert!(!t[root].flags().contains(Flags::SERR));
        assert_eq!(totals(&t, root), (21, 21, 2));
    }

    #[test]
    fn leaves_that_change_hard_link_identity_are_reinserted() {
        let mut t = Tree::new(false);
        let root = t.insert(Attach::Root, dir("/r", 0));
        let a = t.insert(Attach::Child(root), dir("a", 0));
        t.insert(Attach::Child(a), link("x1", 5, 100, 100));
        let x2 = t.insert(Attach::Child(root), link("x2", 5, 100, 100));
        let old = t.node_ref(x2);
        assert_eq!(totals(&t, root), (100, 100, 3));
        // x2 is now a file of its own.
        let new = t.update_leaf(x2, file("x2", 30, 30));
        assert_eq!(totals(&t, root), (130, 130, 3));
        assert!(!t[new].flags().contains(Flags::HLNKC));
        // The old handle no longer resolves, even though the slot was reused.
        assert_eq!(new, x2);
        assert_eq!(t.resolve(old), None);
        assert_eq!(t.links_of(child(&t, a, "x1")).len(), 1);
    }

    #[test]
    fn directories_update_their_own_sizes_and_keep_contents() {
        let mut t = Tree::new(false);
        let root = t.insert(Attach::Root, dir("/r", 4096));
        let a = t.insert(Attach::Child(root), dir("a", 4096));
        t.insert(Attach::Child(a), file("f", 100, 100));
        t.set_verified(a, true);
        assert_eq!(t.own_sizes(a), (4096, 4096));
        let mut new = dir("a", 12288);
        new.stamp = Some(Stamp {
            mtime: 7,
            ..Stamp::default()
        });
        t.update_dir(a, new);
        assert_eq!(t.own_sizes(a), (12288, 12288));
        assert_eq!(totals(&t, a), (12388, 12388, 1));
        assert_eq!(totals(&t, root), (16484, 16484, 2));
        assert_eq!(t.stamp(a).unwrap().mtime, 7);
        assert!(t[a].flags().contains(Flags::VERIFIED));
        let mut broken = dir("a", 12288);
        broken.flags.insert(Flags::ERR);
        t.update_dir(a, broken);
        assert!(t[root].flags().contains(Flags::SERR));
    }
}
