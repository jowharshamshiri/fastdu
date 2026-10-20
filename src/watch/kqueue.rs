//! kqueue (FreeBSD): one open descriptor per watched directory (see
//! [`super::around`]). It reports changes to a directory's entries, not
//! files growing in place inside it; those show up when the directory is
//! read again (the background pass).

use std::collections::HashMap;
use std::ffi::CStr;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

use super::around::{Added, Around, Event, PerDir};
use crate::sys;

/// What is reported about a watched directory.
const NOTES: u32 = libc::NOTE_WRITE
    | libc::NOTE_EXTEND
    | libc::NOTE_ATTRIB
    | libc::NOTE_LINK
    | libc::NOTE_DELETE
    | libc::NOTE_RENAME
    | libc::NOTE_REVOKE;

/// The directory itself went away (or its file system).
const GONE: u32 = libc::NOTE_DELETE | libc::NOTE_RENAME | libc::NOTE_REVOKE;

/// Every watch holds a descriptor: fastdu takes at most this share of its
/// descriptor limit for watching, within the bounds below.
const SHARE: u64 = 8;
const MIN_BUDGET: u64 = 64;
const MAX_BUDGET: u64 = 8192;

/// Events taken per call.
const BATCH: usize = 64;

pub struct Kqueue {
    kq: OwnedFd,
    /// The watched directories, by descriptor.
    dirs: HashMap<i32, OwnedFd>,
}

/// Starts watching with kqueue.
pub fn start() -> io::Result<Around<Kqueue>> {
    // SAFETY: plain system call.
    let kq = unsafe { libc::kqueue() };
    if kq < 0 {
        return Err(io::Error::last_os_error());
    }
    let kqueue = Kqueue {
        // SAFETY: a new descriptor that nothing else owns.
        kq: unsafe { OwnedFd::from_raw_fd(kq) },
        dirs: HashMap::new(),
    };
    let budget = (sys::nofile_limit() / SHARE).clamp(MIN_BUDGET, MAX_BUDGET);
    Ok(Around::new(kqueue, budget as usize))
}

fn no_time() -> libc::timespec {
    libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    }
}

impl PerDir for Kqueue {
    type Key = i32;
    const DESCRIPTION: &'static str = "entries around this directory (kqueue)";

    fn add(&mut self, path: &CStr) -> io::Result<Added<i32>> {
        // SAFETY: valid NUL-terminated path.
        let fd = unsafe {
            libc::open(
                path.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC | libc::O_NOFOLLOW,
            )
        };
        if fd < 0 {
            let e = sys::symlink_refused(io::Error::last_os_error());
            return match e.raw_os_error() {
                Some(libc::EMFILE | libc::ENFILE) => Ok(Added::Exhausted),
                Some(
                    libc::ENOENT | libc::ENOTDIR | libc::EACCES | libc::ENAMETOOLONG | libc::ELOOP,
                ) => Ok(Added::Skipped),
                _ => Err(e),
            };
        }
        // SAFETY: a new descriptor that nothing else owns.
        let dir = unsafe { OwnedFd::from_raw_fd(fd) };
        // SAFETY: kevent is plain data; the fields that matter are set.
        let mut change: libc::kevent = unsafe { std::mem::zeroed() };
        change.ident = fd as libc::uintptr_t;
        change.filter = libc::EVFILT_VNODE;
        change.flags = libc::EV_ADD | libc::EV_CLEAR;
        change.fflags = NOTES;
        let timeout = no_time();
        // SAFETY: valid queue and one change record; no events are taken.
        let r = unsafe {
            libc::kevent(
                self.kq.as_raw_fd(),
                &change,
                1,
                std::ptr::null_mut(),
                0,
                &timeout,
            )
        };
        if r < 0 {
            return Err(io::Error::last_os_error());
        }
        self.dirs.insert(fd, dir);
        Ok(Added::Watching(fd))
    }

    fn remove(&mut self, fd: i32) -> io::Result<()> {
        // Closing the descriptor ends its watch.
        self.dirs.remove(&fd);
        Ok(())
    }

    fn read(&mut self, out: &mut Vec<Event<i32>>) -> io::Result<()> {
        // SAFETY: kevent is plain data.
        let mut events: [libc::kevent; BATCH] = unsafe { std::mem::zeroed() };
        let timeout = no_time();
        loop {
            // SAFETY: valid queue and room for BATCH events.
            let n = unsafe {
                libc::kevent(
                    self.kq.as_raw_fd(),
                    std::ptr::null(),
                    0,
                    events.as_mut_ptr(),
                    BATCH as libc::c_int,
                    &timeout,
                )
            };
            if n < 0 {
                let e = io::Error::last_os_error();
                if e.raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                return Err(e);
            }
            for ev in &events[..n as usize] {
                let fd = ev.ident as i32;
                if ev.flags & libc::EV_ERROR != 0 {
                    return Err(io::Error::from_raw_os_error(ev.data as i32));
                }
                if ev.fflags & GONE != 0 {
                    out.push(Event::SelfGone(fd));
                    out.push(Event::Ended(fd));
                    self.dirs.remove(&fd);
                } else {
                    out.push(Event::Changed(fd));
                }
            }
            if (n as usize) < BATCH {
                return Ok(());
            }
        }
    }
}
