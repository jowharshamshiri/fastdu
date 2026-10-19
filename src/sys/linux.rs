//! Linux: `getdents64` and `statx`.

use std::cell::RefCell;
use std::ffi::{CStr, CString};
use std::io;
use std::mem::MaybeUninit;
use std::os::fd::{AsRawFd, BorrowedFd, OwnedFd};
use std::sync::atomic::{AtomicBool, Ordering};

use super::{DirEntries, Kind, Meta, RawEntry, cvt, owned};

/// Size of the per-thread buffer for directory entries.
const DIRENT_BUFFER: usize = 64 * 1024;

thread_local! {
    /// 8-byte aligned, as `linux_dirent64` records require.
    static DIRENT_BUF: RefCell<Vec<u64>> = RefCell::new(vec![0; DIRENT_BUFFER / 8]);
}

/// Offsets within `struct linux_dirent64`.
const D_INO: usize = 0;
const D_RECLEN: usize = 16;
const D_NAME: usize = 19;

/// Reads all entries of the directory with `getdents64`, straight into a
/// reusable buffer.
pub fn list_dir(dir: BorrowedFd<'_>) -> io::Result<DirEntries> {
    DIRENT_BUF.with_borrow_mut(|buf| {
        let mut entries = Vec::new();
        let mut incomplete = false;
        let mut first = true;
        loop {
            // SAFETY: the buffer is valid for DIRENT_BUFFER bytes.
            let n = unsafe {
                libc::syscall(
                    libc::SYS_getdents64,
                    dir.as_raw_fd(),
                    buf.as_mut_ptr().cast::<u8>(),
                    DIRENT_BUFFER,
                )
            };
            if n < 0 {
                let e = io::Error::last_os_error();
                if first {
                    return Err(e);
                }
                incomplete = true;
                break;
            }
            first = false;
            if n == 0 {
                break;
            }
            // SAFETY: the kernel wrote `n` bytes of records into the buffer.
            let bytes =
                unsafe { std::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), n as usize) };
            let mut off = 0;
            while off < bytes.len() {
                let rec = &bytes[off..];
                let reclen = u16::from_ne_bytes([rec[D_RECLEN], rec[D_RECLEN + 1]]) as usize;
                let ino = u64::from_ne_bytes(rec[D_INO..D_INO + 8].try_into().expect("8 bytes"));
                let name_bytes = &rec[D_NAME..reclen];
                let len = name_bytes
                    .iter()
                    .position(|&b| b == 0)
                    .expect("directory entry name is terminated");
                let name = &name_bytes[..len];
                off += reclen;
                if name == b"." || name == b".." {
                    continue;
                }
                entries.push(RawEntry {
                    name: CString::new(name).expect("names contain no NUL"),
                    ino,
                    meta: None,
                    error: false,
                });
            }
        }
        Ok(DirEntries {
            entries,
            incomplete,
        })
    })
}

/// The fields every scan needs; access time and birth time are not
/// requested.
const STATX_MASK: libc::c_uint = libc::STATX_TYPE
    | libc::STATX_MODE
    | libc::STATX_NLINK
    | libc::STATX_UID
    | libc::STATX_GID
    | libc::STATX_MTIME
    | libc::STATX_CTIME
    | libc::STATX_INO
    | libc::STATX_SIZE
    | libc::STATX_BLOCKS;

