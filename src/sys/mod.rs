//! Thin safe wrappers around the directory-relative system calls used for
//! scanning, verifying and deleting.
//!
//! Directory listing and stat are platform specific: Linux uses `getdents64`
//! and `statx`, macOS `getattrlistbulk` (names and attributes in one call),
//! other systems `readdir` and `fstatat`. All of them produce [`Meta`].

use std::ffi::{CStr, CString};
use std::io;
use std::mem::MaybeUninit;
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd};

#[cfg(any(target_os = "macos", test))]
mod attrbulk;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
mod readdir;

#[cfg(target_os = "linux")]
pub use linux::{fs_magic, fs_magic_at, is_rotational};
#[cfg(target_os = "macos")]
pub use macos::is_firmlink;

use crate::model::Stamp;

pub(crate) fn cvt(rc: libc::c_int) -> io::Result<libc::c_int> {
    if rc < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(rc)
    }
}

pub(crate) fn owned(fd: libc::c_int) -> io::Result<OwnedFd> {
    let fd = cvt(fd)?;
    // SAFETY: fd is a valid descriptor that was just returned to us.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// The type of a file system object.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    File,
    Dir,
    Symlink,
    Other,
}

/// What a stat call tells about an object.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Meta {
    pub kind: Kind,
    /// Permission bits and file type, as in `st_mode`.
    pub mode: u16,
    pub nlink: u64,
    pub ino: u64,
    /// Device number; `dev_t` is signed on some platforms, the bit pattern
    /// is kept as it is only an identifier.
    pub dev: u64,
    /// Apparent size.
    pub size: u64,
    /// Allocated size in 512-byte units.
    pub blocks: u64,
    pub mtime: i64,
    pub mtime_nsec: u32,
    pub ctime: i64,
    pub ctime_nsec: u32,
    pub uid: u32,
    pub gid: u32,
}

impl Meta {
    /// Modification and change times, which tell whether a directory's
    /// list of entries may have changed.
    pub fn stamp(&self) -> Stamp {
        Stamp {
            mtime: self.mtime,
            mtime_nsec: self.mtime_nsec,
            ctime: self.ctime,
            ctime_nsec: self.ctime_nsec,
        }
    }

    /// Converts a `stat` structure.
    #[allow(clippy::unnecessary_cast, clippy::useless_conversion)]
    pub fn from_stat(st: &libc::stat) -> Meta {
        let kind = match st.st_mode & libc::S_IFMT {
            libc::S_IFREG => Kind::File,
            libc::S_IFDIR => Kind::Dir,
            libc::S_IFLNK => Kind::Symlink,
            _ => Kind::Other,
        };
        Meta {
            kind,
            mode: st.st_mode as u16,
            nlink: st.st_nlink as u64,
            ino: st.st_ino as u64,
            dev: st.st_dev as u64,
            size: st.st_size as u64,
            blocks: st.st_blocks as u64,
            mtime: st.st_mtime as i64,
            mtime_nsec: st.st_mtime_nsec as u32,
            ctime: st.st_ctime as i64,
            ctime_nsec: st.st_ctime_nsec as u32,
            uid: st.st_uid,
            gid: st.st_gid,
        }
    }
}

/// One entry of a directory listing.
#[derive(Debug)]
pub struct RawEntry {
    pub name: CString,
    /// Inode number from the directory, used to order stat calls.
    pub ino: u64,
    /// Attributes, when the listing call provides them (macOS). `None`
    /// means a separate stat call is needed.
    pub meta: Option<Meta>,
    /// The listing call reported an error for this entry.
    pub error: bool,
}

/// The entries of a directory, excluding `.` and `..`.
pub struct DirEntries {
    pub entries: Vec<RawEntry>,
    /// Reading stopped early; `entries` may be incomplete.
    pub incomplete: bool,
}

/// Lists the directory open at `dir`, which must be positioned at its start
/// (freshly opened).
pub fn list_dir(dir: BorrowedFd<'_>) -> io::Result<DirEntries> {
    #[cfg(target_os = "linux")]
    return linux::list_dir(dir);
    #[cfg(target_os = "macos")]
    return macos::list_dir(dir);
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    return readdir::list_dir(dir);
}

