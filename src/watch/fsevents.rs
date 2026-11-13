//! FSEvents: changes below a directory, reported by directory, including
//! (from the volume's persistent history) those made while no browser
//! ran.

use std::ffi::{CString, c_char, c_void};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};

use super::{Backend, Change, lookup};
use crate::cache::format::History;
use crate::model::{NodeId, Tree};

type CFIndex = isize;
type CFAllocatorRef = *const c_void;
type CFArrayRef = *const c_void;
type CFStringRef = *const c_void;
type CFUUIDRef = *const c_void;
type FSEventStreamRef = *mut c_void;
type DispatchQueue = *mut c_void;
type FSEventStreamEventId = u64;

#[repr(C)]
struct FSEventStreamContext {
    version: CFIndex,
    info: *mut c_void,
    retain: Option<extern "C" fn(*const c_void) -> *const c_void>,
    release: Option<extern "C" fn(*const c_void)>,
    copy_description: Option<extern "C" fn(*const c_void) -> CFStringRef>,
}

#[repr(C)]
struct CFUUIDBytes {
    bytes: [u8; 16],
}

#[repr(C)]
struct CFArrayCallBacks {
    _private: [u8; 0],
}

type FSEventStreamCallback = extern "C" fn(
    stream: FSEventStreamRef,
    info: *mut c_void,
    count: usize,
    paths: *mut c_void,
    flags: *const u32,
    ids: *const FSEventStreamEventId,
);

#[link(name = "CoreServices", kind = "framework")]
unsafe extern "C" {
    fn FSEventStreamCreate(
        allocator: CFAllocatorRef,
        callback: FSEventStreamCallback,
        context: *const FSEventStreamContext,
        paths: CFArrayRef,
        since: FSEventStreamEventId,
        latency: f64,
        flags: u32,
    ) -> FSEventStreamRef;
    fn FSEventStreamSetDispatchQueue(stream: FSEventStreamRef, queue: DispatchQueue);
    fn FSEventStreamStart(stream: FSEventStreamRef) -> u8;
    fn FSEventStreamStop(stream: FSEventStreamRef);
    fn FSEventStreamInvalidate(stream: FSEventStreamRef);
    fn FSEventStreamRelease(stream: FSEventStreamRef);
    fn FSEventsGetCurrentEventId() -> FSEventStreamEventId;
    fn FSEventsCopyUUIDForDevice(dev: libc::dev_t) -> CFUUIDRef;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFTypeArrayCallBacks: CFArrayCallBacks;
    fn CFArrayCreate(
        allocator: CFAllocatorRef,
        values: *const *const c_void,
        count: CFIndex,
        callbacks: *const CFArrayCallBacks,
    ) -> CFArrayRef;
    fn CFStringCreateWithFileSystemRepresentation(
        allocator: CFAllocatorRef,
        path: *const c_char,
    ) -> CFStringRef;
    fn CFUUIDGetUUIDBytes(uuid: CFUUIDRef) -> CFUUIDBytes;
    fn CFRelease(cf: *const c_void);
}

unsafe extern "C" {
    fn dispatch_queue_create(label: *const c_char, attr: *const c_void) -> DispatchQueue;
    fn dispatch_release(object: *mut c_void);
}

const SINCE_NOW: FSEventStreamEventId = u64::MAX;
/// Report changes as they happen when nothing else came shortly before.
const CREATE_NO_DEFER: u32 = 0x02;
/// Seconds events are collected before they are delivered.
const LATENCY: f64 = 0.1;

const MUST_SCAN_SUBDIRS: u32 = 0x01;
const USER_DROPPED: u32 = 0x02;
const KERNEL_DROPPED: u32 = 0x04;
const IDS_WRAPPED: u32 = 0x08;
const HISTORY_DONE: u32 = 0x10;

enum Msg {
    Event { path: Vec<u8>, flags: u32, id: u64 },
}

extern "C" fn callback(
    _stream: FSEventStreamRef,
    info: *mut c_void,
    count: usize,
    paths: *mut c_void,
    flags: *const u32,
    ids: *const FSEventStreamEventId,
) {
    // SAFETY: `info` is the sender given at creation, alive until the
    // stream releases it; the arrays have `count` elements (paths as C
    // strings, without kFSEventStreamCreateFlagUseCFTypes).
    unsafe {
        let tx = &*info.cast::<Sender<Msg>>();
        let paths = paths.cast::<*const c_char>();
        for i in 0..count {
            let path = std::ffi::CStr::from_ptr(*paths.add(i)).to_bytes().to_vec();
            // The receiver is gone only while the stream is being stopped.
            let _ = tx.send(Msg::Event {
                path,
                flags: *flags.add(i),
                id: *ids.add(i),
            });
        }
    }
}

