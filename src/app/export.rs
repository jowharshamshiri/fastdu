//! Following an export job: a status line, a full-screen progress window
//! (there is no tree to browse while exporting), or nothing.

use std::time::Duration;

use super::session::{INPUT_INTERVAL, Session};
use super::{AppError, job_error};
use crate::cli::ScanUi;
use crate::job::{Destination, Report, ScanJob, ScanMsg, Source};
use crate::model::Tree;
use crate::scan::Outcome;
use crate::ui::browser::Browser;
use crate::ui::dialogs::{self, ExportView};
use crate::ui::screen::Screen;
use crate::ui::term::Event as Input;

/// Runs an export from `source` with feedback `ui`.
pub(super) fn run(
    session: &mut Session,
    source: Source,
    destination: Destination,
    ui: ScanUi,
) -> Result<(), AppError> {
    if ui == ScanUi::Full {
        session.ensure_terminal()?;
    }
    let loading = source.is_import();
    let job = ScanJob::spawn(source, destination).map_err(|e| job_error(&e))?;
    let mut background = (Tree::new(false), Browser::default());
    match drive(session, ui, job, loading, &mut background)? {
        Outcome::Complete | Outcome::Aborted => Ok(()),
        Outcome::Failed { path, message } => {
            report_failure(session, ui, &mut background, &path, &message)?;
            Err(AppError::Reported)
        }
    }
}

/// An empty browser behind the progress window.
fn draw_background(
    s: &mut Screen,
    background: &mut (Tree, Browser),
    opts: &crate::ui::ViewOptions,
) {
    let (tree, browser) = background;
    browser.draw(s, tree, opts);
}

fn update(view: &mut ExportView, report: Report) {
    view.current = report.current;
    view.last_error = report.last_error;
    view.items = report.items;
}

fn redraw(
    session: &mut Session,
    background: &mut (Tree, Browser),
    view: &mut ExportView,
) -> Result<(), AppError> {
    session.frame(&mut |s, o| {
        draw_background(s, background, o);
        view.draw(s, o);
    })?;
    Ok(())
}

/// Runs the feedback of `job` until it ends. With the full interface, the
/// user may abort: the job is then abandoned and `Aborted` returned at
/// once, even if the job is blocked.
fn drive(
    session: &mut Session,
    ui: ScanUi,
    mut job: ScanJob,
    loading: bool,
    background: &mut (Tree, Browser),
) -> Result<Outcome, AppError> {
    let mut view = ExportView::new(loading);
    // Nothing is shown on the status line before the first report.
    let mut reported = false;
    session.reset_timers();
    let outcome = loop {
        match job.recv(INPUT_INTERVAL) {
            Some(ScanMsg::Batch(_)) => unreachable!("an export job sends no items"),
            Some(ScanMsg::Progress(report)) => {
                update(&mut view, report);
                reported = true;
            }
            Some(ScanMsg::Finished(outcome)) => break outcome,
            None => {}
        }
        match ui {
            ScanUi::None => {}
            ScanUi::Line => {
                if reported && session.draw_due() {
                    eprint!("\r{}", view.status_line());
                }
            }
            ScanUi::Full => {
                if session.draw_due() {
                    redraw(session, background, &mut view)?;
                }
                if session.input_due() {
                    while let Some(input) = session.event(Some(Duration::ZERO))? {
                        if let Input::Key(k) = input
                            && view.key(k, session.opts.confirm_quit)
                        {
                            drop(job);
                            return Ok(Outcome::Aborted);
                        }
                        redraw(session, background, &mut view)?;
                    }
                }
            }
        }
    };
    job.finish();
    if ui == ScanUi::Line && outcome == Outcome::Complete {
        eprintln!("\r{}", view.status_line());
    }
    Ok(outcome)
}

/// Reports a fatal scan or import error with the export's feedback; with
/// the full interface, waits for a key.
fn report_failure(
    session: &mut Session,
    ui: ScanUi,
    background: &mut (Tree, Browser),
    path: &[u8],
    message: &str,
) -> Result<(), AppError> {
    match ui {
        ScanUi::None => eprintln!("{message}."),
        ScanUi::Line => eprint!("\r{message}.\n"),
        ScanUi::Full => {
            session.wait_key(&mut |s, o| {
                draw_background(s, background, o);
                dialogs::draw_scan_error(s, path, message);
            })?;
        }
    }
    Ok(())
}
