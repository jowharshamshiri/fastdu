//! inotify: one watch per directory, so only a budget of directories can be
//! watched. They are placed around the directory on screen: it and its
//! subdirectories, breadth first and largest first.

use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::CString;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

use super::{Backend, Change};
use crate::model::{NodeId, NodeRef, Tree};

const MASK: u32 = libc::IN_CREATE
    | libc::IN_DELETE
    | libc::IN_MOVED_FROM
    | libc::IN_MOVED_TO
    | libc::IN_MODIFY
    | libc::IN_ATTRIB
    | libc::IN_DELETE_SELF
    | libc::IN_MOVE_SELF
    | libc::IN_ONLYDIR
    | libc::IN_DONT_FOLLOW
    | libc::IN_EXCL_UNLINK;

/// Watches are shared with every other program of the user (editors,
/// file managers): fastdu takes at most this share of the limit.
const SHARE: usize = 8;

/// Bounds of the number of watches fastdu places.
const MIN_BUDGET: usize = 256;
const MAX_BUDGET: usize = 65_536;

/// The limit when the system does not say: the smallest default of the
/// kernels that have inotify.
const DEFAULT_LIMIT: usize = 8192;

/// Size of the event buffer; a multiple of the event alignment.
const BUFFER: usize = 64 * 1024;

/// Offsets within `struct inotify_event`.
const EV_WD: usize = 0;
const EV_MASK: usize = 4;
const EV_LEN: usize = 12;
const EV_NAME: usize = 16;

fn budget() -> usize {
    let limit = std::fs::read_to_string("/proc/sys/fs/inotify/max_user_watches")
        .ok()
        .and_then(|s| s.trim().parse::<usize>().ok())
        .unwrap_or(DEFAULT_LIMIT);
    (limit / SHARE).clamp(MIN_BUDGET, MAX_BUDGET)
}

pub struct Inotify {
    fd: OwnedFd,
    /// The directories each watch is for: one directory may be reached by
    /// several paths (bind mounts), and inotify has one watch per inode.
    by_wd: HashMap<i32, Vec<NodeRef>>,
    by_node: HashMap<NodeRef, i32>,
    budget: usize,
    /// The directory the watches are placed around.
    around: Option<NodeRef>,
    /// The user's watches ran out: no more are added until the watches are
    /// placed again.
    exhausted: bool,
    buf: Vec<u64>,
}

impl Inotify {
    pub fn start() -> io::Result<Inotify> {
        // SAFETY: plain system call.
        let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Inotify {
            // SAFETY: a new descriptor that nothing else owns.
            fd: unsafe { OwnedFd::from_raw_fd(fd) },
            by_wd: HashMap::new(),
            by_node: HashMap::new(),
            budget: budget(),
            around: None,
            exhausted: false,
            buf: vec![0; BUFFER / 8],
        })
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
        let Some(wd) = self.by_node.remove(&node) else {
            return Ok(());
        };
        let nodes = self
            .by_wd
            .get_mut(&wd)
            .expect("watches are recorded both ways");
        nodes.retain(|&n| n != node);
        if nodes.is_empty() {
            self.by_wd.remove(&wd);
            // SAFETY: plain system call.
            if unsafe { libc::inotify_rm_watch(self.fd.as_raw_fd(), wd) } < 0 {
                let e = io::Error::last_os_error();
                // The watch is gone already when its directory is.
                if e.raw_os_error() != Some(libc::EINVAL) {
                    return Err(e);
                }
            }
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

    /// Watches directory `id`, unless it is watched already or the user's
    /// watches ran out; returns whether a watch was added.
    fn add(&mut self, tree: &Tree, id: NodeId) -> io::Result<bool> {
        let node = tree.node_ref(id);
        if self.exhausted || self.by_node.contains_key(&node) {
            return Ok(false);
        }
        let path = CString::new(tree.path_of(id)).expect("paths contain no NUL");
        // SAFETY: valid descriptor and NUL-terminated path.
        let wd = unsafe { libc::inotify_add_watch(self.fd.as_raw_fd(), path.as_ptr(), MASK) };
        if wd < 0 {
            let e = io::Error::last_os_error();
            return match e.raw_os_error() {
                // The user's watches are used up: the rest stays unwatched.
                Some(libc::ENOSPC) => {
                    self.exhausted = true;
                    Ok(false)
                }
                // Gone, replaced, unreadable or too deep: verification takes
                // care of it.
                Some(
                    libc::ENOENT | libc::ENOTDIR | libc::EACCES | libc::ENAMETOOLONG | libc::ELOOP,
                ) => Ok(false),
                _ => Err(e),
            };
        }
        self.by_wd.entry(wd).or_default().push(node);
        self.by_node.insert(node, wd);
        Ok(true)
    }
}

impl Backend for Inotify {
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
        "around this directory (inotify)"
    }

