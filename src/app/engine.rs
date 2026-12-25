//! The engine: the thread that owns the tree and does all the work on it
//! (loading, scanning, checking, watching for changes, saving the cache,
//! keeping track of deletions), so that the interface thread only reads
//! keys and draws. Between small slices of work it takes [`Command`]s; what
//! the interface shows it sends as [`Update`]s: the listing of the open
//! directory as a snapshot, the status panel, messages.

use std::collections::VecDeque;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use super::disk::DiskProbe;
use super::save::Saver;
use crate::build::TreeBuilder;
use crate::cache::CacheDir;
use crate::delete::{Decision, DeleteJob, DeleteMsg, DeletePlan, Deleted};
use crate::errors::strerror;
use crate::format::display_bytes;
use crate::job::{Destination, ScanJob, ScanMsg, Source};
use crate::model::{Flags, NodeId, NodeRef, Tree};
use crate::scan::{Outcome, Root, ScanOptions};
use crate::ui::listing::{Listing, Sort};
use crate::ui::panel::{Activity, Disk, Status};
use crate::ui::term::Waker;
use crate::verify::{Focus, Verifier};
use crate::watch::{self, Change, Watcher};
use crate::worker::Next;

/// What the engine is asked to do. Commands that change the listing carry
/// a sequence number, which the listing made after them answers.
pub(super) enum Command {
    /// Show this directory.
    Open {
        dir: NodeRef,
        seq: u64,
    },
    Sort {
        sort: Sort,
        seq: u64,
    },
    Hide {
        hide: bool,
        seq: u64,
    },
    /// The directories on screen, top to bottom: they are read first.
    Visible(Vec<NodeRef>),
    /// Check everything below this directory again.
    Refresh(NodeRef),
    /// Anything below this directory may have changed (a shell ran there).
    Changed(NodeRef),
    Delete {
        target: NodeRef,
        ignore_all: bool,
    },
    /// Stop the deletion after the current item.
    CancelDelete,
    /// The paths of the other links of this file.
    Links(NodeRef),
    Quit,
}

/// The course of a deletion.
pub(super) enum DeleteUpdate {
    /// The item being deleted.
    Progress(Vec<u8>),
    /// Deleting failed; the deletion waits for the answer on `reply`.
    Failed {
        path: Vec<u8>,
        error: String,
        reply: Sender<Decision>,
    },
    /// It ended, finished or stopped; `ignore_all` is the "ignore all
    /// errors" choice as it is now.
    Finished { ignore_all: bool },
}

/// What the interface shows.
pub(super) enum Update {
    /// The open directory, as it is now.
    Listing(Arc<Listing>),
    /// There is nothing to list (the tree was emptied).
    NoListing,
    Status(Status),
    Message(String),
    /// The tree was loaded from a cache written then.
    CachedSince(u64),
    Links {
        node: NodeRef,
        paths: Vec<Vec<u8>>,
    },
    Delete(DeleteUpdate),
    /// Loading an import failed: once its message is read, the program ends
    /// with a failure.
    Fatal,
}

/// What to browse.
pub(super) enum Start {
    /// A directory, opened already; `cache` is where its caches live,
    /// unless caching is off.
    Scan { root: Root, cache: Option<CacheDir> },
    /// An export read from `reader`.
    Import {
        reader: Box<dyn io::Read + Send>,
        name: Vec<u8>,
    },
}

pub(super) struct Setup {
    pub start: Start,
    pub scan: ScanOptions,
    pub extended: bool,
    /// Least time between two listings or status updates of the same kind.
    pub update_delay: Duration,
}

/// Where loaded data comes from.
enum LoadKind {
    /// A cache of the scanned directory or of one of its ancestors.
    Cache {
        file: PathBuf,
        created: u64,
        from_ancestor: bool,
        /// The system's history of changes since the cache was written is
        /// replayed by the watcher.
        replay: bool,
    },
    Import {
        name: String,
    },
}

/// Data being loaded into the tree.
struct Loading {
    job: ScanJob,
    builder: TreeBuilder,
    kind: LoadKind,
    items: u64,
    current: Vec<u8>,
    /// The top-level directory of a cache was found to be the scanned one.
    checked: bool,
}

/// Where the tree came from.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Origin {
    Scanned,
    Cached,
    Imported(String),
}

/// What the tree is going through; a change is shown at once.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Loading,
    Scanning,
    Checking,
    Current,
    Imported,
    Stopped,
}

/// How long one turn of the loop may spend applying loaded data.
const LOAD_BUDGET: Duration = Duration::from_millis(10);

/// How many loaded items are applied between looks at the clock.
const LOAD_CHECK: u32 = 256;

/// How long one turn of the loop may spend letting the watcher take the
/// tree in.
const ATTACH_STEP: Duration = Duration::from_millis(10);

/// How long the engine waits for results before it looks at its commands
/// again.
const WAIT: Duration = Duration::from_millis(5);

/// Why changes are not watched.
fn unwatched(e: &io::Error) -> String {
    format!(
        "Changes show up only when directories are checked again: watching failed ({}).",
        strerror(e)
    )
}

fn job_error(e: &io::Error) -> String {
    format!("Can't start a background thread: {}", strerror(e))
}

