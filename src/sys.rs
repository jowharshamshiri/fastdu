//! Thin safe wrappers around the directory-relative system calls used for
//! scanning and deleting.

use std::ffi::{CStr, CString};
use std::io;
use std::mem::MaybeUninit;
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd};

fn cvt(rc: libc::c_int) -> io::Result<libc::c_int> {
    if rc < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(rc)
    }
}

fn owned(fd: libc::c_int) -> io::Result<OwnedFd> {
    let fd = cvt(fd)?;
    // SAFETY: fd is a valid descriptor that was just returned to us.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Opens a directory by absolute or cwd-relative path for reading.
pub fn open_dir(path: &CStr) -> io::Result<OwnedFd> {
    // SAFETY: path is NUL-terminated; flags request a new descriptor.
    owned(unsafe {
        libc::open(
            path.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC | libc::O_NOCTTY,
        )
    })
}

/// Opens the subdirectory `name` of `dir` for reading without following a
/// symlink in its place.
pub fn open_dir_at(dir: BorrowedFd<'_>, name: &CStr) -> io::Result<OwnedFd> {
    // SAFETY: valid directory fd and NUL-terminated name.
    owned(unsafe {
        libc::openat(
            dir.as_raw_fd(),
            name.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    })
}

pub fn fstat(fd: BorrowedFd<'_>) -> io::Result<libc::stat> {
    let mut st = MaybeUninit::<libc::stat>::uninit();
    // SAFETY: st is written completely on success.
    cvt(unsafe { libc::fstat(fd.as_raw_fd(), st.as_mut_ptr()) })?;
    // SAFETY: fstat succeeded.
    Ok(unsafe { st.assume_init() })
}

/// `fstatat`, optionally following a final symlink.
pub fn stat_at(dir: BorrowedFd<'_>, name: &CStr, follow: bool) -> io::Result<libc::stat> {
    let mut st = MaybeUninit::<libc::stat>::uninit();
    let flags = if follow { 0 } else { libc::AT_SYMLINK_NOFOLLOW };
    // SAFETY: valid fd and name; st is written completely on success.
    cvt(unsafe { libc::fstatat(dir.as_raw_fd(), name.as_ptr(), st.as_mut_ptr(), flags) })?;
    // SAFETY: fstatat succeeded.
    Ok(unsafe { st.assume_init() })
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn errno_location() -> *mut libc::c_int {
    // SAFETY: always returns the calling thread's errno slot.
    unsafe { libc::__errno_location() }
}

#[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd"))]
fn errno_location() -> *mut libc::c_int {
    // SAFETY: always returns the calling thread's errno slot.
    unsafe { libc::__error() }
}

/// The names in a directory, excluding `.` and `..`.
pub struct DirNames {
    pub names: Vec<CString>,
    /// Reading stopped early or closing failed; `names` may be incomplete.
    pub incomplete: bool,
}

/// Reads all names of the directory open at `dir`. The descriptor itself is
/// left open and positioned at the end.
pub fn read_names(dir: BorrowedFd<'_>) -> io::Result<DirNames> {
    // fdopendir takes ownership of the descriptor it is given, so hand it a
    // duplicate.
    // SAFETY: F_DUPFD_CLOEXEC on a valid fd returns a new descriptor.
    let dup = owned(unsafe { libc::fcntl(dir.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) })?;
    // SAFETY: dup is a valid directory descriptor; on success the DIR stream
    // owns it, so we release our ownership.
    let stream = unsafe { libc::fdopendir(dup.as_raw_fd()) };
    if stream.is_null() {
        return Err(io::Error::last_os_error());
    }
    std::mem::forget(dup);
    // SAFETY: stream is a valid DIR*, positioned at the start.
    unsafe { libc::rewinddir(stream) };

    let mut names = Vec::new();
    let mut incomplete = false;
    loop {
        // SAFETY: errno_location points at this thread's errno.
        unsafe { *errno_location() = 0 };
        // SAFETY: stream is valid until closedir below.
        let entry = unsafe { libc::readdir(stream) };
        if entry.is_null() {
            // SAFETY: errno_location points at this thread's errno.
            if unsafe { *errno_location() } != 0 {
                incomplete = true;
            }
            break;
        }
        // SAFETY: d_name of a returned entry is NUL-terminated.
        let name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) };
        let bytes = name.to_bytes();
        if bytes == b"." || bytes == b".." {
            continue;
        }
        names.push(name.to_owned());
    }
    // SAFETY: stream is valid and not used afterwards.
    if unsafe { libc::closedir(stream) } != 0 {
        incomplete = true;
    }
    Ok(DirNames { names, incomplete })
}

/// Removes `name` from `dir`; directories are removed with `AT_REMOVEDIR`.
pub fn unlink_at(dir: BorrowedFd<'_>, name: &CStr, is_dir: bool) -> io::Result<()> {
    let flags = if is_dir { libc::AT_REMOVEDIR } else { 0 };
    // SAFETY: valid fd and NUL-terminated name.
    cvt(unsafe { libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), flags) }).map(drop)
}

