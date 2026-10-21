//! The interactive browser's interface thread: it reads keys and draws.
//! Everything that needs the tree belongs to the engine ([`super::engine`]):
//! the interface draws the snapshots the engine sends, handles the cursor,
//! the windows and the dialogs itself, and asks the engine for the rest,
//! so it responds at once whatever the engine is busy with.

use std::collections::VecDeque;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::sync::mpsc::Sender;

use super::engine::{Command, DeleteUpdate, EngineHandle, Setup, Update};
use super::session::Session;
use super::shell::{run_shell, shell_command};
use super::{AppError, job_error};
use crate::cli::PanelSide;
use crate::delete::Decision;
use crate::model::NodeRef;
use crate::ui::ViewOptions;
use crate::ui::browser::{Action, Browser};
use crate::ui::dialogs::{self, Choice};
use crate::ui::help::Help;
use crate::ui::listing::Entry;
use crate::ui::panel::{self, Activity, Status};
use crate::ui::screen::{Rect, Screen};
use crate::ui::term::{Event, Key};

/// A deletion that failed on an item and waits for the user's answer.
struct Failure {
    path: Vec<u8>,
    error: String,
    reply: Sender<Decision>,
    choice: usize,
}

enum Mode {
    Browse,
    Help(Help),
    ConfirmQuit,
    ConfirmDelete {
        target: Entry,
        next: Option<NodeRef>,
        choice: usize,
    },
    Deleting {
        target: NodeRef,
        next: Option<NodeRef>,
        /// The item being deleted.
        current: Vec<u8>,
        failure: Option<Failure>,
    },
}

/// Draws the browser and the status panel in their places, and the
/// browser's popup over both.
fn draw_main(
    s: &mut Screen,
    side: PanelSide,
    browser: &mut Browser,
    status: Option<&Status>,
    opts: &ViewOptions,
) {
    let full = s.full();
    let (browser_area, panel_area) = panel::layout(full, side);
    s.set_area(browser_area);
    browser.draw(s, opts);
    if let Some(status) = status {
        s.set_area(panel_area);
        panel::draw(s, side, status, opts);
    }
    s.set_area(full);
    browser.draw_popup(s, opts);
}

/// Opens the browser and runs it; when it closes, the engine finishes
/// (saving the cache).
pub(super) fn start(mut session: Session, setup: Setup, panel: PanelSide) -> Result<(), AppError> {
    session.ensure_terminal()?;
    let waker = session.waker().map_err(AppError::Io)?;
    let engine = EngineHandle::spawn(setup, waker).map_err(|e| job_error(&e))?;
    let mut ui = Ui {
        session,
        engine,
        browser: Browser::default(),
        panel,
        status: None,
        mode: Mode::Browse,
        seq: 0,
        waiting: None,
        queued: VecDeque::new(),
        fatal: false,
        no_confirm: false,
        ignore_all: false,
        visible: Vec::new(),
        dirty: true,
    };
    let result = ui.run();
    let Ui {
        session, engine, ..
    } = ui;
    // The terminal is given back first; the engine may take a moment to
    // save the cache.
    drop(session);
    let finished = engine.finish();
    result?;
    finished.map_err(AppError::Message)
}

struct Ui {
    session: Session,
    engine: EngineHandle,
    browser: Browser,
    panel: PanelSide,
    status: Option<Status>,
    mode: Mode,
    /// The number of the last command that changes the listing.
    seq: u64,
    /// Waiting for the listing that answers this command: keys are kept
    /// until it is shown, so they apply to what they were meant for.
    waiting: Option<u64>,
    queued: VecDeque<Key>,
    /// Loading an import failed: once its message is read, the program
    /// ends with a failure.
    fatal: bool,
    /// "Don't ask me again" was chosen when deleting.
    no_confirm: bool,
    /// "Ignore all" was chosen after a deletion error.
    ignore_all: bool,
    /// The directories on screen, as the engine was last told.
    visible: Vec<NodeRef>,
    /// Something changed since the last frame.
    dirty: bool,
}

impl Ui {
    fn run(&mut self) -> Result<(), AppError> {
        loop {
            while let Some(update) = self.engine.try_recv().map_err(AppError::Message)? {
                // A new phase is drawn as it comes, not just the last one.
                let phase_change = match (&update, &self.status) {
                    (Update::Status(new), Some(old)) => {
                        std::mem::discriminant(&new.activity)
                            != std::mem::discriminant(&old.activity)
                    }
                    (Update::Status(_), None) => true,
                    _ => false,
                };
                if self.apply(update)? {
                    return Ok(());
                }
                self.dirty = true;
                if phase_change {
                    self.dirty = false;
                    self.draw()?;
                }
            }
            if self.fatal && !self.browser.has_message() {
                return Err(AppError::Reported);
            }
            if std::mem::take(&mut self.dirty) {
                self.draw()?;
            }
            // The engine's updates end the wait (see `Session::waker`).
            match self.session.event(None)? {
                Some(Event::Key(key)) => {
                    self.dirty = true;
                    if self.key(key)? {
                        return Ok(());
                    }
                }
                Some(Event::Redraw) => self.dirty = true,
                None => {}
            }
        }
    }