/// The engine's thread, as the interface holds it.
pub(super) struct EngineHandle {
    commands: Sender<Command>,
    updates: Receiver<Update>,
    thread: Option<JoinHandle<Result<(), String>>>,
}

impl EngineHandle {
    /// Starts the engine; `waker` is woken with every update sent.
    pub fn spawn(setup: Setup, waker: Waker) -> io::Result<EngineHandle> {
        let (commands, command_rx) = mpsc::channel();
        let (update_tx, updates) = mpsc::channel();
        let thread = thread::Builder::new()
            .name("fastdu-engine".to_owned())
            .spawn(move || Engine::run(setup, command_rx, update_tx, waker))?;
        Ok(EngineHandle {
            commands,
            updates,
            thread: Some(thread),
        })
    }

    /// The engine ended without being asked to: it failed or panicked.
    fn ended(&mut self) -> String {
        let thread = self.thread.take().expect("engine thread joined twice");
        match thread.join() {
            Ok(Err(message)) => message,
            Ok(Ok(())) => unreachable!("the engine ends only when asked to"),
            Err(panic) => std::panic::resume_unwind(panic),
        }
    }

    pub fn send(&mut self, command: Command) -> Result<(), String> {
        match self.commands.send(command) {
            Ok(()) => Ok(()),
            Err(_) => Err(self.ended()),
        }
    }

    /// The next update, if one is ready.
    pub fn try_recv(&mut self) -> Result<Option<Update>, String> {
        match self.updates.try_recv() {
            Ok(u) => Ok(Some(u)),
            Err(TryRecvError::Empty) => Ok(None),
            Err(TryRecvError::Disconnected) => Err(self.ended()),
        }
    }

    /// Asks the engine to stop and waits until it has (and has saved the
    /// cache).
    pub fn finish(mut self) -> Result<(), String> {
        // A send fails only when the engine ended already.
        let _ = self.commands.send(Command::Quit);
        let thread = self.thread.take().expect("engine thread joined twice");
        match thread.join() {
            Ok(result) => result,
            Err(panic) => std::panic::resume_unwind(panic),
        }
    }
}

struct Engine {
    tree: Tree,
    scan: ScanOptions,
    updates: Sender<Update>,
    /// Ends the interface's wait for input, to show an update at once.
    waker: Waker,
    commands: Receiver<Command>,
    /// Commands taken while waiting, not handled yet.
    queued: VecDeque<Command>,
    update_delay: Duration,
    /// The scanned directory; `None` for imports.
    top: Option<Root>,
    loading: Option<Loading>,
    origin: Origin,
    /// The first reading of the whole tree is under way.
    first_pass: bool,
    /// Why the tree is no longer kept current.
    stopped: Option<String>,
    /// Keeps the tree current; `None` while loading, for imported data, and
    /// once the top-level directory can no longer be read.
    verifier: Option<Verifier>,
    /// Keeps the cache current; `None` when caching is off.
    saver: Option<Saver>,
    /// Reports changes as they happen; `None` for imported data, when the
    /// system offers nothing to watch with, or after it failed.
    watcher: Option<Watcher>,
    /// The directory the watcher was told is on screen.
    watched: Option<NodeRef>,
    /// The watcher is taking the tree in (see [`Watcher::attach`]).
    attaching: bool,
    deletion: Option<DeleteJob>,
    /// Measures the file system of the open directory; `None` for imported
    /// data, which may not be of this system.
    disk: Option<DiskProbe>,

    /// The open directory and its path, to find it again when it is
    /// replaced in the tree.
    open: Option<(NodeRef, Vec<u8>)>,
    sort: Sort,
    hide: bool,
    /// The directories on screen.
    visible: Vec<NodeRef>,
    /// The last command answered by a listing.
    answered: u64,
    /// The listing must be sent at once (a command changed it).
    listing_now: bool,
    /// The tree changed since the last listing.
    listing_stale: bool,
    listing_sent: Instant,
    /// How long making the last listing took: huge directories are listed
    /// less often.
    listing_cost: Duration,
    status_sent: Option<(Status, Phase, Instant)>,
}

impl Engine {
    fn run(
        setup: Setup,
        commands: Receiver<Command>,
        updates: Sender<Update>,
        waker: Waker,
    ) -> Result<(), String> {
        let Setup {
            start,
            scan,
            extended,
            update_delay,
        } = setup;
        let mut e = Engine {
            tree: Tree::new(extended),
            scan,
            updates,
            waker,
            commands,
            queued: VecDeque::new(),
            update_delay,
            top: None,
            loading: None,
            origin: Origin::Scanned,
            first_pass: false,
            stopped: None,
            verifier: None,
            saver: None,
            watcher: None,
            watched: None,
            attaching: false,
            deletion: None,
            disk: None,
            open: None,
            sort: Sort::default(),
            hide: false,
            visible: Vec::new(),
            answered: 0,
            listing_now: false,
            listing_stale: false,
            listing_sent: Instant::now(),
            listing_cost: Duration::ZERO,
            status_sent: None,
        };
        match start {
            Start::Import { reader, name } => {
                let name = display_bytes(&name).into_owned();
                e.origin = Origin::Imported(name.clone());
                e.load(
                    Source::Import {
                        reader,
                        name: name.clone().into_bytes(),
                    },
                    LoadKind::Import { name },
                    TreeBuilder::new(),
                )?;
            }
            Start::Scan { root, cache } => e.start_scan(root, cache, extended)?,
        }
        loop {
            while let Some(command) = e.next_command() {
                if !e.command(command)? {
                    return e.close();
                }
            }
            e.work()?;
            e.publish();
            e.wait();
        }
    }

