//! Where caches live: one file per scanned directory and set of scan
//! options, in the user's cache directory.

use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use super::format::{self, Header};
use crate::cli::CacheChoice;
use crate::errors::strerror;
use crate::scan::Fnv;

/// How many cache files are kept; the least recently written go first.
const KEEP: usize = 16;

const SUFFIX: &str = "fdu";

/// The directory holding the cache files.
#[derive(Clone, Debug)]
pub struct CacheDir {
    dir: PathBuf,
}

/// A cache file that can provide the data of a directory.
#[derive(Debug, PartialEq, Eq)]
pub struct Found {
    pub path: PathBuf,
    pub header: Header,
    /// The directory wanted, when the cache is for one of its ancestors.
    pub subtree: Option<Vec<u8>>,
}

impl CacheDir {
    /// The cache directory for the user's choice, `None` when caching is
    /// off. Without an explicit directory, `$XDG_CACHE_HOME/fastdu` or
    /// `~/.cache/fastdu` is used; if neither variable is set the location is
    /// unknown, which is an error rather than a silent "no cache".
    pub fn locate(choice: &CacheChoice) -> Result<Option<CacheDir>, String> {
        let dir = match choice {
            CacheChoice::Off => return Ok(None),
            CacheChoice::Dir(d) => d.clone(),
            CacheChoice::Default => {
                let xdg = std::env::var_os("XDG_CACHE_HOME")
                    .map(PathBuf::from)
                    .filter(|p| p.is_absolute());
                let base = match xdg {
                    Some(p) => p,
                    None => match std::env::var_os("HOME").map(PathBuf::from) {
                        Some(home) if home.is_absolute() => home.join(".cache"),
                        _ => {
                            return Err("Cannot locate the cache directory: neither \
                                 XDG_CACHE_HOME nor HOME is set (use --cache-dir or --no-cache)"
                                .to_owned());
                        }
                    },
                };
                base.join("fastdu")
            }
        };
        Ok(Some(CacheDir { dir }))
    }

    pub fn path(&self) -> &Path {
        &self.dir
    }

    /// The file for the data of directory `root` scanned with options
    /// `fingerprint`.
    pub fn file_for(&self, root: &[u8], fingerprint: u64) -> PathBuf {
        let mut h = Fnv::default();
        h.write(root);
        h.write(&fingerprint.to_le_bytes());
        self.dir.join(format!("{:016x}.{SUFFIX}", h.0))
    }

