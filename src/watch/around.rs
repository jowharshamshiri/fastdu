//! Watching directories one by one (inotify, kqueue). Only a budget of
//! directories can be watched, so the watches are placed around the
//! directory on screen: it and its subdirectories, breadth first and
//! largest first. Directories found by reading a watched directory are
//! watched before they are read themselves.

use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::{CStr, CString};
use std::hash::Hash;
use std::io;

use super::{Backend, Change};
use crate::model::{NodeId, NodeRef, Tree};

/// What happened when a directory was to be watched.
pub(super) enum Added<K> {
    Watching(K),
    /// It cannot be watched (gone, replaced, unreadable): verification
    /// takes care of it.
    Skipped,
    /// The system's watches are used up.
    Exhausted,
}

/// What a watch reported.
pub(super) enum Event<K> {
    /// The directory's entries, or files in it, changed.
    Changed(K),
    /// The directory itself was removed or moved: its parent changed.
    SelfGone(K),
    /// The system ended the watch.
    Ended(K),
    /// Events were lost (inotify's queue overflowed; kqueue coalesces
    /// events per directory and loses none).
    #[cfg_attr(
        target_os = "freebsd",
        expect(dead_code, reason = "kqueue loses no events")
    )]
    Overflow,
}

/// One way of watching single directories.
pub(super) trait PerDir {
    type Key: Copy + Eq + Hash;
    /// What is watched, for the user.
    const DESCRIPTION: &'static str;
    fn add(&mut self, path: &CStr) -> io::Result<Added<Self::Key>>;
    fn remove(&mut self, key: Self::Key) -> io::Result<()>;
    /// Appends the events since the last call.
    fn read(&mut self, out: &mut Vec<Event<Self::Key>>) -> io::Result<()>;
}

pub(super) struct Around<W: PerDir> {
    w: W,
    /// The directories each watch is for: one directory may be reached by
    /// several paths (bind mounts), and some systems have one watch per
    /// inode.
    by_key: HashMap<W::Key, Vec<NodeRef>>,
    pub(super) by_node: HashMap<NodeRef, W::Key>,
    pub(super) budget: usize,
    /// The directory the watches are placed around.
    around: Option<NodeRef>,
    /// The system's watches ran out: no more are added until the watches
    /// are placed again.
    exhausted: bool,
}

impl<W: PerDir> Around<W> {
    pub fn new(w: W, budget: usize) -> Around<W> {
        Around {
            w,
            by_key: HashMap::new(),
            by_node: HashMap::new(),
            budget,
            around: None,
            exhausted: false,
        }
    }

    /// The directories to watch around `dir`, at most the budget.
    fn wanted(&self, tree: &Tree, dir: NodeId) -> Vec<NodeId> {
        let mut out = Vec::new();
        let mut queue = VecDeque::from([dir]);
        while let Some(id) = queue.pop_front() {
            if out.len() >= self.budget {
                break;
            }
            out.push(id);
            let mut children: Vec<NodeId> = tree
                .children(id)
                .filter(|&c| tree[c].flags().is_walkable_dir())
                .collect();
            children.sort_by_key(|&c| std::cmp::Reverse(tree[c].size()));
            queue.extend(children);
        }
        out
    }

    fn remove(&mut self, node: NodeRef) -> io::Result<()> {
        let Some(key) = self.by_node.remove(&node) else {
            return Ok(());
        };
        let nodes = self
            .by_key
            .get_mut(&key)
            .expect("watches are recorded both ways");
        nodes.retain(|&n| n != node);
        if nodes.is_empty() {
            self.by_key.remove(&key);
            self.w.remove(key)?;
        }
        Ok(())
    }