    fn send(&self, update: Update) {
        // The interface goes away only after asking the engine to stop; the
        // next command then says so.
        let _ = self.updates.send(update);
        self.waker.wake();
    }

    fn message(&self, text: impl Into<String>) {
        self.send(Update::Message(text.into()));
    }

    fn next_command(&mut self) -> Option<Command> {
        if let Some(c) = self.queued.pop_front() {
            return Some(c);
        }
        match self.commands.try_recv() {
            Ok(c) => Some(c),
            Err(TryRecvError::Empty) => None,
            // The interface is gone (it failed): stop.
            Err(TryRecvError::Disconnected) => Some(Command::Quit),
        }
    }

    /// Handles a command; returns `false` to stop.
    fn command(&mut self, command: Command) -> Result<bool, String> {
        match command {
            Command::Open { dir, seq } => {
                if let Some(id) = self.tree.resolve(dir).filter(|&id| self.tree[id].is_dir()) {
                    self.set_open(id);
                }
                // A directory gone meanwhile leaves the open one open.
                self.answer(seq);
            }
            Command::Sort { sort, seq } => {
                self.sort = sort;
                self.answer(seq);
            }
            Command::Hide { hide, seq } => {
                self.hide = hide;
                self.answer(seq);
            }
            Command::Visible(rows) => self.visible = rows,
            Command::Refresh(dir) => match (&mut self.verifier, self.tree.resolve(dir)) {
                (Some(v), Some(id)) => v.mark_subtree(&mut self.tree, id),
                (Some(_), None) => {}
                (None, _) => {
                    self.message("Can't check again: the directory can no longer be read.")
                }
            },
            Command::Changed(dir) => {
                if let (Some(v), Some(id)) = (&mut self.verifier, self.tree.resolve(dir)) {
                    v.mark_subtree(&mut self.tree, id);
                }
            }
            Command::Delete { target, ignore_all } => self.start_delete(target, ignore_all),
            Command::CancelDelete => {
                if let Some(job) = &self.deletion {
                    job.cancel();
                }
            }
            Command::Links(node) => {
                let paths = match self.tree.resolve(node) {
                    Some(id) => self
                        .tree
                        .other_links(id)
                        .into_iter()
                        .map(|o| self.tree.path_of(o))
                        .collect(),
                    None => Vec::new(),
                };
                self.send(Update::Links { node, paths });
            }
            Command::Quit => return Ok(false),
        }
        Ok(true)
    }

    /// The listing answers command `seq`: it is sent at once.
    fn answer(&mut self, seq: u64) {
        self.answered = seq;
        self.listing_now = true;
    }

    fn set_open(&mut self, id: NodeId) {
        let path = self.tree.path_of(id);
        if let Some(probe) = &mut self.disk {
            probe.show(&path);
        }
        self.open = Some((self.tree.node_ref(id), path));
        self.listing_now = true;
    }

    fn open_id(&self) -> Option<NodeId> {
        self.open.as_ref().and_then(|(r, _)| self.tree.resolve(*r))
    }

    /// Stops: reading ends, the cache is saved.
    fn close(mut self) -> Result<(), String> {
        self.verifier = None;
        self.loading = None;
        if let Some(job) = self.deletion.take() {
            job.cancel();
        }
        let history = self.watcher.as_ref().and_then(Watcher::history);
        match &mut self.saver {
            Some(saver) => saver.close(&self.tree, history),
            None => Ok(()),
        }
    }

    /// Starts on a directory: from its cache if there is one, otherwise by
    /// reading it.
    fn start_scan(
        &mut self,
        root: Root,
        cache: Option<CacheDir>,
        extended: bool,
    ) -> Result<(), String> {
        let fingerprint = self.scan.fingerprint(extended);
        let mut notices = Vec::new();
        let found = cache
            .as_ref()
            .and_then(|c| c.find(&root.path, fingerprint, &mut notices));
        self.saver = cache.map(|dir| Saver::new(dir, fingerprint));
        // The system's history of changes since the cache was written, if it
        // keeps one and it covers the cache.
        let history = found.as_ref().and_then(|f| {
            f.header
                .meta
                .history
                .filter(|h| watch::history_usable(&root.path, h))
        });
        // Watching starts before the tree is built, so changes made
        // meanwhile are not missed.
        match Watcher::start(&root.path, history) {
            Ok(w) => self.watcher = w,
            Err(e) => notices.push(unwatched(&e)),
        }
        for notice in notices {
            self.message(notice);
        }
        self.top = Some(root);
        self.disk = Some(DiskProbe::spawn().map_err(|e| job_error(&e))?);
        match found {
            Some(found) => {
                let kind = LoadKind::Cache {
                    file: found.path.clone(),
                    created: found.header.meta.created,
                    from_ancestor: found.subtree.is_some(),
                    replay: history.is_some(),
                };
                self.load(Source::Cache(found), kind, TreeBuilder::cached())
            }
            None => self.scan_fresh(),
        }
    }

