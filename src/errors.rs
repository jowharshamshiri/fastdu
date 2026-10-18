//! Error text helpers.

use std::ffi::CStr;
use std::io;

/// The C library's description of an error number, e.g. `No such file or
/// directory`.
pub fn errno_str(code: i32) -> String {
    let mut buf = [0 as libc::c_char; 256];
    // SAFETY: strerror_r (XSI) writes a NUL-terminated message into `buf`,
    // never more than `buf.len()` bytes.
    let rc = unsafe { libc::strerror_r(code, buf.as_mut_ptr(), buf.len()) };
    if rc != 0 {
        return format!("Unknown error {code}");
    }
    // SAFETY: on success the buffer holds a NUL-terminated string.
    unsafe { CStr::from_ptr(buf.as_ptr()) }
        .to_string_lossy()
        .into_owned()
}

/// Describes an I/O error the way the C library would for OS errors.
pub fn strerror(e: &io::Error) -> String {
    match e.raw_os_error() {
        Some(code) => errno_str(code),
        None => e.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn os_errors_have_no_rust_suffix() {
        let e = io::Error::from_raw_os_error(libc::ENOENT);
        assert_eq!(strerror(&e), "No such file or directory");
    }
}
