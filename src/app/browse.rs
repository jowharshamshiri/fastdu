//! The interactive browser. It opens at once: a scanned directory's tree
//! grows as its directories are read (the one on screen first), cached or
//! imported data shows up as it is loaded, and the status panel says what
//! is going on. While browsing, the tree is kept current.

use std::collections::VecDeque;
use std::ffi::OsStr;
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use super::save::Saver;
use super::session::{INPUT_INTERVAL, Session, UiResult};
use super::shell::{run_shell, shell_command};
use super::{AppError, job_error};
use crate::build::TreeBuilder;
use crate::cache::CacheDir;
use crate::cli::PanelSide;
use crate::errors::strerror;
use crate::format::display_bytes;
use crate::job::{Destination, ScanJob, ScanMsg, Source};
use crate::model::{Flags, NodeId, NodeRef, Tree};
use crate::scan::{Outcome, Root, ScanOptions};
use crate::ui::ViewOptions;
use crate::ui::browser::{Action, Browser};
use crate::ui::dialogs;
use crate::ui::help::Help;
use crate::ui::panel::{self, Activity, Status};
use crate::ui::screen::{Rect, Screen};
use crate::ui::term::{Event, Key};
use crate::verify::{Focus, Verifier};
use crate::watch::{self, Change, Watcher};

/// What to browse.
pub(super) enum Start {
    /// A directory, opened already; `cache` is where its caches live,
    /// unless caching is off.
    Scan { root: Root, cache: Option<CacheDir> },
    /// An export read from `reader`.
    Import {
        reader: Box<dyn Read + Send>,
        name: Vec<u8>,
    },
}

