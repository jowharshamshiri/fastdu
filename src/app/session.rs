//! The terminal session of the interactive interface.

use std::io;
use std::time::{Duration, Instant};

use super::AppError;
use crate::ui::ViewOptions;
use crate::ui::dialogs;
use crate::ui::screen::{Screen, Theme};
use crate::ui::term::{Event, Key, Terminal, Waker};

/// How often pending input is checked while a job runs.
pub(super) const INPUT_INTERVAL: Duration = Duration::from_millis(20);

/// Why an interface operation did not complete.
#[derive(Debug)]
pub(super) enum UiError {
    /// The user chose to quit (from the terminal size warning).
    Quit,
    /// The terminal failed.
    Io(io::Error),
}

impl From<io::Error> for UiError {
    fn from(e: io::Error) -> UiError {
        UiError::Io(e)
    }
}

impl From<UiError> for AppError {
    fn from(e: UiError) -> AppError {
        match e {
            UiError::Quit => AppError::Quit,
            UiError::Io(e) => AppError::Io(e),
        }
    }
}

pub(super) type UiResult<T> = Result<T, UiError>;

pub(super) struct Session {
    term: Option<Terminal>,
    /// Use `/dev/tty` because standard input or output carry data.
    dev_tty: bool,
    theme: Theme,
    pub opts: ViewOptions,
    ignore_small: bool,
    last_draw: Option<Instant>,
    last_input: Option<Instant>,
    /// Ends waits for input early (see [`Session::waker`]).
    waker: Option<Waker>,
}

impl Session {
    pub fn new(dev_tty: bool, theme: Theme, opts: ViewOptions) -> Session {
        Session {
            term: None,
            dev_tty,
            theme,
            opts,
            ignore_small: false,
            last_draw: None,
            last_input: None,
            waker: None,
        }
    }

    /// What ends waits for input ([`Session::event`]) early, so another
    /// thread can have what it sends shown at once.
    pub fn waker(&mut self) -> io::Result<Waker> {
        if self.waker.is_none() {
            self.waker = Some(Waker::new()?);
        }
        Ok(self.waker.clone().expect("just made"))
    }

    /// Opens the terminal unless it is open already.
    pub fn ensure_terminal(&mut self) -> Result<(), AppError> {
        if self.term.is_none() {
            self.term = Some(Terminal::open(self.dev_tty).map_err(AppError::Message)?);
            self.check_size()?;
        }
        Ok(())
    }

    fn term(&mut self) -> &mut Terminal {
        self.term.as_mut().expect("terminal is open")
    }

    /// The terminal's size as (rows, columns).
    pub fn size(&mut self) -> io::Result<(i32, i32)> {
        let (rows, cols) = self.term().size()?;
        Ok((rows as i32, cols as i32))
    }

    /// Draws a complete frame.
    pub fn frame(&mut self, draw: &mut dyn FnMut(&mut Screen, &ViewOptions)) -> io::Result<()> {
        let term = self.term.as_mut().expect("terminal is open");
        let (rows, cols) = term.size()?;
        let mut screen = Screen::new(rows, cols, self.theme);
        draw(&mut screen, &self.opts);
        term.draw(&screen)
    }

    /// The next input event, waiting at most `timeout` (forever with
    /// `None`). After a resize the minimum size is checked first.
    pub fn event(&mut self, timeout: Option<Duration>) -> UiResult<Option<Event>> {
        let waker = self.waker.clone();
        let ev = self.term().next_event(timeout, waker.as_ref())?;
        if ev == Some(Event::Redraw) {
            self.check_size()?;
        }
        Ok(ev)
    }

    /// Draws with `draw` until a key is pressed, and returns it.
    pub fn wait_key(&mut self, draw: &mut dyn FnMut(&mut Screen, &ViewOptions)) -> UiResult<Key> {
        loop {
            self.frame(draw)?;
            if let Some(Event::Key(k)) = self.event(None)? {
                return Ok(k);
            }
        }
    }

    /// Shows a warning while the terminal is smaller than the interface
    /// needs, until it is resized, ignored (`i`) or the user quits (`q`).
    fn check_size(&mut self) -> UiResult<()> {
        while !self.ignore_small {
            let (rows, cols) = self.term().size()?;
            if rows >= dialogs::MIN_ROWS && cols >= dialogs::MIN_COLS {
                break;
            }
            self.frame(&mut |s, _| dialogs::draw_too_small(s))?;
            match self.term().next_event(None, None)? {
                Some(Event::Key(Key::Char('q'))) => return Err(UiError::Quit),
                Some(Event::Key(Key::Char('i'))) => self.ignore_small = true,
                _ => {}
            }
        }
        Ok(())
    }

    /// Makes the next periodic draw and input check happen immediately.
    pub fn reset_timers(&mut self) {
        self.last_draw = None;
        self.last_input = None;
    }

    fn due(last: &mut Option<Instant>, interval: Duration) -> bool {
        let now = Instant::now();
        let due = last.is_none_or(|t| now.duration_since(t) >= interval);
        if due {
            *last = Some(now);
        }
        due
    }

    /// Whether progress should be drawn now (at most every update delay).
    pub fn draw_due(&mut self) -> bool {
        Session::due(&mut self.last_draw, self.opts.update_delay)
    }

    /// Whether pending input should be handled now.
    pub fn input_due(&mut self) -> bool {
        Session::due(&mut self.last_input, INPUT_INTERVAL)
    }

    /// Gives the terminal to another program until [`Session::resume`].
    pub fn suspend(&mut self) -> io::Result<()> {
        self.term().suspend()
    }

    pub fn resume(&mut self) -> io::Result<()> {
        self.term().resume()
    }
}
