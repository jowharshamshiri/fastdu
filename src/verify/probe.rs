//! A quick pass over the cached directories that finds those whose list of
//! entries changed since the cache was written: their modification or
//! change time differs. One open and one stat per directory, far less than
//! reading everything, so verification can start with what changed.

use std::io;
use std::os::fd::{AsFd, OwnedFd};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::thread;
use std::time::Duration;

use crate::model::{DirWalk, NodeId, NodeRef, Stamp, Tree};
use crate::scan::Cancel;
use crate::sys;

/// One cached directory; parents come before their children.
pub struct ProbeEntry {
    pub node: NodeRef,
    /// Index of the parent's entry; `None` for the top-level directory.
    pub parent: Option<usize>,
    /// Name within the parent; the full path for the top-level directory.
    pub name: Box<[u8]>,
    pub stamp: Option<Stamp>,
}

/// Collects the entries of the directories of a subtree that are not
/// excluded, in steps (huge trees take long).
pub struct Entries {
    walk: DirWalk<Option<usize>>,
    list: Vec<ProbeEntry>,
}

impl Entries {
    pub fn new(tree: &Tree, root: NodeId) -> Entries {
        Entries {
            walk: DirWalk::new(tree, root, None),
            list: Vec::new(),
        }
    }

    /// Collects for about `budget`; returns whether all are collected.
    pub fn step(&mut self, tree: &Tree, budget: Duration) -> bool {
        let list = &mut self.list;
        let Ok(done) = self.walk.step(tree, budget, |id, parent| {
            let index = list.len();
            list.push(ProbeEntry {
                node: tree.node_ref(id),
                parent,
                name: if parent.is_none() {
                    tree.path_of(id).into_boxed_slice()
                } else {
                    tree[id].name().into()
                },
                stamp: tree.stamp(id),
            });
            Ok::<_, std::convert::Infallible>(Some(index))
        });
        done
    }

    pub fn into_list(self) -> Vec<ProbeEntry> {
        self.list
    }
}

/// The entries of the subtree at `root`, all at once.
#[cfg(test)]
pub fn entries(tree: &Tree, root: NodeId) -> Vec<ProbeEntry> {
    let mut e = Entries::new(tree, root);
    while !e.step(tree, Duration::MAX) {}
    e.into_list()
}

pub enum ProbeMsg {
    /// Directories whose entries changed (or that could not be checked).
    Changed(Vec<NodeRef>),
    Done,
}

pub struct Probe {
    rx: Receiver<ProbeMsg>,
    /// Where the entries to check go, until they are given.
    entries: Option<Sender<Vec<ProbeEntry>>>,
    cancel: Cancel,
}

impl Probe {
    /// Starts the probe's thread, which waits for the entries to check
    /// ([`Probe::check`]).
    pub fn spawn() -> io::Result<Probe> {
        let (tx, rx) = mpsc::channel();
        let (entries_tx, entries_rx) = mpsc::channel::<Vec<ProbeEntry>>();
        let cancel = Cancel::new();
        let job_cancel = cancel.clone();
        thread::Builder::new()
            .name("fastdu-probe".to_owned())
            .spawn(move || {
                // Without entries the probe was dropped: nothing to do.
                let Ok(entries) = entries_rx.recv() else {
                    return;
                };
                let changed = run(&entries, &job_cancel, &mut |batch| {
                    let _ = tx.send(ProbeMsg::Changed(batch));
                });
                // The receiver is only gone after cancellation.
                let _ = tx.send(ProbeMsg::Changed(changed));
                let _ = tx.send(ProbeMsg::Done);
            })?;
        Ok(Probe {
            rx,
            entries: Some(entries_tx),
            cancel,
        })
    }

    /// Starts checking `entries`.
    pub fn check(&mut self, entries: Vec<ProbeEntry>) {
        let tx = self.entries.take().expect("entries are given once");
        tx.send(entries)
            .expect("the probe thread waits for its entries");
    }

    /// The next message, if one is ready. Panics if the probe's thread
    /// panicked, and also after [`ProbeMsg::Done`], when the thread has ended:
    /// the probe is dropped then, not asked again.
    pub fn try_recv(&self) -> Option<ProbeMsg> {
        match self.rx.try_recv() {
            Ok(m) => Some(m),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => panic!("the stamp probe thread panicked"),
        }
    }
}

