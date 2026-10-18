//! Producers of directory information (live scans and imports) and the
//! interface they deliver it through.
//!
//! Producers know nothing about the user interface: they write items to an
//! [`Output`], report their position through it, and stop when their
//! [`Cancel`] token is triggered.

pub mod exclude;
mod import;
mod walk;

use std::io;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::model::{Ext, Flags};

pub use exclude::Excludes;
pub use import::import;
pub use walk::scan;

/// Options that control a live scan.
#[derive(Clone, Debug)]
pub struct ScanOptions {
    /// Do not cross filesystem boundaries (`-x`).
    pub same_fs: bool,
    /// Count the target of symlinks to non-directories (`-L`).
    pub follow_symlinks: bool,
    pub excludes: Excludes,
    /// Skip directories containing a valid `CACHEDIR.TAG` (`--exclude-caches`).
    pub exclude_caches: bool,
    /// Skip Linux pseudo filesystems (`--exclude-kernfs`).
    pub exclude_kernfs: bool,
    /// Skip macOS firmlinks (`--exclude-firmlinks`).
    pub exclude_firmlinks: bool,
    /// Number of threads reading directories.
    pub threads: NonZeroUsize,
}

impl Default for ScanOptions {
    fn default() -> ScanOptions {
        ScanOptions {
            same_fs: false,
            follow_symlinks: false,
            excludes: Excludes::default(),
            exclude_caches: false,
            exclude_kernfs: false,
            exclude_firmlinks: false,
            threads: default_threads(),
        }
    }
}

/// One thread per available CPU. When the number of CPUs cannot be
/// determined, a single thread is used, which is always correct.
pub fn default_threads() -> NonZeroUsize {
    std::thread::available_parallelism().unwrap_or(NonZeroUsize::MIN)
}

/// One scanned or imported item.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Item {
    pub name: Box<[u8]>,
    /// Only DIR, FILE, ERR, OTHFS, EXL, HLNKC, KERNFS and FRMLNK are set.
    pub flags: Flags,
    /// Disk usage of the item itself.
    pub size: u64,
    /// Apparent size of the item itself.
    pub asize: u64,
    pub ino: u64,
    pub dev: u64,
    pub ext: Option<Ext>,
}

/// An element of the depth-first item stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    Item(Item),
    /// The most recent open directory is complete.
    Leave,
}

/// Receives the items of a scan or import, in depth-first order.
///
/// The first item is the top-level directory; its name is the absolute path
/// that was scanned. Every directory item is followed by its contents and then
/// by a call to [`Output::leave`].
pub trait Output {
    fn item(&mut self, item: Item) -> io::Result<()>;
    fn leave(&mut self) -> io::Result<()>;
    /// Reports the full path of the item just delivered and of the most
    /// recent item that could not be read. Called for every item;
    /// implementations decide how often to pass it on.
    fn progress(&mut self, current: &[u8], last_error: Option<&[u8]>);
    /// Like [`Output::progress`], but everything should be passed on now:
    /// the producer is about to wait for input, or has delivered its last
    /// item.
    fn flush(&mut self, current: &[u8], last_error: Option<&[u8]>);
}

/// A shared flag that asks producers to stop.
#[derive(Clone, Debug, Default)]
pub struct Cancel(Arc<AtomicBool>);

impl Cancel {
    pub fn new() -> Cancel {
        Cancel::default()
    }

    pub fn cancel(&self) {
        self.0.store(true, Ordering::Relaxed);
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

/// How a scan or import ended.
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    /// All items were delivered.
    Complete,
    /// The producer was cancelled.
    Aborted,
    /// A fatal error happened while processing `path`.
    Failed { path: Vec<u8>, message: String },
}

/// The message for an error writing to the output.
pub fn output_error(e: &io::Error) -> String {
    format!("Output error: {}", crate::errors::strerror(e))
}
