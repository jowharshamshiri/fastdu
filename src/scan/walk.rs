//! Live filesystem scanning.

use std::ffi::{CStr, CString};
use std::io;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use super::exclude::has_cachedir_tag;
use super::{Flow, Host, Item, Outcome, Progress, ScanOptions};
use crate::errors::strerror;
use crate::model::{Ext, Flags};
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

/// Why a walk stopped before completing.
enum Stop {
    Aborted,
    Failed(String),
    Ui(io::Error),
}

type Walk = Result<(), Stop>;

struct Walker<'a> {
    opts: &'a ScanOptions,
    host: &'a mut dyn Host,
    root_dev: u64,
    /// Full path of the current item.
    path: Vec<u8>,
    last_error: Option<Vec<u8>>,
}

/// The fields of an item, filled in step by step.
struct Entry {
    flags: Flags,
    size: u64,
    asize: u64,
    ino: u64,
    dev: u64,
    ext: Option<Ext>,
}

impl Entry {
    fn new() -> Entry {
        Entry {
            flags: Flags::NONE,
            size: 0,
            asize: 0,
            ino: 0,
            dev: 0,
            ext: None,
        }
    }

    fn item<'n>(&self, name: &'n [u8]) -> Item<'n> {
        Item {
            name,
            flags: self.flags,
            size: self.size,
            asize: self.asize,
            ino: self.ino,
            dev: self.dev,
            ext: self.ext,
        }
    }
}

/// The device number as an unsigned value. `dev_t` is signed on some
/// platforms; the bit pattern is kept, as the number is only an identifier.
#[allow(clippy::unnecessary_cast)]
fn dev_of(st: &libc::stat) -> u64 {
    st.st_dev as u64
}

/// The file mode, which always fits in 16 bits; `mode_t` is wider on some
/// platforms.
#[allow(clippy::unnecessary_cast)]
fn mode_of(st: &libc::stat) -> u16 {
    st.st_mode as u16
}

fn is_dir_mode(st: &libc::stat) -> bool {
    st.st_mode & libc::S_IFMT == libc::S_IFDIR
}

/// Scans the directory at `path` and reports everything below it to `host`.
/// An `Err` means the host's user interface failed.
pub fn scan(path: &Path, opts: &ScanOptions, host: &mut dyn Host) -> io::Result<Outcome> {
    let mut walker = Walker {
        opts,
        host,
        root_dev: 0,
        path: path.as_os_str().as_bytes().to_vec(),
        last_error: None,
    };
    match walker.root(path) {
        Ok(()) => Ok(Outcome::Complete),
        Err(Stop::Aborted) => Ok(Outcome::Aborted),
        Err(Stop::Failed(message)) => Ok(Outcome::Failed {
            path: walker.path,
            message,
        }),
        Err(Stop::Ui(e)) => Err(e),
    }
}

fn output_error(e: io::Error) -> Stop {
    Stop::Failed(format!("Output error: {}", strerror(&e)))
}

