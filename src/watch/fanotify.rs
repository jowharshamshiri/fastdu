//! fanotify: every change on whole file systems, reported with the handle
//! of the directory it happened in. Needs `CAP_SYS_ADMIN` (and
//! `CAP_DAC_READ_SEARCH` to turn handles into paths, which root has too).

use std::collections::{HashMap, HashSet};
use std::ffi::CString;
use std::io;
use std::mem::MaybeUninit;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::time::Duration;

use super::{Backend, Change, lookup};
use crate::model::{DirWalk, NodeId, NodeRef, Tree};

/// Changes to entries of directories and to the files in them. Changes to
/// a directory's own entry (a rename, a deletion) are reported to its
/// parent's.
const MASK: u64 = libc::FAN_CREATE
    | libc::FAN_DELETE
    | libc::FAN_MOVED_FROM
    | libc::FAN_MOVED_TO
    | libc::FAN_MODIFY
    | libc::FAN_ATTRIB
    | libc::FAN_ONDIR;

const BUFFER: usize = 64 * 1024;

/// Offsets within `struct fanotify_event_metadata`.
const EV_LEN: usize = 0;
const EV_VERS: usize = 4;
const EV_METADATA_LEN: usize = 6;
const EV_MASK: usize = 8;

/// Offsets within an info record: `struct fanotify_event_info_header`,
/// the file system id, then `struct file_handle`.
const INFO_TYPE: usize = 0;
const INFO_LEN: usize = 2;
const INFO_FSID: usize = 4;
const INFO_HANDLE: usize = 12;
/// Size of `struct file_handle` before the handle bytes.
const HANDLE_HEADER: usize = 8;

/// Resolved handles kept at most; then the cache starts over.
const HANDLE_CACHE: usize = 65_536;

type Fsid = [i32; 2];

fn fsid_of(fd: &OwnedFd) -> io::Result<Fsid> {
    let mut st = MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: valid descriptor; st is written on success.
    if unsafe { libc::fstatfs(fd.as_raw_fd(), st.as_mut_ptr()) } < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fstatfs succeeded.
    let st = unsafe { st.assume_init() };
    // SAFETY: fsid_t is two ints; its fields are private in libc.
    Ok(unsafe { std::mem::transmute::<libc::fsid_t, Fsid>(st.f_fsid) })
}

/// Whether a failure to watch a file system means that this way of
/// watching does not work here (rather than something going wrong).
fn unsupported(e: &io::Error) -> bool {
    matches!(
        e.raw_os_error(),
        Some(
            libc::EPERM
                | libc::EINVAL
                | libc::ENOSYS
                | libc::EXDEV
                | libc::EOPNOTSUPP
                | libc::ENODEV
        )
    )
}

pub struct Fanotify {
    fd: OwnedFd,
    /// A directory on each watched file system, to open handles with.
    mounts: HashMap<Fsid, OwnedFd>,
    /// Devices of the watched file systems.
    devices: HashSet<u64>,
    /// Directory handles (with their file system id) and the node they
    /// were found to be, if any.
    handles: HashMap<Vec<u8>, Option<NodeRef>>,
    /// Handles of directories with changes not passed on yet.
    pending: Vec<Vec<u8>>,
    pending_set: HashSet<Vec<u8>>,
    /// Events were lost since changes were last passed on.
    overflow: bool,
    /// Directories were moved since then.
    moved: bool,
    buf: Vec<u64>,
    /// The walk over the tree looking for other file systems, while
    /// [`Backend::attach`] is under way.
    attaching: Option<DirWalk<()>>,
}

