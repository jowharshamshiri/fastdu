//! Reading one directory: everything a scan learns about its entries.

use std::collections::HashMap;
use std::ffi::{CStr, CString};
use std::io;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use super::sched::Scheduler;
use crate::model::{Ext, Flags};
use crate::scan::exclude::has_cachedir_tag;
use crate::scan::{Cancel, Item, ScanOptions};
use crate::sys::{self, Kind, Meta, RawEntry};

/// Unit of `st_blocks`.
const BLOCK_SIZE: u64 = 512;

/// Directories with more entries than this are inspected by several
/// threads, in chunks of [`CHUNK`] entries.
pub(super) const SPLIT_THRESHOLD: usize = 4096;
pub(super) const CHUNK: usize = 2048;

/// On rotating disks, directories with more entries than this are
/// inspected in inode order, which keeps the disk head moving forward.
const INODE_ORDER_THRESHOLD: usize = 10_000;

/// Linux pseudo filesystem magic numbers excluded by `--exclude-kernfs`.
#[cfg(target_os = "linux")]
const KERNFS_MAGICS: [u32; 12] = [
    0x4249_4e4d, // binfmt_misc
    0xcafe_4a11, // bpf
    0x0027_e0eb, // cgroup
    0x6367_7270, // cgroup2
    0x6462_6720, // debugfs
    0x0000_1cd1, // devpts
    0x0000_9fa0, // proc
    0x6165_676c, // pstore
    0x7363_6673, // securityfs
    0xf97c_ff8c, // selinuxfs
    0x6265_6572, // sysfs
    0x7472_6163, // tracefs
];

/// Everything the threads of one scan share.
pub(super) struct Ctx {
    pub opts: ScanOptions,
    pub root_dev: u64,
    pub cancel: Cancel,
    /// Number of open directory descriptors.
    pub open_dirs: Arc<AtomicUsize>,
    /// How many directories background threads may keep open; the emitter
    /// is never limited, so the scan always makes progress.
    pub dir_budget: usize,
    /// Whether each device seen so far is a rotating disk.
    rotational: Mutex<HashMap<u64, bool>>,
}

impl Ctx {
    pub fn new(opts: ScanOptions, root_dev: u64, cancel: Cancel, dir_budget: usize) -> Ctx {
        Ctx {
            opts,
            root_dev,
            cancel,
            open_dirs: Arc::new(AtomicUsize::new(0)),
            dir_budget,
            rotational: Mutex::new(HashMap::new()),
        }
    }

    pub fn may_open_dir(&self) -> bool {
        self.open_dirs.load(Ordering::Relaxed) < self.dir_budget
    }

    fn is_rotational(&self, dev: u64) -> bool {
        *self
            .rotational
            .lock()
            .expect("rotational cache poisoned")
            .entry(dev)
            .or_insert_with(|| device_is_rotational(dev))
    }
}

#[cfg(target_os = "linux")]
fn device_is_rotational(dev: u64) -> bool {
    sys::is_rotational(dev)
}

/// Seek ordering only pays off on rotating disks, which only Linux reports.
#[cfg(not(target_os = "linux"))]
fn device_is_rotational(_dev: u64) -> bool {
    false
}

/// An open directory, counted while it lives.
pub(super) struct DirFd {
    fd: OwnedFd,
    open_dirs: Arc<AtomicUsize>,
}

impl DirFd {
    pub fn new(fd: OwnedFd, ctx: &Ctx) -> DirFd {
        ctx.open_dirs.fetch_add(1, Ordering::Relaxed);
        DirFd {
            fd,
            open_dirs: Arc::clone(&ctx.open_dirs),
        }
    }

    pub fn fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }
}

impl Drop for DirFd {
    fn drop(&mut self) {
        self.open_dirs.fetch_sub(1, Ordering::Relaxed);
    }
}

/// A directory still to be read: `name` inside the open directory `parent`.
pub(super) struct Task {
    pub parent: Arc<DirFd>,
    pub name: CString,
    /// Full path, for exclude patterns and firmlink detection.
    pub path: Vec<u8>,
}

/// One entry of a directory. Directories to descend into carry the task
/// that reads them.
pub(super) struct Entry {
    pub item: Item,
    pub descend: Option<Task>,
}

/// The contents of a directory.
pub(super) struct RawListing {
    /// The directory could not be opened or read completely.
    pub error: bool,
    pub entries: Vec<Entry>,
}

impl RawListing {
    fn failed() -> RawListing {
        RawListing {
            error: true,
            entries: Vec::new(),
        }
    }
}