pub(super) struct Setup {
    pub start: Start,
    pub scan: ScanOptions,
    pub extended: bool,
    pub panel: PanelSide,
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
    /// Messages received while waiting for input, not applied yet.
    ready: VecDeque<ScanMsg>,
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

pub(super) struct App {
    pub tree: Tree,
    pub browser: Browser,
    pub session: Session,
    /// "Don't ask me again" was chosen when deleting.
    pub no_confirm: bool,
    /// "Ignore all" was chosen after a deletion error.
    pub ignore_all: bool,
    scan: ScanOptions,
    pub panel: PanelSide,
    /// The scanned directory; `None` for imports.
    top: Option<Root>,
    loading: Option<Loading>,
    origin: Origin,
    /// The first reading of the whole tree is under way.
    first_pass: bool,
    /// Why the tree is no longer kept current.
    stopped: Option<String>,
    /// Loading an import failed: once the message is read, the program
    /// ends with a failure.
    fatal: bool,
    /// Keeps the tree current; `None` while loading, for imported data, and
    /// once the top-level directory can no longer be read.
    pub verifier: Option<Verifier>,
    /// Keeps the cache current; `None` when caching is off.
    pub saver: Option<Saver>,
    /// Reports changes as they happen; `None` for imported data, when the
    /// system offers nothing to watch with, or after it failed.
    watcher: Option<Watcher>,
    /// The directory the watcher was told is on screen.
    watched: Option<NodeRef>,
    /// The open directory and its path, to find it again when it is
    /// replaced in the tree.
    open: Option<(NodeRef, Vec<u8>)>,
    /// Sizes or entries in the open directory changed: it is listed again
    /// before the next frame.
    resort: bool,
}

fn path_of(tree: &Tree, id: NodeId) -> PathBuf {
    PathBuf::from(OsStr::from_bytes(&tree.path_of(id)))
}

/// Why changes are not watched.
fn unwatched(e: &std::io::Error) -> String {
    format!(
        "Changes show up only when directories are checked again: watching failed ({}).",
        strerror(e)
    )
}

/// Draws the browser and the status panel in their places, and the
/// browser's popup over both.
pub(super) fn draw_main(
    s: &mut Screen,
    side: PanelSide,
    tree: &Tree,
    browser: &mut Browser,
    status: &Status,
    opts: &ViewOptions,
) {
    let full = s.full();
    let (browser_area, panel_area) = panel::layout(full, side);
    s.set_area(browser_area);
    browser.draw(s, tree, opts);
    s.set_area(panel_area);
    panel::draw(s, side, status, opts);
    s.set_area(full);
    browser.draw_popup(s, tree, opts);
}

/// Opens the browser and runs it; finally saves the cache.
pub(super) fn start(session: Session, setup: Setup) -> Result<(), AppError> {
    let Setup {
        start,
        scan,
        extended,
        panel,
    } = setup;
    let mut app = App {
        tree: Tree::new(extended),
        browser: Browser::default(),
        session,
        no_confirm: false,
        ignore_all: false,
        scan,
        panel,
        top: None,
        loading: None,
        origin: Origin::Scanned,
        first_pass: false,
        stopped: None,
        fatal: false,
        verifier: None,
        saver: None,
        watcher: None,
        watched: None,
        open: None,
        resort: false,
    };
    app.session.ensure_terminal()?;
    match start {
        Start::Import { reader, name } => {
            let name = display_bytes(&name).into_owned();
            app.origin = Origin::Imported(name.clone());
            app.load(
                Source::Import {
                    reader,
                    name: name.clone().into_bytes(),
                },
                LoadKind::Import { name },
                TreeBuilder::new(),
            )?;
        }
        Start::Scan { root, cache } => app.start_scan(root, cache, extended)?,
    }
    let result = app.browse();
    // Reading results stops before the last save.
    app.verifier = None;
    app.loading = None;
    result?;
    let history = app.watcher.as_ref().and_then(Watcher::history);
    match &mut app.saver {
        Some(saver) => saver.close(&app.tree, history).map_err(AppError::Message),
        None => Ok(()),
    }
}

impl App {
    /// Starts on a directory: from its cache if there is one, otherwise by
    /// reading it.
    fn start_scan(
        &mut self,
        root: Root,
        cache: Option<CacheDir>,
        extended: bool,
    ) -> Result<(), AppError> {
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
            self.browser.show_message(notice);
        }
        self.top = Some(root);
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
    fn load(
        &mut self,
        source: Source,
        kind: LoadKind,
        builder: TreeBuilder,
    ) -> Result<(), AppError> {
        let job = ScanJob::spawn(source, Destination::Tree).map_err(|e| job_error(&e))?;
        self.loading = Some(Loading {
            job,
            builder,
            kind,
            ready: VecDeque::new(),
            items: 0,
            current: Vec::new(),
            checked: false,
        });
        Ok(())
    }

    /// Starts reading the scanned directory from scratch: the tree is just
    /// its top-level directory, the rest appears as it is read.
    fn scan_fresh(&mut self) -> Result<(), AppError> {
        let top = self.top.as_ref().expect("scans have a top-level directory");
        let mut builder = TreeBuilder::cached();
        builder.item(&mut self.tree, top.item(&self.scan));
        builder.leave();
        let root = builder
            .finish(&mut self.tree, true)
            .expect("the top-level directory was added");
        self.browser.open(&mut self.tree, root);
        self.remember_open();
        self.origin = Origin::Scanned;
        self.first_pass = true;
        self.start_verifier(false, false)?;
        // Saved once everything is read.
        if let Some(saver) = &mut self.saver {
            saver.changed();
        }
        Ok(())
    }

    fn start_verifier(&mut self, probe: bool, replay: bool) -> Result<(), AppError> {
        let mut verifier =
            Verifier::start(&self.tree, &self.scan, probe).map_err(|e| job_error(&e))?;
        if replay {
            verifier.track_reports();
        }
        self.verifier = Some(verifier);
        if let Some(w) = &mut self.watcher
            && let Err(e) = w.attach(&self.tree)
        {
            self.browser.show_message(unwatched(&e));
            self.watcher = None;
        }
        Ok(())
    }

