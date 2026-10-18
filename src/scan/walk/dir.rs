//! Reading one directory: everything a scan learns about its entries.

use std::ffi::{CStr, CString};
use std::io;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::model::{Ext, Flags};
use crate::scan::exclude::has_cachedir_tag;
use crate::scan::{Cancel, Item, ScanOptions};
use crate::sys;

/// Unit of `st_blocks`.
const BLOCK_SIZE: u64 = 512;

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
}

impl Ctx {
    pub fn may_open_dir(&self) -> bool {
        self.open_dirs.load(Ordering::Relaxed) < self.dir_budget
    }
}

/// An open directory, counted while it lives.
pub(super) struct DirFd {
    fd: OwnedFd,
    open_dirs: Arc<AtomicUsize>,
}

impl DirFd {
    pub fn new(fd: OwnedFd, ctx_counter: &Arc<AtomicUsize>) -> DirFd {
        ctx_counter.fetch_add(1, Ordering::Relaxed);
        DirFd {
            fd,
            open_dirs: Arc::clone(ctx_counter),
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

/// The device number as an unsigned value. `dev_t` is signed on some
/// platforms; the bit pattern is kept, as the number is only an identifier.
#[allow(clippy::unnecessary_cast)]
pub(super) fn dev_of(st: &libc::stat) -> u64 {
    st.st_dev as u64
}

/// The file mode, which always fits in 16 bits; `mode_t` is wider on some
/// platforms.
#[allow(clippy::unnecessary_cast)]
fn mode_of(st: &libc::stat) -> u16 {
    st.st_mode as u16
}

pub(super) fn is_dir_mode(st: &libc::stat) -> bool {
    st.st_mode & libc::S_IFMT == libc::S_IFDIR
}

/// An item with nothing known about it yet.
fn blank(name: Box<[u8]>) -> Item {
    Item {
        name,
        flags: Flags::NONE,
        size: 0,
        asize: 0,
        ino: 0,
        dev: 0,
        ext: None,
    }
}

/// Fills in everything that follows from a successful stat call.
pub(super) fn apply_stat(item: &mut Item, st: &libc::stat, ctx: &Ctx) {
    item.ino = st.st_ino;
    item.dev = dev_of(st);
    let kind = st.st_mode & libc::S_IFMT;
    if kind == libc::S_IFREG {
        item.flags.insert(Flags::FILE);
    } else if kind == libc::S_IFDIR {
        item.flags.insert(Flags::DIR);
    }
    if kind != libc::S_IFDIR && st.st_nlink > 1 {
        item.flags.insert(Flags::HLNKC);
    }
    if ctx.opts.same_fs && item.dev != ctx.root_dev {
        item.flags.insert(Flags::OTHFS);
    }
    if !item.flags.intersects(Flags::EXCLUDED_ANY) {
        item.size = (st.st_blocks as u64).saturating_mul(BLOCK_SIZE);
        item.asize = st.st_size as u64;
    }
    item.ext = Some(Ext {
        // The export format only knows non-negative timestamps; times before
        // the epoch are stored as the epoch.
        mtime: u64::try_from(st.st_mtime).unwrap_or(0),
        uid: st.st_uid,
        gid: st.st_gid,
        mode: mode_of(st),
    });
}

/// Opens and reads the directory of a task.
pub(super) fn list_task(task: Task, ctx: &Ctx) -> RawListing {
    let Task { parent, name, path } = task;
    let fd = match sys::open_dir_at(parent.fd(), &name) {
        Ok(fd) => fd,
        Err(_) => return RawListing::failed(),
    };
    // The parent is only needed to open this directory.
    drop(parent);
    let names = match sys::read_names(fd.as_fd()) {
        Ok(names) => names,
        Err(_) => return RawListing::failed(),
    };
    let dir = Arc::new(DirFd::new(fd, &ctx.open_dirs));
    let mut listing = list_entries(&dir, &path, names.names, ctx);
    listing.error |= names.incomplete;
    listing
}

/// Inspects the entries `names` of the open directory `dir` at `dir_path`.
/// Stops early when the scan is cancelled.
pub(super) fn list_entries(
    dir: &Arc<DirFd>,
    dir_path: &[u8],
    names: Vec<CString>,
    ctx: &Ctx,
) -> RawListing {
    let mut entries = Vec::with_capacity(names.len());
    let mut path = dir_path.to_vec();
    if path != b"/" {
        path.push(b'/');
    }
    let base = path.len();
    for name in names {
        if ctx.cancel.is_cancelled() {
            break;
        }
        path.truncate(base);
        path.extend_from_slice(name.to_bytes());
        let (item, descend) = inspect(dir.fd(), &name, &path, ctx);
        let descend = descend.then(|| Task {
            parent: Arc::clone(dir),
            name,
            path: path.clone(),
        });
        entries.push(Entry { item, descend });
    }
    RawListing {
        error: false,
        entries,
    }
}

/// Everything about one entry, and whether to descend into it.
fn inspect(dir: BorrowedFd<'_>, name: &CStr, path: &[u8], ctx: &Ctx) -> (Item, bool) {
    let opts = &ctx.opts;
    let mut item = blank(name.to_bytes().into());
    if opts.excludes.matches(path) {
        item.flags.insert(Flags::EXL);
    }

    let mut st = None;
    if !item.flags.contains(Flags::EXL) {
        match sys::stat_at(dir, name, false) {
            Ok(s) => st = Some(s),
            Err(_) => item.flags.insert(Flags::ERR),
        }
    }

    if let Some(s) = &st
        && opts.exclude_kernfs
        && is_dir_mode(s)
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

    if let Some(s) = st.filter(|_| !item.flags.intersects(Flags::ERR | Flags::EXL)) {
        let target = (opts.follow_symlinks && s.st_mode & libc::S_IFMT == libc::S_IFLNK)
            .then(|| sys::stat_at(dir, name, true).ok())
            .flatten()
            .filter(|t| !is_dir_mode(t));
        apply_stat(&mut item, target.as_ref().unwrap_or(&s), ctx);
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