    fn loading(&self) -> bool {
        matches!(
            self.status.as_ref().map(|s| &s.activity),
            Some(Activity::Loading { .. })
        )
    }

    fn send(&mut self, command: Command) -> Result<(), AppError> {
        self.engine.send(command).map_err(AppError::Message)
    }

    /// Applies an update from the engine; returns whether to quit.
    fn apply(&mut self, update: Update) -> Result<bool, AppError> {
        match update {
            Update::Listing(listing) => {
                let answered = self.waiting.is_some_and(|seq| listing.answers >= seq);
                self.browser.show(listing);
                if answered {
                    self.waiting = None;
                    return self.handle_queued();
                }
            }
            Update::NoListing => self.browser.close(),
            Update::Status(status) => self.status = Some(status),
            Update::Message(text) => self.browser.show_message(text),
            Update::CachedSince(time) => self.browser.set_cached_since(time),
            Update::Links { node, paths } => self.browser.set_links(node, paths),
            Update::Fatal => self.fatal = true,
            Update::Delete(d) => {
                self.deletion(d);
                return self.handle_queued();
            }
        }
        Ok(false)
    }

    fn deletion(&mut self, update: DeleteUpdate) {
        let Mode::Deleting {
            target,
            next,
            current,
            failure,
        } = &mut self.mode
        else {
            unreachable!("deletion updates come while deleting");
        };
        match update {
            DeleteUpdate::Progress(path) => *current = path,
            DeleteUpdate::Failed { path, error, reply } => {
                *failure = Some(Failure {
                    path,
                    error,
                    reply,
                    choice: dialogs::FAILED_ABORT,
                });
            }
            DeleteUpdate::Finished { ignore_all } => {
                self.ignore_all = ignore_all;
                self.browser.select_after_delete(*target, *next);
                self.mode = Mode::Browse;
            }
        }
    }

