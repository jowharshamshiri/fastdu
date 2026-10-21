//! Noticing changes while browsing, so they show up without waiting for
//! the background pass, using what the system offers:
//!
//! - Linux with `CAP_SYS_ADMIN`: fanotify reports every change on the
//!   scanned file systems.
//! - Linux otherwise: inotify watches a budget of directories around the
//!   one on screen (it cannot watch whole trees).
//! - macOS: FSEvents reports every change below the top-level directory,
//!   including those made while no browser ran (its persistent history).
//! - FreeBSD: kqueue watches the entries of a budget of directories around
//!   the one on screen (not files growing in place).
//!
//! Elsewhere nothing is watched; changes show up through verification.

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
mod around;
#[cfg(target_os = "linux")]
mod fanotify;
#[cfg(target_os = "macos")]
mod fsevents;
#[cfg(target_os = "linux")]
mod inotify;
#[cfg(target_os = "freebsd")]
mod kqueue;

use std::collections::{HashMap, HashSet};
use std::io;
use std::time::{Duration, Instant};

use crate::cache::format::History;
use crate::model::{NodeId, NodeRef, Tree};

/// A directory is reported at most this often; changes in between wait.
/// A directory that changes all the time (a log being written) would
/// otherwise be read again and again.
const THROTTLE: Duration = Duration::from_secs(1);

/// How often the watcher must be asked for changes.
pub const TICK: Duration = Duration::from_millis(100);

/// What changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Change {
    /// Entries of the directory were added, removed or modified.
    Dir(NodeId),
    /// Anything below the directory may have changed (events were lost).
    Subtree(NodeId),
    /// The system's history of changes since the data was produced has been
    /// reported completely: directories it did not report are unchanged.
    HistoryComplete,
}

/// A way of watching; what does not apply to it does nothing.
trait Backend {
    /// Takes the built tree into account, for about `budget`; returns
    /// whether it is done.
    fn attach(&mut self, _tree: &Tree, _budget: Duration) -> io::Result<bool> {
        Ok(true)
    }
    /// The directory on screen is `dir`; returns the directories watched
    /// from now on that were not before.
    fn focus(&mut self, _tree: &Tree, _dir: NodeId) -> io::Result<Vec<NodeId>> {
        Ok(Vec::new())
    }
    /// Entries of the directories `dirs` were added or replaced.
    fn tree_changed(&mut self, _tree: &Tree, _dirs: &[NodeId]) -> io::Result<()> {
        Ok(())
    }
    /// Takes queued events, to be passed on by the next
    /// [`Backend::changes`].
    fn gather(&mut self) -> io::Result<()> {
        Ok(())
    }
    /// See [`Watcher::history`].
    fn history(&self) -> Option<History> {
        None
    }
    /// Changes since the last call.
    fn changes(&mut self, tree: &Tree) -> io::Result<Vec<Change>>;
    /// What is watched, for the user.
    fn describe(&self) -> &'static str;
}

pub struct Watcher {
    backend: Box<dyn Backend>,
    /// When directories were last reported.
    reported: HashMap<NodeRef, Instant>,
    /// Directories with changes that wait for their turn.
    held: HashSet<NodeRef>,
    /// Gathering events failed; reported by the next [`Watcher::changes`].
    failed: Option<io::Error>,
}

/// The part of `path` below the directory at `root` (both absolute), if
/// it is there.
#[cfg(any(target_os = "linux", target_os = "macos", test))]
fn relative<'a>(root: &[u8], path: &'a [u8]) -> Option<&'a [u8]> {
    if root == b"/" {
        return path.strip_prefix(b"/");
    }
    let rest = path.strip_prefix(root)?;
    if rest.is_empty() {
        Some(rest)
    } else {
        rest.strip_prefix(b"/")
    }
}

/// Whether `path` is the directory at `root` or below it.
#[cfg(any(target_os = "linux", test))]
fn is_below(root: &[u8], path: &[u8]) -> bool {
    relative(root, path).is_some()
}

/// The node at `path` (absolute), if the tree has it.
#[cfg(any(target_os = "linux", target_os = "macos", test))]
fn lookup(tree: &Tree, path: &[u8]) -> Option<NodeId> {
    let root = tree.root()?;
    let below = relative(&tree.path_of(root), path)?;
    let mut cur = root;
    for name in below.split(|&b| b == b'/').filter(|n| !n.is_empty()) {
        cur = tree.children(cur).find(|&c| tree[c].name() == name)?;
    }
    Some(cur)
}

/// Whether the history position `h`, recorded with data of the directory at
/// `root`, can be replayed: the system keeps a history of changes, for the
/// same volume, and the position is in it.
pub fn history_usable(root: &[u8], h: &History) -> bool {
    #[cfg(target_os = "macos")]
    return fsevents::usable(root, h);
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (root, h);
        false
    }
}

impl Watcher {
    /// Starts watching for changes below the directory at `root` (its
    /// canonical path), before its tree is built so that changes made
    /// meanwhile are not missed. `since` is where the system's history of
    /// changes for the tree's data begins, if known. `None` when the
    /// system offers nothing to watch with.
    pub fn start(root: &[u8], since: Option<History>) -> io::Result<Option<Watcher>> {
        let backend = Watcher::backend(root, since)?;
        Ok(backend.map(|backend| Watcher {
            backend,
            reported: HashMap::new(),
            held: HashSet::new(),
            failed: None,
        }))
    }