    /// Starts loading data into the empty tree.
    fn load(&mut self, source: Source, kind: LoadKind, builder: TreeBuilder) -> Result<(), String> {
        let job = ScanJob::spawn(source, Destination::Tree).map_err(|e| job_error(&e))?;
        self.loading = Some(Loading {
            job,
            builder,
            kind,
            items: 0,
            current: Vec::new(),
            checked: false,
        });
        Ok(())
    }

    /// Starts reading the scanned directory from scratch: the tree is just
    /// its top-level directory, the rest appears as it is read.
    fn scan_fresh(&mut self) -> Result<(), String> {
        let top = self.top.as_ref().expect("scans have a top-level directory");
        let mut builder = TreeBuilder::cached();
        builder.item(&mut self.tree, top.item(&self.scan));
        builder.leave();
        let root = builder
            .finish(&mut self.tree, true)
            .expect("the top-level directory was added");
        self.set_open(root);
        self.origin = Origin::Scanned;
        self.first_pass = true;
        self.start_verifier(false, false)?;
        // Saved once everything is read.
        if let Some(saver) = &mut self.saver {
            saver.changed();
        }
        Ok(())
    }

    fn start_verifier(&mut self, probe: bool, replay: bool) -> Result<(), String> {
        let mut verifier =
            Verifier::start(&self.tree, &self.scan, probe).map_err(|e| job_error(&e))?;
        if replay {
            verifier.track_reports();
        }
        self.verifier = Some(verifier);
        // Reading waits until the watcher has taken the tree in.
        self.attaching = self.watcher.is_some();
        Ok(())
    }

    /// Lets the watcher take the tree in, a step at a time; returns
    /// whether it is done.
    fn attach(&mut self) -> bool {
        let Some(w) = &mut self.watcher else {
            self.attaching = false;
            return true;
        };
        match w.attach(&self.tree, ATTACH_STEP) {
            Ok(false) => return false,
            Ok(true) => {}
            Err(e) => {
                self.message(unwatched(&e));
                self.watcher = None;
            }
        }
        self.attaching = false;
        true
    }

    /// Applies loaded data.
    fn advance_loading(&mut self) -> Result<(), String> {
        let Some(l) = &mut self.loading else {
            return Ok(());
        };
        let start = Instant::now();
        let mut ended = false;
        while start.elapsed() < LOAD_BUDGET {
            match l.job.poll() {
                Next::Message(ScanMsg::Batch(events)) => {
                    let mut events = events.into_iter();
                    let mut applied = 0u32;
                    for event in events.by_ref() {
                        l.builder.apply(&mut self.tree, event);
                        applied += 1;
                        if applied.is_multiple_of(LOAD_CHECK) && start.elapsed() >= LOAD_BUDGET {
                            break;
                        }
                    }
                    // The rest comes first next time.
                    let rest: Vec<_> = events.collect();
                    if !rest.is_empty() {
                        l.job.put_back(ScanMsg::Batch(rest));
                    }
                    self.listing_stale = true;
                }
                Next::Message(ScanMsg::Progress(report)) => {
                    l.items = report.items;
                    l.current = report.current;
                }
                Next::Nothing => break,
                Next::Ended => {
                    ended = true;
                    break;
                }
            }
        }
        if let Some(root) = l.builder.root() {
            if let LoadKind::Cache { .. } = l.kind
                && !l.checked
            {
                let top = self
                    .top
                    .as_ref()
                    .expect("caches are of scanned directories");
                if (self.tree[root].dev(), self.tree[root].ino()) != top.identity() {
                    let path = display_bytes(&top.path).into_owned();
                    self.abandon_load();
                    self.message(format!(
                        "{path} is not the directory that was cached; scanning it."
                    ));
                    return self.scan_fresh();
                }
                l.checked = true;
            }
            if self.open.is_none() {
                self.set_open(root);
            }
        }
        if ended {
            self.finish_loading()?;
        }
        Ok(())
    }

    /// Empties the tree of what was loaded.
    fn clear(&mut self, builder: TreeBuilder) {
        self.open = None;
        builder.finish(&mut self.tree, false);
        self.send(Update::NoListing);
    }

    /// Drops the data loaded so far; the loading job is cancelled.
    fn abandon_load(&mut self) {
        let l = self.loading.take().expect("loading");
        self.clear(l.builder);
    }