    /// Applies loaded data; returns whether what is shown changed.
    fn advance_loading(&mut self) -> Result<bool, AppError> {
        let Some(l) = &mut self.loading else {
            return Ok(false);
        };
        let start = Instant::now();
        // Items were added; the progress shown changed.
        let mut applied = false;
        let mut progressed = false;
        let mut finished = None;
        while start.elapsed() < LOAD_BUDGET {
            let Some(msg) = l.ready.pop_front().or_else(|| l.job.recv(Duration::ZERO)) else {
                break;
            };
            match msg {
                ScanMsg::Batch(events) => {
                    for event in events {
                        l.builder.apply(&mut self.tree, event);
                    }
                    applied = true;
                }
                ScanMsg::Progress(report) => {
                    l.items = report.items;
                    l.current = report.current;
                    progressed = true;
                }
                ScanMsg::Finished(outcome) => {
                    finished = Some(outcome);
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
                    self.browser.show_message(format!(
                        "{path} is not the directory that was cached; scanning it."
                    ));
                    self.scan_fresh()?;
                    return Ok(true);
                }
                l.checked = true;
            }
            if self.browser.list.dir().is_none() {
                self.browser.open(&mut self.tree, root);
                self.remember_open();
            }
        }
        if applied {
            self.resort = true;
        }
        if let Some(outcome) = finished {
            self.finish_loading(outcome)?;
            return Ok(true);
        }
        // A report on its own changes the panel too: when the input then
        // stalls (a pipe), nothing else would draw it.
        Ok(applied || progressed)
    }

    /// Drops the data loaded so far; the loading job is cancelled.
    fn abandon_load(&mut self) {
        let l = self.loading.take().expect("loading");
        self.browser.close();
        self.open = None;
        l.builder.finish(&mut self.tree, false);
    }