    #[cfg(target_os = "linux")]
    fn backend(root: &[u8], _since: Option<History>) -> io::Result<Option<Box<dyn Backend>>> {
        if let Some(f) = fanotify::Fanotify::start(root)? {
            return Ok(Some(Box::new(f)));
        }
        Ok(Some(Box::new(inotify::start()?)))
    }

    #[cfg(target_os = "macos")]
    fn backend(root: &[u8], since: Option<History>) -> io::Result<Option<Box<dyn Backend>>> {
        Ok(Some(Box::new(fsevents::FsEvents::start(root, since)?)))
    }

    #[cfg(target_os = "freebsd")]
    fn backend(_root: &[u8], _since: Option<History>) -> io::Result<Option<Box<dyn Backend>>> {
        Ok(Some(Box::new(kqueue::start()?)))
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "freebsd")))]
    fn backend(_root: &[u8], _since: Option<History>) -> io::Result<Option<Box<dyn Backend>>> {
        Ok(None)
    }

    /// Takes the built tree into account (file systems found below the
    /// top-level directory), for about `budget`; returns whether it is
    /// done. Until then, directories are not to be read: changes in them
    /// may not be reported.
    pub fn attach(&mut self, tree: &Tree, budget: Duration) -> io::Result<bool> {
        self.backend.attach(tree, budget)
    }

    /// The directory on screen is `dir`; watchers that cannot watch
    /// everything watch around it. Returns the directories watched from now
    /// on that were not before: what changed in them since they were read
    /// was not reported.
    pub fn focus(&mut self, tree: &Tree, dir: NodeId) -> io::Result<Vec<NodeId>> {
        self.backend.focus(tree, dir)
    }

    /// What is watched, for the user.
    pub fn describe(&self) -> &'static str {
        self.backend.describe()
    }

    /// Entries of the directories `dirs` were added or replaced; new
    /// directories among them are watched (where watching goes by
    /// directory) before they are first read, so no change between the
    /// reading and the watching is missed.
    pub fn tree_changed(&mut self, tree: &Tree, dirs: &[NodeId]) -> io::Result<()> {
        self.backend.tree_changed(tree, dirs)
    }

    /// The position in the system's change history up to which every
    /// change has been reported, if the system keeps a history. A cache of
    /// a tree whose directories were all read after the changes reported
    /// to it records this, so a later run needs to read only what changed
    /// since.
    pub fn history(&self) -> Option<History> {
        self.backend.history()
    }

    /// Keeps up with events while the tree is being built.
    pub fn gather(&mut self) {
        if self.failed.is_none()
            && let Err(e) = self.backend.gather()
        {
            self.failed = Some(e);
        }
    }

    /// Changes reported since the last call, busy directories held back.
    pub fn changes(&mut self, tree: &Tree) -> io::Result<Vec<Change>> {
        if let Some(e) = self.failed.take() {
            return Err(e);
        }
        let raw = self.backend.changes(tree)?;
        let now = Instant::now();
        let mut out = Vec::new();
        for change in raw {
            match change {
                Change::Dir(id) => {
                    self.held.insert(tree.node_ref(id));
                }
                other => out.push(other),
            }
        }
        let reported = &mut self.reported;
        self.held.retain(|r| {
            let Some(id) = tree.resolve(*r) else {
                return false;
            };
            let due = reported
                .get(r)
                .is_none_or(|&last| now.duration_since(last) >= THROTTLE);
            if due {
                reported.insert(*r, now);
                out.push(Change::Dir(id));
            }
            !due
        });
        self.reported.retain(|r, &mut last| {
            now.duration_since(last) < THROTTLE && tree.resolve(*r).is_some()
        });
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Attach, Flags, NewNode};

    fn add(t: &mut Tree, at: Attach, name: &str) -> NodeId {
        t.insert(
            at,
            NewNode {
                name: name.as_bytes().into(),
                flags: Flags::DIR,
                ..NewNode::default()
            },
        )
    }

    #[test]
    fn paths_are_found_in_the_tree() {
        let mut t = Tree::new(false);
        let root = add(&mut t, Attach::Root, "/data");
        let a = add(&mut t, Attach::Child(root), "a");
        let b = add(&mut t, Attach::Child(a), "b");
        assert_eq!(lookup(&t, b"/data"), Some(root));
        assert_eq!(lookup(&t, b"/data/a/b"), Some(b));
        assert_eq!(lookup(&t, b"/data/a//b/"), Some(b));
        assert_eq!(lookup(&t, b"/data/c"), None);
        // A name that only starts like the top-level directory is outside.
        assert_eq!(lookup(&t, b"/database"), None);
        assert_eq!(lookup(&t, b"/elsewhere"), None);

        let mut t = Tree::new(false);
        let root = add(&mut t, Attach::Root, "/");
        let etc = add(&mut t, Attach::Child(root), "etc");
        assert_eq!(lookup(&t, b"/"), Some(root));
        assert_eq!(lookup(&t, b"/etc"), Some(etc));
        assert!(is_below(b"/", b"/etc") && is_below(b"/data", b"/data"));
        assert!(!is_below(b"/data", b"/data2/x"));
    }
}