    /// Handles the keys that waited for a listing or a deletion.
    fn handle_queued(&mut self) -> Result<bool, AppError> {
        while self.waiting.is_none()
            && matches!(self.mode, Mode::Browse)
            && let Some(key) = self.queued.pop_front()
        {
            if self.key(key)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Height of the browser's part of the screen.
    fn browser_rows(&mut self) -> std::io::Result<i32> {
        let (rows, cols) = self.session.size()?;
        let full = Rect {
            row: 0,
            col: 0,
            rows,
            cols,
        };
        Ok(panel::layout(full, self.panel).0.rows)
    }

    fn draw(&mut self) -> Result<(), AppError> {
        let Ui {
            session,
            browser,
            status,
            mode,
            panel,
            ..
        } = self;
        session.frame(&mut |s, o| {
            draw_main(s, *panel, browser, status.as_ref(), o);
            match &*mode {
                Mode::Browse => {}
                Mode::Help(h) => h.draw(s),
                Mode::ConfirmQuit => dialogs::draw_quit(s),
                Mode::ConfirmDelete { target, choice, .. } => dialogs::draw_delete_confirm(
                    s,
                    &target.name,
                    target.is_dir() && target.has_children,
                    *choice,
                ),
                Mode::Deleting {
                    current, failure, ..
                } => match failure {
                    Some(f) => dialogs::draw_delete_error(s, &f.path, &f.error, f.choice),
                    None => dialogs::draw_delete_progress(s, current),
                },
            }
        })?;
        // What is on screen is read first.
        let visible = self.browser.visible_dirs();
        if visible != self.visible {
            self.visible = visible.clone();
            self.send(Command::Visible(visible))?;
        }
        Ok(())
    }

    /// A command that changes the listing: keys wait for its answer.
    fn ask(&mut self, command: impl FnOnce(u64) -> Command) -> Result<(), AppError> {
        self.seq += 1;
        self.waiting = Some(self.seq);
        let c = command(self.seq);
        self.send(c)
    }

    /// Handles a key; returns whether to quit.
    fn key(&mut self, key: Key) -> Result<bool, AppError> {
        // Until the listing a command asked for is shown, keys wait for it;
        // quitting does not. While a deletion runs (and does not ask
        // anything), keys wait for it to end; q stops it.
        let waits = match &self.mode {
            Mode::Browse => self.waiting.is_some(),
            Mode::Deleting { failure: None, .. } => true,
            _ => false,
        };
        if waits && key != Key::Char('q') {
            self.queued.push_back(key);
            return Ok(false);
        }
        match &mut self.mode {
            Mode::Help(h) => {
                if h.key(key) {
                    self.mode = Mode::Browse;
                }
            }
            Mode::ConfirmQuit => {
                if matches!(key, Key::Char('y' | 'Y')) {
                    return Ok(true);
                }
                self.mode = Mode::Browse;
            }
            Mode::ConfirmDelete {
                target,
                next,
                choice,
            } => match dialogs::choose(choice, key) {
                Choice::Pending => {}
                Choice::Chosen(dialogs::CONFIRM_YES) => {
                    let (target, next) = (target.clone(), *next);
                    self.start_delete(target, next)?;
                }
                Choice::Chosen(dialogs::CONFIRM_DONT_ASK) => {
                    self.no_confirm = true;
                    let (target, next) = (target.clone(), *next);
                    self.start_delete(target, next)?;
                }
                Choice::Chosen(_) | Choice::Cancelled => self.mode = Mode::Browse,
            },
            Mode::Deleting { failure, .. } if failure.is_some() => {
                let f = failure.as_mut().expect("checked above");
                let decision = match dialogs::choose(&mut f.choice, key) {
                    Choice::Pending => return Ok(false),
                    Choice::Chosen(dialogs::FAILED_IGNORE) => Decision::Ignore,
                    Choice::Chosen(dialogs::FAILED_IGNORE_ALL) => Decision::IgnoreAll,
                    Choice::Chosen(_) | Choice::Cancelled => Decision::Abort,
                };
                let f = failure.take().expect("checked above");
                f.reply
                    .send(decision)
                    .expect("the deletion waits for the decision");
            }
            Mode::Deleting { .. } => {
                if key == Key::Char('q') {
                    // The deletion stops after the current item and still
                    // reports everything it removed.
                    self.send(Command::CancelDelete)?;
                }
            }
            Mode::Browse => return self.browse_key(key),
        }
        Ok(false)
    }

    fn browse_key(&mut self, key: Key) -> Result<bool, AppError> {
        let rows = self.browser_rows()?;
        let action = self.browser.key(key, rows, &self.session.opts);
        let needs_tree = matches!(
            action,
            Action::Refresh(_) | Action::Delete { .. } | Action::Shell
        );
        match action {
            _ if needs_tree && self.loading() => {
                self.browser.show_message("Not available while loading.");
            }
            Action::None => {}
            Action::Quit => return Ok(true),
            Action::ConfirmQuit => self.mode = Mode::ConfirmQuit,
            Action::Help => self.mode = Mode::Help(Help::default()),
            Action::Open(dir) => self.ask(|seq| Command::Open { dir, seq })?,
            Action::Sort(sort) => self.ask(|seq| Command::Sort { sort, seq })?,
            Action::Hide(hide) => self.ask(|seq| Command::Hide { hide, seq })?,
            Action::Refresh(dir) => self.send(Command::Refresh(dir))?,
            Action::Links(node) => self.send(Command::Links(node))?,
            Action::Delete { target, next } => {
                if self.no_confirm {
                    self.start_delete(target, next)?;
                } else {
                    self.mode = Mode::ConfirmDelete {
                        target,
                        next,
                        choice: dialogs::CONFIRM_NO,
                    };
                }
            }
            Action::Shell => self.shell()?,
        }
        Ok(false)
    }

    fn start_delete(&mut self, target: Entry, next: Option<NodeRef>) -> Result<(), AppError> {
        let mut current = self
            .browser
            .view
            .listing()
            .map(|l| l.path.clone())
            .unwrap_or_default();
        if current != b"/" {
            current.push(b'/');
        }
        current.extend_from_slice(&target.name);
        self.mode = Mode::Deleting {
            target: target.node,
            next,
            current,
            failure: None,
        };
        let ignore_all = self.ignore_all;
        self.send(Command::Delete {
            target: target.node,
            ignore_all,
        })
    }

    /// Runs the user's shell in the open directory; whatever it changed is
    /// checked afterwards.
    fn shell(&mut self) -> Result<(), AppError> {
        let Some(l) = self.browser.view.listing() else {
            return Ok(());
        };
        let (path, dir) = (PathBuf::from(OsStr::from_bytes(&l.path)), l.dir.node);
        self.session.suspend()?;
        let error = run_shell(&path, &shell_command());
        self.session.resume()?;
        self.send(Command::Changed(dir))?;
        if let Some(message) = error {
            self.browser.show_message(message);
        }
        Ok(())
    }
}