    fn changes(&mut self, tree: &Tree) -> io::Result<Vec<Change>> {
        let mut changed: Vec<NodeRef> = Vec::new();
        let mut ignored = Vec::new();
        let mut overflow = false;
        loop {
            // SAFETY: the buffer is valid for BUFFER bytes.
            let n =
                unsafe { libc::read(self.fd.as_raw_fd(), self.buf.as_mut_ptr().cast(), BUFFER) };
            if n < 0 {
                let e = io::Error::last_os_error();
                match e.raw_os_error() {
                    Some(libc::EAGAIN) => break,
                    Some(libc::EINTR) => continue,
                    _ => return Err(e),
                }
            }
            // SAFETY: the kernel wrote `n` bytes of events.
            let bytes =
                unsafe { std::slice::from_raw_parts(self.buf.as_ptr().cast::<u8>(), n as usize) };
            let mut off = 0;
            while off < bytes.len() {
                let field = |at: usize| {
                    u32::from_ne_bytes(bytes[off + at..off + at + 4].try_into().expect("4 bytes"))
                };
                let wd = field(EV_WD) as i32;
                let mask = field(EV_MASK);
                let len = field(EV_LEN) as usize;
                off += EV_NAME + len;
                if mask & libc::IN_Q_OVERFLOW != 0 {
                    overflow = true;
                } else if mask & libc::IN_IGNORED != 0 {
                    ignored.push(wd);
                } else if let Some(nodes) = self.by_wd.get(&wd) {
                    let self_event = mask & (libc::IN_DELETE_SELF | libc::IN_MOVE_SELF) != 0;
                    for &node in nodes {
                        // A directory that went away changed its parent.
                        let target = match tree.resolve(node) {
                            Some(id) if self_event => tree[id].parent().map(|p| tree.node_ref(p)),
                            Some(_) => Some(node),
                            None => None,
                        };
                        changed.extend(target);
                    }
                }
            }
        }
        for wd in ignored {
            for node in self.by_wd.remove(&wd).unwrap_or_default() {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::build::collect;
    use crate::model::{Attach, Flags, NewNode};
    use crate::scan::ScanOptions;
    use std::fs;
    use std::time::{Duration, Instant};

    fn opts() -> ScanOptions {
        ScanOptions {
            threads: std::num::NonZeroUsize::new(2).unwrap(),
            ..ScanOptions::default()
        }
    }

    fn changed_names(tree: &Tree, changes: &[Change]) -> Vec<String> {
        let mut names: Vec<String> = changes
            .iter()
            .map(|c| match c {
                Change::Dir(id) => String::from_utf8_lossy(tree[*id].name()).into_owned(),
                other => panic!("{other:?}"),
            })
            .collect();
        names.sort();
        names
    }

    /// Waits for the kernel to queue the events of what the test just did.
    fn settle(i: &mut Inotify, tree: &Tree) -> Vec<Change> {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut all = Vec::new();
        loop {
            let got = i.changes(tree).unwrap();
            let empty = got.is_empty();
            all.extend(got);
            if (!all.is_empty() && empty) || Instant::now() > deadline {
                return all;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn changes_in_watched_directories_are_reported() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path();
        for dir in ["top/a/deep", "top/b", "other"] {
            fs::create_dir_all(p.join(dir)).unwrap();
        }
        fs::write(p.join("top/b/file"), b"x").unwrap();
        let (tree, _) = collect(false, |c, o| crate::scan::scan(p, &opts(), c, o));
        let root = tree.root().unwrap();
        let top = tree
            .children(root)
            .find(|&c| tree[c].name() == b"top")
            .unwrap();

        let mut i = Inotify::start().unwrap();
        i.budget = 3;
        i.focus(&tree, top).unwrap();
        // The budget covers top and its subdirectories, not deeper.
        assert_eq!(i.by_node.len(), 3);

        fs::write(p.join("top/new"), b"n").unwrap();
        std::io::Write::write_all(
            &mut fs::OpenOptions::new()
                .append(true)
                .open(p.join("top/b/file"))
                .unwrap(),
            b"more",
        )
        .unwrap();
        fs::write(p.join("top/a/deep/unwatched"), b"u").unwrap();
        fs::write(p.join("other/unwatched"), b"u").unwrap();
        assert_eq!(changed_names(&tree, &settle(&mut i, &tree)), ["b", "top"]);

        // A watched directory that goes away changes its parent.
        fs::remove_dir_all(p.join("top/a/deep")).unwrap();
        fs::rename(p.join("top/b"), p.join("other/b")).unwrap();
        let names = changed_names(&tree, &settle(&mut i, &tree));
        assert!(
            names.contains(&"a".to_owned()) && names.contains(&"top".to_owned()),
            "{names:?}"
        );
        assert!(!names.contains(&"other".to_owned()));
    }

    #[test]
    fn new_directories_below_watched_ones_are_watched() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().canonicalize().unwrap();
        fs::create_dir_all(p.join("a/b")).unwrap();
        let mut tree = Tree::new(false);
        let dir = |t: &mut Tree, at, name: &str| {
            t.insert(
                at,
                NewNode {
                    name: name.as_bytes().into(),
                    flags: Flags::DIR,
                    ..NewNode::default()
                },
            )
        };
        let root = dir(&mut tree, Attach::Root, p.to_str().unwrap());
        let mut i = Inotify::start().unwrap();
        i.focus(&tree, root).unwrap();
        assert_eq!(i.by_node.len(), 1);
        // Reading the top level found `a`: it is watched before it is read.
        let a = dir(&mut tree, Attach::Child(root), "a");
        i.tree_changed(&tree, &[root]).unwrap();
        assert!(i.by_node.contains_key(&tree.node_ref(a)));
        // Beyond the budget nothing is added.
        let b = dir(&mut tree, Attach::Child(a), "b");
        i.budget = 2;
        i.tree_changed(&tree, &[a]).unwrap();
        assert!(!i.by_node.contains_key(&tree.node_ref(b)));
        i.budget = 3;
        i.tree_changed(&tree, &[a]).unwrap();
        assert!(i.by_node.contains_key(&tree.node_ref(b)));
    }

    #[test]
    fn moving_the_focus_reports_newly_watched_directories() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().canonicalize().unwrap();
        fs::create_dir_all(p.join("a")).unwrap();
        fs::create_dir_all(p.join("b")).unwrap();
        let (tree, _) = collect(false, |c, o| crate::scan::scan(&p, &opts(), c, o));
        let root = tree.root().unwrap();
        let child = |name: &[u8]| {
            tree.children(root)
                .find(|&c| tree[c].name() == name)
                .unwrap()
        };
        let (a, b) = (child(b"a"), child(b"b"));
        let mut i = Inotify::start().unwrap();
        i.budget = 1;
        assert_eq!(i.focus(&tree, a).unwrap(), [a]);
        // Watched already: nothing new.
        assert_eq!(i.focus(&tree, a).unwrap(), []);
        // Only one watch fits: `a` gives way to `b`, and back.
        assert_eq!(i.focus(&tree, b).unwrap(), [b]);
        assert_eq!(i.focus(&tree, a).unwrap(), [a]);
        i.budget = 3;
        // Around the top level, `b` is new; the others were watched.
        let mut new = i.focus(&tree, root).unwrap();
        new.sort();
        let mut expected = vec![root, b];
        expected.sort();
        assert_eq!(new, expected);
    }
}