extern "C" fn release_sender(info: *const c_void) {
    // SAFETY: created by Box::into_raw in FsEvents::start, released once.
    drop(unsafe { Box::from_raw(info.cast_mut().cast::<Sender<Msg>>()) });
}

/// The volume identity of the device of `root`.
fn volume_of(root: &[u8]) -> Option<[u8; 16]> {
    let dev = std::fs::metadata(std::ffi::OsStr::from_bytes(root))
        .ok()?
        .dev();
    // SAFETY: plain calls; the UUID is released after reading it.
    unsafe {
        let uuid = FSEventsCopyUUIDForDevice(dev as libc::dev_t);
        if uuid.is_null() {
            return None;
        }
        let bytes = CFUUIDGetUUIDBytes(uuid).bytes;
        CFRelease(uuid);
        Some(bytes)
    }
}

/// The deepest directory of the tree on `path`: the directory itself,
/// or the closest ancestor the tree has (a new directory is read with its
/// parent).
fn deepest(tree: &Tree, path: &[u8]) -> Option<NodeId> {
    let mut p = path;
    loop {
        if let Some(id) = lookup(tree, p).filter(|&id| tree[id].is_dir()) {
            return Some(id);
        }
        if p == b"/" {
            return None;
        }
        let i = p.iter().rposition(|&b| b == b'/')?;
        p = if i == 0 { b"/" } else { &p[..i] };
    }
}

/// Whether the history position `h` recorded for data of `root` can be
/// replayed: same volume, and not ahead of the volume's events.
pub fn usable(root: &[u8], h: &History) -> bool {
    // SAFETY: plain call.
    let current = unsafe { FSEventsGetCurrentEventId() };
    volume_of(root) == Some(h.volume) && h.event_id <= current
}

pub struct FsEvents {
    stream: FSEventStreamRef,
    queue: DispatchQueue,
    rx: Receiver<Msg>,
    volume: Option<[u8; 16]>,
    /// Every change up to this event has been passed on.
    latest: u64,
    /// Whether the replayed history is complete and intact.
    replaying: bool,
}

impl FsEvents {
    /// Watches below `root`; with `since`, first replays the volume's
    /// history from there.
    pub fn start(root: &[u8], since: Option<History>) -> io::Result<FsEvents> {
        let since = since.filter(|h| usable(root, h));
        // SAFETY: plain call. Taken before the stream starts, so nothing
        // after it is missed.
        let start = since.map_or_else(|| unsafe { FSEventsGetCurrentEventId() }, |h| h.event_id);
        let (tx, rx) = mpsc::channel();
        let path = CString::new(root).expect("paths contain no NUL");
        // SAFETY: CoreFoundation objects are created and released here; the
        // stream retains what it keeps.
        unsafe {
            let cf_path =
                CFStringCreateWithFileSystemRepresentation(std::ptr::null(), path.as_ptr());
            if cf_path.is_null() {
                return Err(io::Error::other("cannot represent the path for FSEvents"));
            }
            let paths = CFArrayCreate(std::ptr::null(), &cf_path, 1, &kCFTypeArrayCallBacks);
            CFRelease(cf_path);
            let context = FSEventStreamContext {
                version: 0,
                info: Box::into_raw(Box::new(tx)).cast(),
                retain: None,
                release: Some(release_sender),
                copy_description: None,
            };
            let stream = FSEventStreamCreate(
                std::ptr::null(),
                callback,
                &context,
                paths,
                since.map_or(SINCE_NOW, |h| h.event_id),
                LATENCY,
                CREATE_NO_DEFER,
            );
            CFRelease(paths);
            if stream.is_null() {
                release_sender(context.info);
                return Err(io::Error::other("FSEvents stream could not be created"));
            }
            let queue = dispatch_queue_create(c"fastdu.fsevents".as_ptr(), std::ptr::null());
            FSEventStreamSetDispatchQueue(stream, queue);
            if FSEventStreamStart(stream) == 0 {
                FSEventStreamInvalidate(stream);
                FSEventStreamRelease(stream);
                dispatch_release(queue);
                return Err(io::Error::other("FSEvents stream could not be started"));
            }
            Ok(FsEvents {
                stream,
                queue,
                rx,
                volume: volume_of(root),
                latest: start,
                replaying: since.is_some(),
            })
        }
    }
}

