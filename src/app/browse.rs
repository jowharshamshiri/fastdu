//! The interactive browser: the initial scan, the key loop, refreshing and
//! spawning a shell.

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;

use super::scan::{self, Target};
use super::session::Session;
use super::shell::{run_shell, shell_command};
use super::{AppError, job_error};
use crate::build::TreeBuilder;
use crate::job::{Destination, ScanJob, Source};
use crate::model::{NodeId, Tree};
use crate::scan::{Outcome, ScanOptions};
use crate::ui::browser::{Action, Browser};
use crate::ui::dialogs;
use crate::ui::dirlist::TopHint;
use crate::ui::help::Help;
use crate::ui::term::Key;

pub(super) struct App {
    pub tree: Tree,
    pub browser: Browser,
    pub session: Session,
    pub scan: ScanOptions,
    /// "Don't ask me again" was chosen when deleting.
    pub no_confirm: bool,
    /// "Ignore all" was chosen after a deletion error.
    pub ignore_all: bool,
}

fn path_of(tree: &Tree, id: NodeId) -> PathBuf {
    PathBuf::from(OsStr::from_bytes(&tree.path_of(id)))
}

/// Builds the tree from `source` and browses it.
pub(super) fn start(
    session: Session,
    source: Source,
    scan: ScanOptions,
    extended: bool,
) -> Result<(), AppError> {
    let mut app = App {
        tree: Tree::new(extended),
        browser: Browser::default(),
        session,
        scan,
        no_confirm: false,
        ignore_all: false,
    };
    app.initial(source)?;
    app.browse()
}

impl App {
    fn initial(&mut self, source: Source) -> Result<(), AppError> {
        let loading = source.is_import();
        let job = ScanJob::spawn(source, Destination::Tree).map_err(|e| job_error(&e))?;
        let mut builder = TreeBuilder::new();
        let mut target = Target::Tree {
            tree: &mut self.tree,
            builder: &mut builder,
            browser: &mut self.browser,
        };
        match scan::drive(&mut self.session, job, loading, &mut target)? {
            Outcome::Complete => {
                let root = builder
                    .finish(&mut self.tree, true)
                    .expect("a complete scan has a top-level directory");
                self.session.ensure_terminal()?;
                self.browser.open(&mut self.tree, root);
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

    fn browse(&mut self) -> Result<(), AppError> {
        enum Mode {
            Browse,
            Help(Help),
            ConfirmQuit,
        }
        let mut mode = Mode::Browse;
        loop {
            let App {
                tree,
                browser,
                session,
                ..
            } = self;
            let key = session.wait_key(&mut |s, o| {
                browser.draw(s, tree, o);
                match &mode {
                    Mode::Browse => {}
                    Mode::Help(h) => h.draw(s),
                    Mode::ConfirmQuit => dialogs::draw_quit(s),
                }
            })?;
            let rows = session.rows()?;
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
                Mode::Browse => match browser.key(tree, key, rows, &session.opts) {
                    Action::None => {}
                    Action::Quit => return Ok(()),
                    Action::ConfirmQuit => mode = Mode::ConfirmQuit,
                    Action::Help => mode = Mode::Help(Help::default()),
                    Action::Refresh(dir) => self.refresh(dir)?,
                    Action::Delete { target, next } => self.delete(target, next)?,
                    Action::Shell(dir) => self.shell(dir)?,
                },
            }
        }
    }

    /// Rescans `dir` and replaces it in the tree if the scan completes.
    fn refresh(&mut self, dir: NodeId) -> Result<(), AppError> {
        let source = Source::Scan {
            path: path_of(&self.tree, dir),
            opts: self.scan.clone(),
        };
        let job = ScanJob::spawn(source, Destination::Tree).map_err(|e| job_error(&e))?;
        self.session.scan_ui = crate::cli::ScanUi::Full;
        let mut builder = TreeBuilder::replacing(dir);
        let mut target = Target::Tree {
            tree: &mut self.tree,
            builder: &mut builder,
            browser: &mut self.browser,
        };
        let outcome = scan::drive(&mut self.session, job, false, &mut target)?;
        if let Outcome::Failed { path, message } = &outcome {
            scan::report_failure(&mut self.session, &mut target, path, message)?;
        }
        let open = match outcome {
            Outcome::Complete => builder
                .finish(&mut self.tree, true)
                .expect("a complete scan has a top-level directory"),
            Outcome::Aborted | Outcome::Failed { .. } => {
                builder.finish(&mut self.tree, false);
                dir
            }
        };
        self.browser.open(&mut self.tree, open);
        let rows = self.session.rows()?;
        self.browser.list.top(TopHint::Reset, rows);
        Ok(())
    }

    /// Runs the user's shell in `dir`.
    fn shell(&mut self, dir: NodeId) -> Result<(), AppError> {
        let path = path_of(&self.tree, dir);
        self.session.suspend()?;
        let error = run_shell(&path, &shell_command());
        self.session.resume()?;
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