    /// Places the watches around `dir`; returns the directories that were
    /// not watched before.
    fn place(&mut self, tree: &Tree, dir: NodeId) -> io::Result<Vec<NodeId>> {
        let wanted: Vec<NodeRef> = self
            .wanted(tree, dir)
            .into_iter()
            .map(|id| tree.node_ref(id))
            .collect();
        let keep: HashSet<NodeRef> = wanted.iter().copied().collect();
        let gone: Vec<NodeRef> = self
            .by_node
            .keys()
            .filter(|n| !keep.contains(n))
            .copied()
            .collect();
        for node in gone {
            self.remove(node)?;
        }
        self.exhausted = false;
        let mut added = Vec::new();
        for node in wanted {
            let id = tree
                .resolve(node)
                .expect("wanted directories are in the tree");
            if self.add(tree, id)? {
                added.push(id);
            }
            if self.exhausted {
                break;
            }
        }
        self.around = Some(tree.node_ref(dir));
        Ok(added)
    }

    /// Watches directory `id`, unless it is watched already or the
    /// system's watches ran out; returns whether a watch was added.
    fn add(&mut self, tree: &Tree, id: NodeId) -> io::Result<bool> {
        let node = tree.node_ref(id);
        if self.exhausted || self.by_node.contains_key(&node) {
            return Ok(false);
        }
        let path = CString::new(tree.path_of(id)).expect("paths contain no NUL");
        match self.w.add(&path)? {
            Added::Watching(key) => {
                self.by_key.entry(key).or_default().push(node);
                self.by_node.insert(node, key);
                Ok(true)
            }
            Added::Skipped => Ok(false),
            Added::Exhausted => {
                self.exhausted = true;
                Ok(false)
            }
        }
    }
}

impl<W: PerDir> Backend for Around<W> {
    fn focus(&mut self, tree: &Tree, dir: NodeId) -> io::Result<Vec<NodeId>> {
        if self.around == Some(tree.node_ref(dir)) {
            return Ok(Vec::new());
        }
        self.place(tree, dir)
    }

    /// New directories in watched directories are watched, within the
    /// budget: they are read after this, so nothing changes unseen.
    fn tree_changed(&mut self, tree: &Tree, dirs: &[NodeId]) -> io::Result<()> {
        for &dir in dirs {
            if !self.by_node.contains_key(&tree.node_ref(dir)) {
                continue;
            }
            let children: Vec<NodeId> = tree
                .children(dir)
                .filter(|&c| tree[c].flags().is_walkable_dir())
                .collect();
            for child in children {
                if self.by_node.len() >= self.budget {
                    return Ok(());
                }
                self.add(tree, child)?;
            }
        }
        Ok(())
    }

    fn describe(&self) -> &'static str {
        W::DESCRIPTION
    }

    fn changes(&mut self, tree: &Tree) -> io::Result<Vec<Change>> {
        let mut events = Vec::new();
        self.w.read(&mut events)?;
        let mut changed: Vec<NodeRef> = Vec::new();
        let mut ended = Vec::new();
        let mut overflow = false;
        for event in events {
            match event {
                Event::Changed(key) => {
                    changed.extend(self.by_key.get(&key).into_iter().flatten().copied());
                }
                Event::SelfGone(key) => {
                    // A directory that went away changed its parent.
                    for &node in self.by_key.get(&key).into_iter().flatten() {
                        let parent = tree
                            .resolve(node)
                            .and_then(|id| tree[id].parent())
                            .map(|p| tree.node_ref(p));
                        changed.extend(parent);
                    }
                }
                Event::Ended(key) => ended.push(key),
                Event::Overflow => overflow = true,
            }
        }
        for key in ended {
            for node in self.by_key.remove(&key).unwrap_or_default() {
                self.by_node.remove(&node);
            }
        }
        if overflow {
            // Events of any watched directory may be lost.
            changed.extend(self.by_node.keys().copied());
        }
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        for node in changed {
            match tree.resolve(node) {
                Some(id) => {
                    if seen.insert(node) {
                        out.push(Change::Dir(id));
                    }
                }
                // Watching a directory that left the tree.
                None => self.remove(node)?,
            }
        }
        Ok(out)
    }
}
