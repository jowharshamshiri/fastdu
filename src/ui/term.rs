//! Terminal setup, output of [`Screen`] frames and input events.

use std::fs::{File, OpenOptions};
use std::io::{self, IsTerminal, Write};
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::time::{Duration, Instant};

use crossterm::event::{self, Event as CtEvent, KeyCode, KeyEventKind, KeyModifiers};
use crossterm::style::{Attribute, Color as CtColor, Colors, Print, SetAttribute, SetColors};
use crossterm::terminal::{self, EnterAlternateScreen, LeaveAlternateScreen};
use crossterm::{cursor, queue};

use super::screen::{Color, Screen, Style};
use crate::errors::strerror;

/// A key press, independent of the terminal library.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Key {
    Up,
    Down,
    Left,
    Right,
    Home,
    End,
    PageUp,
    PageDown,
    Enter,
    Backspace,
    Char(char),
    /// Any other key (Escape, function keys, ...).
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    Key(Key),
    /// The terminal was resized or the screen content was lost (after a
    /// suspend); everything must be redrawn.
    Redraw,
}

/// Signals that, while the terminal is in raw mode, are caught so the
/// terminal can be restored before the process terminates.
const CAUGHT_SIGNALS: [libc::c_int; 4] = [libc::SIGTERM, libc::SIGHUP, libc::SIGINT, libc::SIGQUIT];

static PENDING_SIGNAL: AtomicI32 = AtomicI32::new(0);
/// Whether raw mode / the alternate screen are active, and on which file
/// descriptor; used to restore the terminal from the panic hook.
static ACTIVE: AtomicBool = AtomicBool::new(false);
static OUT_FD: AtomicI32 = AtomicI32::new(libc::STDOUT_FILENO);

extern "C" fn on_signal(sig: libc::c_int) {
    PENDING_SIGNAL.store(sig, Ordering::SeqCst);
}

const RESTORE_SEQUENCE: &[u8] = b"\x1b[0m\x1b[?25h\x1b[?1049l";

/// Restores the terminal after a panic. Only uses async-signal-safe calls.
pub fn emergency_restore() {
    if ACTIVE.swap(false, Ordering::SeqCst) {
        let fd = OUT_FD.load(Ordering::SeqCst);
        // SAFETY: writing a static buffer to a descriptor we opened.
        unsafe { libc::write(fd, RESTORE_SEQUENCE.as_ptr().cast(), RESTORE_SEQUENCE.len()) };
        let _ = terminal::disable_raw_mode();
    }
}

enum Output {
    Stdout(io::Stdout),
    Tty(File),
}

impl Write for Output {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Output::Stdout(s) => s.write(buf),
            Output::Tty(f) => f.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Output::Stdout(s) => s.flush(),
            Output::Tty(f) => f.flush(),
        }
    }
}

impl Output {
    fn raw_fd(&self) -> i32 {
        match self {
            Output::Stdout(s) => s.as_raw_fd(),
            Output::Tty(f) => f.as_raw_fd(),
        }
    }
}

pub struct Terminal {
    out: io::BufWriter<Output>,
    /// The frame currently on the terminal, if known.
    shown: Option<(usize, usize, Vec<super::screen::Cell>)>,
    active: bool,
    old_actions: Vec<(libc::c_int, libc::sigaction)>,
}

impl Terminal {
    /// Prepares the controlling terminal. With `dev_tty`, `/dev/tty` is used
    /// for output because standard input or output carry data.
    pub fn open(dev_tty: bool) -> Result<Terminal, String> {
        let out = if dev_tty {
            let tty = OpenOptions::new()
                .read(true)
                .write(true)
                .open("/dev/tty")
                .map_err(|e| format!("Error opening /dev/tty: {}", strerror(&e)))?;
            Output::Tty(tty)
        } else {
            // Keystrokes piped into standard input could delete files, so
            // refuse to run the interface on anything but a terminal.
            if !io::stdin().is_terminal() {
                return Err(
                    "Standard input is not a TTY. Did you mean to import a file using '-f -'?"
                        .to_owned(),
                );
            }
            Output::Stdout(io::stdout())
        };
        let mut t = Terminal {
            out: io::BufWriter::with_capacity(64 * 1024, out),
            shown: None,
            active: false,
            old_actions: Vec::new(),
        };
        t.enter()
            .map_err(|e| format!("Error initializing the terminal: {}", strerror(&e)))?;
        Ok(t)
    }

