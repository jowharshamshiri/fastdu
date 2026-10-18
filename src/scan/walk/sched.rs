//! Reads directories ahead of the emitter on background threads.
//!
//! Every directory to descend into becomes a task. Worker threads take tasks
//! from a stack, so they read ahead close to the emitter's depth-first
//! position, and park the results until the emitter asks for them. The
//! emitter never waits for a task that nobody runs: if the task it needs has
//! not been started, it reads that directory itself.
//!
//! Large directories are inspected in chunks that idle threads help with
//! (see [`Scheduler::inspect_shared`]); helping takes precedence over
//! starting new directories.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;

use super::dir::{CHUNK, Ctx, Inspection, RawListing, Task, list_task};
use crate::scan::Item;

/// Identifies a task within one scan.
pub(super) type TaskId = u64;

/// How many entries of read-ahead listings may wait for the emitter.
const MAX_BUFFERED_ENTRIES: usize = 1 << 18;

/// How often a worker that is held back by the descriptor budget re-checks
/// it; descriptors are released without notifying the scheduler.
const BUDGET_RECHECK: Duration = Duration::from_millis(5);

/// An entry of a listing; directories to descend into refer to their task.
pub(super) struct ListedEntry {
    pub item: Item,
    pub child: Option<TaskId>,
}

pub(super) struct Listing {
    pub error: bool,
    pub entries: Vec<ListedEntry>,
}

enum Slot {
    Queued(Task),
    Running,
    Done(Listing),
}

/// A large directory being inspected by several threads.
struct Shared {
    job: Inspection,
    chunks: usize,
    /// The next chunk to hand out.
    next: AtomicUsize,
    results: Mutex<Vec<(usize, (Item, bool))>>,
    finished: AtomicUsize,
}

impl Shared {
    /// Takes and inspects one chunk; returns whether there was one.
    fn work_one(&self, ctx: &Ctx) -> bool {
        let chunk = self.next.fetch_add(1, Ordering::Relaxed);
        if chunk >= self.chunks {
            return false;
        }
        let start = chunk * CHUNK;
        let end = (start + CHUNK).min(self.job.order.len());
        let mut out = Vec::with_capacity(end - start);
        self.job
            .inspect_range(start..end, ctx, &mut |i, r| out.push((i, r)));
        self.results
            .lock()
            .expect("inspection results poisoned")
            .extend(out);
        self.finished.fetch_add(1, Ordering::Release);
        true
    }

    fn has_chunks(&self) -> bool {
        self.next.load(Ordering::Relaxed) < self.chunks
    }
}

#[derive(Default)]
struct State {
    slots: HashMap<TaskId, Slot>,
    /// Task ids in the order workers should take them (last first). Ids of
    /// tasks the emitter claimed stay here and are skipped.
    queue: Vec<TaskId>,
    next_id: TaskId,
    /// Entries in `Done` listings.
    buffered: usize,
    /// Large directories with chunks left to inspect.
    shared: Vec<Arc<Shared>>,
    /// Threads waiting on the condition variable.
    waiting: usize,
    shutdown: bool,
}

impl State {
    /// Turns the child directories of a listing into queued tasks.
    fn register(&mut self, raw: RawListing) -> Listing {
        let mut ids = Vec::new();
        let entries = raw
            .entries
            .into_iter()
            .map(|e| ListedEntry {
                item: e.item,
                child: e.descend.map(|task| {
                    let id = self.next_id;
                    self.next_id += 1;
                    self.slots.insert(id, Slot::Queued(task));
                    ids.push(id);
                    id
                }),
            })
            .collect();
        // The first child ends up on top of the stack.
        self.queue.extend(ids.into_iter().rev());
        Listing {
            error: raw.error,
            entries,
        }
    }

    /// Takes the next queued task, if any.
    fn pop_queued(&mut self) -> Option<(TaskId, Task)> {
        while let Some(id) = self.queue.pop() {
            if let Some(slot @ Slot::Queued(_)) = self.slots.get_mut(&id) {
                let Slot::Queued(task) = std::mem::replace(slot, Slot::Running) else {
                    unreachable!()
                };
                return Some((id, task));
            }
        }
        None
    }

    fn has_queued(&self) -> bool {
        self.queue
            .iter()
            .any(|id| matches!(self.slots.get(id), Some(Slot::Queued(_))))
    }

    /// A large directory that still has chunks to hand out.
    fn shared_work(&mut self) -> Option<Arc<Shared>> {
        self.shared.retain(|s| s.has_chunks());
        self.shared.first().cloned()
    }
}

/// What a worker does next.
enum Work {
    Help(Arc<Shared>),
    Read(TaskId, Task),
}

pub(super) struct Scheduler {
    state: Mutex<State>,
    changed: Condvar,
    ctx: Arc<Ctx>,
}

