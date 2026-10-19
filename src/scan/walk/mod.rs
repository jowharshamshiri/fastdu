//! Live filesystem scanning.
//!
//! Directories are read by several threads (see [`sched`]), but items are
//! delivered strictly depth-first in directory order, exactly as a single
//! thread would deliver them. The output does not depend on the number of
//! threads, and exports stream without holding the tree in memory.

mod dir;
mod sched;

pub use dir::{DirRead, DirReader, Listed, Opened};

/// The top-level directory of a scan, opened.
pub struct Root {
    /// Its canonical path.
    pub path: Vec<u8>,
    dir: OwnedFd,
    meta: Meta,
}

impl Root {
    /// Opens the directory at `path` for scanning; the error says what
    /// failed.
    pub fn open(path: &Path) -> Result<Root, String> {
        let msg = |what: &str, e: &std::io::Error| format!("{what}: {}", strerror(e));
        let real = std::fs::canonicalize(path).map_err(|e| msg("Error obtaining full path", &e))?;
        let path = real.as_os_str().as_bytes().to_vec();
        let cpath = CString::new(path.clone()).expect("path contains no NUL");
        let dir = sys::open_dir(&cpath).map_err(|e| msg("Error changing directory", &e))?;
        let meta = sys::fstat(dir.as_fd())
            .map_err(|e| msg("Error obtaining directory information", &e))?;
        if meta.kind != Kind::Dir {
            return Err("Not a directory".to_owned());
        }
        Ok(Root { path, dir, meta })
    }

    /// Device and inode number of the directory.
    pub fn identity(&self) -> (u64, u64) {
        (self.meta.dev, self.meta.ino)
    }

    /// The top-level item as a scan with `opts` delivers it, before its
    /// contents are read.
    pub fn item(&self, opts: &ScanOptions) -> Item {
        let mut item = Item::blank(self.path.clone().into());
        apply_meta(&mut item, &self.meta, opts, self.meta.dev);
        item
    }
}

use std::ffi::CString;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::sync::Arc;

use dir::{Ctx, DirFd, apply_meta, list_entries, root_dir};
use sched::{ListedEntry, Scheduler};

use super::{Cancel, Item, Outcome, Output, ScanOptions, output_error};
use crate::errors::strerror;
use crate::model::Flags;
use crate::sys::{self, Kind, Meta, RawEntry};

enum Stop {
    Aborted,
    Failed(String),
}

/// Scans the directory at `path` and writes everything below it to `out`.
pub fn scan(path: &Path, opts: &ScanOptions, cancel: &Cancel, out: &mut dyn Output) -> Outcome {
    let mut emitter = Emitter {
        out,
        cancel,
        path: path.as_os_str().as_bytes().to_vec(),
        last_error: None,
    };
    match emitter.run(path, opts) {
        Ok(()) => Outcome::Complete,
        Err(Stop::Aborted) => Outcome::Aborted,
        Err(Stop::Failed(message)) => Outcome::Failed {
            path: emitter.path,
            message,
        },
    }
}

/// Delivers the items in depth-first order.
struct Emitter<'a> {
    out: &'a mut dyn Output,
    cancel: &'a Cancel,
    /// Full path of the current item.
    path: Vec<u8>,
    last_error: Option<Vec<u8>>,
}

/// A directory whose entries are being delivered.
struct Frame {
    entries: std::vec::IntoIter<ListedEntry>,
    /// Length of the path before this directory's name was appended.
    parent_path_len: usize,
}

fn fatal(what: &str, e: &std::io::Error) -> Stop {
    Stop::Failed(format!("{what}: {}", strerror(e)))
}

