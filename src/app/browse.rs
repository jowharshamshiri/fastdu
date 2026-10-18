//! The interactive browser: building the tree (from the cache or a scan),
//! the key loop that keeps the tree current while it is browsed, and
//! spawning a shell.

use std::ffi::OsStr;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::time::Duration;

use super::save::Saver;
use super::scan::{self, Target};
use super::session::{INPUT_INTERVAL, Session, UiResult};
use super::shell::{run_shell, shell_command};
use super::{AppError, job_error};
use crate::build::TreeBuilder;
use crate::cache::{CacheDir, Found};
use crate::errors::strerror;
use crate::format::display_bytes;
use crate::job::{Destination, ScanJob, Source};
use crate::model::{NodeId, NodeRef, Tree};
use crate::scan::{Outcome, ScanOptions};
use crate::ui::browser::{Action, Browser};
use crate::ui::dialogs;
use crate::ui::help::Help;
use crate::ui::term::{Event, Key};
use crate::verify::{Focus, Verifier};
use crate::watch::{self, Change, Watcher};

/// What to browse and how.
pub(super) struct Setup {
    pub source: Source,
    pub scan: ScanOptions,
    pub extended: bool,
    /// Where caches live; `None` when caching is off or the data is
    /// imported.
    pub cache: Option<CacheDir>,
}

pub(super) struct App {
    pub tree: Tree,
    pub browser: Browser,
    pub session: Session,
    /// "Don't ask me again" was chosen when deleting.
    pub no_confirm: bool,
    /// "Ignore all" was chosen after a deletion error.
    pub ignore_all: bool,
    scan: ScanOptions,
    /// Keeps the tree current; `None` for imported data, and once the
    /// top-level directory can no longer be read.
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
    /// Sizes in the open directory changed: it is sorted again before the
    /// next frame.
    resort: bool,
}

/// Why changes are not watched.
fn unwatched(e: &std::io::Error) -> String {
    format!(
        "Changes show up only when directories are checked again: watching failed ({}).",
        strerror(e)
    )
}

fn path_of(tree: &Tree, id: NodeId) -> PathBuf {
    PathBuf::from(OsStr::from_bytes(&tree.path_of(id)))
}

/// Whether the directory at the top of a cached tree is still the one the
/// cache was made of. `None` if it cannot be checked (the scan that
/// follows reports why).
fn same_directory(tree: &Tree, root: NodeId) -> Option<bool> {
    let meta = std::fs::metadata(path_of(tree, root)).ok()?;
    Some(meta.dev() == tree[root].dev() && meta.ino() == tree[root].ino())
}

/// Builds the tree and browses it; finally saves the cache.
pub(super) fn start(session: Session, setup: Setup) -> Result<(), AppError> {
    let Setup {
        source,
        scan,
        extended,
        cache,
    } = setup;
    let fingerprint = scan.fingerprint(extended);
    let mut app = App {
        tree: Tree::new(extended),
        browser: Browser::default(),
        session,
        no_confirm: false,
        ignore_all: false,
        scan,
        verifier: None,
        saver: cache.clone().map(|dir| Saver::new(dir, fingerprint)),
        watcher: None,
        watched: None,
        open: None,
        resort: false,
    };
    app.initial(source, cache.as_ref(), fingerprint)?;
    app.browse()?;
    // Reading results stops before the last save.
    app.verifier = None;
    let history = app.watcher.as_ref().and_then(Watcher::history);
    match &mut app.saver {
        Some(saver) => saver.close(&app.tree, history).map_err(AppError::Message),
        None => Ok(()),
    }
}

