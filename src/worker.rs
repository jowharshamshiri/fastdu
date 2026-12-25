//! A thread that works on one thing for another thread, its owner: it
//! sends messages while it works and returns a result when it ends.
//!
//! The end is not a message, which could be missed or left out: a worker
//! has ended when its function has returned (or panicked), [`Worker::poll`]
//! says so however often it is asked, after everything sent before, and the
//! result is had by giving the worker up with [`Worker::finish`].

use std::collections::VecDeque;
use std::io;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::scan::Cancel;

/// What a worker has for its owner.
#[derive(Debug, PartialEq, Eq)]
pub enum Next<M> {
    Message(M),
    /// Nothing at the moment.
    Nothing,
    /// The worker has ended and all its messages have been taken.
    Ended,
}

/// Cancels when the worker is dropped.
struct CancelOnDrop(Cancel);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

/// A running (or ended) worker that sends `M`s and results in a `T`.
///
/// Dropping it abandons the work: it is cancelled and left to end on its
/// own, as its thread may be blocked by a slow file system or pipe.
pub struct Worker<M, T> {
    /// Messages received or put back, not taken yet.
    ready: VecDeque<M>,
    rx: Receiver<M>,
    thread: JoinHandle<T>,
    cancel: CancelOnDrop,
}

impl<M: Send + 'static, T: Send + 'static> Worker<M, T> {
    /// Runs `work` on a thread called `name`.
    pub(crate) fn start(
        name: &str,
        work: impl FnOnce(&Sender<M>, &Cancel) -> T + Send + 'static,
    ) -> io::Result<Worker<M, T>> {
        let (tx, rx) = mpsc::channel();
        let cancel = Cancel::new();
        let work_cancel = cancel.clone();
        let thread = thread::Builder::new()
            .name(name.to_owned())
            // The channel is open until `work` is over: closed, it tells
            // the end.
            .spawn(move || work(&tx, &work_cancel))?;
        Ok(Worker {
            ready: VecDeque::new(),
            rx,
            thread,
            cancel: CancelOnDrop(cancel),
        })
    }

    /// Takes the next message, without waiting.
    pub fn poll(&mut self) -> Next<M> {
        if let Some(msg) = self.ready.pop_front() {
            return Next::Message(msg);
        }
        match self.rx.try_recv() {
            Ok(msg) => Next::Message(msg),
            Err(TryRecvError::Empty) => Next::Nothing,
            Err(TryRecvError::Disconnected) => Next::Ended,
        }
    }

    /// Puts back what is left of a message: [`Worker::poll`] returns it
    /// next.
    pub fn put_back(&mut self, msg: M) {
        self.ready.push_front(msg);
    }

    /// Waits until [`Worker::poll`] has something to say, a message or the
    /// end, but at most `timeout`.
    pub fn wait(&mut self, timeout: Duration) {
        if !self.ready.is_empty() {
            return;
        }
        match self.rx.recv_timeout(timeout) {
            Ok(msg) => self.ready.push_back(msg),
            // Poll tells these apart.
            Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => {}
        }
    }

    /// The result, waiting for the worker if it has not ended. Messages not
    /// taken are lost; a panic of the worker is passed on.
    pub fn finish(self) -> T {
        match self.thread.join() {
            Ok(result) => result,
            Err(panic) => std::panic::resume_unwind(panic),
        }
    }
}

/// The result of work whose owner may ask it to stop and still wants to know
/// how it ended. Other work is only cancelled by dropping its [`Worker`], so
/// an owner that takes its result never finds it cancelled.
pub trait Stoppable {}

impl<M, T: Stoppable> Worker<M, T> {
    /// Asks the worker to stop. What it did until then is still reported.
    pub fn cancel(&self) {
        self.cancel.0.cancel();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::panic::{AssertUnwindSafe, catch_unwind};

    const LONG: Duration = Duration::from_secs(60);

    #[test]
    fn the_end_is_told_after_all_messages_and_again_whenever_asked() {
        let mut w = Worker::start("test", |tx, _| {
            tx.send(1).unwrap();
            tx.send(2).unwrap();
            "result"
        })
        .unwrap();
        w.wait(LONG);
        // Waiting again does not go past a message not taken yet.
        w.wait(LONG);
        assert_eq!(w.poll(), Next::Message(1));
        w.put_back(1);
        w.wait(LONG);
        assert_eq!(w.poll(), Next::Message(1));
        w.wait(LONG);
        assert_eq!(w.poll(), Next::Message(2));
        for _ in 0..3 {
            w.wait(LONG);
            assert_eq!(w.poll(), Next::Ended);
        }
        assert_eq!(w.finish(), "result");
    }

    #[test]
    fn a_running_worker_has_nothing_until_it_is_stopped() {
        struct Stopped;
        impl Stoppable for Stopped {}
        let mut w = Worker::<(), Stopped>::start("test", |_, cancel| {
            while !cancel.is_cancelled() {
                thread::sleep(Duration::from_millis(1));
            }
            Stopped
        })
        .unwrap();
        w.wait(Duration::from_millis(5));
        assert_eq!(w.poll(), Next::Nothing);
        w.cancel();
        w.wait(LONG);
        assert_eq!(w.poll(), Next::Ended);
        let Stopped = w.finish();
    }

    #[test]
    fn a_dropped_worker_is_cancelled() {
        let (tx, rx) = mpsc::channel();
        let w = Worker::<(), ()>::start("test", move |_, cancel| {
            while !cancel.is_cancelled() {
                thread::sleep(Duration::from_millis(1));
            }
            tx.send(()).unwrap();
        })
        .unwrap();
        drop(w);
        rx.recv_timeout(LONG).expect("the worker stops");
    }

    #[test]
    fn a_panic_ends_the_worker_and_is_passed_on() {
        let mut w = Worker::<(), ()>::start("test", |_, _| panic!("broken")).unwrap();
        w.wait(LONG);
        assert_eq!(w.poll(), Next::Ended);
        let panic = catch_unwind(AssertUnwindSafe(|| w.finish())).unwrap_err();
        assert_eq!(panic.downcast_ref(), Some(&"broken"));
    }
}