/// Fills in everything that follows from a successful stat call, for a scan
/// with `opts` of a top-level directory on device `root_dev`.
pub(super) fn apply_meta(item: &mut Item, m: &Meta, opts: &ScanOptions, root_dev: u64) {
    item.ino = m.ino;
    item.dev = m.dev;
    match m.kind {
        Kind::File => item.flags.insert(Flags::FILE),
        Kind::Dir => {
            item.flags.insert(Flags::DIR);
            item.stamp = Some(m.stamp());
        }
        Kind::Symlink | Kind::Other => {}
    }
    if m.kind != Kind::Dir && m.nlink > 1 {
        item.flags.insert(Flags::HLNKC);
    }
    if opts.same_fs && item.dev != root_dev {
        item.flags.insert(Flags::OTHFS);
    }
    if !item.flags.intersects(Flags::EXCLUDED_ANY) {
        item.size = m.blocks.saturating_mul(BLOCK_SIZE);
        item.asize = m.size;
    }
    item.ext = Some(Ext {
        // The export format only knows non-negative timestamps; times before
        // the epoch are stored as the epoch.
        mtime: u64::try_from(m.mtime).unwrap_or(0),
        uid: m.uid,
        gid: m.gid,
        mode: m.mode,
    });
}

/// Opens and reads the directory of a task.
pub(super) fn list_task(task: Task, ctx: &Ctx, sched: &Scheduler) -> RawListing {
    let Task { parent, name, path } = task;
    let fd = match sys::open_dir_at(parent.fd(), &name) {
        Ok(fd) => fd,
        Err(_) => return RawListing::failed(),
    };
    // The parent is only needed to open this directory.
    drop(parent);
    let listed = match sys::list_dir(fd.as_fd()) {
        Ok(listed) => listed,
        Err(_) => return RawListing::failed(),
    };
    let dir = Arc::new(DirFd::new(fd, ctx));
    let mut listing = list_entries(&dir, &path, listed.entries, ctx, sched);
    listing.error |= listed.incomplete;
    listing
}

/// Inspects the entries of the open directory `dir` at `dir_path`. Large
/// directories are shared with idle threads of `sched`. Stops early when
/// the scan is cancelled.
pub(super) fn list_entries(
    dir: &Arc<DirFd>,
    dir_path: &[u8],
    raw: Vec<RawEntry>,
    ctx: &Ctx,
    sched: &Scheduler,
) -> RawListing {
    let mut order: Vec<usize> = (0..raw.len()).collect();
    if raw.len() > INODE_ORDER_THRESHOLD
        && let Ok(m) = sys::fstat(dir.fd())
        && ctx.is_rotational(m.dev)
    {
        order.sort_by_key(|&i| raw[i].ino);
    }
    let job = Inspection {
        dir: Arc::clone(dir),
        dir_path: dir_path.to_vec(),
        raw,
        order,
    };
    let inspected: Vec<Option<(Item, bool)>> =
        if job.raw.len() > SPLIT_THRESHOLD && ctx.opts.threads.get() > 1 {
            sched.inspect_shared(job, ctx)
        } else {
            let mut out: Vec<Option<(Item, bool)>> = std::iter::repeat_with(|| None)
                .take(job.raw.len())
                .collect();
            job.inspect_range(0..job.order.len(), ctx, &mut |i, r| out[i] = Some(r));
            out
        };
    // A cancelled scan leaves gaps; the emitter notices the cancellation.
    let mut entries = Vec::with_capacity(inspected.len());
    for (item, descend) in inspected.into_iter().flatten() {
        let descend = descend.then(|| {
            let mut path = dir_path.to_vec();
            if path != b"/" {
                path.push(b'/');
            }
            path.extend_from_slice(&item.name);
            Task {
                parent: Arc::clone(dir),
                name: CString::new(item.name.clone()).expect("names contain no NUL"),
                path,
            }
        });
        entries.push(Entry { item, descend });
    }
    RawListing {
        error: false,
        entries,
    }
}

/// The entries of one directory, to be inspected in `order`.
pub(super) struct Inspection {
    dir: Arc<DirFd>,
    dir_path: Vec<u8>,
    pub raw: Vec<RawEntry>,
    /// Indices into `raw`, in the order to inspect them.
    pub order: Vec<usize>,
}

impl Inspection {
    /// Inspects the entries at positions `range` of the order and reports
    /// each result with its index in `raw`.
    pub fn inspect_range(
        &self,
        range: std::ops::Range<usize>,
        ctx: &Ctx,
        put: &mut dyn FnMut(usize, (Item, bool)),
    ) {
        let mut path = self.dir_path.clone();
        if path != b"/" {
            path.push(b'/');
        }
        let base = path.len();
        for &i in &self.order[range] {
            if ctx.cancel.is_cancelled() {
                return;
            }
            let entry = &self.raw[i];
            path.truncate(base);
            path.extend_from_slice(entry.name.to_bytes());
            put(i, inspect(self.dir.fd(), entry, &path, ctx));
        }
    }
}

