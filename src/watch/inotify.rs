//! inotify: one watch per directory (see [`super::around`]), events read
//! from a single descriptor.

use std::ffi::CStr;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

use super::around::{Added, Around, Event, PerDir};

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
    buf: Vec<u64>,
}

/// Starts watching with inotify.
pub fn start() -> io::Result<Around<Inotify>> {
    // SAFETY: plain system call.
    let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let inotify = Inotify {
        // SAFETY: a new descriptor that nothing else owns.
        fd: unsafe { OwnedFd::from_raw_fd(fd) },
        buf: vec![0; BUFFER / 8],
    };
    Ok(Around::new(inotify, budget()))
}

impl PerDir for Inotify {
    type Key = i32;
    const DESCRIPTION: &'static str = "around this directory (inotify)";

    fn add(&mut self, path: &CStr) -> io::Result<Added<i32>> {
        // SAFETY: valid descriptor and NUL-terminated path.
        let wd = unsafe { libc::inotify_add_watch(self.fd.as_raw_fd(), path.as_ptr(), MASK) };
        if wd >= 0 {
            return Ok(Added::Watching(wd));
        }
        let e = io::Error::last_os_error();
        match e.raw_os_error() {
            Some(libc::ENOSPC) => Ok(Added::Exhausted),
            Some(
                libc::ENOENT | libc::ENOTDIR | libc::EACCES | libc::ENAMETOOLONG | libc::ELOOP,
            ) => Ok(Added::Skipped),
            _ => Err(e),
        }
    }

    fn remove(&mut self, wd: i32) -> io::Result<()> {
        // SAFETY: plain system call.
        if unsafe { libc::inotify_rm_watch(self.fd.as_raw_fd(), wd) } < 0 {
            let e = io::Error::last_os_error();
            // The watch is gone already when its directory is.
            if e.raw_os_error() != Some(libc::EINVAL) {
                return Err(e);
            }
        }
        Ok(())
    }

    fn read(&mut self, out: &mut Vec<Event<i32>>) -> io::Result<()> {
        loop {
            // SAFETY: the buffer is valid for BUFFER bytes.
            let n =
                unsafe { libc::read(self.fd.as_raw_fd(), self.buf.as_mut_ptr().cast(), BUFFER) };
            if n < 0 {
                let e = io::Error::last_os_error();
                match e.raw_os_error() {
                    Some(libc::EAGAIN) => return Ok(()),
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
                out.push(if mask & libc::IN_Q_OVERFLOW != 0 {
                    Event::Overflow
                } else if mask & libc::IN_IGNORED != 0 {
                    Event::Ended(wd)
                } else if mask & (libc::IN_DELETE_SELF | libc::IN_MOVE_SELF) != 0 {
                    Event::SelfGone(wd)
                } else {
                    Event::Changed(wd)
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::build::collect;
    use crate::model::Tree;
    use crate::model::{Attach, Flags, NewNode};
    use crate::scan::ScanOptions;
    use crate::watch::{Backend, Change};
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
    fn settle(i: &mut Around<Inotify>, tree: &Tree) -> Vec<Change> {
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

        let mut i = start().unwrap();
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
        let mut i = start().unwrap();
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
        let mut i = start().unwrap();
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