impl Emitter<'_> {
    fn run(&mut self, path: &Path, opts: &ScanOptions) -> Result<(), Stop> {
        let top = Root::open(path).map_err(Stop::Failed)?;
        self.path.clone_from(&top.path);
        let listed =
            sys::list_dir(top.dir.as_fd()).map_err(|e| fatal("Error reading directory", &e))?;

        let ctx = Arc::new(Ctx::new(
            opts.clone(),
            top.meta.dev,
            self.cancel.clone(),
            dir_budget(opts.threads.get()),
        ));
        let mut root = top.item(opts);
        if listed.incomplete {
            root.flags.insert(Flags::ERR);
        }
        let root_dir = root_dir(top.dir, &ctx);

        let sched = Scheduler::new(Arc::clone(&ctx));
        std::thread::scope(|scope| {
            for _ in 1..opts.threads.get() {
                scope.spawn(|| sched.work());
            }
            let result = self.emit(&sched, &ctx, root, root_dir, listed.entries);
            sched.shutdown();
            result
        })
    }

    fn deliver(&mut self, item: Item) -> Result<(), Stop> {
        if item.flags.contains(Flags::ERR) {
            self.last_error = Some(self.path.clone());
        }
        self.out
            .item(item)
            .map_err(|e| Stop::Failed(output_error(&e)))?;
        self.out.progress(&self.path, self.last_error.as_deref());
        Ok(())
    }

    fn leave(&mut self) -> Result<(), Stop> {
        self.out.leave().map_err(|e| Stop::Failed(output_error(&e)))
    }

    fn emit(
        &mut self,
        sched: &Scheduler,
        ctx: &Ctx,
        root: Item,
        root_dir: Arc<DirFd>,
        entries: Vec<RawEntry>,
    ) -> Result<(), Stop> {
        self.deliver(root)?;
        let raw = list_entries(&root_dir, &self.path, entries, ctx, sched);
        drop(root_dir);
        let listing = sched.register(raw);
        let mut stack = vec![Frame {
            entries: listing.entries.into_iter(),
            parent_path_len: self.path.len(),
        }];
        while let Some(frame) = stack.last_mut() {
            if self.cancel.is_cancelled() {
                return Err(Stop::Aborted);
            }
            let Some(entry) = frame.entries.next() else {
                let done = stack.pop().expect("frame exists");
                if stack.is_empty() {
                    // Report the final position before closing the root.
                    self.out.flush(&self.path, self.last_error.as_deref());
                }
                self.path.truncate(done.parent_path_len);
                self.leave()?;
                continue;
            };
            let before = self.path.len();
            if self.path != b"/" {
                self.path.push(b'/');
            }
            self.path.extend_from_slice(&entry.item.name);
            let mut item = entry.item;
            match entry.child {
                Some(id) => {
                    let (out, path, last_error) = (&mut *self.out, &self.path, &self.last_error);
                    let listing = sched.take(id, &mut || out.flush(path, last_error.as_deref()));
                    if listing.error {
                        item.flags.insert(Flags::ERR);
                    }
                    self.deliver(item)?;
                    stack.push(Frame {
                        entries: listing.entries.into_iter(),
                        parent_path_len: before,
                    });
                }
                None => {
                    let is_dir = item.flags.contains(Flags::DIR);
                    self.deliver(item)?;
                    if is_dir {
                        self.leave()?;
                    }
                    self.path.truncate(before);
                }
            }
        }
        Ok(())
    }
}

/// Descriptors each thread may use briefly while reading a directory, on top
/// of the directory itself (the duplicate for reading, tag and filesystem
/// probes).
const TRANSIENT_PER_THREAD: u64 = 4;

/// Descriptors kept free for the rest of the program.
const RESERVED: u64 = 16;

/// Directories background threads may hold open: half of the descriptor
/// limit, minus what reading uses transiently and a reserve. With very low
/// limits this is zero, and the emitter reads everything itself.
fn dir_budget(threads: usize) -> usize {
    let transient = TRANSIENT_PER_THREAD.saturating_mul(threads as u64);
    let budget = (sys::nofile_limit() / 2).saturating_sub(transient + RESERVED);
    usize::try_from(budget).unwrap_or(usize::MAX)
}