/// Everything about one entry, and whether to descend into it.
fn inspect(dir: BorrowedFd<'_>, entry: &RawEntry, path: &[u8], ctx: &Ctx) -> (Item, bool) {
    let opts = &ctx.opts;
    let name = entry.name.as_c_str();
    let mut item = Item::blank(name.to_bytes().into());
    if opts.excludes.matches(path) {
        item.flags.insert(Flags::EXL);
    }

    let mut meta = None;
    if !item.flags.contains(Flags::EXL) {
        if entry.error {
            item.flags.insert(Flags::ERR);
        } else {
            match entry.meta {
                Some(m) => meta = Some(m),
                None => match sys::stat_at(dir, name, false) {
                    Ok(m) => meta = Some(m),
                    Err(_) => item.flags.insert(Flags::ERR),
                },
            }
        }
    }

    if let Some(m) = &meta
        && opts.exclude_kernfs
        && m.kind == Kind::Dir
    {
        match is_kernfs(dir, name) {
            Ok(true) => item.flags.insert(Flags::KERNFS),
            Ok(false) => {}
            Err(_) => item.flags.insert(Flags::ERR),
        }
    }
    if opts.exclude_firmlinks && !item.flags.intersects(Flags::ERR | Flags::EXL) {
        match is_firmlink(path) {
            Ok(true) => item.flags.insert(Flags::FRMLNK),
            Ok(false) => {}
            Err(_) => item.flags.insert(Flags::ERR),
        }
    }

    if let Some(m) = meta.filter(|_| !item.flags.intersects(Flags::ERR | Flags::EXL)) {
        let target = (opts.follow_symlinks && m.kind == Kind::Symlink)
            .then(|| sys::stat_at(dir, name, true).ok())
            .flatten()
            .filter(|t| t.kind != Kind::Dir);
        apply_meta(
            &mut item,
            target.as_ref().unwrap_or(&m),
            &ctx.opts,
            ctx.root_dev,
        );
    }

    let skip = Flags::ERR | Flags::EXCLUDED_ANY;
    if opts.exclude_caches
        && item.flags.contains(Flags::DIR)
        && !item.flags.intersects(skip)
        && has_cachedir_tag(dir, name)
    {
        item.flags.insert(Flags::EXL);
        item.size = 0;
        item.asize = 0;
    }
    let descend = item.flags.contains(Flags::DIR) && !item.flags.intersects(skip);
    (item, descend)
}

#[cfg(target_os = "linux")]
fn is_kernfs(dir: BorrowedFd<'_>, name: &CStr) -> io::Result<bool> {
    Ok(KERNFS_MAGICS.contains(&sys::fs_magic_at(dir, name)?))
}

#[cfg(not(target_os = "linux"))]
fn is_kernfs(_dir: BorrowedFd<'_>, _name: &CStr) -> io::Result<bool> {
    unreachable!("--exclude-kernfs is rejected on this platform")
}

#[cfg(target_os = "macos")]
fn is_firmlink(path: &[u8]) -> io::Result<bool> {
    let path = CString::new(path).expect("path contains no NUL");
    sys::is_firmlink(&path)
}

#[cfg(not(target_os = "macos"))]
fn is_firmlink(_path: &[u8]) -> io::Result<bool> {
    unreachable!("--exclude-firmlinks is rejected on this platform")
}

/// Turns an open root directory into a [`DirFd`] (used by the emitter).
pub(super) fn root_dir(fd: OwnedFd, ctx: &Ctx) -> Arc<DirFd> {
    Arc::new(DirFd::new(fd, ctx))
}

/// The contents of one directory read by path.
pub enum DirRead {
    /// The directory could not be opened (removed, replaced, no
    /// permission); its parent knows what is there now.
    Unavailable(io::Error),
    /// The directory is now excluded by the scan options (another file
    /// system, a cache tag, a pseudo file system): its parent decides what
    /// it is.
    Excluded,
    Read {
        /// The directory itself.
        meta: Meta,
        /// Reading stopped early; `entries` may be incomplete.
        incomplete: bool,
        /// Every entry, and whether it is a directory to read in turn.
        entries: Vec<(Item, bool)>,
    },
}

/// A directory opened by [`DirReader::open`].
pub enum Opened {
    /// There is nothing to inspect.
    Done(DirRead),
    Listed(Listed),
}

