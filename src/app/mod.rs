//! Program flow: producing the directory information (scan or import),
//! exporting it or browsing it, and the interactive operations.
//!
//! This thread owns the terminal and the tree; scans, imports, exports and
//! deletions run as background jobs (see [`crate::job`] and
//! [`crate::delete`]).

mod browse;
mod disk;
mod engine;
mod export;
mod save;
mod session;
mod shell;

use std::fs::File;
use std::io::{self, Read, Write};

use crate::cache::CacheDir;
use crate::cli::{Config, FileArg, Input, Output};
use crate::errors::strerror;
use crate::format::{self, NumberFormat};
use crate::job::{Destination, Source};
use crate::scan::Root;
use crate::sys;
use crate::ui::ViewOptions;
use crate::ui::screen::Theme;

use engine::{Setup, Start};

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

    let opts = ViewOptions {
        fmt: NumberFormat::from_locale(cfg.si),
        extended: cfg.extended,
        read_only: cfg.read_only,
        imported: matches!(cfg.input, Input::Import(_)),
        confirm_quit: cfg.confirm_quit,
        update_delay: cfg.update_delay,
    };
    let dev_tty = matches!(
        cfg.output,
        Output::Export {
            file: FileArg::Stdio,
            ..
        }
    ) || matches!(cfg.input, Input::Import(FileArg::Stdio));
    let mut session = Session::new(dev_tty, Theme::new(cfg.color), opts);

    match cfg.output {
        Output::Export { file, format, ui } => {
            // The export file is opened (and created) before the import is
            // read.
            let out: Box<dyn Write + Send> = match &file {
                FileArg::Stdio => Box::new(io::stdout()),
                FileArg::Path(p) => {
                    Box::new(File::create(p).map_err(|e| open_error(&p.to_string_lossy(), &e))?)
                }
            };
            let source = match cfg.input {
                Input::Scan(path) => Source::Scan {
                    path,
                    opts: cfg.scan.clone(),
                },
                Input::Import(file) => import_source(&file)?,
            };
            let destination = Destination::Export {
                out,
                format,
                extended: cfg.extended,
                fingerprint: cfg.scan.fingerprint(cfg.extended),
            };
            export::run(&mut session, source, destination, ui)
        }
        Output::Browse => {
            let start = match cfg.input {
                // Problems with the directory are reported before the
                // browser opens.
                Input::Scan(path) => Start::Scan {
                    root: Root::open(&path).map_err(|e| AppError::Message(format!("{e}.")))?,
                    cache: CacheDir::locate(&cfg.cache).map_err(AppError::Message)?,
                },
                Input::Import(file) => match import_source(&file)? {
                    Source::Import { reader, name } => Start::Import { reader, name },
                    _ => unreachable!("an import source"),
                },
            };
            let setup = Setup {
                start,
                scan: cfg.scan,
                extended: cfg.extended,
                update_delay: cfg.update_delay,
            };
            browse::start(session, setup, cfg.panel)
        }
    }
}

/// Opens an export to import.
fn import_source(file: &FileArg) -> Result<Source, AppError> {
    Ok(Source::Import {
        reader: match file {
            FileArg::Stdio => Box::new(io::stdin()) as Box<dyn Read + Send>,
            FileArg::Path(p) => {
                Box::new(File::open(p).map_err(|e| open_error(&p.to_string_lossy(), &e))?)
            }
        },
        name: file.display().as_bytes().to_vec(),
    })
}
