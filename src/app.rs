//! Program flow: producing the directory information (scan or import),
//! exporting it or browsing it, and the interactive operations.

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{self, BufWriter, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use crate::cli::{Config, FileArg, Input, Output, ScanUi};
use crate::delete::{self, DeleteUi, OnError};
use crate::errors::strerror;
use crate::export::Exporter;
use crate::format::{self, NumberFormat};
use crate::mem::TreeBuilder;
use crate::model::{NodeId, Tree};
use crate::scan::{self, Flow, Host, Item, Outcome, Progress, ScanOptions};
use crate::sys;
use crate::ui::ViewOptions;
use crate::ui::browser::{Action, Browser};
use crate::ui::dialogs::{self, Choice, ScanView};
use crate::ui::dirlist::TopHint;
use crate::ui::help::Help;
use crate::ui::screen::{Screen, Theme};
use crate::ui::term::{Event, Key, Terminal};

/// Why the program stops other than by a normal quit.
#[derive(Debug)]
pub enum AppError {
    /// The user asked to quit from a place that cannot return normally.
    Quit,
    /// A fatal error that has already been shown to the user.
    Reported,
    /// A fatal error to print on standard error.
    Message(String),
    /// The terminal failed.
    Io(io::Error),
}

#[derive(Debug)]
struct QuitRequested;

impl std::fmt::Display for QuitRequested {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("quit requested")
    }
}

impl std::error::Error for QuitRequested {}

impl From<io::Error> for AppError {
    fn from(e: io::Error) -> AppError {
        if e.get_ref().is_some_and(|inner| inner.is::<QuitRequested>()) {
            AppError::Quit
        } else {
            AppError::Io(e)
        }
    }
}

/// How often pending input is checked during long operations.
const INPUT_INTERVAL: Duration = Duration::from_millis(20);

/// Shell used to run the configured shell command.
const SYSTEM_SHELL: &str = "/bin/sh";

fn path_from_bytes(bytes: Vec<u8>) -> PathBuf {
    PathBuf::from(OsString::from(OsStr::from_bytes(&bytes)))
}

struct Ui {
    term: Option<Terminal>,
    dev_tty: bool,
    theme: Theme,
    opts: ViewOptions,
    scan_ui: ScanUi,
    ignore_small: bool,
    last_draw: Option<Instant>,
    last_poll: Option<Instant>,
}

impl Ui {
    fn ensure_terminal(&mut self) -> Result<(), AppError> {
        if self.term.is_none() {
            self.term = Some(Terminal::open(self.dev_tty).map_err(AppError::Message)?);
            self.check_size()?;
        }
        Ok(())
    }

    fn term(&mut self) -> &mut Terminal {
        self.term.as_mut().expect("terminal is initialized")
    }

    fn rows(&mut self) -> io::Result<i32> {
        Ok(self.term().size()?.0 as i32)
    }

    fn frame(&mut self, draw: &mut dyn FnMut(&mut Screen, &ViewOptions)) -> io::Result<()> {
        let term = self.term.as_mut().expect("terminal is initialized");
        let (rows, cols) = term.size()?;
        let mut screen = Screen::new(rows, cols, self.theme);
        draw(&mut screen, &self.opts);
        term.draw(&screen)
    }

    /// The next input event; a resize first re-checks the minimum size.
    fn event(&mut self, timeout: Option<Duration>) -> io::Result<Option<Event>> {
        let ev = self.term().next_event(timeout)?;
        if ev == Some(Event::Redraw) {
            self.check_size()?;
        }
        Ok(ev)
    }

    /// Draws with `draw` until a key is pressed, and returns it.
    fn wait_key(&mut self, draw: &mut dyn FnMut(&mut Screen, &ViewOptions)) -> io::Result<Key> {
        loop {
            self.frame(draw)?;
            if let Some(Event::Key(k)) = self.event(None)? {
                return Ok(k);
            }
        }
    }

    /// Shows a warning while the terminal is smaller than the interface
    /// needs, until it is resized, ignored (`i`) or the user quits (`q`).
    fn check_size(&mut self) -> io::Result<()> {
        while !self.ignore_small {
            let (rows, cols) = self.term().size()?;
            if rows >= dialogs::MIN_ROWS && cols >= dialogs::MIN_COLS {
                break;
            }
            self.frame(&mut |s, _| dialogs::draw_too_small(s))?;
            match self.term().next_event(None)? {
                Some(Event::Key(Key::Char('q'))) => return Err(io::Error::other(QuitRequested)),
                Some(Event::Key(Key::Char('i'))) => self.ignore_small = true,
                _ => {}
            }
        }
        Ok(())
    }