    fn enter(&mut self) -> io::Result<()> {
        OUT_FD.store(self.out.get_ref().raw_fd(), Ordering::SeqCst);
        terminal::enable_raw_mode()?;
        ACTIVE.store(true, Ordering::SeqCst);
        self.active = true;
        self.install_signal_handlers();
        queue!(
            self.out,
            EnterAlternateScreen,
            cursor::Hide,
            terminal::Clear(terminal::ClearType::All)
        )?;
        self.out.flush()?;
        self.shown = None;
        Ok(())
    }

    fn leave(&mut self) -> io::Result<()> {
        if !self.active {
            return Ok(());
        }
        self.active = false;
        self.restore_signal_handlers();
        let result = queue!(
            self.out,
            SetAttribute(Attribute::Reset),
            cursor::Show,
            LeaveAlternateScreen
        )
        .and_then(|()| self.out.flush());
        let raw = terminal::disable_raw_mode();
        ACTIVE.store(false, Ordering::SeqCst);
        result.and(raw)
    }

    fn install_signal_handlers(&mut self) {
        for sig in CAUGHT_SIGNALS {
            // SAFETY: installing a handler that only stores to an atomic.
            unsafe {
                let mut action: libc::sigaction = std::mem::zeroed();
                action.sa_sigaction = on_signal as extern "C" fn(libc::c_int) as usize;
                libc::sigemptyset(&mut action.sa_mask);
                let mut old: libc::sigaction = std::mem::zeroed();
                if libc::sigaction(sig, &action, &mut old) == 0 {
                    self.old_actions.push((sig, old));
                }
            }
        }
    }

    fn restore_signal_handlers(&mut self) {
        for (sig, old) in self.old_actions.drain(..) {
            // SAFETY: restoring a previously returned action.
            unsafe { libc::sigaction(sig, &old, std::ptr::null_mut()) };
        }
    }

    /// Restores the terminal and terminates the process with `sig`, as the
    /// default action of that signal would have.
    fn die_by_signal(&mut self, sig: libc::c_int) -> ! {
        let _ = self.leave();
        // SAFETY: resetting to the default action and raising the signal.
        unsafe {
            libc::signal(sig, libc::SIG_DFL);
            libc::raise(sig);
        }
        // SIGQUIT and friends terminate; should the signal be ignored by the
        // environment, exit with the conventional status.
        std::process::exit(128 + sig);
    }

    fn check_signals(&mut self) {
        let sig = PENDING_SIGNAL.swap(0, Ordering::SeqCst);
        if sig != 0 {
            self.die_by_signal(sig);
        }
    }

    /// Temporarily gives the terminal back (for a subshell).
    pub fn suspend(&mut self) -> io::Result<()> {
        self.leave()
    }

    /// Takes the terminal back after [`Terminal::suspend`].
    pub fn resume(&mut self) -> io::Result<()> {
        self.enter()
    }

    /// Current size as (rows, columns).
    pub fn size(&self) -> io::Result<(usize, usize)> {
        let (cols, rows) = terminal::size()?;
        Ok((rows as usize, cols as usize))
    }

    /// Writes a frame, transmitting only the rows that differ from the frame
    /// currently shown.
    pub fn draw(&mut self, screen: &Screen) -> io::Result<()> {
        let (rows, cols) = (screen.rows() as usize, screen.cols() as usize);
        let full = match &self.shown {
            Some((r, c, _)) => *r != rows || *c != cols,
            None => true,
        };
        if full {
            queue!(
                self.out,
                SetAttribute(Attribute::Reset),
                terminal::Clear(terminal::ClearType::All)
            )?;
        }
        let mut current: Option<Style> = None;
        for row in 0..rows {
            let cells = screen.row_cells(row);
            if let Some((_, _, old)) = self.shown.as_ref().filter(|_| !full)
                && old[row * cols..(row + 1) * cols] == *cells
            {
                continue;
            }
            queue!(self.out, cursor::MoveTo(0, row as u16))?;
            for cell in cells.iter().filter(|c| !c.is_continuation()) {
                if current != Some(cell.style) {
                    apply_style(&mut self.out, cell.style)?;
                    current = Some(cell.style);
                }
                queue!(self.out, Print(&cell.sym))?;
            }
        }
        let (crow, ccol) = screen.cursor();
        queue!(
            self.out,
            SetAttribute(Attribute::Reset),
            cursor::MoveTo(ccol as u16, crow as u16)
        )?;
        self.out.flush()?;
        self.shown = Some((rows, cols, screen.cells().to_vec()));
        Ok(())
    }

