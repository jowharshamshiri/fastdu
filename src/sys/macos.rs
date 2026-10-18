//! macOS: `getattrlistbulk`, which returns names and attributes of many
//! entries per call, and firmlink detection.

use std::cell::RefCell;
use std::ffi::CStr;
use std::io;
use std::mem::MaybeUninit;
use std::os::fd::{AsRawFd, BorrowedFd};

use super::attrbulk::{self, BadRecord};
use super::{DirEntries, cvt};

/// Size of the per-thread attribute buffer; larger buffers bring no gain.
const BULK_BUFFER: usize = 128 * 1024;

thread_local! {
    /// 8-byte aligned.
    static BULK_BUF: RefCell<Vec<u64>> = RefCell::new(vec![0; BULK_BUFFER / 8]);
}

/// Lists the directory with its entries' attributes; directories are left
/// for a separate stat call.
pub fn list_dir(dir: BorrowedFd<'_>) -> io::Result<DirEntries> {
    let mut list = libc::attrlist {
        bitmapcount: libc::ATTR_BIT_MAP_COUNT,
        reserved: 0,
        commonattr: attrbulk::COMMON,
        volattr: 0,
        dirattr: 0,
        fileattr: attrbulk::FILE,
        forkattr: 0,
    };
    BULK_BUF.with_borrow_mut(|buf| {
        let mut entries = Vec::new();
        let mut incomplete = false;
        let mut first = true;
        loop {
            // SAFETY: list describes the requested attributes and the buffer
            // is valid for BULK_BUFFER bytes.
            let count = unsafe {
                libc::getattrlistbulk(
                    dir.as_raw_fd(),
                    (&mut list as *mut libc::attrlist).cast(),
                    buf.as_mut_ptr().cast(),
                    BULK_BUFFER,
                    0,
                )
            };
            if count < 0 {
                let e = io::Error::last_os_error();
                if first {
                    return Err(e);
                }
                incomplete = true;
                break;
            }
            first = false;
            if count == 0 {
                break;
            }
            // SAFETY: the kernel filled the buffer with `count` records.
            let bytes =
                unsafe { std::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), BULK_BUFFER) };
            let mut off = 0;
            for _ in 0..count {
                let (entry, used) =
                    attrbulk::decode(&bytes[off..]).unwrap_or_else(|BadRecord(why)| {
                        panic!("unexpected getattrlistbulk record: {why}")
                    });
                off += used;
                entries.extend(entry);
            }
        }
        Ok(DirEntries {
            entries,
            incomplete,
        })
    })
}

/// Whether `path` is reached through a firmlink, i.e. its path without
/// firmlinks differs from `path` itself.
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