    /// Makes the next progress update draw immediately.
    fn reset_timers(&mut self) {
        self.last_draw = None;
        self.last_poll = None;
    }

    fn draw_due(&mut self) -> bool {
        let now = Instant::now();
        let due = self
            .last_draw
            .is_none_or(|t| now.duration_since(t) >= self.opts.update_delay);
        if due {
            self.last_draw = Some(now);
        }
        due
    }

    fn poll_due(&mut self) -> bool {
        let now = Instant::now();
        let due = self
            .last_poll
            .is_none_or(|t| now.duration_since(t) >= INPUT_INTERVAL);
        if due {
            self.last_poll = Some(now);
        }
        due
    }

    /// Reports a fatal scan or import error in the current scan interface.
    fn report_scan_error(
        &mut self,
        background: &mut dyn FnMut(&mut Screen, &ViewOptions),
        path: &[u8],
        message: &str,
    ) -> io::Result<()> {
        match self.scan_ui {
            ScanUi::None => eprintln!("{message}."),
            ScanUi::Line => eprint!("\r{message}.\n"),
            ScanUi::Full => {
                self.wait_key(&mut |s, o| {
                    background(s, o);
                    dialogs::draw_scan_error(s, path, message);
                })?;
            }
        }
        Ok(())
    }
}

/// Where scanned items go.
trait Sink {
    fn item(&mut self, item: &Item<'_>) -> io::Result<()>;
    fn leave(&mut self) -> io::Result<()>;
    /// (items, total size) for the progress display.
    fn counts(&self) -> (u64, u64);
    /// Draws what is shown behind the progress window.
    fn background(&mut self, s: &mut Screen, opts: &ViewOptions);
}

struct TreeSink<'a> {
    tree: &'a mut Tree,
    builder: TreeBuilder,
    browser: &'a mut Browser,
}

impl Sink for TreeSink<'_> {
    fn item(&mut self, item: &Item<'_>) -> io::Result<()> {
        self.builder.item(self.tree, item);
        Ok(())
    }

    fn leave(&mut self) -> io::Result<()> {
        self.builder.leave();
        Ok(())
    }

    fn counts(&self) -> (u64, u64) {
        self.builder.progress(self.tree)
    }

    fn background(&mut self, s: &mut Screen, opts: &ViewOptions) {
        self.browser.draw(s, self.tree, opts);
    }
}

struct ExportSink<W: Write> {
    exporter: Exporter<W>,
    /// An empty browser over an empty tree: the export has nothing to browse.
    browser: Browser,
    tree: Tree,
}

impl<W: Write> Sink for ExportSink<W> {
    fn item(&mut self, item: &Item<'_>) -> io::Result<()> {
        self.exporter.item(item)
    }

    fn leave(&mut self) -> io::Result<()> {
        self.exporter.leave()
    }

    fn counts(&self) -> (u64, u64) {
        (self.exporter.items(), 0)
    }

    fn background(&mut self, s: &mut Screen, opts: &ViewOptions) {
        self.browser.draw(s, &self.tree, opts);
    }
}

/// A scan host that forwards items to a sink and gives feedback.
struct Feedback<'u, S: Sink> {
    sink: S,
    ui: &'u mut Ui,
    view: ScanView,
}

impl<S: Sink> Feedback<'_, S> {
    fn update_view(&mut self, progress: &Progress<'_>) {
        self.view.current.clear();
        self.view.current.extend_from_slice(progress.current);
        self.view.last_error = progress.last_error.map(<[u8]>::to_vec);
        (self.view.items, self.view.size) = self.sink.counts();
    }

    fn redraw(&mut self) -> io::Result<()> {
        let Feedback { sink, ui, view } = self;
        ui.frame(&mut |s, o| {
            sink.background(s, o);
            view.draw(s, o);
        })
    }
}

impl<S: Sink> Host for Feedback<'_, S> {
    fn item(&mut self, item: &Item<'_>) -> io::Result<()> {
        self.sink.item(item)
    }

    fn leave(&mut self) -> io::Result<()> {
        self.sink.leave()
    }

    fn tick(&mut self, progress: &Progress<'_>) -> io::Result<Flow> {
        match self.ui.scan_ui {
            ScanUi::None => {}
            ScanUi::Line => {
                if self.ui.draw_due() {
                    self.update_view(progress);
                    eprint!("\r{}", self.view.status_line(&self.ui.opts.fmt));
                }
            }
            ScanUi::Full => {
                if self.ui.draw_due() {
                    self.update_view(progress);
                    self.redraw()?;
                }
                if self.ui.poll_due() {
                    while let Some(ev) = self.ui.event(Some(Duration::ZERO))? {
                        if let Event::Key(k) = ev
                            && self.view.key(k, self.ui.opts.confirm_quit)
                        {
                            return Ok(Flow::Abort);
                        }
                        self.update_view(progress);
                        self.redraw()?;
                    }
                }
            }
        }
        Ok(Flow::Continue)
    }
}

