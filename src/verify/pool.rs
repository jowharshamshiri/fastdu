//! Threads that read directories by path on request. The entries of a
//! large directory are inspected by all threads that are free.

use std::collections::VecDeque;
use std::io;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

use crate::model::NodeRef;
use crate::scan::{Cancel, DirRead, DirReader, Item, Listed, Opened};

pub struct Request {
    pub node: NodeRef,
    /// Absolute path of the directory.
    pub path: Vec<u8>,
}

pub struct Response {
    pub node: NodeRef,
    pub read: DirRead,
}

/// A large directory whose entries are inspected in parts.
struct Large {
    node: NodeRef,
    listed: Listed,
    slots: Mutex<Vec<Option<(Item, bool)>>>,
    /// Parts not inspected yet; whoever inspects the last one sends the
    /// result.
    left: AtomicUsize,
}

enum Job {
    Read(Request),
    Part(Arc<Large>, Range<usize>),
}

#[derive(Default)]
struct Queue {
    jobs: VecDeque<Job>,
    shutdown: bool,
}

struct Shared {
    queue: Mutex<Queue>,
    ready: Condvar,
    /// A worker panicked; its request will never be answered.
    panicked: AtomicBool,
    threads: usize,
}

/// Marks the pool as broken if a worker unwinds.
struct PanicGuard<'a>(&'a AtomicBool);

impl Drop for PanicGuard<'_> {
    fn drop(&mut self) {
        if thread::panicking() {
            self.0.store(true, Ordering::SeqCst);
        }
    }
}

pub struct Pool {
    shared: Arc<Shared>,
    cancel: Cancel,
    results: Receiver<Response>,
}

/// Ends the program's use of a pool that lost a worker. A closed result
/// channel means the same as [`Shared::panicked`]: until the pool is dropped,
/// a worker ends only by panicking.
fn worker_panicked() -> ! {
    panic!("a verification thread panicked")
}

impl Pool {
    pub fn spawn(threads: usize, reader: DirReader, cancel: Cancel) -> io::Result<Pool> {
        let shared = Arc::new(Shared {
            queue: Mutex::new(Queue::default()),
            ready: Condvar::new(),
            panicked: AtomicBool::new(false),
            threads,
        });
        let reader = Arc::new(reader);
        let (tx, results) = mpsc::channel();
        for i in 0..threads {
            let worker_shared = Arc::clone(&shared);
            let reader = Arc::clone(&reader);
            let tx: Sender<Response> = tx.clone();
            let spawned = thread::Builder::new()
                .name(format!("fastdu-verify-{i}"))
                .spawn(move || worker(&worker_shared, &reader, &tx));
            if let Err(e) = spawned {
                // Stop the threads that did start.
                shared.queue.lock().expect("pool queue poisoned").shutdown = true;
                shared.ready.notify_all();
                return Err(e);
            }
        }
        Ok(Pool {
            shared,
            cancel,
            results,
        })
    }

    /// Queues directories to read.
    pub fn submit(&self, requests: Vec<Request>) {
        let n = requests.len();
        let mut q = self.shared.queue.lock().expect("pool queue poisoned");
        q.jobs.extend(requests.into_iter().map(Job::Read));
        drop(q);
        if n == 1 {
            self.shared.ready.notify_one();
        } else if n > 1 {
            self.shared.ready.notify_all();
        }
    }

    fn check_workers(&self) {
        if self.shared.panicked.load(Ordering::SeqCst) {
            worker_panicked();
        }
    }

    /// The next result, if one is ready.
    pub fn try_recv(&self) -> Option<Response> {
        self.check_workers();
        match self.results.try_recv() {
            Ok(r) => Some(r),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => worker_panicked(),
        }
    }

    /// The next result, waiting at most `timeout`.
    pub fn recv_timeout(&self, timeout: Duration) -> Option<Response> {
        self.check_workers();
        match self.results.recv_timeout(timeout) {
            Ok(r) => Some(r),
            Err(RecvTimeoutError::Timeout) => {
                // A worker that panicked while waited for sends nothing.
                self.check_workers();
                None
            }
            Err(RecvTimeoutError::Disconnected) => worker_panicked(),
        }
    }
}

impl Drop for Pool {
    /// Stops the workers after their current directory. They are not
    /// waited for: one may be blocked on a slow file system, and reading
    /// changes nothing.
    fn drop(&mut self) {
        self.cancel.cancel();
        self.shared
            .queue
            .lock()
            .expect("pool queue poisoned")
            .shutdown = true;
        self.shared.ready.notify_all();
    }
}

fn worker(shared: &Shared, reader: &DirReader, tx: &Sender<Response>) {
    let _guard = PanicGuard(&shared.panicked);
    loop {
        let job = {
            let mut q = shared.queue.lock().expect("pool queue poisoned");
            loop {
                if q.shutdown {
                    return;
                }
                if let Some(job) = q.jobs.pop_front() {
                    break job;
                }
                q = shared.ready.wait(q).expect("pool queue poisoned");
            }
        };
        let response = match job {
            Job::Read(request) => read(shared, reader, request),
            Job::Part(large, range) => inspect_part(reader, &large, range),
        };
        // Without a receiver the pool was dropped.
        if let Some(r) = response
            && tx.send(r).is_err()
        {
            return;
        }
    }
}