    /// Waits for the next event, at most `timeout` (forever with `None`).
    pub fn next_event(&mut self, timeout: Option<Duration>) -> io::Result<Option<Event>> {
        let deadline = timeout.map(|t| Instant::now() + t);
        loop {
            self.check_signals();
            // Wake up regularly to notice caught signals.
            let mut slice = Duration::from_millis(200);
            if let Some(d) = deadline {
                slice = slice.min(d.saturating_duration_since(Instant::now()));
            }
            if event::poll(slice)? {
                match event::read()? {
                    CtEvent::Key(k) if k.kind != KeyEventKind::Release => {
                        if let Some(ev) = self.translate(k.code, k.modifiers)? {
                            return Ok(Some(ev));
                        }
                    }
                    CtEvent::Resize(..) => {
                        self.shown = None;
                        return Ok(Some(Event::Redraw));
                    }
                    _ => {}
                }
            } else if deadline.is_some_and(|d| Instant::now() >= d) {
                return Ok(None);
            }
        }
    }

    fn translate(&mut self, code: KeyCode, mods: KeyModifiers) -> io::Result<Option<Event>> {
        if mods.contains(KeyModifiers::CONTROL) {
            match code {
                KeyCode::Char('c') => self.die_by_signal(libc::SIGINT),
                KeyCode::Char('\\') | KeyCode::Char('4') => self.die_by_signal(libc::SIGQUIT),
                KeyCode::Char('z') => {
                    self.leave()?;
                    // SAFETY: stopping ourselves with the default action.
                    unsafe { libc::raise(libc::SIGTSTP) };
                    self.enter()?;
                    return Ok(Some(Event::Redraw));
                }
                KeyCode::Char('j' | 'm') => return Ok(Some(Event::Key(Key::Enter))),
                KeyCode::Char('h') => return Ok(Some(Event::Key(Key::Backspace))),
                _ => return Ok(Some(Event::Key(Key::Other))),
            }
        }
        let key = match code {
            KeyCode::Up => Key::Up,
            KeyCode::Down => Key::Down,
            KeyCode::Left => Key::Left,
            KeyCode::Right => Key::Right,
            KeyCode::Home => Key::Home,
            KeyCode::End => Key::End,
            KeyCode::PageUp => Key::PageUp,
            KeyCode::PageDown => Key::PageDown,
            KeyCode::Enter => Key::Enter,
            KeyCode::Backspace => Key::Backspace,
            KeyCode::Tab => Key::Char('\t'),
            KeyCode::Char(c) => Key::Char(c),
            _ => Key::Other,
        };
        Ok(Some(Event::Key(key)))
    }

    /// Restores the terminal for good.
    pub fn close(mut self) -> io::Result<()> {
        self.leave()
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        let _ = self.leave();
    }
}

fn color(c: Color) -> CtColor {
    match c {
        Color::Default => CtColor::Reset,
        Color::Black => CtColor::Black,
        Color::Red => CtColor::DarkRed,
        Color::Green => CtColor::DarkGreen,
        Color::Yellow => CtColor::DarkYellow,
        Color::Blue => CtColor::DarkBlue,
        Color::Magenta => CtColor::DarkMagenta,
        Color::Cyan => CtColor::DarkCyan,
        Color::White => CtColor::Grey,
    }
}

fn apply_style(out: &mut impl Write, s: Style) -> io::Result<()> {
    queue!(out, SetAttribute(Attribute::Reset))?;
    if s.fg != Color::Default || s.bg != Color::Default {
        queue!(out, SetColors(Colors::new(color(s.fg), color(s.bg))))?;
    }
    if s.bold {
        queue!(out, SetAttribute(Attribute::Bold))?;
    }
    if s.reverse {
        queue!(out, SetAttribute(Attribute::Reverse))?;
    }
    if s.dim {
        queue!(out, SetAttribute(Attribute::Dim))?;
    }
    Ok(())
}
