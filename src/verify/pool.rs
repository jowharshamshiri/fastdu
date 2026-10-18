//! Threads that read directories by path on request.

use std::collections::VecDeque;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

use crate::model::NodeRef;
use crate::scan::{Cancel, DirRead, DirReader};

pub struct Request {
    pub node: NodeRef,
    /// Absolute path of the directory.
    pub path: Vec<u8>,
}

pub struct Response {
    pub node: NodeRef,
    pub read: DirRead,
}

#[derive(Default)]
struct Queue {
    requests: VecDeque<Request>,
    shutdown: bool,
}

struct Shared {
    queue: Mutex<Queue>,
    ready: Condvar,
    /// A worker panicked; its request will never be answered.
    panicked: AtomicBool,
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

impl Pool {
    pub fn spawn(threads: usize, reader: DirReader, cancel: Cancel) -> io::Result<Pool> {
        let shared = Arc::new(Shared {
            queue: Mutex::new(Queue::default()),
            ready: Condvar::new(),
            panicked: AtomicBool::new(false),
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
        q.requests.extend(requests);
        drop(q);
        if n == 1 {
            self.shared.ready.notify_one();
        } else if n > 1 {
            self.shared.ready.notify_all();
        }
    }

    fn check_workers(&self) {
        assert!(
            !self.shared.panicked.load(Ordering::SeqCst),
            "a verification thread panicked"
        );
    }

    /// The next result, if one is ready.
    pub fn try_recv(&self) -> Option<Response> {
        self.check_workers();
        match self.results.try_recv() {
            Ok(r) => Some(r),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => unreachable!("verification threads ended early"),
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
            Err(RecvTimeoutError::Disconnected) => unreachable!("verification threads ended early"),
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
        let request = {
            let mut q = shared.queue.lock().expect("pool queue poisoned");
            loop {
                if q.shutdown {
                    return;
                }
                if let Some(r) = q.requests.pop_front() {
                    break r;
                }
                q = shared.ready.wait(q).expect("pool queue poisoned");
            }
        };
        let read = reader.read(&request.path);
        if tx
            .send(Response {
                node: request.node,
                read,
            })
            .is_err()
        {
            // The pool was dropped.
            return;
        }
    }
}