/// Reads a directory; a large one is shared out in parts, of which this
/// thread takes the first. Returns the response if this thread completed
/// the reading.
fn read(shared: &Shared, reader: &DirReader, request: Request) -> Option<Response> {
    let node = request.node;
    let listed = match reader.open(&request.path) {
        Opened::Done(read) => return Some(Response { node, read }),
        Opened::Listed(listed) => listed,
    };
    if !listed.is_large() || shared.threads == 1 {
        let mut slots = listed.slots();
        reader.inspect(&listed, 0..listed.len(), &mut |i, r| slots[i] = Some(r));
        return Some(Response {
            node,
            read: listed.finish(slots),
        });
    }
    let parts = listed.chunks();
    let large = Arc::new(Large {
        node,
        slots: Mutex::new(listed.slots()),
        left: AtomicUsize::new(parts.len()),
        listed,
    });
    let mut parts = parts.into_iter();
    let first = parts.next().expect("a large directory has entries");
    {
        // Before other directories, so this one is done soon.
        let mut q = shared.queue.lock().expect("pool queue poisoned");
        for part in parts.rev() {
            q.jobs.push_front(Job::Part(Arc::clone(&large), part));
        }
    }
    shared.ready.notify_all();
    inspect_part(reader, &large, first)
}

/// Inspects one part of a large directory; returns the response if it was
/// the last part.
fn inspect_part(reader: &DirReader, large: &Large, range: Range<usize>) -> Option<Response> {
    let mut found = Vec::with_capacity(range.len());
    reader.inspect(&large.listed, range, &mut |i, r| found.push((i, r)));
    {
        let mut slots = large.slots.lock().expect("pool slots poisoned");
        for (i, r) in found {
            slots[i] = Some(r);
        }
    }
    if large.left.fetch_sub(1, Ordering::AcqRel) != 1 {
        return None;
    }
    let slots = std::mem::take(&mut *large.slots.lock().expect("pool slots poisoned"));
    Some(Response {
        node: large.node,
        read: large.listed.finish(slots),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Attach, Flags, NewNode, Tree};
    use crate::scan::ScanOptions;
    use std::fs;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::time::Duration;

    fn summary(read: DirRead) -> Vec<(Vec<u8>, Flags, u64, u64, bool)> {
        match read {
            DirRead::Read {
                incomplete,
                entries,
                ..
            } => {
                assert!(!incomplete);
                entries
                    .into_iter()
                    .map(|(i, descend)| (i.name.into_vec(), i.flags, i.size, i.asize, descend))
                    .collect()
            }
            _ => panic!("the directory could not be read"),
        }
    }

    #[test]
    fn large_directories_are_shared_out_with_the_same_result() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().canonicalize().unwrap();
        for i in 0..9000 {
            fs::write(p.join(format!("f{i}")), vec![b'x'; i % 5000]).unwrap();
        }
        fs::create_dir(p.join("sub")).unwrap();
        let opts = ScanOptions {
            threads: std::num::NonZeroUsize::new(2).unwrap(),
            ..ScanOptions::default()
        };
        let dev = fs::metadata(&p).unwrap().dev();
        let alone = DirReader::new(opts.clone(), dev, Cancel::new()).read(p.as_os_str().as_bytes());

        let mut tree = Tree::new(false);
        let root = tree.insert(
            Attach::Root,
            NewNode {
                name: p.as_os_str().as_bytes().into(),
                flags: Flags::DIR,
                ..NewNode::default()
            },
        );
        let cancel = Cancel::new();
        let pool = Pool::spawn(2, DirReader::new(opts, dev, cancel.clone()), cancel).unwrap();
        pool.submit(vec![Request {
            node: tree.node_ref(root),
            path: p.as_os_str().as_bytes().to_vec(),
        }]);
        let response = pool
            .recv_timeout(Duration::from_secs(30))
            .expect("the directory is read");
        assert_eq!(response.node, tree.node_ref(root));
        let shared = summary(response.read);
        assert_eq!(shared.len(), 9001);
        assert_eq!(shared, summary(alone));
        // One reading, one response.
        assert!(pool.recv_timeout(Duration::from_millis(100)).is_none());
    }

    /// The threads panic after the pool was found sound and while a result is
    /// waited for: what ends the wait is the channel they leave closed.
    #[test]
    fn threads_that_all_panic_while_waited_for_are_said_to_have() {
        let threads = 2;
        let cancel = Cancel::new();
        let reader = DirReader::new(ScanOptions::default(), 0, cancel.clone());
        let pool = Pool::spawn(threads, reader, cancel).unwrap();
        let mut tree = Tree::new(false);
        let root = tree.insert(Attach::Root, NewNode::default());
        let node = tree.node_ref(root);
        let shared = Arc::clone(&pool.shared);
        let breaker = thread::spawn(move || {
            // By then the other side waits.
            thread::sleep(Duration::from_millis(200));
            let mut q = shared.queue.lock().unwrap();
            for _ in 0..threads {
                // Reading a path that is not absolute panics.
                let path = b"relative".to_vec();
                q.jobs.push_back(Job::Read(Request { node, path }));
            }
            drop(q);
            shared.ready.notify_all();
        });
        let said = |receive: &dyn Fn() -> Option<Response>| {
            let panic = catch_unwind(AssertUnwindSafe(|| receive().is_some()))
                .expect_err("no result comes from threads that panicked");
            (panic.downcast_ref::<&str>().map(|s| (*s).to_owned()))
                .or_else(|| panic.downcast_ref::<String>().cloned())
                .expect("a panic with a message")
        };
        assert_eq!(
            said(&|| pool.recv_timeout(Duration::from_secs(60))),
            "a verification thread panicked"
        );
        breaker.join().unwrap();
        assert_eq!(said(&|| pool.try_recv()), "a verification thread panicked");
    }
}