impl App {
    fn initial(
        &mut self,
        source: Source,
        cache: Option<&CacheDir>,
        fingerprint: u64,
    ) -> Result<(), AppError> {
        let imported = source.is_import();
        let mut notices = Vec::new();
        // A path that cannot be resolved has no cache and is not watched;
        // the scan reports it.
        let root = match &source {
            Source::Scan { path, .. } => std::fs::canonicalize(path)
                .ok()
                .map(|p| p.into_os_string().into_vec()),
            _ => None,
        };
        let found = match (&root, cache) {
            (Some(root), Some(cache)) => cache.find(root, fingerprint, &mut notices),
            _ => None,
        };
        // The system's history of changes since the cache was written, if
        // it keeps one and it covers the cache.
        let history = match (&root, &found) {
            (Some(root), Some(found)) => found
                .header
                .meta
                .history
                .filter(|h| watch::history_usable(root, h)),
            _ => None,
        };
        // Watching starts before the tree is built, so changes made
        // meanwhile are not missed.
        if let Some(root) = &root {
            match Watcher::start(root, history) {
                Ok(w) => self.watcher = w,
                Err(e) => notices.push(unwatched(&e)),
            }
        }

        let mut cached_since = None;
        if let Some(found) = found {
            let from_ancestor = found.subtree.is_some();
            cached_since = self.load_cache(found, &mut notices)?;
            // The directory gets a cache of its own, which is faster to
            // load than its ancestor's.
            if cached_since.is_some()
                && from_ancestor
                && let Some(saver) = &mut self.saver
            {
                saver.changed();
            }
        }
        let fresh = self.tree.root().is_none();
        if fresh {
            self.produce(source)?;
        }
        let root = self.tree.root().expect("a tree was built");
        if let Some(w) = &mut self.watcher
            && let Err(e) = w.attach(&self.tree)
        {
            notices.push(unwatched(&e));
            self.watcher = None;
        }
        self.session.ensure_terminal()?;
        if !notices.is_empty() {
            notices.extend([String::new(), "Press any key to continue.".to_owned()]);
            self.session
                .wait_key(&mut |s, _| dialogs::draw_text(s, &notices))?;
        }
        self.browser.open(&mut self.tree, root);
        self.remember_open();
        if let Some(time) = cached_since {
            self.browser.set_cached_since(time);
        }
        if !imported {
            // With a history of changes, what changed is known; otherwise
            // directories with changed stamps are looked for first.
            let replay = cached_since.is_some() && history.is_some();
            let probe = cached_since.is_some() && !replay;
            let mut verifier =
                Verifier::start(&self.tree, &self.scan, probe).map_err(|e| job_error(&e))?;
            if replay {
                verifier.track_reports();
            }
            self.verifier = Some(verifier);
        }
        if fresh && let Some(saver) = &mut self.saver {
            let history = self.watcher.as_ref().and_then(Watcher::history);
            saver
                .start(&self.tree, history)
                .map_err(AppError::Message)?;
        }
        Ok(())
    }

    /// Loads the cached data; returns when the cache was written, or `None`
    /// if it cannot be used (with the reason in `notices`) or does not have
    /// the directory.
    fn load_cache(
        &mut self,
        found: Found,
        notices: &mut Vec<String>,
    ) -> Result<Option<u64>, AppError> {
        let created = found.header.meta.created;
        let name = found.path.display().to_string();
        let job =
            ScanJob::spawn(Source::Cache(found), Destination::Tree).map_err(|e| job_error(&e))?;
        let mut builder = TreeBuilder::cached();
        let mut target = Target::Tree {
            tree: &mut self.tree,
            builder: &mut builder,
            browser: &mut self.browser,
            watcher: self.watcher.as_mut(),
        };
        match scan::drive(&mut self.session, job, true, &mut target)? {
            Outcome::Complete => {
                let Some(root) = builder.finish(&mut self.tree, true) else {
                    return Ok(None);
                };
                match same_directory(&self.tree, root) {
                    Some(true) => return Ok(Some(created)),
                    Some(false) => notices.push(format!(
                        "{} is not the directory that was cached; scanning it.",
                        display_bytes(&self.tree.path_of(root))
                    )),
                    None => {}
                }
                self.tree = Tree::new(self.tree.is_extended());
                Ok(None)
            }
            Outcome::Aborted => Err(AppError::Quit),
            Outcome::Failed { message, .. } => {
                builder.finish(&mut self.tree, false);
                notices.push(format!("Ignoring the cache {name}: {message}."));
                Ok(None)
            }
        }
    }