impl Scheduler {
    pub fn new(ctx: Arc<Ctx>) -> Scheduler {
        Scheduler {
            state: Mutex::new(State::default()),
            changed: Condvar::new(),
            ctx,
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().expect("scheduler state poisoned")
    }

    /// Wakes waiting threads after the state changed. Waking costs a system
    /// call, so it is skipped when nobody waits.
    fn notify(&self, st: MutexGuard<'_, State>) {
        let waiting = st.waiting > 0;
        drop(st);
        if waiting {
            self.changed.notify_all();
        }
    }

    fn wait<'a>(&self, mut st: MutexGuard<'a, State>) -> MutexGuard<'a, State> {
        st.waiting += 1;
        let mut st = self.changed.wait(st).expect("scheduler state poisoned");
        st.waiting -= 1;
        st
    }

    fn wait_timeout<'a>(
        &self,
        mut st: MutexGuard<'a, State>,
        d: Duration,
    ) -> MutexGuard<'a, State> {
        st.waiting += 1;
        let mut st = self
            .changed
            .wait_timeout(st, d)
            .expect("scheduler state poisoned")
            .0;
        st.waiting -= 1;
        st
    }

    /// Registers a listing the emitter read itself.
    pub fn register(&self, raw: RawListing) -> Listing {
        let mut st = self.lock();
        let listing = st.register(raw);
        self.notify(st);
        listing
    }

    /// The listing of a task, reading it on this thread if no worker has
    /// started it. `before_wait` runs once if the call has to wait for a
    /// worker.
    pub fn take(&self, id: TaskId, before_wait: &mut dyn FnMut()) -> Listing {
        let mut st = self.lock();
        let mut waited = false;
        loop {
            match st.slots.get_mut(&id).expect("unknown task") {
                Slot::Done(_) => {
                    let Some(Slot::Done(listing)) = st.slots.remove(&id) else {
                        unreachable!()
                    };
                    st.buffered -= listing.entries.len();
                    self.notify(st);
                    return listing;
                }
                slot @ Slot::Queued(_) => {
                    let Slot::Queued(task) = std::mem::replace(slot, Slot::Running) else {
                        unreachable!()
                    };
                    drop(st);
                    let raw = list_task(task, &self.ctx, self);
                    let mut st = self.lock();
                    st.slots.remove(&id);
                    let listing = st.register(raw);
                    self.notify(st);
                    return listing;
                }
                Slot::Running => {
                    if !waited {
                        waited = true;
                        drop(st);
                        before_wait();
                        st = self.lock();
                        continue;
                    }
                    st = self.wait(st);
                }
            }
        }
    }

    /// Inspects a large directory with the help of idle threads; the
    /// results are in the directory's own order, so the output does not
    /// depend on who inspected what.
    pub fn inspect_shared(&self, job: Inspection, ctx: &Ctx) -> Vec<Option<(Item, bool)>> {
        let len = job.raw.len();
        let shared = Arc::new(Shared {
            chunks: job.order.len().div_ceil(CHUNK),
            job,
            next: AtomicUsize::new(0),
            results: Mutex::new(Vec::with_capacity(len)),
            finished: AtomicUsize::new(0),
        });
        let mut st = self.lock();
        st.shared.push(Arc::clone(&shared));
        self.notify(st);
        while shared.work_one(ctx) {}
        let mut st = self.lock();
        while shared.finished.load(Ordering::Acquire) < shared.chunks {
            st = self.wait(st);
        }
        drop(st);
        let mut out: Vec<Option<(Item, bool)>> =
            std::iter::repeat_with(|| None).take(len).collect();
        for (i, r) in shared
            .results
            .lock()
            .expect("inspection results poisoned")
            .drain(..)
        {
            out[i] = Some(r);
        }
        out
    }

    /// The loop of a worker thread; returns after [`Scheduler::shutdown`].
    pub fn work(&self) {
        loop {
            let mut st = self.lock();
            let work = loop {
                if st.shutdown {
                    return;
                }
                if let Some(shared) = st.shared_work() {
                    break Work::Help(shared);
                }
                let room = st.buffered < MAX_BUFFERED_ENTRIES;
                if room && self.ctx.may_open_dir() {
                    if let Some((id, task)) = st.pop_queued() {
                        break Work::Read(id, task);
                    }
                    st = self.wait(st);
                } else if room && st.has_queued() {
                    // Held back only by the descriptor budget.
                    st = self.wait_timeout(st, BUDGET_RECHECK);
                } else {
                    st = self.wait(st);
                }
            };
            drop(st);
            match work {
                Work::Help(shared) => {
                    shared.work_one(&self.ctx);
                    // The owner of the directory may be waiting for this
                    // chunk.
                    let st = self.lock();
                    self.notify(st);
                }
                Work::Read(id, task) => {
                    let raw = list_task(task, &self.ctx, self);
                    let mut st = self.lock();
                    let listing = st.register(raw);
                    st.buffered += listing.entries.len();
                    st.slots.insert(id, Slot::Done(listing));
                    self.notify(st);
                }
            }
        }
    }

    /// Stops all workers once they finish their current directory.
    pub fn shutdown(&self) {
        let mut st = self.lock();
        st.shutdown = true;
        drop(st);
        self.changed.notify_all();
    }
}