impl Fanotify {
    /// Watches the file system of `root`. `None` when fanotify cannot be
    /// used here (no privileges, an old kernel, a file system without
    /// handles).
    pub fn start(root: &[u8]) -> io::Result<Option<Fanotify>> {
        let flags = libc::FAN_CLASS_NOTIF
            | libc::FAN_CLOEXEC
            | libc::FAN_NONBLOCK
            | libc::FAN_REPORT_DFID_NAME;
        // SAFETY: plain system call.
        let fd = unsafe { libc::fanotify_init(flags, (libc::O_RDONLY | libc::O_CLOEXEC) as u32) };
        if fd < 0 {
            let e = io::Error::last_os_error();
            return if unsupported(&e) { Ok(None) } else { Err(e) };
        }
        let mut f = Fanotify {
            // SAFETY: a new descriptor that nothing else owns.
            fd: unsafe { OwnedFd::from_raw_fd(fd) },
            mounts: HashMap::new(),
            devices: HashSet::new(),
            handles: HashMap::new(),
            pending: Vec::new(),
            pending_set: HashSet::new(),
            overflow: false,
            moved: false,
            buf: vec![0; BUFFER / 8],
            attaching: None,
        };
        match f.mark(root) {
            Ok(()) => Ok(Some(f)),
            Err(e) if unsupported(&e) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Watches the whole file system that `path` is on.
    fn mark(&mut self, path: &[u8]) -> io::Result<()> {
        let c = CString::new(path).expect("paths contain no NUL");
        // SAFETY: valid descriptor and NUL-terminated path.
        let r = unsafe {
            libc::fanotify_mark(
                self.fd.as_raw_fd(),
                libc::FAN_MARK_ADD | libc::FAN_MARK_FILESYSTEM,
                MASK,
                libc::AT_FDCWD,
                c.as_ptr(),
            )
        };
        if r < 0 {
            return Err(io::Error::last_os_error());
        }
        // open_by_handle_at does not take O_PATH descriptors.
        // SAFETY: valid NUL-terminated path.
        let dir = unsafe {
            libc::open(
                c.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
            )
        };
        if dir < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: a new descriptor that nothing else owns.
        let dir = unsafe { OwnedFd::from_raw_fd(dir) };
        let mut st = MaybeUninit::<libc::stat>::uninit();
        // SAFETY: valid descriptor; st is written on success.
        if unsafe { libc::fstat(dir.as_raw_fd(), st.as_mut_ptr()) } < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: fstat succeeded.
        self.devices.insert(unsafe { st.assume_init() }.st_dev);
        self.mounts.insert(fsid_of(&dir)?, dir);
        Ok(())
    }

    /// Watches the file system of directory `id` unless it is watched.
    fn cover(&mut self, tree: &Tree, id: NodeId) -> io::Result<()> {
        let dev = tree[id].dev();
        if self.devices.contains(&dev) {
            return Ok(());
        }
        match self.mark(&tree.path_of(id)) {
            Ok(()) => Ok(()),
            // Changes there show up through verification.
            Err(e) if unsupported(&e) => {
                self.devices.insert(dev);
                Ok(())
            }
            Err(e) => Err(e),
        }
    }

    /// The directory a handle refers to, by its path.
    fn path_of_handle(&self, key: &[u8]) -> io::Result<Option<Vec<u8>>> {
        let fsid: Fsid = [
            i32::from_ne_bytes(key[0..4].try_into().expect("4 bytes")),
            i32::from_ne_bytes(key[4..8].try_into().expect("4 bytes")),
        ];
        // Another file system on a watched device (a subvolume).
        let Some(mount) = self.mounts.get(&fsid) else {
            return Ok(None);
        };
        // struct file_handle, aligned for its integer fields.
        let handle = &key[8..];
        let mut buf = vec![0u64; handle.len().div_ceil(8)];
        // SAFETY: the buffer holds at least handle.len() bytes.
        unsafe {
            std::ptr::copy_nonoverlapping(
                handle.as_ptr(),
                buf.as_mut_ptr().cast::<u8>(),
                handle.len(),
            )
        };
        // SAFETY: valid descriptor and a complete file_handle.
        let fd = unsafe {
            libc::open_by_handle_at(
                mount.as_raw_fd(),
                buf.as_mut_ptr().cast::<libc::file_handle>(),
                libc::O_PATH | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            let e = io::Error::last_os_error();
            // The directory is gone; its parent reports that.
            return if e.raw_os_error() == Some(libc::ESTALE) {
                Ok(None)
            } else {
                Err(e)
            };
        }
        // SAFETY: a new descriptor that nothing else owns.
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        let link = std::fs::read_link(format!("/proc/self/fd/{}", fd.as_raw_fd()))?;
        Ok(Some(link.as_os_str().as_bytes().to_vec()))
    }
}

impl Backend for Fanotify {
    /// Watches the other file systems the tree reaches into.
    fn attach(&mut self, tree: &Tree, budget: Duration) -> io::Result<bool> {
        let Some(root) = tree.root() else {
            return Ok(true);
        };
        let mut walk = self
            .attaching
            .take()
            .unwrap_or_else(|| DirWalk::new(tree, root, ()));
        let done = walk.step(tree, budget, |id, ()| self.cover(tree, id))?;
        if !done {
            self.attaching = Some(walk);
        }
        Ok(done)
    }

    /// File systems mounted on directories found by reading `dirs` are
    /// watched before those directories are read.
    fn tree_changed(&mut self, tree: &Tree, dirs: &[NodeId]) -> io::Result<()> {
        for &dir in dirs {
            let found: Vec<NodeId> = tree
                .children(dir)
                .filter(|&c| tree[c].flags().is_walkable_dir())
                .collect();
            for c in found {
                self.cover(tree, c)?;
            }
        }
        Ok(())
    }

    /// Takes the queued events, so the queue does not overflow while
    /// nothing asks for changes.
    fn gather(&mut self) -> io::Result<()> {
        loop {
            // SAFETY: the buffer is valid for BUFFER bytes.
            let n =
                unsafe { libc::read(self.fd.as_raw_fd(), self.buf.as_mut_ptr().cast(), BUFFER) };
            if n < 0 {
                let e = io::Error::last_os_error();
                match e.raw_os_error() {
                    Some(libc::EAGAIN) => break,
                    Some(libc::EINTR) => continue,
                    _ => return Err(e),
                }
            }
            // SAFETY: the kernel wrote `n` bytes of events.
            let bytes =
                unsafe { std::slice::from_raw_parts(self.buf.as_ptr().cast::<u8>(), n as usize) };
            let mut off = 0;
            while off < bytes.len() {
                let ev = &bytes[off..];
                let len = u32::from_ne_bytes(ev[EV_LEN..EV_LEN + 4].try_into().expect("4 bytes"))
                    as usize;
                if ev[EV_VERS] != libc::FANOTIFY_METADATA_VERSION {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "unknown fanotify event format",
                    ));
                }
                let meta_len = u16::from_ne_bytes(
                    ev[EV_METADATA_LEN..EV_METADATA_LEN + 2]
                        .try_into()
                        .expect("2 bytes"),
                ) as usize;
                let mask =
                    u64::from_ne_bytes(ev[EV_MASK..EV_MASK + 8].try_into().expect("8 bytes"));
                off += len;
                if mask & libc::FAN_Q_OVERFLOW != 0 {
                    self.overflow = true;
                    continue;
                }
                self.moved |= mask & (libc::FAN_MOVED_FROM | libc::FAN_MOVED_TO) != 0;
                let mut info = meta_len;
                while info < len {
                    let rec = &ev[info..len];
                    let rec_len = u16::from_ne_bytes(
                        rec[INFO_LEN..INFO_LEN + 2].try_into().expect("2 bytes"),
                    ) as usize;
                    if matches!(
                        rec[INFO_TYPE],
                        libc::FAN_EVENT_INFO_TYPE_DFID_NAME | libc::FAN_EVENT_INFO_TYPE_DFID
                    ) {
                        let handle_bytes = u32::from_ne_bytes(
                            rec[INFO_HANDLE..INFO_HANDLE + 4]
                                .try_into()
                                .expect("4 bytes"),
                        ) as usize;
                        // File system id and the whole file_handle.
                        let key =
                            rec[INFO_FSID..INFO_HANDLE + HANDLE_HEADER + handle_bytes].to_vec();
                        if self.pending_set.insert(key.clone()) {
                            self.pending.push(key);
                        }
                    }
                    info += rec_len;
                }
            }
        }
        Ok(())
    }

    fn describe(&self) -> &'static str {
        "whole file system (fanotify)"
    }

