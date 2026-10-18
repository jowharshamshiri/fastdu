//! Reads directories ahead of the emitter on background threads.
//!
//! Every directory to descend into becomes a task. Worker threads take tasks
//! from a stack, so they read ahead close to the emitter's depth-first
//! position, and park the results until the emitter asks for them. The
//! emitter never waits for a task that nobody runs: if the task it needs has
//! not been started, it reads that directory itself.

use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;

use super::dir::{Ctx, RawListing, Task, list_task};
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

#[derive(Default)]
struct State {
    slots: HashMap<TaskId, Slot>,
    /// Task ids in the order workers should take them (last first). Ids of
    /// tasks the emitter claimed stay here and are skipped.
    queue: Vec<TaskId>,
    next_id: TaskId,
    /// Entries in `Done` listings.
    buffered: usize,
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

    /// Registers a listing the emitter read itself.
    pub fn register(&self, raw: RawListing) -> Listing {
        let listing = self.lock().register(raw);
        self.changed.notify_all();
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
                    drop(st);
                    self.changed.notify_all();
                    return listing;
                }
                slot @ Slot::Queued(_) => {
                    let Slot::Queued(task) = std::mem::replace(slot, Slot::Running) else {
                        unreachable!()
                    };
                    drop(st);
                    let raw = list_task(task, &self.ctx);
                    let mut st = self.lock();
                    st.slots.remove(&id);
                    let listing = st.register(raw);
                    drop(st);
                    self.changed.notify_all();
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
                    st = self.changed.wait(st).expect("scheduler state poisoned");
                }
            }
        }
    }

    /// The loop of a worker thread; returns after [`Scheduler::shutdown`].
    pub fn work(&self) {
        loop {
            let mut st = self.lock();
            let (id, task) = loop {
                if st.shutdown {
                    return;
                }
                let room = st.buffered < MAX_BUFFERED_ENTRIES;
                if room && self.ctx.may_open_dir() {
                    if let Some(next) = st.pop_queued() {
                        break next;
                    }
                    st = self.changed.wait(st).expect("scheduler state poisoned");
                } else if room && st.has_queued() {
                    // Held back only by the descriptor budget.
                    st = self
                        .changed
                        .wait_timeout(st, BUDGET_RECHECK)
                        .expect("scheduler state poisoned")
                        .0;
                } else {
                    st = self.changed.wait(st).expect("scheduler state poisoned");
                }
            };
            drop(st);
            let raw = list_task(task, &self.ctx);
            let mut st = self.lock();
            let listing = st.register(raw);
            st.buffered += listing.entries.len();
            st.slots.insert(id, Slot::Done(listing));
            drop(st);
            self.changed.notify_all();
        }
    }

    /// Stops all workers once they finish their current directory.
    pub fn shutdown(&self) {
        self.lock().shutdown = true;
        self.changed.notify_all();
    }
}