impl Walker<'_> {
    fn root(&mut self, path: &Path) -> Walk {
        let real = std::fs::canonicalize(path)
            .map_err(|e| Stop::Failed(format!("Error obtaining full path: {}", strerror(&e))))?;
        self.path = real.as_os_str().as_bytes().to_vec();
        let cpath = CString::new(self.path.clone()).expect("path contains no NUL");
        let dir = sys::open_dir(&cpath)
            .map_err(|e| Stop::Failed(format!("Error changing directory: {}", strerror(&e))))?;
        let st = sys::fstat(dir.as_fd()).map_err(|e| {
            Stop::Failed(format!(
                "Error obtaining directory information: {}",
                strerror(&e)
            ))
        })?;
        if !is_dir_mode(&st) {
            return Err(Stop::Failed("Not a directory".to_owned()));
        }
        let names = sys::read_names(dir.as_fd())
            .map_err(|e| Stop::Failed(format!("Error reading directory: {}", strerror(&e))))?;

        self.root_dev = dev_of(&st);
        let mut entry = Entry::new();
        if names.incomplete {
            entry.flags.insert(Flags::ERR);
        }
        self.apply_stat(&mut entry, &st);
        let name = self.path.clone();
        self.host.item(&entry.item(&name)).map_err(output_error)?;
        self.walk(dir.as_fd(), names.names)?;
        self.host.leave().map_err(output_error)
    }

    /// Fills in everything that follows from a successful stat call.
    fn apply_stat(&self, e: &mut Entry, st: &libc::stat) {
        e.ino = st.st_ino;
        e.dev = dev_of(st);
        let kind = st.st_mode & libc::S_IFMT;
        if kind == libc::S_IFREG {
            e.flags.insert(Flags::FILE);
        } else if kind == libc::S_IFDIR {
            e.flags.insert(Flags::DIR);
        }
        if kind != libc::S_IFDIR && st.st_nlink > 1 {
            e.flags.insert(Flags::HLNKC);
        }
        if self.opts.same_fs && e.dev != self.root_dev {
            e.flags.insert(Flags::OTHFS);
        }
        if !e.flags.intersects(Flags::EXCLUDED_ANY) {
            e.size = (st.st_blocks as u64).saturating_mul(BLOCK_SIZE);
            e.asize = st.st_size as u64;
        }
        e.ext = Some(Ext {
            // The export format only knows non-negative timestamps; times
            // before the epoch are stored as the epoch.
            mtime: u64::try_from(st.st_mtime).unwrap_or(0),
            uid: st.st_uid,
            gid: st.st_gid,
            mode: mode_of(st),
        });
    }

    fn record_error(&mut self, e: &mut Entry) {
        e.flags.insert(Flags::ERR);
        self.last_error = Some(self.path.clone());
    }

    fn walk(&mut self, dir: BorrowedFd<'_>, names: Vec<CString>) -> Walk {
        for name in names {
            let len = self.path.len();
            if self.path != b"/" {
                self.path.push(b'/');
            }
            self.path.extend_from_slice(name.to_bytes());
            let result = self.item(dir, &name);
            self.path.truncate(len);
            result?;
        }
        Ok(())
    }

    fn item(&mut self, dir: BorrowedFd<'_>, name: &CStr) -> Walk {
        let mut e = Entry::new();
        if self.opts.excludes.matches(&self.path) {
            e.flags.insert(Flags::EXL);
        }

        let mut st = None;
        if !e.flags.contains(Flags::EXL) {
            match sys::stat_at(dir, name, false) {
                Ok(s) => st = Some(s),
                Err(_) => self.record_error(&mut e),
            }
        }

        if let Some(s) = &st
            && self.opts.exclude_kernfs
            && is_dir_mode(s)
        {
            match self.is_kernfs(dir, name) {
                Ok(true) => e.flags.insert(Flags::KERNFS),
                Ok(false) => {}
                Err(_) => self.record_error(&mut e),
            }
        }
        if self.opts.exclude_firmlinks && !e.flags.intersects(Flags::ERR | Flags::EXL) {
            match self.is_firmlink() {
                Ok(true) => e.flags.insert(Flags::FRMLNK),
                Ok(false) => {}
                Err(_) => self.record_error(&mut e),
            }
        }

        if let Some(s) = st.filter(|_| !e.flags.intersects(Flags::ERR | Flags::EXL)) {
            let target = (self.opts.follow_symlinks && s.st_mode & libc::S_IFMT == libc::S_IFLNK)
                .then(|| sys::stat_at(dir, name, true).ok())
                .flatten()
                .filter(|t| !is_dir_mode(t));
            self.apply_stat(&mut e, target.as_ref().unwrap_or(&s));
        }

        let skip = Flags::ERR | Flags::EXCLUDED_ANY;
        if self.opts.exclude_caches
            && e.flags.contains(Flags::DIR)
            && !e.flags.intersects(skip)
            && has_cachedir_tag(dir, name)
        {
            e.flags.insert(Flags::EXL);
            e.size = 0;
            e.asize = 0;
        }

        if e.flags.contains(Flags::DIR) && !e.flags.intersects(skip) {
            self.descend(dir, name, e)?;
        } else {
            self.host
                .item(&e.item(name.to_bytes()))
                .map_err(output_error)?;
            if e.flags.contains(Flags::DIR) {
                self.host.leave().map_err(output_error)?;
            }
        }
        self.tick()
    }

    fn descend(&mut self, dir: BorrowedFd<'_>, name: &CStr, mut e: Entry) -> Walk {
        let opened: io::Result<(OwnedFd, sys::DirNames)> = sys::open_dir_at(dir, name)
            .and_then(|fd| sys::read_names(fd.as_fd()).map(|names| (fd, names)));
        match opened {
            Ok((fd, names)) => {
                if names.incomplete {
                    self.record_error(&mut e);
                }
                self.host
                    .item(&e.item(name.to_bytes()))
                    .map_err(output_error)?;
                self.walk(fd.as_fd(), names.names)?;
            }
            Err(_) => {
                self.record_error(&mut e);
                self.host
                    .item(&e.item(name.to_bytes()))
                    .map_err(output_error)?;
            }
        }
        self.host.leave().map_err(output_error)
    }

    fn tick(&mut self) -> Walk {
        let progress = Progress {
            current: &self.path,
            last_error: self.last_error.as_deref(),
        };
        match self.host.tick(&progress) {
            Ok(Flow::Continue) => Ok(()),
            Ok(Flow::Abort) => Err(Stop::Aborted),
            Err(e) => Err(Stop::Ui(e)),
        }
    }

    #[cfg(target_os = "linux")]
    fn is_kernfs(&self, dir: BorrowedFd<'_>, name: &CStr) -> io::Result<bool> {
        Ok(KERNFS_MAGICS.contains(&sys::fs_magic_at(dir, name)?))
    }

    #[cfg(not(target_os = "linux"))]
    fn is_kernfs(&self, _dir: BorrowedFd<'_>, _name: &CStr) -> io::Result<bool> {
        unreachable!("--exclude-kernfs is rejected on this platform")
    }

    #[cfg(target_os = "macos")]
    fn is_firmlink(&self) -> io::Result<bool> {
        let path = CString::new(self.path.clone()).expect("path contains no NUL");
        sys::is_firmlink(&path)
    }

    #[cfg(not(target_os = "macos"))]
    fn is_firmlink(&self) -> io::Result<bool> {
        unreachable!("--exclude-firmlinks is rejected on this platform")
    }
}