/// Produces the directory information from the configured source.
enum Source {
    Scan(PathBuf),
    Import {
        reader: Box<dyn Read>,
        name: Vec<u8>,
    },
}

impl Source {
    fn produce(self, opts: &ScanOptions, host: &mut dyn Host) -> io::Result<Outcome> {
        match self {
            Source::Scan(path) => scan::scan(&path, opts, host),
            Source::Import { reader, name } => scan::import(reader, &name, host),
        }
    }

    fn is_import(&self) -> bool {
        matches!(self, Source::Import { .. })
    }
}

fn open_error(name: &str, e: &io::Error) -> AppError {
    AppError::Message(format!("Can't open {name}: {}", strerror(e)))
}

/// Runs the program with a parsed configuration.
pub fn run(cfg: Config) -> Result<(), AppError> {
    // SAFETY: called before any other thread exists or locale data is read.
    unsafe { libc::setlocale(libc::LC_ALL, c"".as_ptr()) };
    format::init_timezone();
    sys::raise_nofile_limit();

    let export: Option<Box<dyn Write>> = match &cfg.output {
        Output::Browse => None,
        Output::Export(FileArg::Stdio) => Some(Box::new(io::stdout().lock())),
        Output::Export(FileArg::Path(p)) => Some(Box::new(
            File::create(p).map_err(|e| open_error(&p.to_string_lossy(), &e))?,
        )),
    };
    let source = match &cfg.input {
        Input::Scan(path) => Source::Scan(path.clone()),
        Input::Import(file) => Source::Import {
            reader: match file {
                FileArg::Stdio => Box::new(io::stdin().lock()),
                FileArg::Path(p) => {
                    Box::new(File::open(p).map_err(|e| open_error(&p.to_string_lossy(), &e))?)
                }
            },
            name: file.display().as_bytes().to_vec(),
        },
    };
    let dev_tty = matches!(cfg.output, Output::Export(FileArg::Stdio))
        || matches!(cfg.input, Input::Import(FileArg::Stdio));

    let mut ui = Ui {
        term: None,
        dev_tty,
        theme: Theme::new(cfg.color),
        opts: ViewOptions {
            fmt: NumberFormat::from_locale(cfg.si),
            extended: cfg.extended,
            read_only: cfg.read_only,
            imported: source.is_import(),
            confirm_quit: cfg.confirm_quit,
            update_delay: cfg.update_delay,
        },
        scan_ui: cfg.scan_ui,
        ignore_small: false,
        last_draw: None,
        last_poll: None,
    };
    if ui.scan_ui == ScanUi::Full {
        ui.ensure_terminal()?;
    }

    match export {
        Some(out) => export_run(&cfg, source, out, &mut ui),
        None => {
            let mut app = App {
                tree: Tree::new(),
                browser: Browser::default(),
                ui,
                scan: cfg.scan.clone(),
                no_confirm: false,
                ignore_all: false,
            };
            app.initial_scan(source)?;
            app.browse()
        }
    }
}

fn export_run(
    cfg: &Config,
    source: Source,
    out: Box<dyn Write>,
    ui: &mut Ui,
) -> Result<(), AppError> {
    let loading = source.is_import();
    let mut fb = Feedback {
        sink: ExportSink {
            exporter: Exporter::new(BufWriter::new(out), cfg.extended),
            browser: Browser::default(),
            tree: Tree::new(),
        },
        ui,
        view: ScanView::new(loading),
    };
    let outcome = source.produce(&cfg.scan, &mut fb)?;
    let Feedback { sink, ui, .. } = fb;
    let ExportSink {
        exporter,
        mut browser,
        tree,
    } = sink;
    let (path, message) = match outcome {
        Outcome::Complete => match exporter.into_inner() {
            Ok(_) => {
                if ui.scan_ui == ScanUi::Line {
                    eprintln!();
                }
                return Ok(());
            }
            Err(e) => (Vec::new(), format!("Output error: {}", strerror(&e))),
        },
        Outcome::Aborted => return Ok(()),
        Outcome::Failed { path, message } => (path, message),
    };
    ui.report_scan_error(&mut |s, o| browser.draw(s, &tree, o), &path, &message)?;
    Err(AppError::Reported)
}

