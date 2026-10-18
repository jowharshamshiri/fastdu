//! Exclude patterns (`--exclude`, `-X`) and cache directory tags.

use std::ffi::{CStr, CString};
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read};
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::path::Path;

/// A list of shell glob patterns, matched with `fnmatch(3)` (flags 0, so `*`
/// also matches `/`).
#[derive(Clone, Debug, Default)]
pub struct Excludes {
    patterns: Vec<CString>,
}

#[derive(Debug)]
pub enum ExcludeFileError {
    Io(io::Error),
    NulByte { line: usize },
}

impl std::fmt::Display for ExcludeFileError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ExcludeFileError::Io(e) => write!(f, "{}", crate::errors::strerror(e)),
            ExcludeFileError::NulByte { line } => {
                write!(f, "line {line} contains a NUL byte")
            }
        }
    }
}

impl Excludes {
    pub fn is_empty(&self) -> bool {
        self.patterns.is_empty()
    }

    /// The patterns, in the order they were added.
    pub fn patterns(&self) -> impl Iterator<Item = &[u8]> {
        self.patterns.iter().map(|p| p.as_bytes())
    }

    /// Adds one pattern. Command line arguments cannot contain NUL bytes.
    pub fn add(&mut self, pattern: &[u8]) {
        self.patterns
            .push(CString::new(pattern).expect("pattern from argv contains NUL"));
    }

    /// Adds every non-empty line of a file as a pattern. Trailing CR/LF
    /// characters are stripped.
    pub fn add_file(&mut self, path: &Path) -> Result<(), ExcludeFileError> {
        let file = File::open(path).map_err(ExcludeFileError::Io)?;
        self.add_lines(BufReader::new(file))
    }

    fn add_lines(&mut self, reader: impl Read) -> Result<(), ExcludeFileError> {
        let mut reader = BufReader::new(reader);
        let mut line = Vec::new();
        let mut number = 0;
        loop {
            line.clear();
            if reader
                .read_until(b'\n', &mut line)
                .map_err(ExcludeFileError::Io)?
                == 0
            {
                return Ok(());
            }
            number += 1;
            while matches!(line.last(), Some(b'\n' | b'\r')) {
                line.pop();
            }
            if line.is_empty() {
                continue;
            }
            let pattern = CString::new(line.as_slice())
                .map_err(|_| ExcludeFileError::NulByte { line: number })?;
            self.patterns.push(pattern);
        }
    }

    /// Whether a full path matches any pattern, either as a whole or from the
    /// start of any of its path components.
    pub fn matches(&self, path: &[u8]) -> bool {
        if self.patterns.is_empty() {
            return false;
        }
        let Ok(cpath) = CString::new(path) else {
            // File system paths never contain NUL bytes.
            unreachable!("path contains a NUL byte");
        };
        let bytes = cpath.as_bytes_with_nul();
        self.patterns.iter().any(|pat| {
            fnmatch(pat, &cpath)
                || bytes.windows(2).enumerate().any(|(i, w)| {
                    w[0] == b'/'
                        && w[1] != b'/'
                        && fnmatch(
                            pat,
                            CStr::from_bytes_with_nul(&bytes[i + 1..])
                                .expect("suffix is terminated"),
                        )
                })
        })
    }
}

fn fnmatch(pattern: &CStr, s: &CStr) -> bool {
    // SAFETY: both arguments are valid NUL-terminated strings.
    unsafe { libc::fnmatch(pattern.as_ptr(), s.as_ptr(), 0) == 0 }
}

const CACHEDIR_TAG_SIGNATURE: &[u8] = b"Signature: 8a477f597d28d172789f06886806bc55";

/// Whether the directory `name` (relative to `parent`) contains a valid
/// `CACHEDIR.TAG` file. Unreadable tags do not count.
pub fn has_cachedir_tag(parent: BorrowedFd<'_>, name: &CStr) -> bool {
    let mut path = name.to_bytes().to_vec();
    path.extend_from_slice(b"/CACHEDIR.TAG");
    tag_at(parent, &CString::new(path).expect("name contains no NUL"))
}

/// Whether the open directory `dir` itself contains a valid tag.
pub fn contains_cachedir_tag(dir: BorrowedFd<'_>) -> bool {
    tag_at(dir, c"CACHEDIR.TAG")
}

fn tag_at(dir: BorrowedFd<'_>, path: &CStr) -> bool {
    // SAFETY: openat with a valid directory fd and NUL-terminated path; the
    // returned descriptor is owned by the OwnedFd.
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            path.as_ptr(),
            libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOCTTY,
        )
    };
    if fd < 0 {
        return false;
    }
    // SAFETY: fd is a freshly opened, valid descriptor we exclusively own.
    let mut file = File::from(unsafe { OwnedFd::from_raw_fd(fd) });
    let mut buf = [0u8; CACHEDIR_TAG_SIGNATURE.len()];
    file.read_exact(&mut buf).is_ok() && buf == CACHEDIR_TAG_SIGNATURE
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(patterns: &[&str]) -> Excludes {
        let mut e = Excludes::default();
        for p in patterns {
            e.add(p.as_bytes());
        }
        e
    }

    #[test]
    fn matches_whole_path_or_any_trailing_component_sequence() {
        let e = set(&["*.o", "build"]);
        assert!(e.matches(b"/src/main.o"));
        assert!(e.matches(b"/home/u/build"));
        assert!(!e.matches(b"/home/u/build2"));
        assert!(!e.matches(b"/home/u/rebuild"));
        // `build` only matches a component sequence that ends the path.
        assert!(!e.matches(b"/home/build/x"));
    }

    #[test]
    fn star_crosses_slashes() {
        let e = set(&["home/*/cache"]);
        assert!(e.matches(b"/home/u/cache"));
        assert!(e.matches(b"/home/u/v/cache"));
        assert!(!e.matches(b"/home/u/cachex"));
    }

    #[test]
    fn absolute_patterns_match_from_root() {
        let e = set(&["/tmp/*"]);
        assert!(e.matches(b"/tmp/a"));
        assert!(!e.matches(b"/var/tmp/a"));
    }

    #[test]
    fn exclude_file_lines() {
        let mut e = Excludes::default();
        e.add_lines(&b"*.tmp\r\n\n\nnode_modules\nlast"[..])
            .unwrap();
        assert_eq!(e.patterns.len(), 3);
        assert!(e.matches(b"/p/node_modules"));
        assert!(e.matches(b"/p/x.tmp"));
        assert!(e.matches(b"/p/last"));
    }

    #[test]
    fn exclude_file_with_nul_is_rejected() {
        let mut e = Excludes::default();
        let err = e.add_lines(&b"ok\nb\0ad\n"[..]).unwrap_err();
        assert!(matches!(err, ExcludeFileError::NulByte { line: 2 }));
    }
}
