//! Portable directory listing with `readdir`.

use std::ffi::CStr;
use std::io;
use std::os::fd::{AsRawFd, BorrowedFd};

use super::{DirEntries, RawEntry, owned};

fn errno_location() -> *mut libc::c_int {
    // SAFETY: always returns the calling thread's errno slot.
    unsafe { libc::__error() }
}

pub fn list_dir(dir: BorrowedFd<'_>) -> io::Result<DirEntries> {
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

    let mut entries = Vec::new();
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
        entries.push(RawEntry {
            name: name.to_owned(),
            // SAFETY: entry is valid until the next readdir call.
            ino: unsafe { (*entry).d_fileno } as u64,
            meta: None,
            error: false,
        });
    }
    // SAFETY: stream is valid and not used afterwards.
    if unsafe { libc::closedir(stream) } != 0 {
        incomplete = true;
    }
    Ok(DirEntries {
        entries,
        incomplete,
    })
}
