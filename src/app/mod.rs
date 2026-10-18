//! Program flow: producing the directory information (scan or import),
//! exporting it or browsing it, and the interactive operations.
//!
//! This thread owns the terminal and the tree; scans, imports, exports and
//! deletions run as background jobs (see [`crate::job`] and
//! [`crate::delete`]).

mod browse;
mod delete;
mod save;
mod scan;
mod session;
mod shell;

use std::fs::File;
use std::io::{self, Read, Write};

use crate::cache::CacheDir;
use crate::cli::{Config, ExportFormat, FileArg, Input, Output, ScanUi};
use crate::errors::strerror;
use crate::format::{self, NumberFormat};
use crate::job::{Destination, ScanJob, Source};
use crate::scan::Outcome;
use crate::sys;
use crate::ui::ViewOptions;
use crate::ui::screen::Theme;

use browse::Setup;
use scan::Target;
use session::Session;

/// Why the program stops other than by a normal quit.
#[derive(Debug)]
pub enum AppError {
    /// The user asked to quit before anything could be browsed.
    Quit,
    /// A fatal error that has already been shown to the user.
    Reported,
    /// A fatal error to print on standard error.
    Message(String),
    /// The terminal failed.
    Io(io::Error),
}

impl From<io::Error> for AppError {
    fn from(e: io::Error) -> AppError {
        AppError::Io(e)
    }
}

fn open_error(name: &str, e: &io::Error) -> AppError {
    AppError::Message(format!("Can't open {name}: {}", strerror(e)))
}

fn job_error(e: &io::Error) -> AppError {
    AppError::Message(format!("Can't start a background thread: {}", strerror(e)))
}

/// Runs the program with a parsed configuration.
pub fn run(cfg: Config) -> Result<(), AppError> {
    // SAFETY: called before any other thread exists or locale data is read.
    unsafe { libc::setlocale(libc::LC_ALL, c"".as_ptr()) };
    format::init_timezone();
    sys::raise_nofile_limit();

    // The export file is opened (and created) before the import is read.
    let export: Option<(Box<dyn Write + Send>, ExportFormat)> = match &cfg.output {
        Output::Browse => None,
        Output::Export { file, format } => Some((
            match file {
                FileArg::Stdio => Box::new(io::stdout()),
                FileArg::Path(p) => {
                    Box::new(File::create(p).map_err(|e| open_error(&p.to_string_lossy(), &e))?)
                }
            },
            *format,
        )),
    };
    let source = match &cfg.input {
        Input::Scan(path) => Source::Scan {
            path: path.clone(),
            opts: cfg.scan.clone(),
        },
        Input::Import(file) => Source::Import {
            reader: match file {
                FileArg::Stdio => Box::new(io::stdin()) as Box<dyn Read + Send>,
                FileArg::Path(p) => {
                    Box::new(File::open(p).map_err(|e| open_error(&p.to_string_lossy(), &e))?)
                }
            },
            name: file.display().as_bytes().to_vec(),
        },
    };
    let dev_tty = matches!(
        cfg.output,
        Output::Export {
            file: FileArg::Stdio,
            ..
        }
    ) || matches!(cfg.input, Input::Import(FileArg::Stdio));
    let opts = ViewOptions {
        fmt: NumberFormat::from_locale(cfg.si),
        extended: cfg.extended,
        read_only: cfg.read_only,
        imported: source.is_import(),
        confirm_quit: cfg.confirm_quit,
        update_delay: cfg.update_delay,
    };
    let mut session = Session::new(dev_tty, Theme::new(cfg.color), opts, cfg.scan_ui);
    if session.scan_ui == ScanUi::Full {
        session.ensure_terminal()?;
    }

    match export {
        Some((out, format)) => {
            let destination = Destination::Export {
                out,
                format,
                extended: cfg.extended,
                fingerprint: cfg.scan.fingerprint(cfg.extended),
            };
            export_run(&mut session, source, destination)
        }
        None => {
            // Only scans have a cache: imports show what the file says.
            let cache = match &cfg.input {
                Input::Scan(_) => CacheDir::locate(&cfg.cache).map_err(AppError::Message)?,
                Input::Import(_) => None,
            };
            let setup = Setup {
                source,
                scan: cfg.scan,
                extended: cfg.extended,
                cache,
            };
            browse::start(session, setup)
        }
    }
}

fn export_run(
    session: &mut Session,
    source: Source,
    destination: Destination,
) -> Result<(), AppError> {
    let loading = source.is_import();
    let job = ScanJob::spawn(source, destination).map_err(|e| job_error(&e))?;
    let mut target = Target::export();
    match scan::drive(session, job, loading, &mut target)? {
        Outcome::Complete | Outcome::Aborted => Ok(()),
        Outcome::Failed { path, message } => {
            scan::report_failure(session, &mut target, &path, &message)?;
            Err(AppError::Reported)
        }
    }
}
