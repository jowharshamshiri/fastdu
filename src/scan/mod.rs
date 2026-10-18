//! Producers of directory information (live scans and imports) and the
//! interface they report to.

pub mod exclude;
mod import;
mod walk;

use std::io;

use crate::model::{Ext, Flags};

pub use exclude::Excludes;
pub use import::import;
pub use walk::scan;

/// Options that control a live scan.
#[derive(Clone, Debug, Default)]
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
}

/// One scanned or imported item.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Item<'a> {
    pub name: &'a [u8],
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

/// What a producer is doing, for progress feedback.
#[derive(Clone, Copy, Debug)]
pub struct Progress<'a> {
    /// Full path of the item being processed.
    pub current: &'a [u8],
    /// Path of the most recent item that could not be read.
    pub last_error: Option<&'a [u8]>,
}

/// Whether a producer should keep going.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Flow {
    Continue,
    Abort,
}

/// Receives the items of a scan or import, in depth-first order.
///
/// The first item is the top-level directory; its name is the absolute path
/// that was scanned. Every directory item is followed by its contents and then
/// by a call to [`Host::leave`].
pub trait Host {
    fn item(&mut self, item: &Item<'_>) -> io::Result<()>;
    fn leave(&mut self) -> io::Result<()>;
    /// Called regularly to report progress and handle user input. An error
    /// means the user interface failed and the producer must stop.
    fn tick(&mut self, progress: &Progress<'_>) -> io::Result<Flow>;
}

/// How a scan or import ended.
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    /// All items were delivered.
    Complete,
    /// The user asked to stop.
    Aborted,
    /// A fatal error happened while processing `path`.
    Failed { path: Vec<u8>, message: String },
}