/// A listed directory whose entries are still to be inspected; those of a
/// large one can be inspected by several threads.
pub struct Listed {
    meta: Meta,
    incomplete: bool,
    job: Inspection,
}

impl Listed {
    /// Number of entries.
    pub fn len(&self) -> usize {
        self.job.order.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Whether the entries are worth inspecting on several threads.
    pub fn is_large(&self) -> bool {
        self.len() > SPLIT_THRESHOLD
    }

    /// The parts of the entries that can be inspected separately.
    pub fn chunks(&self) -> Vec<std::ops::Range<usize>> {
        (0..self.len())
            .step_by(CHUNK)
            .map(|start| start..(start + CHUNK).min(self.len()))
            .collect()
    }

    /// Room for the inspected entries, by index.
    pub fn slots(&self) -> Vec<Option<(Item, bool)>> {
        std::iter::repeat_with(|| None).take(self.len()).collect()
    }

    /// The reading, from the inspected entries; missing ones (inspection
    /// was cancelled) make it incomplete.
    pub fn finish(&self, slots: Vec<Option<(Item, bool)>>) -> DirRead {
        let entries: Vec<(Item, bool)> = slots.into_iter().flatten().collect();
        DirRead::Read {
            meta: self.meta,
            incomplete: self.incomplete || entries.len() < self.job.raw.len(),
            entries,
        }
    }
}

/// Reads single directories by path with the same rules as a scan; used to
/// verify cached data.
pub struct DirReader {
    ctx: Ctx,
}

impl DirReader {
    /// `root_dev` is the device of the top-level directory, for `-x`.
    pub fn new(opts: ScanOptions, root_dev: u64, cancel: Cancel) -> DirReader {
        DirReader {
            ctx: Ctx::new(opts, root_dev, cancel, usize::MAX),
        }
    }

    /// Whether the directory's parent would no longer descend into it.
    fn excluded(&self, fd: BorrowedFd<'_>, path: &[u8], meta: &Meta) -> bool {
        let opts = &self.ctx.opts;
        if opts.same_fs && meta.dev != self.ctx.root_dev {
            return true;
        }
        if opts.excludes.matches(path) {
            return true;
        }
        if opts.exclude_caches && crate::scan::exclude::contains_cachedir_tag(fd) {
            return true;
        }
        // When a check fails, the parent's reading records the error.
        #[cfg(target_os = "linux")]
        if opts.exclude_kernfs && sys::fs_magic(fd).map_or(true, |m| KERNFS_MAGICS.contains(&m)) {
            return true;
        }
        if opts.exclude_firmlinks && is_firmlink(path).unwrap_or(true) {
            return true;
        }
        false
    }

    /// Opens and lists the directory at `path`; its entries are inspected
    /// next (see [`DirReader::inspect`]).
    pub fn open(&self, path: &[u8]) -> Opened {
        let fd = match sys::open_dir_path(path) {
            Ok(fd) => fd,
            Err(e) => return Opened::Done(DirRead::Unavailable(e)),
        };
        let meta = match sys::fstat(fd.as_fd()) {
            Ok(m) => m,
            Err(e) => return Opened::Done(DirRead::Unavailable(e)),
        };
        if self.excluded(fd.as_fd(), path, &meta) {
            return Opened::Done(DirRead::Excluded);
        }
        let (raw, incomplete) = match sys::list_dir(fd.as_fd()) {
            Ok(listed) => (listed.entries, listed.incomplete),
            Err(_) => (Vec::new(), true),
        };
        let mut order: Vec<usize> = (0..raw.len()).collect();
        if raw.len() > INODE_ORDER_THRESHOLD && self.ctx.is_rotational(meta.dev) {
            order.sort_by_key(|&i| raw[i].ino);
        }
        Opened::Listed(Listed {
            meta,
            incomplete,
            job: Inspection {
                dir: Arc::new(DirFd::new(fd, &self.ctx)),
                dir_path: path.to_vec(),
                raw,
                order,
            },
        })
    }

    /// Inspects the entries at positions `range` of a listing (see
    /// [`Listed::chunks`]), reporting each with its index.
    pub fn inspect(
        &self,
        listed: &Listed,
        range: std::ops::Range<usize>,
        put: &mut dyn FnMut(usize, (Item, bool)),
    ) {
        listed.job.inspect_range(range, &self.ctx, put);
    }

    /// Reads the directory at `path` on this thread.
    pub fn read(&self, path: &[u8]) -> DirRead {
        match self.open(path) {
            Opened::Done(read) => read,
            Opened::Listed(listed) => {
                let mut slots = listed.slots();
                self.inspect(&listed, 0..listed.len(), &mut |i, r| slots[i] = Some(r));
                listed.finish(slots)
            }
        }
    }
}
