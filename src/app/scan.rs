//! Following a scan, import or export job from the interface thread.

use std::time::Duration;

use super::AppError;
use super::session::{INPUT_INTERVAL, Session};
use crate::build::TreeBuilder;
use crate::cli::ScanUi;
use crate::job::{Report, ScanJob, ScanMsg};
use crate::model::Tree;
use crate::scan::{Event, Outcome};
use crate::ui::ViewOptions;
use crate::ui::browser::Browser;
use crate::ui::dialogs::{self, ScanView};
use crate::ui::screen::Screen;
use crate::ui::term::Event as Input;
use crate::watch::Watcher;

/// What happens to the items of a job on this side.
pub(super) enum Target<'a> {
    /// They are added to a tree; the browser of that tree is shown behind
    /// the progress window.
    Tree {
        tree: &'a mut Tree,
        builder: &'a mut TreeBuilder,
        browser: &'a mut Browser,
        /// Watches for changes while the tree is built.
        watcher: Option<&'a mut Watcher>,
    },
    /// The job exports them itself; there is nothing to browse, so an
    /// empty browser is shown.
    Export(Box<(Tree, Browser)>),
}

impl Target<'_> {
    pub fn export() -> Target<'static> {
        Target::Export(Box::new((Tree::new(false), Browser::default())))
    }

    fn apply(&mut self, events: Vec<Event>) {
        match self {
            Target::Tree { tree, builder, .. } => {
                for event in events {
                    builder.apply(tree, event);
                }
            }
            Target::Export(_) => unreachable!("an export job sends no items"),
        }
    }

    /// Keeps up with change events while the job runs.
    fn gather(&mut self) {
        if let Target::Tree {
            watcher: Some(w), ..
        } = self
        {
            w.gather();
        }
    }

    /// Disk usage found so far, when it is known.
    fn size(&self) -> u64 {
        match self {
            Target::Tree { tree, builder, .. } => builder.root().map_or(0, |r| tree[r].size()),
            Target::Export(_) => 0,
        }
    }

    /// Draws what is shown behind dialogs.
    pub fn background(&mut self, s: &mut Screen, opts: &ViewOptions) {
        match self {
            Target::Tree { tree, browser, .. } => browser.draw(s, tree, opts),
            Target::Export(empty) => {
                let (tree, browser) = &mut **empty;
                browser.draw(s, tree, opts);
            }
        }
    }
}

fn update(view: &mut ScanView, report: Report) {
    view.current = report.current;
    view.last_error = report.last_error;
    view.items = report.items;
}

fn redraw(
    session: &mut Session,
    target: &mut Target<'_>,
    view: &mut ScanView,
) -> Result<(), AppError> {
    session.frame(&mut |s, o| {
        target.background(s, o);
        view.draw(s, o);
    })?;
    Ok(())
}

/// Runs the feedback of `job` until it ends, applying its items to
/// `target`. With the full interface, the user may abort: the job is then
/// abandoned and `Aborted` returned at once, even if the job is blocked.
pub(super) fn drive(
    session: &mut Session,
    mut job: ScanJob,
    loading: bool,
    target: &mut Target<'_>,
) -> Result<Outcome, AppError> {
    let mut view = ScanView::new(loading);
    // Nothing is shown on the status line before the first report.
    let mut reported = false;
    session.reset_timers();
    let outcome = loop {
        match job.recv(INPUT_INTERVAL) {
            Some(ScanMsg::Batch(events)) => target.apply(events),
            Some(ScanMsg::Progress(report)) => {
                update(&mut view, report);
                reported = true;
            }
            Some(ScanMsg::Finished(outcome)) => break outcome,
            None => {}
        }
        target.gather();
        view.size = target.size();
        match session.scan_ui {
            ScanUi::None => {}
            ScanUi::Line => {
                if reported && session.draw_due() {
                    eprint!("\r{}", view.status_line(&session.opts.fmt));
                }
            }
            ScanUi::Full => {
                if session.draw_due() {
                    redraw(session, target, &mut view)?;
                }
                if session.input_due() {
                    while let Some(input) = session.event(Some(Duration::ZERO))? {
                        if let Input::Key(k) = input
                            && view.key(k, session.opts.confirm_quit)
                        {
                            drop(job);
                            return Ok(Outcome::Aborted);
                        }
                        redraw(session, target, &mut view)?;
                    }
                }
            }
        }
    };
    job.finish();
    if session.scan_ui == ScanUi::Line && outcome == Outcome::Complete {
        view.size = target.size();
        eprintln!("\r{}", view.status_line(&session.opts.fmt));
    }
    Ok(outcome)
}

/// Reports a fatal scan or import error in the current scan interface; with
/// the full interface, waits for a key.
pub(super) fn report_failure(
    session: &mut Session,
    target: &mut Target<'_>,
    path: &[u8],
    message: &str,
) -> Result<(), AppError> {
    match session.scan_ui {
        ScanUi::None => eprintln!("{message}."),
        ScanUi::Line => eprint!("\r{message}.\n"),
        ScanUi::Full => {
            session.wait_key(&mut |s, o| {
                target.background(s, o);
                dialogs::draw_scan_error(s, path, message);
            })?;
        }
    }
    Ok(())
}