    /// Reads the header of a cache file; `None` when the file does not exist.
    fn header_of(path: &Path) -> Result<Option<Header>, String> {
        let file = match File::open(path) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => {
                return Err(format!(
                    "Can't read cache {}: {}",
                    path.display(),
                    strerror(&e)
                ));
            }
        };
        format::read_header(&mut BufReader::new(file))
            .map(Some)
            .map_err(|e| format!("Ignoring damaged cache {}: {e}", path.display()))
    }

    /// Finds cached data for directory `root` (an absolute, canonical path)
    /// scanned with options `fingerprint`: its own cache or that of the
    /// nearest cached ancestor. A damaged cache file is reported in
    /// `notices` and skipped.
    pub fn find(&self, root: &[u8], fingerprint: u64, notices: &mut Vec<String>) -> Option<Found> {
        let mut candidate = root.to_vec();
        loop {
            let path = self.file_for(&candidate, fingerprint);
            match CacheDir::header_of(&path) {
                Ok(Some(header))
                    if header.root == candidate && header.meta.fingerprint == fingerprint =>
                {
                    let subtree = (candidate != root).then(|| root.to_vec());
                    return Some(Found {
                        path,
                        header,
                        subtree,
                    });
                }
                // A hash collision or a foreign file: not ours to use.
                Ok(_) => {}
                Err(notice) => notices.push(notice),
            }
            if candidate == b"/" {
                return None;
            }
            match candidate.iter().rposition(|&b| b == b'/') {
                Some(0) => candidate.truncate(1),
                Some(i) => candidate.truncate(i),
                None => return None,
            }
        }
    }

    /// Stores `data` (an encoded tree, see [`format::TreeEncoder`]) as the
    /// cache of directory `root` scanned with options `fingerprint`,
    /// atomically: readers see either the old or the new file, never a
    /// partial one.
    pub fn write(&self, root: &[u8], fingerprint: u64, data: &[u8]) -> io::Result<PathBuf> {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&self.dir)?;
        let target = self.file_for(root, fingerprint);
        let temp = self.dir.join(format!(
            ".{}.{}.tmp",
            target
                .file_name()
                .map(OsStr::to_string_lossy)
                .unwrap_or_default(),
            std::process::id()
        ));
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&temp)?;
        let result = (|| {
            file.write_all(data)?;
            file.sync_all()?;
            fs::rename(&temp, &target)
        })();
        if let Err(e) = result {
            // The temporary file is ours; it must not stay behind.
            let _ = fs::remove_file(&temp);
            return Err(e);
        }
        self.prune()?;
        Ok(target)
    }

    /// Removes all but the [`KEEP`] most recently written cache files.
    fn prune(&self) -> io::Result<()> {
        let mut files: Vec<(std::time::SystemTime, PathBuf)> = Vec::new();
        for entry in fs::read_dir(&self.dir)? {
            let entry = entry?;
            let path = entry.path();
            if path.extension() == Some(OsStr::new(SUFFIX)) {
                files.push((entry.metadata()?.modified()?, path));
            }
        }
        files.sort_by_key(|f| std::cmp::Reverse(f.0));
        for (_, path) in files.into_iter().skip(KEEP) {
            match fs::remove_file(&path) {
                Ok(()) => {}
                // Another fastdu pruned it concurrently.
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }
}

/// Whether a cache directory and its files are private to the user.
pub fn is_private(path: &Path) -> io::Result<bool> {
    Ok(fs::metadata(path)?.permissions().mode() & 0o077 == 0)
}

#[cfg(test)]
mod tests {
    use super::super::format::HeaderMeta;
    use super::*;
    use crate::model::{Attach, Flags, NewNode, NodeId, Tree};

    fn tree(root: &str) -> (Tree, NodeId) {
        let mut t = Tree::new(false);
        let r = t.insert(
            Attach::Root,
            NewNode {
                name: root.as_bytes().into(),
                flags: Flags::DIR,
                dev: 1,
                verified: true,
                ..NewNode::default()
            },
        );
        let sub = t.insert(
            Attach::Child(r),
            NewNode {
                name: b"sub".as_slice().into(),
                flags: Flags::DIR,
                dev: 1,
                verified: true,
                ..NewNode::default()
            },
        );
        t.insert(
            Attach::Child(sub),
            NewNode {
                name: b"f".as_slice().into(),
                flags: Flags::FILE,
                size: 10,
                dev: 1,
                ..NewNode::default()
            },
        );
        (t, r)
    }

    /// Encodes and stores the tree, as a cache for options `fingerprint`.
    fn save(cache: &CacheDir, t: &Tree, r: NodeId, fingerprint: u64) -> PathBuf {
        let meta = HeaderMeta {
            fingerprint,
            created: 1,
            history: None,
        };
        let data = format::encode_tree(t, r, Vec::new(), meta).unwrap();
        cache.write(&t.path_of(r), fingerprint, &data).unwrap()
    }

    #[test]
    fn locating_the_directory() {
        assert!(CacheDir::locate(&CacheChoice::Off).unwrap().is_none());
        let explicit = CacheDir::locate(&CacheChoice::Dir("/x/y".into()))
            .unwrap()
            .unwrap();
        assert_eq!(explicit.path(), Path::new("/x/y"));
    }

    #[test]
    fn written_caches_are_found_for_the_root_and_its_subdirectories() {
        let d = tempfile::tempdir().unwrap();
        let cache = CacheDir {
            dir: d.path().join("cache"),
        };
        let (t, r) = tree("/data");
        let file = save(&cache, &t, r, 7);
        assert!(is_private(&cache.dir).unwrap());
        assert!(is_private(&file).unwrap());
        let mut notices = Vec::new();
        let exact = cache.find(b"/data", 7, &mut notices).unwrap();
        assert_eq!(exact.path, file);
        assert_eq!(exact.subtree, None);
        assert_eq!(exact.header.root, b"/data");
        let below = cache.find(b"/data/sub", 7, &mut notices).unwrap();
        assert_eq!(below.path, file);
        assert_eq!(below.subtree.as_deref(), Some(b"/data/sub".as_slice()));
        // Other options or unrelated paths have no cache.
        assert!(cache.find(b"/data", 8, &mut notices).is_none());
        assert!(cache.find(b"/other", 7, &mut notices).is_none());
        assert!(notices.is_empty());
        // No temporary files stay behind.
        let names: Vec<_> = fs::read_dir(&cache.dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names.len(), 1);
    }

    #[test]
    fn damaged_caches_are_reported_and_skipped() {
        let d = tempfile::tempdir().unwrap();
        let cache = CacheDir {
            dir: d.path().to_path_buf(),
        };
        fs::write(cache.file_for(b"/data", 7), b"garbage").unwrap();
        let mut notices = Vec::new();
        assert!(cache.find(b"/data", 7, &mut notices).is_none());
        assert_eq!(notices.len(), 1);
        assert!(
            notices[0].starts_with("Ignoring damaged cache"),
            "{}",
            notices[0]
        );
    }

    #[test]
    fn only_the_most_recent_caches_are_kept() {
        let d = tempfile::tempdir().unwrap();
        let cache = CacheDir {
            dir: d.path().to_path_buf(),
        };
        for i in 0..20 {
            let (t, r) = tree(&format!("/data{i}"));
            save(&cache, &t, r, 1);
            // Distinct modification times.
            let f = cache.file_for(format!("/data{i}").as_bytes(), 1);
            let when = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000 + i);
            File::options()
                .write(true)
                .open(&f)
                .unwrap()
                .set_modified(when)
                .unwrap();
        }
        let (t, r) = tree("/last");
        save(&cache, &t, r, 1);
        let mut notices = Vec::new();
        assert!(cache.find(b"/last", 1, &mut notices).is_some());
        assert!(cache.find(b"/data19", 1, &mut notices).is_some());
        assert!(cache.find(b"/data0", 1, &mut notices).is_none());
        assert_eq!(fs::read_dir(&cache.dir).unwrap().count(), KEEP);
    }
}
