//! Keeping the cache file up to date while browsing.
//!
//! The tree is encoded on the interface thread a part at a time, between
//! frames, while nothing else changes it; the encoded data is written to
//! disk by a thread of its own.

use std::io;
use std::path::PathBuf;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::cache::CacheDir;
use crate::cache::format::{HeaderMeta, History, TreeEncoder};
use crate::errors::strerror;
use crate::job::unix_now;
use crate::model::Tree;

fn write_error(dir: &CacheDir, e: &io::Error) -> String {
    format!(
        "Can't write the cache in {}: {}",
        dir.path().display(),
        strerror(e)
    )
}

/// Nodes encoded per step: a few milliseconds of work.
const STEP_ITEMS: usize = 20_000;

/// Least time between two saves made because the tree changed while
/// browsing; quitting always saves.
const SAVE_INTERVAL: Duration = Duration::from_secs(300);

enum State {
    Idle,
    Encoding {
        /// Boxed: the compressor's state is large.
        enc: Box<TreeEncoder<Vec<u8>>>,
        /// Full path of the top-level directory.
        root: Vec<u8>,
    },
    Writing(JoinHandle<io::Result<PathBuf>>),
}

pub(super) struct Saver {
    dir: CacheDir,
    fingerprint: u64,
    state: State,
    /// The tree changed since the last save began.
    unsaved: bool,
    last_start: Option<Instant>,
}

impl Saver {
    pub fn new(dir: CacheDir, fingerprint: u64) -> Saver {
        Saver {
            dir,
            fingerprint,
            state: State::Idle,
            unsaved: false,
            last_start: None,
        }
    }

    /// Records that the tree changed.
    pub fn changed(&mut self) {
        self.unsaved = true;
    }

    /// Whether a save is being encoded; the tree must not change until it
    /// is done.
    pub fn encoding(&self) -> bool {
        matches!(self.state, State::Encoding { .. })
    }

    /// Begins saving the tree, after the previous save is written. The
    /// tree's data is up to date with the system's change `history` if
    /// that is given: only when every directory is current.
    pub fn start(&mut self, tree: &Tree, history: Option<History>) -> Result<(), String> {
        self.wait()?;
        let root = tree.root().expect("saving an empty tree");
        assert!(
            history.is_none() || tree[root].pending() == 0,
            "a change history only describes a current tree"
        );
        let meta = HeaderMeta {
            fingerprint: self.fingerprint,
            created: unix_now(),
            history,
        };
        self.state = State::Encoding {
            enc: Box::new(TreeEncoder::new(root, Vec::new(), meta)),
            root: tree.path_of(root),
        };
        self.unsaved = false;
        self.last_start = Some(Instant::now());
        Ok(())
    }

    /// Begins a save if the tree changed and everything in it is current,
    /// unless one was made recently or one is still being written (it is
    /// never waited for). `first_read` says that the whole tree was just
    /// read for the first time in this session, which is always worth
    /// saving; later changes are saved at most every [`SAVE_INTERVAL`]: the
    /// cache may itself be in the tree, and writing it is a change.
    pub fn start_if_due(
        &mut self,
        tree: &Tree,
        first_read: bool,
        history: Option<History>,
    ) -> Result<(), String> {
        let current = tree.root().is_some_and(|r| tree[r].pending() == 0);
        let recent = self.last_start.is_some_and(|t| t.elapsed() < SAVE_INTERVAL);
        let busy = !matches!(self.state, State::Idle);
        if self.unsaved && current && !busy && (first_read || !recent) {
            self.start(tree, history)?;
        }
        Ok(())
    }

    /// Encodes the next part of the tree; once all of it is encoded, the
    /// data is written in the background. A finished write is checked.
    pub fn step(&mut self, tree: &Tree, items: usize) -> Result<(), String> {
        match &mut self.state {
            State::Idle => Ok(()),
            State::Writing(handle) => {
                if handle.is_finished() {
                    self.wait()?;
                }
                Ok(())
            }
            State::Encoding { enc, .. } => {
                // Encoding into memory fails only if compression does.
                if !enc
                    .step(tree, items)
                    .map_err(|e| write_error(&self.dir, &e))?
                {
                    return Ok(());
                }
                let State::Encoding { enc, root } = std::mem::replace(&mut self.state, State::Idle)
                else {
                    unreachable!("the state was just matched");
                };
                let data = enc.finish().map_err(|e| write_error(&self.dir, &e))?;
                let dir = self.dir.clone();
                let fingerprint = self.fingerprint;
                let handle = thread::Builder::new()
                    .name("fastdu-save".to_owned())
                    .spawn(move || dir.write(&root, fingerprint, &data))
                    .map_err(|e| write_error(&self.dir, &e))?;
                self.state = State::Writing(handle);
                Ok(())
            }
        }
    }

    /// Encodes a part of the tree (see [`Saver::step`]).
    pub fn work(&mut self, tree: &Tree) -> Result<(), String> {
        self.step(tree, STEP_ITEMS)
    }

    /// Completes the encoding in progress at once, so the tree may change.
    pub fn finish_encoding(&mut self, tree: &Tree) -> Result<(), String> {
        if self.encoding() {
            self.step(tree, usize::MAX)?;
        }
        Ok(())
    }

    /// Waits until the save in progress is written.
    fn wait(&mut self) -> Result<(), String> {
        match std::mem::replace(&mut self.state, State::Idle) {
            State::Writing(handle) => match handle.join() {
                Ok(result) => result.map(drop).map_err(|e| write_error(&self.dir, &e)),
                Err(panic) => std::panic::resume_unwind(panic),
            },
            State::Encoding { .. } => unreachable!("waiting for a save that is still encoding"),
            State::Idle => Ok(()),
        }
    }

    /// Before quitting: saves the tree if it changed since the last save
    /// and waits until everything is written. `history` as for
    /// [`Saver::start`]; it is left out unless every directory is current.
    pub fn close(&mut self, tree: &Tree, history: Option<History>) -> Result<(), String> {
        self.finish_encoding(tree)?;
        if self.unsaved {
            let current = tree.root().is_some_and(|r| tree[r].pending() == 0);
            self.start(tree, history.filter(|_| current))?;
            self.finish_encoding(tree)?;
        }
        self.wait()
    }
}
