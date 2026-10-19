//! Deleting files and directories that are present in the tree.
//!
//! Only items known to the tree are removed: a directory is removed after its
//! known contents, and if anything unexpected remains in it, removing it fails
//! and the error is reported.
//!
//! The deletion itself works on a [`DeletePlan`] — a copy of the relevant
//! part of the tree — and reports what it removed; the owner of the tree
//! applies those removals. [`DeleteJob`] runs it on a background thread.

use std::ffi::CString;
use std::io;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::model::{NodeId, Tree};
use crate::scan::Cancel;
use crate::sys;

/// What to do after a failure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    Abort,
    Ignore,
    /// Ignore this and all further failures.
    IgnoreAll,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Everything that could be deleted was (failures may have been ignored).
    Finished,
    Aborted,
}

/// Receives the course of a deletion.
pub trait DeleteReport {
    /// `node` is about to be deleted.
    fn progress(&mut self, node: NodeId);
    /// `node` is gone. Nodes are reported after everything below them.
    fn removed(&mut self, node: NodeId);
    /// Deleting `node` failed; how to continue?
    fn failed(&mut self, node: NodeId, error: &io::Error) -> Decision;
}

struct PlanNode {
    id: NodeId,
    name: CString,
    is_dir: bool,
    children: Vec<usize>,
}

/// What to delete: a node and everything below it, as known to the tree.
pub struct DeletePlan {
    /// Path of the directory containing the target.
    parent: CString,
    /// The target first; children refer to indices.
    nodes: Vec<PlanNode>,
}

impl DeletePlan {
    pub fn new(tree: &Tree, target: NodeId) -> DeletePlan {
        let parent = tree[target]
            .parent()
            .expect("the top-level directory cannot be deleted");
        let mut nodes = Vec::new();
        let mut pending = vec![(target, None::<usize>)];
        while let Some((id, parent_index)) = pending.pop() {
            let index = nodes.len();
            nodes.push(PlanNode {
                id,
                name: CString::new(tree[id].name()).expect("names contain no NUL"),
                is_dir: tree[id].is_dir(),
                children: Vec::new(),
            });
            if let Some(p) = parent_index {
                nodes[p].children.push(index);
            }
            pending.extend(tree.children(id).map(|c| (c, Some(index))));
        }
        DeletePlan {
            parent: CString::new(tree.path_of(parent)).expect("paths contain no NUL"),
            nodes,
        }
    }
}

/// A directory being emptied.
struct Frame {
    index: usize,
    fd: OwnedFd,
    next_child: usize,
    /// Some of its contents remain, so it cannot be removed.
    kept_contents: bool,
}

struct Run<'a> {
    plan: &'a DeletePlan,
    report: &'a mut dyn DeleteReport,
    ignore_all: &'a mut bool,
}

impl Run<'_> {
    /// Handles the result of deleting a node. `Err` means abort.
    fn settle(
        &mut self,
        index: usize,
        result: io::Result<()>,
        parent: Option<&mut Frame>,
    ) -> Result<(), ()> {
        let node = &self.plan.nodes[index];
        match result {
            Ok(()) => {
                self.report.removed(node.id);
                Ok(())
            }
            Err(e) => {
                if let Some(parent) = parent {
                    parent.kept_contents = true;
                }
                if *self.ignore_all {
                    return Ok(());
                }
                match self.report.failed(node.id, &e) {
                    Decision::Abort => Err(()),
                    Decision::Ignore => Ok(()),
                    Decision::IgnoreAll => {
                        *self.ignore_all = true;
                        Ok(())
                    }
                }
            }
        }
    }
}

/// Deletes everything in the plan, children before their directory.
/// `ignore_all` is the "ignore all errors" choice; it is updated when the
/// user makes it.
pub fn execute(
    plan: &DeletePlan,
    cancel: &Cancel,
    ignore_all: &mut bool,
    report: &mut dyn DeleteReport,
) -> Outcome {
    let mut run = Run {
        plan,
        report,
        ignore_all,
    };
    // Not by following symlinks: what was scanned may have been replaced.
    let base = match sys::open_dir_path(plan.parent.as_bytes()) {
        Ok(fd) => fd,
        Err(e) => {
            return match run.settle(0, Err(e), None) {
                Ok(()) => Outcome::Finished,
                Err(()) => Outcome::Aborted,
            };
        }
    };

    let mut stack: Vec<Frame> = Vec::new();
    let mut visit = Some(0);
    loop {
        if let Some(index) = visit.take() {
            if cancel.is_cancelled() {
                return Outcome::Aborted;
            }
            let node = &plan.nodes[index];
            run.report.progress(node.id);
            let parent: BorrowedFd<'_> = stack.last().map_or(base.as_fd(), |f| f.fd.as_fd());
            if node.is_dir {
                match sys::open_dir_at(parent, &node.name) {
                    Ok(fd) => stack.push(Frame {
                        index,
                        fd,
                        next_child: 0,
                        kept_contents: false,
                    }),
                    Err(e) => {
                        if run.settle(index, Err(e), stack.last_mut()).is_err() {
                            return Outcome::Aborted;
                        }
                    }
                }
            } else {
                let result = sys::unlink_at(parent, &node.name, false);
                if run.settle(index, result, stack.last_mut()).is_err() {
                    return Outcome::Aborted;
                }
            }
        }

        let Some(top) = stack.last_mut() else {
            return Outcome::Finished;
        };
        let children = &plan.nodes[top.index].children;
        if top.next_child < children.len() {
            visit = Some(children[top.next_child]);
            top.next_child += 1;
            continue;
        }
        let done = stack.pop().expect("frame exists");
        drop(done.fd);
        if done.kept_contents {
            if let Some(parent) = stack.last_mut() {
                parent.kept_contents = true;
            }
            continue;
        }
        let parent = stack.last().map_or(base.as_fd(), |f| f.fd.as_fd());
        let result = sys::unlink_at(parent, &plan.nodes[done.index].name, true);
        if run.settle(done.index, result, stack.last_mut()).is_err() {
            return Outcome::Aborted;
        }
    }
}