/// Stat of `name` in `dir`, optionally following a final symlink.
pub fn stat_at(dir: BorrowedFd<'_>, name: &CStr, follow: bool) -> io::Result<Meta> {
    #[cfg(target_os = "linux")]
    return linux::stat_at(dir, name, follow);
    #[cfg(not(target_os = "linux"))]
    return fstatat(dir, name, follow);
}

#[cfg(not(target_os = "linux"))]
fn fstatat(dir: BorrowedFd<'_>, name: &CStr, follow: bool) -> io::Result<Meta> {
    let mut st = MaybeUninit::<libc::stat>::uninit();
    let flags = if follow { 0 } else { libc::AT_SYMLINK_NOFOLLOW };
    // SAFETY: valid fd and name; st is written completely on success.
    cvt(unsafe { libc::fstatat(dir.as_raw_fd(), name.as_ptr(), st.as_mut_ptr(), flags) })?;
    // SAFETY: fstatat succeeded.
    let st = unsafe { st.assume_init() };
    Ok(Meta::from_stat(&st))
}

/// Stat of an open file.
pub fn fstat(fd: BorrowedFd<'_>) -> io::Result<Meta> {
    let mut st = MaybeUninit::<libc::stat>::uninit();
    // SAFETY: st is written completely on success.
    cvt(unsafe { libc::fstat(fd.as_raw_fd(), st.as_mut_ptr()) })?;
    // SAFETY: fstat succeeded.
    let st = unsafe { st.assume_init() };
    Ok(Meta::from_stat(&st))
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

/// The error of an open with `O_NOFOLLOW` that met a symlink, the same on
/// every system: `ELOOP`. FreeBSD says `EMLINK` instead.
pub fn symlink_refused(e: io::Error) -> io::Error {
    if cfg!(target_os = "freebsd") && e.raw_os_error() == Some(libc::EMLINK) {
        io::Error::from_raw_os_error(libc::ELOOP)
    } else {
        e
    }
}

/// Opens the subdirectory `name` of `dir` for reading without following a
/// symlink in its place (`ELOOP` if there is one).
pub fn open_dir_at(dir: BorrowedFd<'_>, name: &CStr) -> io::Result<OwnedFd> {
    // SAFETY: valid directory fd and NUL-terminated name.
    owned(unsafe {
        libc::openat(
            dir.as_raw_fd(),
            name.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    })
    .map_err(symlink_refused)
}

/// Opens the directory at `path`, relative to `dir` (or absolute, with
/// `None`), without following a symlink in any component: a directory
/// that was replaced by a symlink since it was read must not lead
/// elsewhere.
fn open_dir_strict(dir: Option<BorrowedFd<'_>>, path: &CStr) -> io::Result<OwnedFd> {
    #[cfg(target_os = "linux")]
    if let Some(result) = linux::open_dir_no_symlinks(dir, path) {
        return result;
    }
    #[cfg(target_os = "macos")]
    {
        // SAFETY: valid fd (or AT_FDCWD) and NUL-terminated path.
        return owned(unsafe {
            libc::openat(
                dir.map_or(libc::AT_FDCWD, |d| d.as_raw_fd()),
                path.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC | libc::O_NOFOLLOW_ANY,
            )
        });
    }
    #[allow(unreachable_code)]
    open_components(dir, path)
}

/// Like [`open_dir_strict`], one component at a time.
fn open_components(dir: Option<BorrowedFd<'_>>, path: &CStr) -> io::Result<OwnedFd> {
    let bytes = path.to_bytes();
    let mut cur: Option<OwnedFd> = None;
    if bytes.first() == Some(&b'/') || dir.is_none() {
        assert_eq!(
            bytes.first(),
            Some(&b'/'),
            "relative paths need a directory"
        );
        cur = Some(open_dir(c"/")?);
    }
    for part in bytes.split(|&b| b == b'/').filter(|p| !p.is_empty()) {
        let name = CString::new(part).expect("paths contain no NUL");
        let base = match (&cur, dir) {
            (Some(fd), _) => std::os::fd::AsFd::as_fd(fd),
            (None, Some(d)) => d,
            (None, None) => unreachable!("absolute paths start at the root"),
        };
        cur = Some(open_dir_at(base, &name)?);
    }
    match cur {
        Some(fd) => Ok(fd),
        // An empty relative path: the directory itself.
        None => open_dir_at(dir.expect("relative paths have a directory"), c"."),
    }
}

/// Opens a directory by absolute path without following symlinks in any
/// component, also when the path is longer than the system accepts in one
/// call: then it is opened in pieces of whole components, each as long as
/// fits.
pub fn open_dir_path(path: &[u8]) -> io::Result<OwnedFd> {
    assert!(path.first() == Some(&b'/'), "path must be absolute");
    let max = libc::PATH_MAX as usize - 1;
    if path.len() <= max {
        let cpath = CString::new(path).expect("paths contain no NUL");
        return open_dir_strict(None, &cpath);
    }
    let mut dir = open_dir(c"/")?;
    let mut rest = &path[1..];
    while !rest.is_empty() {
        let take = if rest.len() <= max {
            rest.len()
        } else {
            // Names are far shorter than PATH_MAX, so a piece always ends
            // at a separator.
            rest[..=max]
                .iter()
                .rposition(|&b| b == b'/')
                .filter(|&i| i > 0)
                .ok_or_else(|| io::Error::from_raw_os_error(libc::ENAMETOOLONG))?
        };
        let piece = CString::new(&rest[..take]).expect("paths contain no NUL");
        dir = open_dir_strict(Some(std::os::fd::AsFd::as_fd(&dir)), &piece)?;
        rest = &rest[take..];
        while let Some(r) = rest.strip_prefix(b"/") {
            rest = r;
        }
    }
    Ok(dir)
}

/// The space of a file system, in bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FsSpace {
    /// Its size.
    pub size: u64,
    /// The space available to the user: without what is reserved for the
    /// superuser.
    pub free: u64,
}

/// The space of the file system holding the open file `fd`.
///
/// Linux and other systems ask `fstatvfs`, in fragments. macOS and FreeBSD
/// ask `fstatfs`: macOS's `statvfs` counts blocks in 32 bits, which
/// overflow on large volumes, and FreeBSD's `statfs` keeps the space
/// available as a signed count, below zero once the superuser's reserve
/// is in use (then nothing is available).
#[allow(clippy::unnecessary_cast, clippy::useless_conversion)]
pub fn fs_space(fd: BorrowedFd<'_>) -> io::Result<FsSpace> {
    #[cfg(any(target_os = "macos", target_os = "freebsd"))]
    {
        let mut st = MaybeUninit::<libc::statfs>::uninit();
        // SAFETY: valid fd; st is written completely on success.
        cvt(unsafe { libc::fstatfs(fd.as_raw_fd(), st.as_mut_ptr()) })?;
        // SAFETY: fstatfs succeeded.
        let st = unsafe { st.assume_init() };
        let block = u64::from(st.f_bsize);
        Ok(FsSpace {
            size: u64::from(st.f_blocks) * block,
            free: u64::try_from(st.f_bavail).unwrap_or(0) * block,
        })
    }
    #[cfg(not(any(target_os = "macos", target_os = "freebsd")))]
    {
        let mut st = MaybeUninit::<libc::statvfs>::uninit();
        // SAFETY: valid fd; st is written completely on success.
        cvt(unsafe { libc::fstatvfs(fd.as_raw_fd(), st.as_mut_ptr()) })?;
        // SAFETY: fstatvfs succeeded.
        let st = unsafe { st.assume_init() };
        let fragment = st.f_frsize as u64;
        Ok(FsSpace {
            size: st.f_blocks as u64 * fragment,
            free: st.f_bavail as u64 * fragment,
        })
    }
}

/// Removes `name` from `dir`; directories are removed with `AT_REMOVEDIR`.
pub fn unlink_at(dir: BorrowedFd<'_>, name: &CStr, is_dir: bool) -> io::Result<()> {
    let flags = if is_dir { libc::AT_REMOVEDIR } else { 0 };
    // SAFETY: valid fd and NUL-terminated name.
    cvt(unsafe { libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), flags) }).map(drop)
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::AsFd;

    #[test]
    fn paths_through_symlinks_are_not_opened() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().canonicalize().unwrap();
        std::fs::create_dir_all(p.join("real/sub")).unwrap();
        std::os::unix::fs::symlink(p.join("real"), p.join("link")).unwrap();
        let path = |rel: &str| p.join(rel).as_os_str().as_encoded_bytes().to_vec();
        let ino = |fd: &OwnedFd| fstat(fd.as_fd()).unwrap().ino;
        let sub = open_dir_path(&path("real/sub")).unwrap();
        // A symlink in the middle or at the end is not followed.
        for through in ["link/sub", "link"] {
            let e = open_dir_path(&path(through)).unwrap_err();
            assert_eq!(e.raw_os_error(), Some(libc::ELOOP), "{through}");
        }
        // The same one component at a time (where openat2 is missing).
        let c = |rel: &str| CString::new(path(rel)).unwrap();
        assert_eq!(
            ino(&open_components(None, &c("real/sub")).unwrap()),
            ino(&sub)
        );
        // O_NOFOLLOW with O_DIRECTORY says ENOTDIR or ELOOP, by system.
        let refused = |e: io::Error| matches!(e.raw_os_error(), Some(libc::ELOOP | libc::ENOTDIR));
        assert!(refused(open_components(None, &c("link/sub")).unwrap_err()));
        let base = open_dir_path(&path("")).unwrap();
        let rel = open_components(Some(base.as_fd()), c"real/sub").unwrap();
        assert_eq!(ino(&rel), ino(&sub));
        assert!(open_components(Some(base.as_fd()), c"link/sub").is_err());
    }

    #[test]
    fn listing_and_stat_agree_with_std() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir(d.path().join("sub")).unwrap();
        std::fs::write(d.path().join("file"), vec![1u8; 10_000]).unwrap();
        std::os::unix::fs::symlink("file", d.path().join("link")).unwrap();
        let path = CString::new(d.path().as_os_str().as_encoded_bytes()).unwrap();
        let dir = open_dir(&path).unwrap();
        let mut list = list_dir(dir.as_fd()).unwrap();
        assert!(!list.incomplete);
        list.entries.sort_by(|a, b| a.name.cmp(&b.name));
        let names: Vec<&[u8]> = list.entries.iter().map(|e| e.name.to_bytes()).collect();
        assert_eq!(names, [b"file".as_slice(), b"link", b"sub"]);
        use std::os::unix::fs::MetadataExt;
        for e in &list.entries {
            let std_meta =
                std::fs::symlink_metadata(d.path().join(e.name.to_str().unwrap())).unwrap();
            assert_eq!(e.ino, std_meta.ino());
            let m = match e.meta {
                Some(m) => m,
                None => stat_at(dir.as_fd(), &e.name, false).unwrap(),
            };
            assert_eq!(m.ino, std_meta.ino());
            assert_eq!(m.dev, std_meta.dev());
            assert_eq!(m.size, std_meta.size());
            assert_eq!(m.blocks, std_meta.blocks());
            assert_eq!(u32::from(m.mode), std_meta.mode());
            assert_eq!(m.mtime, std_meta.mtime());
            assert_eq!(i64::from(m.mtime_nsec), std_meta.mtime_nsec());
            assert_eq!(m.nlink, std_meta.nlink());
        }
        let followed = stat_at(dir.as_fd(), c"link", true).unwrap();
        assert_eq!(followed.kind, Kind::File);
        assert_eq!(followed.size, 10_000);
        let root = fstat(dir.as_fd()).unwrap();
        assert_eq!(root.kind, Kind::Dir);
    }

    /// The size and the space available, in KiB, as `df` reports them.
    fn df_kib(dir: &str) -> (u64, u64) {
        let out = std::process::Command::new("df")
            .args(["-P", "-k", dir])
            .output()
            .unwrap();
        assert!(out.status.success(), "df {dir}: {out:?}");
        let text = String::from_utf8(out.stdout).unwrap();
        let fields: Vec<&str> = text.lines().nth(1).unwrap().split_whitespace().collect();
        let available: i64 = fields[3].parse().unwrap();
        (fields[1].parse().unwrap(), available.max(0) as u64)
    }

    #[test]
    fn file_system_space_agrees_with_df() {
        let d = tempfile::tempdir().unwrap();
        let temp = d.path().to_str().unwrap().to_owned();
        for dir in [temp.as_str(), "/dev", "/"] {
            let fd = open_dir(&CString::new(dir).unwrap()).unwrap();
            let space = fs_space(fd.as_fd()).unwrap();
            let (size, free) = df_kib(dir);
            // df rounds parts of a KiB up.
            assert!(
                (space.size / 1024).abs_diff(size) <= 1,
                "{dir}: {space:?}, df {size} KiB"
            );
            // Others may write meanwhile.
            assert!(
                (space.free / 1024).abs_diff(free) <= 16 * 1024,
                "{dir}: {space:?}, df {free} KiB free"
            );
        }
    }

    #[test]
    fn large_directories_are_listed_completely() {
        let d = tempfile::tempdir().unwrap();
        for i in 0..5000 {
            std::fs::write(
                d.path().join(format!("a-rather-long-file-name-{i:05}")),
                b"",
            )
            .unwrap();
        }
        let path = CString::new(d.path().as_os_str().as_encoded_bytes()).unwrap();
        let dir = open_dir(&path).unwrap();
        let list = list_dir(dir.as_fd()).unwrap();
        assert_eq!(list.entries.len(), 5000);
        let mut names: Vec<_> = list.entries.iter().map(|e| e.name.clone()).collect();
        names.sort();
        names.dedup();
        assert_eq!(names.len(), 5000);
    }

    #[test]
    fn long_paths_are_opened_in_pieces() {
        let d = tempfile::tempdir().unwrap();
        // Directories are opened by canonical path, which has no symlinks.
        let p = d.path().canonicalize().unwrap();
        let mut path = p.clone();
        // 30 levels of 200-byte names: beyond PATH_MAX.
        let name = "n".repeat(200);
        let base = CString::new(p.as_os_str().as_encoded_bytes()).unwrap();
        let mut fd = open_dir(&base).unwrap();
        let cname = CString::new(name.clone()).unwrap();
        for _ in 0..30 {
            // SAFETY: valid fd and name.
            assert_eq!(
                unsafe { libc::mkdirat(fd.as_raw_fd(), cname.as_ptr(), 0o755) },
                0
            );
            fd = open_dir_at(fd.as_fd(), &cname).unwrap();
            path.push(&name);
        }
        let bytes = path.as_os_str().as_encoded_bytes();
        assert!(bytes.len() > libc::PATH_MAX as usize);
        let opened = open_dir_path(bytes).unwrap();
        assert_eq!(
            fstat(opened.as_fd()).unwrap().ino,
            fstat(fd.as_fd()).unwrap().ino
        );
        // Reached through a symlink, the same long path is refused.
        let link = p.join("link");
        std::os::unix::fs::symlink(p.join(&name), &link).unwrap();
        let mut through = link.clone();
        for _ in 1..30 {
            through.push(&name);
        }
        let e = open_dir_path(through.as_os_str().as_encoded_bytes()).unwrap_err();
        assert_eq!(e.raw_os_error(), Some(libc::ELOOP));
        std::fs::remove_file(&link).unwrap();
        // Clean up from the deepest level upwards.
        let mut dirs = vec![open_dir(&base).unwrap()];
        for _ in 0..29 {
            let next = open_dir_at(dirs.last().unwrap().as_fd(), &cname).unwrap();
            dirs.push(next);
        }
        while let Some(parent) = dirs.pop() {
            unlink_at(parent.as_fd(), &cname, true).unwrap();
        }
    }
}