    fn changes(&mut self, tree: &Tree) -> io::Result<Vec<Change>> {
        self.gather()?;
        let keys = std::mem::take(&mut self.pending);
        self.pending_set.clear();
        let overflow = std::mem::take(&mut self.overflow);
        let moved = std::mem::take(&mut self.moved);
        let root = tree.root().expect("watching an empty tree");
        if overflow {
            return Ok(vec![Change::Subtree(root)]);
        }
        // A directory moved into the tree has a handle that was outside.
        if moved || self.handles.len() > HANDLE_CACHE {
            self.handles.clear();
        }
        let root_path = tree.path_of(root);
        let mut out = Vec::new();
        for key in keys {
            let id = match self.handles.get(&key) {
                // Outside the tree.
                Some(None) => None,
                Some(Some(node)) if tree.resolve(*node).is_some() => tree.resolve(*node),
                // Not seen yet, or a node that was replaced since.
                _ => match self.path_of_handle(&key)? {
                    None => None,
                    Some(path) if !super::is_below(&root_path, &path) => {
                        self.handles.insert(key, None);
                        None
                    }
                    // A directory the tree does not have yet is read when
                    // its parent is, which was reported its creation.
                    Some(path) => {
                        let id =
                            lookup(tree, &path).filter(|&id| tree[id].flags().is_walkable_dir());
                        if let Some(id) = id {
                            self.handles.insert(key, Some(tree.node_ref(id)));
                        }
                        id
                    }
                },
            };
            out.extend(id.map(Change::Dir));
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::build::collect;
    use crate::scan::ScanOptions;
    use std::fs;
    use std::os::unix::ffi::OsStrExt;
    use std::time::Instant;

    #[test]
    fn changes_anywhere_below_are_reported() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().canonicalize().unwrap();
        for dir in ["a/b/c", "x"] {
            fs::create_dir_all(p.join(dir)).unwrap();
        }
        fs::write(p.join("a/b/c/f"), b"f").unwrap();
        let Some(mut f) = Fanotify::start(p.as_os_str().as_bytes()).unwrap() else {
            // Not privileged here: inotify is used instead.
            return;
        };
        let opts = ScanOptions {
            threads: std::num::NonZeroUsize::new(2).unwrap(),
            ..ScanOptions::default()
        };
        let (tree, _) = collect(false, |c, o| crate::scan::scan(&p, &opts, c, o));
        while !f.attach(&tree, Duration::ZERO).unwrap() {}

        std::io::Write::write_all(
            &mut fs::OpenOptions::new()
                .append(true)
                .open(p.join("a/b/c/f"))
                .unwrap(),
            b"more",
        )
        .unwrap();
        fs::create_dir(p.join("x/new")).unwrap();
        // Outside the tree: not reported.
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("o"), b"o").unwrap();

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut names = HashSet::new();
        while names.len() < 2 && Instant::now() < deadline {
            for c in f.changes(&tree).unwrap() {
                match c {
                    Change::Dir(id) => {
                        names.insert(String::from_utf8_lossy(&tree.path_of(id)).into_owned());
                    }
                    other => panic!("{other:?}"),
                }
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let rel = |s: &str| format!("{}{s}", p.display());
        assert_eq!(names, HashSet::from([rel("/a/b/c"), rel("/x")]));
    }

    #[test]
    fn file_systems_found_below_are_watched_before_they_are_read() {
        use crate::model::{Attach, Flags, NewNode};
        use std::os::unix::fs::MetadataExt;
        let Some(mut f) = Fanotify::start(b"/").unwrap() else {
            return;
        };
        // `/dev/shm` is a file system of its own, below `/dev`, below `/`.
        let shm = tempfile::tempdir_in("/dev/shm").unwrap();
        let dir = |t: &mut Tree, at, name: &[u8], path: &std::path::Path| {
            t.insert(
                at,
                NewNode {
                    name: name.into(),
                    flags: Flags::DIR,
                    dev: fs::metadata(path).unwrap().dev(),
                    ..NewNode::default()
                },
            )
        };
        let mut tree = Tree::new(false);
        let root = dir(&mut tree, Attach::Root, b"/", "/".as_ref());
        let dev = dir(&mut tree, Attach::Child(root), b"dev", "/dev".as_ref());
        let shm_dir = dir(&mut tree, Attach::Child(dev), b"shm", "/dev/shm".as_ref());
        let name = shm.path().file_name().unwrap().as_bytes();
        let mine = dir(&mut tree, Attach::Child(shm_dir), name, shm.path());

        // Reading `/` found `dev`, reading `dev` found `shm`.
        f.tree_changed(&tree, &[root]).unwrap();
        f.tree_changed(&tree, &[dev]).unwrap();
        assert!(f.devices.contains(&tree[shm_dir].dev()));

        let marked = fsid_of(&fs::File::open("/dev/shm").unwrap().into()).unwrap();
        if f.mounts.contains_key(&marked) {
            fs::write(shm.path().join("new"), b"n").unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut seen = false;
            while !seen && Instant::now() < deadline {
                seen = f.changes(&tree).unwrap().contains(&Change::Dir(mine));
                std::thread::sleep(Duration::from_millis(20));
            }
            assert!(seen, "a change on the file system found below was reported");
        }
    }
}