/// `statx` with the attributes the file system has at hand: on network file
/// systems this avoids a round trip per file.
pub fn stat_at(dir: BorrowedFd<'_>, name: &CStr, follow: bool) -> io::Result<Meta> {
    let mut stx = MaybeUninit::<libc::statx>::uninit();
    let mut flags = libc::AT_STATX_DONT_SYNC;
    if !follow {
        flags |= libc::AT_SYMLINK_NOFOLLOW;
    }
    // SAFETY: valid fd and name; stx is written on success.
    cvt(unsafe {
        libc::statx(
            dir.as_raw_fd(),
            name.as_ptr(),
            flags,
            STATX_MASK,
            stx.as_mut_ptr(),
        )
    })?;
    // SAFETY: statx succeeded.
    let stx = unsafe { stx.assume_init() };
    let mode = stx.stx_mode;
    let kind = match u32::from(mode) & libc::S_IFMT {
        libc::S_IFREG => Kind::File,
        libc::S_IFDIR => Kind::Dir,
        libc::S_IFLNK => Kind::Symlink,
        _ => Kind::Other,
    };
    Ok(Meta {
        kind,
        mode,
        nlink: u64::from(stx.stx_nlink),
        ino: stx.stx_ino,
        dev: libc::makedev(stx.stx_dev_major, stx.stx_dev_minor),
        size: stx.stx_size,
        blocks: stx.stx_blocks,
        mtime: stx.stx_mtime.tv_sec,
        mtime_nsec: stx.stx_mtime.tv_nsec,
        ctime: stx.stx_ctime.tv_sec,
        ctime_nsec: stx.stx_ctime.tv_nsec,
        uid: stx.stx_uid,
        gid: stx.stx_gid,
    })
}

/// The filesystem type magic of an open file.
pub fn fs_magic(fd: BorrowedFd<'_>) -> io::Result<u32> {
    let mut st = MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: valid fd; st is written completely on success.
    cvt(unsafe { libc::fstatfs(fd.as_raw_fd(), st.as_mut_ptr()) })?;
    // SAFETY: fstatfs succeeded.
    let st = unsafe { st.assume_init() };
    Ok(st.f_type as u32)
}

/// The filesystem type magic of the directory `name` in `dir`.
pub fn fs_magic_at(dir: BorrowedFd<'_>, name: &CStr) -> io::Result<u32> {
    // O_PATH needs no read or search permission and is enough for fstatfs.
    // SAFETY: valid fd and NUL-terminated name.
    let fd = owned(unsafe {
        libc::openat(
            dir.as_raw_fd(),
            name.as_ptr(),
            libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    })?;
    // f_type is a signed word whose width depends on the architecture; the
    // magic numbers are 32-bit values.
    fs_magic(std::os::fd::AsFd::as_fd(&fd))
}

/// Whether the block device behind `dev` is a rotating disk, from sysfs.
/// File systems without a block device (tmpfs, network file systems) are
/// not rotational.
pub fn is_rotational(dev: u64) -> bool {
    let (major, minor) = (libc::major(dev), libc::minor(dev));
    if major == 0 {
        return false;
    }
    let base = format!("/sys/dev/block/{major}:{minor}");
    // Partitions keep their queue settings in the parent device.
    ["queue/rotational", "../queue/rotational"]
        .iter()
        .find_map(|rel| std::fs::read(format!("{base}/{rel}")).ok())
        .is_some_and(|v| v.first() == Some(&b'1'))
}

/// The kernel has no openat2 (before 5.6).
static NO_OPENAT2: AtomicBool = AtomicBool::new(false);

/// Opens the directory at `path` (relative to `dir`, or absolute) with
/// openat2, following no symlink in any component. `None` if the kernel
/// has no openat2.
pub fn open_dir_no_symlinks(
    dir: Option<BorrowedFd<'_>>,
    path: &CStr,
) -> Option<io::Result<OwnedFd>> {
    if NO_OPENAT2.load(Ordering::Relaxed) {
        return None;
    }
    // `struct open_how` (libc's is not constructible).
    #[repr(C)]
    struct OpenHow {
        flags: u64,
        mode: u64,
        resolve: u64,
    }
    let how = OpenHow {
        flags: (libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC) as u64,
        mode: 0,
        resolve: libc::RESOLVE_NO_SYMLINKS,
    };
    // SAFETY: valid fd (or AT_FDCWD), NUL-terminated path and a complete
    // open_how of the given size.
    let fd = unsafe {
        libc::syscall(
            libc::SYS_openat2,
            dir.map_or(libc::AT_FDCWD, |d| d.as_raw_fd()),
            path.as_ptr(),
            &how as *const OpenHow,
            std::mem::size_of::<OpenHow>(),
        )
    };
    if fd < 0 {
        let e = io::Error::last_os_error();
        if e.raw_os_error() == Some(libc::ENOSYS) {
            NO_OPENAT2.store(true, Ordering::Relaxed);
            return None;
        }
        return Some(Err(e));
    }
    Some(owned(fd as libc::c_int))
}