    fn finish_loading(&mut self, outcome: Outcome) -> Result<(), AppError> {
        let Loading {
            job, builder, kind, ..
        } = self.loading.take().expect("loading");
        job.finish();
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
                    self.browser.set_cached_since(created);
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
                self.browser.close();
                self.open = None;
                builder.finish(&mut self.tree, false);
                self.browser
                    .show_message(format!("Ignoring the cache {}: {message}.", file.display()));
                self.scan_fresh()
            }
            (LoadKind::Import { .. }, Outcome::Complete) => {
                builder
                    .finish(&mut self.tree, true)
                    .expect("a complete import has a top-level directory");
                Ok(())
            }
            (LoadKind::Import { name }, Outcome::Failed { message, .. }) => {
                self.browser.close();
                self.open = None;
                builder.finish(&mut self.tree, false);
                self.browser
                    .show_message(format!("Can't load {name}: {message}."));
                self.fatal = true;
                Ok(())
            }
            (_, Outcome::Aborted) => unreachable!("loading is only cancelled by dropping it"),
        }
    }

    fn remember_open(&mut self) {
        self.open = self
            .browser
            .list
            .dir()
            .map(|d| (self.tree.node_ref(d), self.tree.path_of(d)));
    }

    /// After the open directory was removed from the tree (replaced by a
    /// new reading of its parent), opens the directory now at its path, or
    /// the closest ancestor that exists.
    fn follow_open_dir(&mut self) -> bool {
        let Some((node, path)) = &self.open else {
            return false;
        };
        if self.tree.resolve(*node).is_some() {
            return false;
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
        self.browser.open(&mut self.tree, cur);
        self.remember_open();
        true
    }

    fn save_failed(&mut self, message: String) {
        // Saving stays off for the rest of the session.
        self.saver = None;
        self.browser.show_message(message);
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
    pub(super) fn status(&self) -> Status {
        let tree = &self.tree;
        let pending = Verifier::pending(tree);
        let here = self.browser.list.dir().map_or(0, |d| tree[d].pending());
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
            };
        }
        let activity = match (self.phase(), &self.stopped, &self.origin) {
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
        }
    }

    /// Height of the browser's part of the screen.
    pub(super) fn browser_rows(&mut self) -> std::io::Result<i32> {
        let (rows, cols) = self.session.size()?;
        let full = Rect {
            row: 0,
            col: 0,
            rows,
            cols,
        };
        Ok(panel::layout(full, self.panel).0.rows)
    }

    /// Advances loading, saving, change watching and verification; returns
    /// whether what is shown changed.
    fn keep_current(&mut self) -> Result<bool, AppError> {
        let mut loaded = false;
        if self.loading.is_some() {
            loaded = self.advance_loading()?;
            // Once loading is over, reading starts right away.
            if self.loading.is_some() {
                return Ok(loaded);
            }
        }
        if let Some(saver) = &mut self.saver {
            if let Err(message) = saver.work(&self.tree) {
                self.save_failed(message);
                return Ok(true);
            }
            // The tree stays as it is until the save is encoded.
            if saver.encoding() {
                return Ok(loaded);
            }
        }
        let Some(verifier) = &mut self.verifier else {
            return Ok(loaded);
        };
        let before = Verifier::pending(&self.tree);
        let last = verifier.last_read(&self.tree);
        let collected = verifier.collect(&mut self.tree);
        let dirty = verifier.take_dirty();
        let read_more = verifier.last_read(&self.tree) != last;
        if let Some(e) = collected.root_lost {
            self.verifier = None;
            self.watcher = None;
            let root = self.tree.root().expect("the top-level directory stays");
            let why = format!(
                "can't read {} ({})",
                display_bytes(&self.tree.path_of(root)),
                strerror(&e)
            );
            self.browser
                .show_message(format!("Reading stopped: {why}; showing what was known."));
            self.stopped = Some(why);
            return Ok(true);
        }
        if !self.follow_open_dir() {
            let open = self.browser.list.dir();
            if open.is_some_and(|d| collected.structure.contains(&d)) {
                // Rows of removed entries must go before anything else.
                self.browser.list.reload(&mut self.tree);
                self.resort = false;
            } else if collected.updated || !collected.structure.is_empty() {
                self.resort = true;
            }
        }
        if let Err(e) = self.apply_watched(&collected.structure) {
            self.watcher = None;
            self.browser.show_message(unwatched(&e));
        }
        let pending = Verifier::pending(&self.tree);
        let first_read = pending == 0 && before > 0 && self.first_pass;
        if first_read {
            self.first_pass = false;
        }
        let App {
            tree,
            browser,
            verifier,
            saver,
            watcher,
            ..
        } = self;
        let verifier = verifier.as_mut().expect("checked above");
        verifier.pump(tree, || Focus {
            dir: browser.list.dir().expect("a directory is open"),
            visible: browser.visible_dirs(tree),
        });
        if let Some(saver) = saver {
            if dirty {
                saver.changed();
            }
            let history = watcher.as_ref().and_then(Watcher::history);
            if let Err(message) = saver.start_if_due(tree, first_read, history) {
                self.save_failed(message);
                return Ok(true);
            }
        }
        Ok(loaded
            || collected.updated
            || !collected.structure.is_empty()
            || pending != before
            || read_more)
    }

    /// Passes the changes the watcher reported on to the verifier.
    /// `structure`: directories whose entries were added or replaced.
    fn apply_watched(&mut self, structure: &[NodeId]) -> std::io::Result<()> {
        let App {
            tree,
            browser,
            verifier,
            watcher,
            watched,
            ..
        } = self;
        let (Some(watcher), Some(verifier)) = (watcher, verifier) else {
            return Ok(());
        };
        let dir = browser.list.dir().expect("a directory is open");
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

    /// The next input event, if one arrives before there is other work.
    /// With `undrawn` changes, waits no longer than until they are due to
    /// be drawn.
    fn next_event(&mut self, undrawn: bool) -> UiResult<Option<Event>> {
        let encoding = self.saver.as_ref().is_some_and(Saver::encoding);
        let reading = self.verifier.as_ref().is_some_and(Verifier::reading);
        if self.loading.is_some() || encoding || reading {
            // Busy: input is checked every INPUT_INTERVAL, results are taken
            // as they come.
            if self.session.input_due()
                && let Some(event) = self.session.event(Some(Duration::ZERO))?
            {
                return Ok(Some(event));
            }
            if let Some(l) = &mut self.loading {
                if let Some(msg) = l.job.recv(INPUT_INTERVAL) {
                    l.ready.push_back(msg);
                }
            } else if !encoding && let Some(v) = &mut self.verifier {
                v.wait(INPUT_INTERVAL);
            }
            return Ok(None);
        }
        let mut timeout = self.verifier.as_ref().map(|v| v.idle_time(&self.tree));
        // The watcher is asked for changes regularly.
        if self.watcher.is_some() {
            timeout = Some(timeout.map_or(watch::TICK, |t| t.min(watch::TICK)));
        }
        if undrawn {
            let draw = self.session.until_draw();
            timeout = Some(timeout.map_or(draw, |t| t.min(draw)));
        }
        self.session.event(timeout)
    }

    fn browse(&mut self) -> Result<(), AppError> {
        enum Mode {
            Browse,
            Help(Help),
            ConfirmQuit,
        }
        let mut mode = Mode::Browse;
        let mut redraw = true;
        let mut changed = false;
        let mut shown_phase = None;
        loop {
            changed |= self.keep_current()?;
            let phase = self.phase();
            if redraw || shown_phase != Some(phase) || (changed && self.session.draw_due()) {
                shown_phase = Some(phase);
                if std::mem::take(&mut self.resort) && self.browser.list.dir().is_some() {
                    self.browser.list.reload(&mut self.tree);
                }
                let status = self.status();
                let App {
                    tree,
                    browser,
                    session,
                    panel,
                    ..
                } = self;
                session.frame(&mut |s, o| {
                    draw_main(s, *panel, tree, browser, &status, o);
                    match &mode {
                        Mode::Browse => {}
                        Mode::Help(h) => h.draw(s),
                        Mode::ConfirmQuit => dialogs::draw_quit(s),
                    }
                })?;
                redraw = false;
                changed = false;
            }
            let Some(event) = self.next_event(changed)? else {
                continue;
            };
            redraw = true;
            let Event::Key(key) = event else {
                continue;
            };
            let rows = self.browser_rows()?;
            match &mut mode {
                Mode::Help(h) => {
                    if h.key(key) {
                        mode = Mode::Browse;
                    }
                }
                Mode::ConfirmQuit => {
                    if matches!(key, Key::Char('y' | 'Y')) {
                        return Ok(());
                    }
                    mode = Mode::Browse;
                }
                Mode::Browse => {
                    let action = self
                        .browser
                        .key(&mut self.tree, key, rows, &self.session.opts);
                    let changes_tree = matches!(
                        action,
                        Action::Refresh(_) | Action::Delete { .. } | Action::Shell(_)
                    );
                    match action {
                        _ if changes_tree && self.loading.is_some() => {
                            self.browser.show_message("Not available while loading.");
                        }
                        Action::None => {}
                        Action::Quit => return Ok(()),
                        Action::ConfirmQuit => mode = Mode::ConfirmQuit,
                        Action::Help => mode = Mode::Help(Help::default()),
                        Action::Refresh(dir) => self.refresh(dir),
                        Action::Delete { target, next } => self.delete(target, next)?,
                        Action::Shell(dir) => self.shell(dir)?,
                    }
                }
            }
            if self.fatal && !self.browser.has_message() {
                return Err(AppError::Reported);
            }
            self.remember_open();
        }
    }

    /// Checks everything below `dir` again, the directory on screen first.
    fn refresh(&mut self, dir: NodeId) {
        match &mut self.verifier {
            Some(v) => v.mark_subtree(&mut self.tree, dir),
            None => self
                .browser
                .show_message("Can't check again: the directory can no longer be read."),
        }
    }

    /// Runs the user's shell in `dir`; whatever it changed is checked
    /// afterwards.
    fn shell(&mut self, dir: NodeId) -> Result<(), AppError> {
        let path = path_of(&self.tree, dir);
        self.session.suspend()?;
        let error = run_shell(&path, &shell_command());
        self.session.resume()?;
        if let Some(v) = &mut self.verifier {
            v.mark_subtree(&mut self.tree, dir);
        }
        if let Some(message) = error {
            self.browser.show_message(message);
        }
        Ok(())
    }
}