struct App {
    tree: Tree,
    browser: Browser,
    ui: Ui,
    scan: ScanOptions,
    /// "Don't ask me again" was chosen when deleting.
    no_confirm: bool,
    /// "Ignore all" was chosen after a deletion error.
    ignore_all: bool,
}

impl App {
    fn initial_scan(&mut self, source: Source) -> Result<(), AppError> {
        let loading = source.is_import();
        let mut fb = Feedback {
            sink: TreeSink {
                tree: &mut self.tree,
                builder: TreeBuilder::new(self.ui.opts.extended),
                browser: &mut self.browser,
            },
            ui: &mut self.ui,
            view: ScanView::new(loading),
        };
        let outcome = source.produce(&self.scan, &mut fb)?;
        let builder = fb.sink.builder;
        match outcome {
            Outcome::Complete => {
                let root = builder
                    .finish(&mut self.tree, true)
                    .expect("a complete scan has a top-level directory");
                if self.ui.scan_ui == ScanUi::Line {
                    eprintln!();
                }
                self.ui.ensure_terminal()?;
                self.browser.open(&mut self.tree, root);
                Ok(())
            }
            Outcome::Aborted => Err(AppError::Quit),
            Outcome::Failed { path, message } => {
                builder.finish(&mut self.tree, false);
                let App {
                    tree, browser, ui, ..
                } = self;
                ui.report_scan_error(&mut |s, o| browser.draw(s, tree, o), &path, &message)?;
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
                tree, browser, ui, ..
            } = self;
            let key = ui.wait_key(&mut |s, o| {
                browser.draw(s, tree, o);
                match &mode {
                    Mode::Browse => {}
                    Mode::Help(h) => h.draw(s),
                    Mode::ConfirmQuit => dialogs::draw_quit(s),
                }
            })?;
            let rows = ui.rows()?;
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
                Mode::Browse => match browser.key(tree, key, rows, &ui.opts) {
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
        let path = path_from_bytes(self.tree.path_of(dir));
        self.ui.scan_ui = ScanUi::Full;
        let mut fb = Feedback {
            sink: TreeSink {
                tree: &mut self.tree,
                builder: TreeBuilder::replacing(dir, self.ui.opts.extended),
                browser: &mut self.browser,
            },
            ui: &mut self.ui,
            view: ScanView::new(false),
        };
        let outcome = scan::scan(&path, &self.scan, &mut fb)?;
        let builder = fb.sink.builder;
        let App {
            tree, browser, ui, ..
        } = self;
        let open = match outcome {
            Outcome::Complete => builder
                .finish(tree, true)
                .expect("a complete scan has a top-level directory"),
            Outcome::Aborted => {
                builder.finish(tree, false);
                dir
            }
            Outcome::Failed { path, message } => {
                ui.report_scan_error(&mut |s, o| browser.draw(s, tree, o), &path, &message)?;
                builder.finish(tree, false);
                dir
            }
        };
        browser.open(tree, open);
        let rows = ui.rows()?;
        browser.list.top(tree, TopHint::Reset, rows);
        Ok(())
    }

    fn delete(&mut self, target: NodeId, next: Option<NodeId>) -> Result<(), AppError> {
        let App {
            tree,
            browser,
            ui,
            no_confirm,
            ignore_all,
            ..
        } = self;
        let parent = tree[target].parent().expect("listed items have a parent");
        if !*no_confirm {
            let node = &tree[target];
            let with_contents = node.is_dir() && !node.children().is_empty();
            let mut choice = dialogs::CONFIRM_NO;
            loop {
                let key = ui.wait_key(&mut |s, o| {
                    browser.draw(s, tree, o);
                    dialogs::draw_delete_confirm(s, tree[target].name(), with_contents, choice);
                })?;
                match dialogs::choose(&mut choice, key) {
                    Choice::Pending => {}
                    Choice::Chosen(dialogs::CONFIRM_YES) => break,
                    Choice::Chosen(dialogs::CONFIRM_DONT_ASK) => {
                        *no_confirm = true;
                        break;
                    }
                    Choice::Chosen(_) | Choice::Cancelled => {
                        browser.open(tree, parent);
                        return Ok(());
                    }
                }
            }
        }

        let mut feedback = DeleteFeedback {
            ui,
            browser,
            choice: dialogs::FAILED_ABORT,
        };
        feedback.ui.reset_timers();
        delete::delete(tree, target, &mut feedback, ignore_all)?;
        if !tree.contains(target)
            && let Some(n) = next
        {
            tree.set_selected(n, true);
        }
        browser.open(tree, parent);
        let rows = ui.rows()?;
        browser.list.top(tree, TopHint::Up, rows);
        Ok(())
    }

    /// Runs the user's shell in `dir`.
    fn shell(&mut self, dir: NodeId) -> Result<(), AppError> {
        let path = path_from_bytes(self.tree.path_of(dir));
        let shell = std::env::var_os("FASTDU_SHELL")
            .or_else(|| std::env::var_os("SHELL"))
            .unwrap_or_else(|| SYSTEM_SHELL.into());
        self.ui.term().suspend()?;
        let error = run_shell(&path, &shell);
        self.ui.term().resume()?;
        if let Some(message) = error {
            let lines = [
                message,
                String::new(),
                "Press any key to continue.".to_owned(),
            ];
            self.ui
                .wait_key(&mut |s, _| dialogs::draw_text(s, &lines))?;
        }
        Ok(())
    }
}

/// Runs `shell` through the system shell in `dir`, the way system(3) does:
/// interrupt and quit signals are ignored while waiting. Returns the error
/// message to show, if any.
fn run_shell(dir: &Path, shell: &OsStr) -> Option<String> {
    match std::fs::metadata(dir) {
        Err(e) => {
            return Some(format!(
                "ERROR: Can't change directory: {} ({})",
                dir.to_string_lossy(),
                strerror(&e)
            ));
        }
        Ok(m) if !m.is_dir() => {
            return Some(format!(
                "ERROR: Can't change directory: {} (Not a directory)",
                dir.to_string_lossy()
            ));
        }
        Ok(_) => {}
    }
    let mut cmd = Command::new(SYSTEM_SHELL);
    cmd.arg("-c").arg(shell).current_dir(dir);
    // SAFETY: only async-signal-safe calls between fork and exec.
    unsafe {
        cmd.pre_exec(|| {
            libc::signal(libc::SIGINT, libc::SIG_DFL);
            libc::signal(libc::SIGQUIT, libc::SIG_DFL);
            Ok(())
        });
    }
    // SAFETY: changing dispositions of signals; restored right after.
    let (old_int, old_quit) = unsafe {
        (
            libc::signal(libc::SIGINT, libc::SIG_IGN),
            libc::signal(libc::SIGQUIT, libc::SIG_IGN),
        )
    };
    let status = cmd.status();
    // SAFETY: restoring the previous dispositions.
    unsafe {
        libc::signal(libc::SIGINT, old_int);
        libc::signal(libc::SIGQUIT, old_quit);
    }
    match status {
        Ok(st) if st.code().is_some_and(|c| c != 127) => None,
        _ => Some(format!(
            "ERROR: Can't execute shell interpreter: {}",
            shell.to_string_lossy()
        )),
    }
}

struct DeleteFeedback<'a> {
    ui: &'a mut Ui,
    browser: &'a mut Browser,
    choice: usize,
}

impl DeleteUi for DeleteFeedback<'_> {
    fn progress(&mut self, tree: &Tree, current: NodeId) -> io::Result<Flow> {
        if self.ui.draw_due() {
            let path = tree.path_of(current);
            let browser = &mut *self.browser;
            self.ui.frame(&mut |s, o| {
                browser.draw(s, tree, o);
                dialogs::draw_delete_progress(s, &path);
            })?;
        }
        if self.ui.poll_due() {
            while let Some(ev) = self.ui.event(Some(Duration::ZERO))? {
                if ev == Event::Key(Key::Char('q')) {
                    return Ok(Flow::Abort);
                }
            }
        }
        Ok(Flow::Continue)
    }

    fn failed(&mut self, tree: &Tree, current: NodeId, error: &io::Error) -> io::Result<OnError> {
        let path = tree.path_of(current);
        let message = strerror(error);
        loop {
            let browser = &mut *self.browser;
            let choice = self.choice;
            let key = self.ui.wait_key(&mut |s, o| {
                browser.draw(s, tree, o);
                dialogs::draw_delete_error(s, &path, &message, choice);
            })?;
            match dialogs::choose(&mut self.choice, key) {
                Choice::Pending => {}
                Choice::Chosen(dialogs::FAILED_IGNORE) => return Ok(OnError::Ignore),
                Choice::Chosen(dialogs::FAILED_IGNORE_ALL) => return Ok(OnError::IgnoreAll),
                Choice::Chosen(_) | Choice::Cancelled => return Ok(OnError::Abort),
            }
        }
    }
}
