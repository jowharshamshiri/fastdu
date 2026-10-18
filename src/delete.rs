//! Deleting files and directories that are present in the tree.
//!
//! Only items known to the tree are removed: a directory is removed after its
//! known contents, and if anything unexpected remains in it, removing it fails
//! and the error is reported.

use std::ffi::CString;
use std::io;
use std::os::fd::{AsFd, BorrowedFd};

use crate::model::{NodeId, Tree};
use crate::scan::Flow;
use crate::sys;

/// What to do after a failure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OnError {
    Abort,
    Ignore,
    /// Ignore this and all further failures.
    IgnoreAll,
}

/// The user interface of a deletion. Errors returned by these methods are
/// failures of the interface itself and stop the deletion.
pub trait DeleteUi {
    /// Reports that `current` is about to be deleted.
    fn progress(&mut self, tree: &Tree, current: NodeId) -> io::Result<Flow>;
    /// Asks how to continue after deleting `current` failed.
    fn failed(&mut self, tree: &Tree, current: NodeId, error: &io::Error) -> io::Result<OnError>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Everything that could be deleted was (failures may have been ignored).
    Finished,
    Aborted,
}

struct Deleter<'a> {
    tree: &'a mut Tree,
    ui: &'a mut dyn DeleteUi,
    ignore_all: &'a mut bool,
}

/// Deletes `target` and everything below it from disk and from the tree.
/// `ignore_all` persists the "ignore all errors" choice across deletions.
pub fn delete(
    tree: &mut Tree,
    target: NodeId,
    ui: &mut dyn DeleteUi,
    ignore_all: &mut bool,
) -> io::Result<Outcome> {
    let parent = tree[target]
        .parent()
        .expect("the top-level directory cannot be deleted");
    let mut d = Deleter {
        tree,
        ui,
        ignore_all,
    };
    let path = CString::new(d.tree.path_of(parent)).expect("paths contain no NUL");
    let dir = match sys::open_dir(&path) {
        Ok(fd) => fd,
        Err(e) => {
            if !*d.ignore_all && d.ask(target, &e)? == OnError::Abort {
                return Ok(Outcome::Aborted);
            }
            return Ok(Outcome::Finished);
        }
    };
    d.node(dir.as_fd(), target)
}

impl Deleter<'_> {
    fn ask(&mut self, node: NodeId, error: &io::Error) -> io::Result<OnError> {
        let choice = self.ui.failed(self.tree, node, error)?;
        if choice == OnError::IgnoreAll {
            *self.ignore_all = true;
        }
        Ok(choice)
    }

    fn node(&mut self, parent: BorrowedFd<'_>, id: NodeId) -> io::Result<Outcome> {
        if self.ui.progress(self.tree, id)? == Flow::Abort {
            return Ok(Outcome::Aborted);
        }
        let name = CString::new(self.tree[id].name()).expect("names contain no NUL");
        let result = if self.tree[id].is_dir() {
            match sys::open_dir_at(parent, &name) {
                Err(e) => Err(e),
                Ok(fd) => {
                    let children = self.tree[id].children().to_vec();
                    for child in children {
                        if self.node(fd.as_fd(), child)? == Outcome::Aborted {
                            return Ok(Outcome::Aborted);
                        }
                    }
                    if self.tree[id].children().is_empty() {
                        sys::unlink_at(parent, &name, true)
                    } else {
                        // Some contents could not be deleted; keep the
                        // directory without reporting it again.
                        return Ok(Outcome::Finished);
                    }
                }
            }
        } else {
            sys::unlink_at(parent, &name, false)
        };
        match result {
            Ok(()) => {
                self.tree.remove_subtree(id);
                Ok(Outcome::Finished)
            }
            Err(e) => {
                if !*self.ignore_all && self.ask(id, &e)? == OnError::Abort {
                    Ok(Outcome::Aborted)
                } else {
                    Ok(Outcome::Finished)
                }
            }
        }
    }
}