    /// The loading job has ended and all its data is applied.
    fn finish_loading(&mut self) -> Result<(), String> {
        let Loading {
            job, builder, kind, ..
        } = self.loading.take().expect("loading");
        let outcome = job.finish();
        self.listing_stale = true;
        match (kind, outcome) {
            (
                LoadKind::Cache {
                    created,
                    from_ancestor,
                    replay,
                    ..
                },
                Outcome::Complete,
            ) => match builder.finish(&mut self.tree, true) {
                // The cache of an ancestor does not have this directory.
                None => self.scan_fresh(),
                Some(_) => {
                    self.origin = Origin::Cached;
                    self.send(Update::CachedSince(created));
                    self.first_pass = true;
                    // With a history of changes, what changed is known;
                    // otherwise directories with changed stamps are looked
                    // for first.
                    self.start_verifier(!replay, replay)?;
                    // The directory gets a cache of its own, which is
                    // faster to load than its ancestor's.
                    if from_ancestor && let Some(saver) = &mut self.saver {
                        saver.changed();
                    }
                    Ok(())
                }
            },
            (LoadKind::Cache { file, .. }, Outcome::Failed { message, .. }) => {
                self.clear(builder);
                self.message(format!("Ignoring the cache {}: {message}.", file.display()));
                self.scan_fresh()
            }
            (LoadKind::Import { .. }, Outcome::Complete) => {
                builder
                    .finish(&mut self.tree, true)
                    .expect("a complete import has a top-level directory");
                Ok(())
            }
            (LoadKind::Import { name }, Outcome::Failed { message, .. }) => {
                self.clear(builder);
                self.message(format!("Can't load {name}: {message}."));
                self.send(Update::Fatal);
                Ok(())
            }
            (_, Outcome::Aborted) => unreachable!("loading is only cancelled by dropping it"),
        }
    }

    /// After the open directory was removed from the tree (replaced by a
    /// new reading of its parent), opens the directory now at its path, or
    /// the closest ancestor that exists.
    fn follow_open_dir(&mut self) {
        let Some((node, path)) = &self.open else {
            return;
        };
        if self.tree.resolve(*node).is_some() {
            return;
        }
        let root = self.tree.root().expect("the top-level directory stays");
        let root_path = self.tree.path_of(root);
        let below = path
            .strip_prefix(root_path.as_slice())
            .expect("the open directory is below the top level");
        let mut cur = root;
        for name in below.split(|&b| b == b'/').filter(|n| !n.is_empty()) {
            let tree = &self.tree;
            match tree
                .children(cur)
                .find(|&c| tree[c].name() == name && tree[c].is_dir())
            {
                Some(c) => cur = c,
                None => break,
            }
        }
        self.set_open(cur);
    }

    fn save_failed(&mut self, message: String) {
        // Saving stays off for the rest of the session.
        self.saver = None;
        self.message(message);
    }

    /// Starts deleting `target`.
    fn start_delete(&mut self, target: NodeRef, ignore_all: bool) {
        let refused = |e: &Engine, why: &str| {
            e.message(why);
            e.send(Update::Delete(DeleteUpdate::Finished { ignore_all }));
        };
        if self.loading.is_some() {
            return refused(self, "Not available while loading.");
        }
        let Some(id) = self.tree.resolve(target) else {
            // Gone already (a change was read meanwhile).
            return refused(self, "The item is no longer there.");
        };
        // The tree changes from here on.
        if let Some(saver) = &mut self.saver
            && let Err(message) = saver.finish_encoding(&self.tree)
        {
            self.save_failed(message);
        }
        match DeleteJob::spawn(DeletePlan::new(&self.tree, id), ignore_all) {
            Ok(job) => self.deletion = Some(job),
            Err(e) => refused(self, &job_error(&e)),
        }
    }

    /// Passes on how the deletion goes and applies what it removed.
    fn advance_delete(&mut self) {
        loop {
            let Some(job) = &mut self.deletion else {
                return;
            };
            match job.poll() {
                Next::Message(DeleteMsg::Progress(node)) => {
                    let path = self.tree.path_of(node);
                    self.send(Update::Delete(DeleteUpdate::Progress(path)));
                }
                Next::Message(DeleteMsg::Removed(nodes)) => self.apply_removals(&nodes),
                Next::Message(DeleteMsg::Failed { node, error, reply }) => {
                    let path = self.tree.path_of(node);
                    self.send(Update::Delete(DeleteUpdate::Failed {
                        path,
                        error: strerror(&error),
                        reply,
                    }));
                }
                Next::Nothing => return,
                Next::Ended => {
                    let Deleted { ignore_all, .. } = self
                        .deletion
                        .take()
                        .expect("a deletion is running")
                        .finish();
                    self.listing_now = true;
                    self.send(Update::Delete(DeleteUpdate::Finished { ignore_all }));
                    return;
                }
            }
        }
    }

    /// Removes deleted nodes from the tree. The directories they were in are
    /// read again, which records their new state (and anything else that
    /// changed in them).
    fn apply_removals(&mut self, nodes: &[NodeId]) {
        let mut parents = Vec::new();
        for &id in nodes {
            let parent = self.tree[id]
                .parent()
                .expect("the top level is not deleted");
            parents.push(self.tree.node_ref(parent));
            self.tree.remove_subtree(id);
        }
        self.listing_stale = true;
        if let Some(saver) = &mut self.saver {
            saver.changed();
        }
        if let Some(verifier) = &mut self.verifier {
            for parent in parents {
                if let Some(p) = self.tree.resolve(parent) {
                    verifier.mark_changed(&mut self.tree, p);
                }
            }
        }
    }