impl Drop for Probe {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

/// How many changed directories are passed on at once.
const BATCH: usize = 256;

/// Checks every entry; returns the last batch of changed directories and
/// passes earlier full batches to `send`.
pub fn run(
    entries: &[ProbeEntry],
    cancel: &Cancel,
    send: &mut dyn FnMut(Vec<NodeRef>),
) -> Vec<NodeRef> {
    // How many children of each entry are still to be checked; a directory
    // stays open only while it has.
    let mut waiting = vec![0usize; entries.len()];
    for e in entries {
        if let Some(p) = e.parent {
            waiting[p] += 1;
        }
    }
    let mut fds: Vec<Option<OwnedFd>> = std::iter::repeat_with(|| None)
        .take(entries.len())
        .collect();
    let mut changed = Vec::new();
    for (i, e) in entries.iter().enumerate() {
        if cancel.is_cancelled() {
            break;
        }
        let opened = match e.parent {
            None => sys::open_dir_path(&e.name),
            Some(p) => match &fds[p] {
                Some(parent) => {
                    let name = std::ffi::CString::new(&*e.name).expect("names contain no NUL");
                    sys::open_dir_at(parent.as_fd(), &name)
                }
                // The parent could not be opened; it is reported already.
                None => Err(io::Error::from(io::ErrorKind::NotFound)),
            },
        };
        let unchanged = match &opened {
            Ok(fd) => {
                e.stamp.is_some()
                    && sys::fstat(fd.as_fd()).is_ok_and(|m| Some(m.stamp()) == e.stamp)
            }
            Err(_) => false,
        };
        let parent_missing = e.parent.is_some_and(|p| fds[p].is_none());
        if !unchanged && !parent_missing {
            changed.push(e.node);
            if changed.len() >= BATCH {
                send(std::mem::take(&mut changed));
            }
        }
        if waiting[i] > 0 {
            fds[i] = opened.ok();
        }
        if let Some(p) = e.parent {
            waiting[p] -= 1;
            if waiting[p] == 0 {
                fds[p] = None;
            }
        }
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::build::TreeBuilder;
    use crate::scan::{Item, Output, ScanOptions};
    use std::fs;

    fn tree_of(p: &std::path::Path) -> Tree {
        let opts = ScanOptions {
            threads: std::num::NonZeroUsize::new(2).unwrap(),
            ..ScanOptions::default()
        };
        let mut tree = Tree::new(false);
        let mut builder = TreeBuilder::cached();
        struct Into<'a>(&'a mut Tree, &'a mut TreeBuilder);
        impl Output for Into<'_> {
            fn item(&mut self, item: Item) -> io::Result<()> {
                self.1.item(self.0, item);
                Ok(())
            }
            fn leave(&mut self) -> io::Result<()> {
                self.1.leave();
                Ok(())
            }
            fn progress(&mut self, _: &[u8], _: Option<&[u8]>) {}
            fn flush(&mut self, _: &[u8], _: Option<&[u8]>) {}
        }
        crate::scan::scan(p, &opts, &Cancel::new(), &mut Into(&mut tree, &mut builder));
        builder.finish(&mut tree, true);
        tree
    }

    #[test]
    fn finds_directories_whose_entries_changed() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path();
        for dir in ["a/x", "a/y", "b", "c/deep/er"] {
            fs::create_dir_all(p.join(dir)).unwrap();
        }
        fs::write(p.join("a/y/file"), b"1").unwrap();
        let tree = tree_of(p);
        let root = tree.root().unwrap();
        let list = entries(&tree, root);
        assert_eq!(list.len(), 8);
        assert!(run(&list, &Cancel::new(), &mut |_| panic!()).is_empty());

        // New entries, a removed entry and a removed directory.
        std::thread::sleep(std::time::Duration::from_millis(20));
        fs::write(p.join("a/x/new"), b"n").unwrap();
        fs::remove_file(p.join("a/y/file")).unwrap();
        fs::remove_dir(p.join("c/deep/er")).unwrap();
        fs::write(p.join("new_at_top"), b"").unwrap();
        let changed = run(&list, &Cancel::new(), &mut |_| panic!());
        let names: Vec<String> = changed
            .iter()
            .map(|r| String::from_utf8_lossy(&tree.path_of(tree.resolve(*r).unwrap())).into_owned())
            .collect();
        let rel = |s: &str| format!("{}{s}", p.canonicalize().unwrap().display());
        let mut names = names;
        names.sort();
        assert_eq!(
            names,
            [
                rel(""),
                rel("/a/x"),
                rel("/a/y"),
                rel("/c/deep"),
                rel("/c/deep/er")
            ]
        );
    }
}
