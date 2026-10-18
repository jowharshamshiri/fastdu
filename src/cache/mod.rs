//! The persistent scan cache and the binary scan format.

pub mod format;
pub mod store;

use std::fs::File;
use std::io::{self, BufReader};

use crate::scan::{Cancel, Item, Outcome, Output};

pub use store::{CacheDir, Found};

/// Passes on only the subtree at `target` (a full path) of a depth-first
/// item stream, with the subtree's top-level item named by its full path.
pub struct Subtree<'a> {
    target: &'a [u8],
    inner: &'a mut dyn Output,
    path: Vec<u8>,
    /// Length of `path` before each open directory's name was appended.
    open: Vec<usize>,
    /// After a file, the length to cut `path` back to at the next event.
    after_file: Option<usize>,
    /// Depth of `open` at which the target directory was entered.
    inside: Option<usize>,
}

impl<'a> Subtree<'a> {
    pub fn new(target: &'a [u8], inner: &'a mut dyn Output) -> Subtree<'a> {
        Subtree {
            target,
            inner,
            path: Vec::new(),
            open: Vec::new(),
            after_file: None,
            inside: None,
        }
    }
}

impl Output for Subtree<'_> {
    fn item(&mut self, mut item: Item) -> io::Result<()> {
        if let Some(len) = self.after_file.take() {
            self.path.truncate(len);
        }
        let before = self.path.len();
        if self.open.is_empty() {
            self.path.clone_from(&item.name.to_vec());
        } else {
            if self.path != b"/" {
                self.path.push(b'/');
            }
            self.path.extend_from_slice(&item.name);
        }
        let is_dir = item.flags.contains(crate::model::Flags::DIR);
        if is_dir {
            self.open.push(before);
        } else {
            self.after_file = Some(before);
        }
        match self.inside {
            Some(_) => self.inner.item(item),
            None if is_dir && self.path == self.target => {
                self.inside = Some(self.open.len());
                item.name = self.target.into();
                self.inner.item(item)
            }
            None => Ok(()),
        }
    }

    fn leave(&mut self) -> io::Result<()> {
        self.after_file = None;
        let depth = self.open.len();
        let before = self.open.pop().expect("leave without an open directory");
        self.path.truncate(before);
        match self.inside {
            Some(d) if d == depth => {
                self.inside = None;
                self.inner.leave()
            }
            Some(_) => self.inner.leave(),
            None => Ok(()),
        }
    }

    fn progress(&mut self, current: &[u8], last_error: Option<&[u8]>) {
        if self.inside.is_some() {
            self.inner.progress(current, last_error);
        }
    }

    fn flush(&mut self, current: &[u8], last_error: Option<&[u8]>) {
        self.inner.flush(current, last_error);
    }
}

/// Reads cached data (the whole cache, or the subtree it was found for)
/// and writes its items to `out`. A subtree that is not in the cache
/// produces no items.
pub fn load(found: &Found, cancel: &Cancel, out: &mut dyn Output) -> Outcome {
    let name = found.path.as_os_str().as_encoded_bytes();
    let file = match File::open(&found.path) {
        Ok(f) => f,
        Err(e) => {
            return Outcome::Failed {
                path: name.to_vec(),
                message: format!("Can't read cache: {}", crate::errors::strerror(&e)),
            };
        }
    };
    let reader = BufReader::with_capacity(256 * 1024, file);
    match &found.subtree {
        None => format::import(reader, name, cancel, out),
        Some(target) => {
            let mut sub = Subtree::new(target, out);
            format::import(reader, name, cancel, &mut sub)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Flags;

    #[derive(Default)]
    struct Names(Vec<String>);

    impl Output for Names {
        fn item(&mut self, item: Item) -> io::Result<()> {
            self.0
                .push(String::from_utf8_lossy(&item.name).into_owned());
            Ok(())
        }
        fn leave(&mut self) -> io::Result<()> {
            self.0.push("-".to_owned());
            Ok(())
        }
        fn progress(&mut self, _: &[u8], _: Option<&[u8]>) {}
        fn flush(&mut self, _: &[u8], _: Option<&[u8]>) {}
    }

    fn feed(out: &mut dyn Output, events: &[(&str, bool)]) {
        for &(name, dir) in events {
            if name == "-" {
                out.leave().unwrap();
            } else {
                let flags = if dir { Flags::DIR } else { Flags::FILE };
                out.item(Item {
                    flags,
                    ..Item::blank(name.as_bytes().into())
                })
                .unwrap();
            }
        }
    }

    const STREAM: &[(&str, bool)] = &[
        ("/r", true),
        ("x", false),
        ("a", true),
        ("f", false),
        ("b", true),
        ("g", false),
        ("-", false),
        ("-", false),
        ("a2", true),
        ("-", false),
        ("-", false),
    ];

    #[test]
    fn subtrees_are_cut_out_with_their_full_path() {
        let mut names = Names::default();
        feed(&mut Subtree::new(b"/r/a", &mut names), STREAM);
        assert_eq!(names.0, ["/r/a", "f", "b", "g", "-", "-"]);

        let mut names = Names::default();
        feed(&mut Subtree::new(b"/r/a/b", &mut names), STREAM);
        assert_eq!(names.0, ["/r/a/b", "g", "-"]);

        // A prefix of a name is not a match, and files are not directories.
        let mut names = Names::default();
        feed(&mut Subtree::new(b"/r/a2", &mut names), STREAM);
        assert_eq!(names.0, ["/r/a2", "-"]);
        let mut names = Names::default();
        feed(&mut Subtree::new(b"/r/x", &mut names), STREAM);
        assert!(names.0.is_empty());
    }
}