    /// Builds the tree from a scan or import.
    fn produce(&mut self, source: Source) -> Result<(), AppError> {
        let loading = source.is_import();
        let job = ScanJob::spawn(source, Destination::Tree).map_err(|e| job_error(&e))?;
        let mut builder = TreeBuilder::new();
        let mut target = Target::Tree {
            tree: &mut self.tree,
            builder: &mut builder,
            browser: &mut self.browser,
            watcher: self.watcher.as_mut(),
        };
        match scan::drive(&mut self.session, job, loading, &mut target)? {
            Outcome::Complete => {
                builder
                    .finish(&mut self.tree, true)
                    .expect("a complete scan has a top-level directory");
                Ok(())
            }
            Outcome::Aborted => Err(AppError::Quit),
            Outcome::Failed { path, message } => {
                scan::report_failure(&mut self.session, &mut target, &path, &message)?;
                builder.finish(&mut self.tree, false);
                Err(AppError::Reported)
            }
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

    /// Advances saving, change watching and verification; returns whether
    /// what is shown changed.
    fn keep_current(&mut self) -> bool {
        if let Some(saver) = &mut self.saver {
            if let Err(message) = saver.work(&self.tree) {
                self.save_failed(message);
                return true;
            }
            // The tree stays as it is until the save is encoded.
            if saver.encoding() {
                return false;
            }
        }
        let Some(verifier) = &mut self.verifier else {
            return false;
        };
        let before = Verifier::pending(&self.tree);
        let collected = verifier.collect(&mut self.tree);
        let dirty = verifier.take_dirty();
        if let Some(e) = collected.root_lost {
            self.verifier = None;
            self.watcher = None;
            let root = self.tree.root().expect("the top-level directory stays");
            self.browser.show_message(format!(
                "Can't read {} any more ({}); showing what was known.",
                display_bytes(&self.tree.path_of(root)),
                strerror(&e)
            ));
            return true;
        }
        if !self.follow_open_dir() {
            let open = self.browser.list.dir();
            if open.is_some_and(|d| collected.structure.contains(&d)) {
                // Rows of removed entries must go before anything else.
                self.browser.list.reload(&mut self.tree);
                self.resort = false;
            } else if collected.updated {
                self.resort = true;
            }
        }
        if let Err(e) = self.apply_watched(!collected.structure.is_empty()) {
            self.watcher = None;
            self.browser.show_message(unwatched(&e));
        }
        let pending = Verifier::pending(&self.tree);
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
            let completed = pending == 0 && before > 0;
            let history = watcher.as_ref().and_then(Watcher::history);
            if let Err(message) = saver.start_if_due(tree, completed, history) {
                self.save_failed(message);
                return true;
            }
        }
        collected.updated || !collected.structure.is_empty() || pending != before
    }

    /// Passes the changes the watcher reported on to the verifier.
    /// `structure`: directories were added to or replaced in the tree.
    fn apply_watched(&mut self, structure: bool) -> std::io::Result<()> {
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
        if structure {
            watcher.tree_changed();
        }
        let dir = browser.list.dir().expect("a directory is open");
        if *watched != Some(tree.node_ref(dir)) {
            watcher.focus(tree, dir)?;
            *watched = Some(tree.node_ref(dir));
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
        if encoding || reading {
            // Busy: input is checked every INPUT_INTERVAL, results are taken
            // as they come.
            if self.session.input_due()
                && let Some(event) = self.session.event(Some(Duration::ZERO))?
            {
                return Ok(Some(event));
            }
            if !encoding && let Some(v) = &mut self.verifier {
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
        loop {
            changed |= self.keep_current();
            if redraw || (changed && self.session.draw_due()) {
                if std::mem::take(&mut self.resort) {
                    self.browser.list.reload(&mut self.tree);
                }
                let App {
                    tree,
                    browser,
                    session,
                    ..
                } = self;
                session.frame(&mut |s, o| {
                    browser.draw(s, tree, o);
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
            let rows = self.session.rows()?;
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
                    match self
                        .browser
                        .key(&mut self.tree, key, rows, &self.session.opts)
                    {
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
            let lines = [
                message,
                String::new(),
                "Press any key to continue.".to_owned(),
            ];
            self.session
                .wait_key(&mut |s, _| dialogs::draw_text(s, &lines))?;
        }
        Ok(())
    }
}