impl Backend for FsEvents {
    fn describe(&self) -> &'static str {
        "everything below (FSEvents)"
    }

    fn changes(&mut self, tree: &Tree) -> io::Result<Vec<Change>> {
        let mut out = Vec::new();
        let root = tree.root().expect("watching an empty tree");
        loop {
            let msg = match self.rx.try_recv() {
                Ok(m) => m,
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => unreachable!("the stream outlives its receiver"),
            };
            let Msg::Event { path, flags, id } = msg;
            if flags & HISTORY_DONE != 0 {
                if std::mem::take(&mut self.replaying) {
                    out.push(Change::HistoryComplete);
                }
                continue;
            }
            self.latest = self.latest.max(id);
            if flags & IDS_WRAPPED != 0 {
                // Event ids started over: the history is unusable.
                self.replaying = false;
                out.push(Change::Subtree(root));
                continue;
            }
            let path = match path.strip_suffix(b"/") {
                Some(p) if !p.is_empty() => p,
                _ => &path,
            };
            let Some(id) = deepest(tree, path) else {
                continue;
            };
            if flags & (MUST_SCAN_SUBDIRS | USER_DROPPED | KERNEL_DROPPED) != 0 {
                out.push(Change::Subtree(id));
            } else {
                out.push(Change::Dir(id));
            }
        }
        Ok(out)
    }

    /// Every change up to the returned position has been passed on.
    fn history(&self) -> Option<History> {
        Some(History {
            event_id: self.latest,
            volume: self.volume?,
        })
    }
}

impl Drop for FsEvents {
    fn drop(&mut self) {
        // SAFETY: the stream and queue were created in start and are
        // released once; after invalidation no callback runs.
        unsafe {
            FSEventStreamStop(self.stream);
            FSEventStreamInvalidate(self.stream);
            FSEventStreamRelease(self.stream);
            dispatch_release(self.queue);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::time::{Duration, Instant};

    use super::*;
    use crate::model::{Attach, Flags, NewNode};

    fn add(t: &mut Tree, at: Attach, name: &[u8]) -> NodeId {
        t.insert(
            at,
            NewNode {
                name: name.into(),
                flags: Flags::DIR,
                ..NewNode::default()
            },
        )
    }

    /// The changes reported until `enough` holds of them.
    fn changes_until(
        w: &mut FsEvents,
        t: &Tree,
        enough: impl Fn(&[Change]) -> bool,
    ) -> Vec<Change> {
        let start = Instant::now();
        let mut all = Vec::new();
        while !enough(&all) {
            assert!(start.elapsed() < Duration::from_secs(20), "only {all:?}");
            std::thread::sleep(Duration::from_millis(50));
            all.extend(w.changes(t).unwrap());
        }
        all
    }

    #[test]
    fn the_history_replays_the_changes_made_since_and_says_when_it_is_complete() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().canonicalize().unwrap();
        let path = p.as_os_str().as_bytes();
        fs::create_dir(p.join("quiet")).unwrap();
        fs::create_dir(p.join("busy")).unwrap();
        let mut t = Tree::new(false);
        let root = add(&mut t, Attach::Root, path);
        let quiet = add(&mut t, Attach::Child(root), b"quiet");
        let busy = add(&mut t, Attach::Child(root), b"busy");

        // A first run: once it is told of a change, every earlier one has
        // been passed on too, so its position covers making the tree.
        let mut first = FsEvents::start(path, None).unwrap();
        fs::write(p.join("seen"), b"s").unwrap();
        changes_until(&mut first, &t, |c| c.contains(&Change::Dir(root)));
        let h = first.history().expect("the volume keeps a history");
        assert!(usable(path, &h));
        drop(first);

        // While no run watches, only `busy` changes.
        fs::write(p.join("busy/new"), b"n").unwrap();

        let mut second = FsEvents::start(path, Some(h)).unwrap();
        let c = changes_until(&mut second, &t, |c| c.contains(&Change::HistoryComplete));
        assert!(c.contains(&Change::Dir(busy)), "{c:?}");
        for unchanged in [root, quiet] {
            assert!(
                !c.iter()
                    .any(|&x| x == Change::Dir(unchanged) || x == Change::Subtree(unchanged)),
                "{c:?}"
            );
        }
        assert!(second.history().unwrap().event_id > h.event_id);

        // Live changes go on after the history.
        fs::write(p.join("quiet/later"), b"l").unwrap();
        changes_until(&mut second, &t, |c| c.contains(&Change::Dir(quiet)));
    }

    #[test]
    fn a_position_ahead_of_the_volume_or_of_another_volume_is_not_replayed() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().canonicalize().unwrap();
        let path = p.as_os_str().as_bytes();
        let volume = volume_of(path).expect("the volume has an identity");
        // SAFETY: plain call.
        let now = unsafe { FSEventsGetCurrentEventId() };
        assert!(usable(
            path,
            &History {
                event_id: now,
                volume
            }
        ));
        let ahead = History {
            event_id: now + 1_000_000_000,
            volume,
        };
        assert!(!usable(path, &ahead));
        let mut other = volume;
        other[0] ^= 0xff;
        assert!(!usable(
            path,
            &History {
                event_id: now,
                volume: other
            }
        ));
    }
}