    /// Advances loading, deletion, saving, change watching and
    /// verification, each by a bounded amount.
    fn work(&mut self) -> Result<(), String> {
        if self.loading.is_some() {
            self.advance_loading()?;
            if self.loading.is_some() {
                return Ok(());
            }
        }
        if self.deletion.is_some() {
            self.advance_delete();
            // While deleting, nothing else changes the tree: the deletion
            // refers to its nodes.
            if self.deletion.is_some() {
                return Ok(());
            }
        }
        if let Some(saver) = &mut self.saver {
            if let Err(message) = saver.work(&self.tree) {
                self.save_failed(message);
                return Ok(());
            }
            // The tree stays as it is until the save is encoded.
            if saver.encoding() {
                return Ok(());
            }
        }
        if self.attaching && !self.attach() {
            return Ok(());
        }
        let Some(verifier) = &mut self.verifier else {
            return Ok(());
        };
        let before = Verifier::pending(&self.tree);
        let collected = verifier.collect(&mut self.tree);
        let dirty = verifier.take_dirty();
        if let Some(e) = collected.root_lost {
            self.verifier = None;
            self.watcher = None;
            let root = self.tree.root().expect("the top-level directory stays");
            let why = format!(
                "can't read {} ({})",
                display_bytes(&self.tree.path_of(root)),
                strerror(&e)
            );
            self.message(format!("Reading stopped: {why}; showing what was known."));
            self.stopped = Some(why);
            return Ok(());
        }
        if collected.updated || !collected.structure.is_empty() {
            self.listing_stale = true;
        }
        self.follow_open_dir();
        if let Err(e) = self.apply_watched(&collected.structure) {
            self.watcher = None;
            self.message(unwatched(&e));
        }
        let pending = Verifier::pending(&self.tree);
        if pending != before {
            self.listing_stale = true;
        }
        let first_read = pending == 0 && before > 0 && self.first_pass;
        if first_read {
            self.first_pass = false;
        }
        let open = self.open_id();
        let Engine {
            tree,
            verifier,
            saver,
            watcher,
            visible,
            ..
        } = self;
        let verifier = verifier.as_mut().expect("checked above");
        if let Some(dir) = open {
            verifier.pump(tree, || Focus {
                dir,
                visible: visible.iter().filter_map(|r| tree.resolve(*r)).collect(),
            });
        }
        if let Some(saver) = saver {
            if dirty {
                saver.changed();
            }
            let history = watcher.as_ref().and_then(Watcher::history);
            if let Err(message) = saver.start_if_due(tree, first_read, history) {
                self.save_failed(message);
            }
        }
        Ok(())
    }

    /// Passes the changes the watcher reported on to the verifier.
    /// `structure`: directories whose entries were added or replaced.
    fn apply_watched(&mut self, structure: &[NodeId]) -> io::Result<()> {
        let open = self.open_id();
        let Engine {
            tree,
            verifier,
            watcher,
            watched,
            ..
        } = self;
        let (Some(watcher), Some(verifier), Some(dir)) = (watcher, verifier, open) else {
            return Ok(());
        };
        if *watched != Some(tree.node_ref(dir)) {
            // Directories read before they were watched are read again:
            // changes in between were not reported.
            for newly in watcher.focus(tree, dir)? {
                if tree[newly].flags().contains(Flags::VERIFIED) {
                    verifier.mark_changed(tree, newly);
                }
            }
            *watched = Some(tree.node_ref(dir));
        }
        // New directories are watched before they are read.
        if !structure.is_empty() {
            watcher.tree_changed(tree, structure)?;
        }
        for change in watcher.changes(tree)? {
            match change {
                Change::Dir(d) => verifier.mark_changed(tree, d),
                Change::Subtree(d) => verifier.mark_subtree(tree, d),
                Change::HistoryComplete => verifier.trust_unreported(tree),
            }
        }
        Ok(())
    }

    fn phase(&self) -> Phase {
        let pending = Verifier::pending(&self.tree);
        match (&self.loading, &self.stopped, &self.origin) {
            (Some(_), _, _) => Phase::Loading,
            (None, Some(_), _) => Phase::Stopped,
            (None, None, Origin::Imported(_)) => Phase::Imported,
            (None, None, Origin::Scanned) if pending > 0 && self.first_pass => Phase::Scanning,
            (None, None, _) if pending > 0 => Phase::Checking,
            (None, None, _) => Phase::Current,
        }
    }