/// How often progress and removals are passed on.
const REPORT_INTERVAL: Duration = Duration::from_millis(50);

#[derive(Debug)]
pub enum DeleteMsg {
    /// The node being deleted.
    Progress(NodeId),
    /// Nodes that are gone, in the order they were removed.
    Removed(Vec<NodeId>),
    /// Deleting `node` failed; the job waits for the answer on `reply`.
    /// All removals before the failure have been sent.
    Failed {
        node: NodeId,
        error: io::Error,
        reply: Sender<Decision>,
    },
    /// The last message; all removals have been sent before it.
    Finished { outcome: Outcome, ignore_all: bool },
}

struct ChannelReport {
    tx: Sender<DeleteMsg>,
    removed: Vec<NodeId>,
    last_sent: Instant,
}

impl ChannelReport {
    /// Sends a message. The receiver is only dropped together with the
    /// [`DeleteJob`], whose owner waits for the job to finish first; a
    /// failed send therefore means the owner is unwinding from a panic, and
    /// the job stops at its next cancellation check.
    fn send(&self, msg: DeleteMsg) {
        let _ = self.tx.send(msg);
    }

    fn send_removed(&mut self) {
        if !self.removed.is_empty() {
            let removed = std::mem::take(&mut self.removed);
            self.send(DeleteMsg::Removed(removed));
        }
        self.last_sent = Instant::now();
    }
}

impl DeleteReport for ChannelReport {
    fn progress(&mut self, node: NodeId) {
        if self.last_sent.elapsed() >= REPORT_INTERVAL {
            self.send_removed();
            self.send(DeleteMsg::Progress(node));
        }
    }

    fn removed(&mut self, node: NodeId) {
        self.removed.push(node);
    }

    fn failed(&mut self, node: NodeId, error: &io::Error) -> Decision {
        self.send_removed();
        let (reply, answer) = mpsc::channel();
        self.send(DeleteMsg::Failed {
            node,
            error: clone_error(error),
            reply,
        });
        // Without an answer (the owner is gone), stop.
        answer.recv().unwrap_or(Decision::Abort)
    }
}

/// io::Error is not Clone; OS errors are fully described by their code.
fn clone_error(e: &io::Error) -> io::Error {
    match e.raw_os_error() {
        Some(code) => io::Error::from_raw_os_error(code),
        None => io::Error::new(e.kind(), e.to_string()),
    }
}

/// A deletion running on a background thread.
pub struct DeleteJob {
    rx: Receiver<DeleteMsg>,
    cancel: Cancel,
    thread: Option<JoinHandle<()>>,
}

impl DeleteJob {
    pub fn spawn(plan: DeletePlan, ignore_all: bool) -> io::Result<DeleteJob> {
        let (tx, rx) = mpsc::channel();
        let cancel = Cancel::new();
        let job_cancel = cancel.clone();
        let thread = thread::Builder::new()
            .name("fastdu-delete".to_owned())
            .spawn(move || {
                let mut ignore_all = ignore_all;
                let mut report = ChannelReport {
                    tx,
                    removed: Vec::new(),
                    last_sent: Instant::now(),
                };
                let outcome = execute(&plan, &job_cancel, &mut ignore_all, &mut report);
                report.send_removed();
                report.send(DeleteMsg::Finished {
                    outcome,
                    ignore_all,
                });
            })?;
        Ok(DeleteJob {
            rx,
            cancel,
            thread: Some(thread),
        })
    }

    /// Asks the job to stop after the item it is working on. Its
    /// [`DeleteMsg::Finished`] message still follows.
    pub fn cancel(&self) {
        self.cancel.cancel();
    }

    /// The next message, waiting at most `timeout`.
    pub fn recv(&mut self, timeout: Duration) -> Option<DeleteMsg> {
        match self.rx.recv_timeout(timeout) {
            Ok(msg) => Some(msg),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => {
                let thread = self.thread.take().expect("job thread joined twice");
                match thread.join() {
                    Err(panic) => std::panic::resume_unwind(panic),
                    Ok(()) => unreachable!("delete job ended without reporting"),
                }
            }
        }
    }

    /// Waits for the thread after its [`DeleteMsg::Finished`] message.
    pub fn finish(mut self) {
        let thread = self.thread.take().expect("job thread joined twice");
        if let Err(panic) = thread.join() {
            std::panic::resume_unwind(panic);
        }
    }
}

impl Drop for DeleteJob {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}