/// The filesystem type magic of the directory `name` in `dir`.
#[cfg(target_os = "linux")]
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
    let mut st = MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: valid fd; st is written completely on success.
    cvt(unsafe { libc::fstatfs(fd.as_raw_fd(), st.as_mut_ptr()) })?;
    // SAFETY: fstatfs succeeded.
    let st = unsafe { st.assume_init() };
    // f_type is a signed word whose width depends on the architecture; the
    // magic numbers are 32-bit values.
    Ok(st.f_type as u32)
}

/// Whether `path` is reached through a firmlink, i.e. its path without
/// firmlinks differs from `path` itself.
#[cfg(target_os = "macos")]
pub fn is_firmlink(path: &CStr) -> io::Result<bool> {
    #[repr(C, packed(4))]
    struct Buf {
        length: u32,
        reference: libc::attrreference_t,
        extra: [u8; libc::PATH_MAX as usize],
    }
    let mut list = libc::attrlist {
        bitmapcount: libc::ATTR_BIT_MAP_COUNT,
        reserved: 0,
        commonattr: 0,
        volattr: 0,
        dirattr: 0,
        fileattr: 0,
        forkattr: libc::ATTR_CMNEXT_NOFIRMLINKPATH,
    };
    let mut buf = MaybeUninit::<Buf>::zeroed();
    // SAFETY: list describes the single attribute that fits into buf.
    cvt(unsafe {
        libc::getattrlist(
            path.as_ptr(),
            (&mut list as *mut libc::attrlist).cast(),
            buf.as_mut_ptr().cast(),
            std::mem::size_of::<Buf>(),
            libc::FSOPT_ATTR_CMN_EXTENDED,
        )
    })?;
    // SAFETY: the buffer was zero-initialized and partially filled by the
    // kernel; the reference points at a NUL-terminated path inside it.
    unsafe {
        let base = std::ptr::addr_of!((*buf.as_ptr()).reference).cast::<u8>();
        let offset = std::ptr::read_unaligned(std::ptr::addr_of!(
            (*buf.as_ptr()).reference.attr_dataoffset
        ));
        let real = CStr::from_ptr(base.offset(offset as isize).cast());
        Ok(real != path)
    }
}

/// The current soft limit on open files.
#[allow(clippy::useless_conversion)]
pub fn nofile_limit() -> u64 {
    let mut lim = MaybeUninit::<libc::rlimit>::uninit();
    // SAFETY: lim is written on success.
    let rc = unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, lim.as_mut_ptr()) };
    assert_eq!(rc, 0, "getrlimit(RLIMIT_NOFILE) failed");
    // SAFETY: getrlimit succeeded. rlim_t is signed on some platforms, where
    // "unlimited" is its maximum value.
    u64::try_from(unsafe { lim.assume_init() }.rlim_cur).unwrap_or(u64::MAX)
}

/// Raises the soft limit on open files to the hard limit, so that deep
/// directory trees can be traversed with one descriptor per level.
pub fn raise_nofile_limit() {
    let mut lim = MaybeUninit::<libc::rlimit>::uninit();
    // SAFETY: lim is written on success.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, lim.as_mut_ptr()) } != 0 {
        return;
    }
    // SAFETY: getrlimit succeeded.
    let mut lim = unsafe { lim.assume_init() };
    if lim.rlim_cur >= lim.rlim_max {
        return;
    }
    lim.rlim_cur = lim.rlim_max;
    // A refusal (e.g. macOS rejecting RLIM_INFINITY) leaves the current limit
    // in place; running out of descriptors is then reported per directory.
    // SAFETY: lim is a valid rlimit.
    unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &lim) };
}