    /// What the status panel shows.
    fn status(&mut self, phase: Phase) -> Status {
        let disk = self.disk.as_mut().map_or(Disk::Unknown, DiskProbe::disk);
        let tree = &self.tree;
        let pending = Verifier::pending(tree);
        let here = self.open_id().map_or(0, |d| tree[d].pending());
        let items = tree.root().map_or(0, |r| tree[r].items() + 1);
        let watching = match (&self.watcher, &self.origin) {
            (_, Origin::Imported(_)) => "-".to_owned(),
            (Some(w), _) => w.describe().to_owned(),
            (None, _) => "nothing".to_owned(),
        };
        if let Some(l) = &self.loading {
            let source = match &l.kind {
                LoadKind::Cache { .. } => "cache".to_owned(),
                LoadKind::Import { name } => name.clone(),
            };
            return Status {
                activity: Activity::Loading { source },
                items: l.items,
                pending,
                here,
                current: Some(l.current.clone()),
                watching,
                disk,
            };
        }
        let activity = match (phase, &self.stopped, &self.origin) {
            (Phase::Stopped, Some(why), _) => Activity::Stopped(why.clone()),
            (Phase::Imported, _, Origin::Imported(name)) => Activity::Imported {
                source: name.clone(),
            },
            (Phase::Scanning, _, _) => Activity::Scanning,
            (Phase::Checking, _, _) => Activity::Checking,
            (Phase::Current, _, _) => Activity::Current,
            (phase, _, _) => unreachable!("{phase:?} without its cause"),
        };
        let current = self
            .verifier
            .as_ref()
            .and_then(|v| v.last_read(tree))
            .map(|id| tree.path_of(id));
        Status {
            activity,
            items,
            pending,
            here,
            current,
            watching,
            disk,
        }
    }

    /// How long to wait before a listing that is due because the tree
    /// changed: the update delay, or longer for directories that take long
    /// to list.
    fn listing_interval(&self) -> Duration {
        self.update_delay.max(self.listing_cost * 2)
    }

    /// Sends the listing and the status when they are due.
    fn publish(&mut self) {
        let phase = self.phase();
        let phase_changed = self
            .status_sent
            .as_ref()
            .is_none_or(|(_, shown, _)| *shown != phase);
        // A change of phase is shown at once, with the listing as it is
        // then (the listing first, so what the panel says is on screen).
        let due = self.listing_now
            || (self.listing_stale
                && (phase_changed || self.listing_sent.elapsed() >= self.listing_interval()));
        if due && let Some(dir) = self.open_id() {
            let start = Instant::now();
            let listing = Listing::build(&self.tree, dir, self.sort, self.hide, self.answered);
            self.listing_cost = start.elapsed();
            self.listing_sent = Instant::now();
            self.listing_now = false;
            self.listing_stale = false;
            self.send(Update::Listing(Arc::new(listing)));
        }

        let due = phase_changed
            || self
                .status_sent
                .as_ref()
                .is_some_and(|(_, _, at)| at.elapsed() >= self.update_delay);
        if due {
            let status = self.status(phase);
            let changed = self
                .status_sent
                .as_ref()
                .is_none_or(|(s, _, _)| *s != status);
            if changed {
                self.send(Update::Status(status.clone()));
            }
            self.status_sent = Some((status, phase, Instant::now()));
        }
    }

    /// Waits for whatever comes next: results being read, loaded data, the
    /// deletion, or else a command (or the time something is due).
    fn wait(&mut self) {
        let encoding = self.saver.as_ref().is_some_and(Saver::encoding);
        if let Some(l) = &mut self.loading {
            l.job.wait(WAIT);
            return;
        }
        if let Some(job) = &mut self.deletion {
            job.wait(WAIT);
            return;
        }
        if encoding || self.attaching {
            return;
        }
        if let Some(v) = &mut self.verifier
            && v.reading()
        {
            v.wait(WAIT);
            return;
        }
        let mut timeout = self.update_delay;
        if let Some(v) = &self.verifier {
            timeout = timeout.min(v.idle_time(&self.tree));
        }
        // The watcher is asked for changes regularly.
        if self.watcher.is_some() {
            timeout = timeout.min(watch::TICK);
        }
        if self.listing_stale {
            timeout = timeout.min(
                self.listing_interval()
                    .saturating_sub(self.listing_sent.elapsed()),
            );
        }
        match self.commands.recv_timeout(timeout) {
            Ok(c) => self.queued.push_back(c),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => self.queued.push_back(Command::Quit),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::CacheChoice;
    use std::fmt::Write;
    use std::fs;
    use std::io::Cursor;
    use std::path::Path;

    /// An engine on `start`, with everything it has said so far.
    struct Running {
        engine: EngineHandle,
        activity: Option<Activity>,
        listing: Option<Arc<Listing>>,
        messages: Vec<String>,
        fatal: bool,
        cached: bool,
    }

    impl Running {
        fn new(start: Start) -> Running {
            let setup = Setup {
                start,
                scan: ScanOptions::default(),
                extended: false,
                update_delay: Duration::from_millis(10),
            };
            Running {
                engine: EngineHandle::spawn(setup, Waker::new().unwrap()).unwrap(),
                activity: None,
                listing: None,
                messages: Vec::new(),
                fatal: false,
                cached: false,
            }
        }

        fn import(reader: impl io::Read + Send + 'static) -> Running {
            Running::new(Start::Import {
                reader: Box::new(reader),
                name: b"file.json".to_vec(),
            })
        }

        fn scan(dir: &Path, cache: &Path) -> Running {
            Running::new(Start::Scan {
                root: Root::open(dir).unwrap(),
                cache: CacheDir::locate(&CacheChoice::Dir(cache.to_owned())).unwrap(),
            })
        }

        /// Takes updates until `done`; a panic of the engine is passed on.
        fn until(&mut self, what: &str, done: impl Fn(&Running) -> bool) {
            let deadline = Instant::now() + Duration::from_secs(60);
            while !done(self) {
                match self.engine.try_recv().unwrap() {
                    Some(Update::Listing(l)) => self.listing = Some(l),
                    Some(Update::NoListing) => self.listing = None,
                    Some(Update::Status(s)) => self.activity = Some(s.activity),
                    Some(Update::Message(m)) => self.messages.push(m),
                    Some(Update::Fatal) => self.fatal = true,
                    Some(Update::CachedSince(_)) => self.cached = true,
                    Some(_) => {}
                    None => {
                        assert!(Instant::now() < deadline, "the engine never got to: {what}");
                        thread::sleep(Duration::from_millis(1));
                    }
                }
            }
        }

        fn until_imported(&mut self) {
            self.until("imported", |r| {
                matches!(r.activity, Some(Activity::Imported { .. }))
            });
        }

        fn until_current(&mut self) {
            self.until("current", |r| r.activity == Some(Activity::Current));
        }

        fn names(&self) -> Vec<&[u8]> {
            let listing = self.listing.as_ref().expect("a directory is listed");
            listing.entries.iter().map(|e| &*e.name).collect()
        }
    }

    /// The job is over long before its items are applied: they come in one
    /// batch, each a link to the same file in a directory of its own, which
    /// is compared with all links before it. The engine takes many turns to
    /// apply them, and waits between any two.
    #[test]
    fn a_job_may_end_long_before_its_items_are_applied() {
        const DIRS: usize = 1300;
        let mut export = r#"[1,0,{},[{"name":"/r","dev":1}"#.to_owned();
        for i in 0..DIRS {
            write!(
                export,
                r#",[{{"name":"d{i}"}},{{"name":"f","ino":7,"hlnkc":true,"dsize":512}}]"#
            )
            .unwrap();
        }
        export.push_str("]]");
        let mut r = Running::import(Cursor::new(export));
        r.until_imported();
        assert_eq!(r.names().len(), DIRS);
        assert_eq!(r.listing.as_ref().unwrap().dir.size, 512);
        r.engine.finish().unwrap();
    }

    #[test]
    fn an_import_that_fails_says_why() {
        let mut r = Running::import(Cursor::new(r#"[1,0,{},[{"name":"/r"},{"name":"#));
        r.until("the failure", |r| r.fatal);
        assert_eq!(r.messages.len(), 1);
        assert!(
            r.messages[0].starts_with("Can't load file.json: Line 1 byte "),
            "{:?}",
            r.messages
        );
        assert!(r.listing.is_none());
        r.engine.finish().unwrap();
    }

    #[test]
    fn a_source_that_cannot_be_read_says_why() {
        struct Unreadable;
        impl io::Read for Unreadable {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                Err(io::Error::from_raw_os_error(libc::EIO))
            }
        }
        let mut r = Running::import(Unreadable);
        r.until("the failure", |r| r.fatal);
        let eio = strerror(&io::Error::from_raw_os_error(libc::EIO));
        assert_eq!(
            r.messages,
            [format!("Can't load file.json: Read error: {eio}.")]
        );
        r.engine.finish().unwrap();
    }

    /// Quitting abandons a job that is still running, here one that waits
    /// for its input: the engine does not wait for it.
    #[test]
    fn quitting_abandons_a_running_job() {
        struct Endless {
            head: Cursor<&'static [u8]>,
            _open: Sender<()>,
            more: Receiver<()>,
        }
        impl io::Read for Endless {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                match self.head.read(buf)? {
                    0 => {
                        self.more.recv().expect("the other end is held open");
                        Ok(0)
                    }
                    n => Ok(n),
                }
            }
        }
        let (open, more) = mpsc::channel();
        let mut r = Running::import(Endless {
            head: Cursor::new(br#"[1,0,{},[{"name":"/r"},"#),
            _open: open,
            more,
        });
        r.until("loading", |r| {
            matches!(r.activity, Some(Activity::Loading { .. }))
        });
        r.engine.finish().unwrap();
    }

    #[test]
    fn an_empty_directory_is_loaded_from_its_cache() {
        let (dir, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        for cached in [false, true] {
            let mut r = Running::scan(dir.path(), cache.path());
            r.until_current();
            assert_eq!(r.cached, cached);
            assert!(r.names().is_empty());
            r.engine.finish().unwrap();
        }
    }

    /// The cache's job is cancelled when the directory turns out to be
    /// another one, which is then scanned.
    #[test]
    fn loading_the_cache_of_a_replaced_directory_is_cancelled() {
        let (temp, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let dir = temp.path().join("dir");
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("old"), "").unwrap();
        let mut r = Running::scan(&dir, cache.path());
        r.until_current();
        r.engine.finish().unwrap();

        fs::rename(&dir, temp.path().join("before")).unwrap();
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("new"), "").unwrap();
        let mut r = Running::scan(&dir, cache.path());
        r.until_current();
        assert!(!r.cached);
        assert!(
            r.messages
                .iter()
                .any(|m| m.ends_with("is not the directory that was cached; scanning it.")),
            "{:?}",
            r.messages
        );
        assert_eq!(r.names(), [b"new"]);
        r.engine.finish().unwrap();
    }
}
