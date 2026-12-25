//! Helpers shared by the integration tests.

#![allow(dead_code)]

use std::io::{Read, Write};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use portable_pty::{Child, CommandBuilder, PtySize, native_pty_system};

pub const BIN: &str = env!("CARGO_BIN_EXE_fastdu");

/// The program running in a pseudo terminal, with a terminal emulator
/// tracking its screen.
pub struct Tui {
    child: Box<dyn Child + Send + Sync>,
    writer: Box<dyn Write + Send>,
    parser: Arc<Mutex<vt100::Parser>>,
    /// Everything the program wrote to the terminal.
    output: Arc<Mutex<Vec<u8>>>,
    _master: Box<dyn portable_pty::MasterPty + Send>,
    _cache: tempfile::TempDir,
}

impl Tui {
    pub fn spawn(args: &[&str], cwd: &Path, rows: u16, cols: u16) -> Tui {
        Tui::spawn_env(args, cwd, rows, cols, &[])
    }

    pub fn spawn_env(args: &[&str], cwd: &Path, rows: u16, cols: u16, env: &[(&str, &str)]) -> Tui {
        // Few scanning threads: the test machines are shared.
        let args = [&["-t2"], args].concat();
        Tui::spawn_program(BIN, &args, cwd, rows, cols, env)
    }

    /// Runs a shell command line (e.g. a pipeline) in the terminal.
    pub fn spawn_shell(line: &str, cwd: &Path, rows: u16, cols: u16) -> Tui {
        let line = line.replace("fastdu", &format!("{BIN} -t2"));
        Tui::spawn_program("/bin/sh", &["-c", &line], cwd, rows, cols, &[])
    }

    fn spawn_program(
        program: &str,
        args: &[&str],
        cwd: &Path,
        rows: u16,
        cols: u16,
        env: &[(&str, &str)],
    ) -> Tui {
        let pty = native_pty_system()
            .openpty(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .expect("openpty");
        let mut cmd = CommandBuilder::new(program);
        cmd.args(args);
        cmd.cwd(cwd);
        cmd.env("TERM", "xterm-256color");
        cmd.env("LC_ALL", "C");
        cmd.env("TZ", "UTC");
        for (k, v) in env {
            cmd.env(k, v);
        }
        // Caches stay with the test, apart from the scanned directories.
        let cache = tempfile::tempdir().expect("cache directory");
        if !env.iter().any(|(k, _)| *k == "XDG_CACHE_HOME") {
            cmd.env("XDG_CACHE_HOME", cache.path());
        }
        let child = pty.slave.spawn_command(cmd).expect("spawn");
        drop(pty.slave);
        let mut reader = pty.master.try_clone_reader().expect("reader");
        let writer = pty.master.take_writer().expect("writer");
        let parser = Arc::new(Mutex::new(vt100::Parser::new(rows, cols, 0)));
        let output = Arc::new(Mutex::new(Vec::new()));
        let p = Arc::clone(&parser);
        let o = Arc::clone(&output);
        thread::spawn(move || {
            let mut buf = [0u8; 8192];
            while let Ok(n) = reader.read(&mut buf) {
                if n == 0 {
                    break;
                }
                o.lock().unwrap().extend_from_slice(&buf[..n]);
                p.lock().unwrap().process(&buf[..n]);
            }
        });
        Tui {
            child,
            writer,
            parser,
            output,
            _master: pty.master,
            _cache: cache,
        }
    }

    pub fn send(&mut self, keys: &str) {
        self.writer.write_all(keys.as_bytes()).unwrap();
        self.writer.flush().unwrap();
    }

    pub fn screen(&self) -> String {
        self.parser.lock().unwrap().screen().contents()
    }

    pub fn row(&self, row: u16) -> String {
        let p = self.parser.lock().unwrap();
        let (_, cols) = p.screen().size();
        p.screen()
            .contents_between(row, 0, row, cols)
            .trim_end()
            .to_owned()
    }

    /// Colors and attributes of a cell: (fg, bg, bold, inverse).
    pub fn cell_style(&self, row: u16, col: u16) -> (vt100::Color, vt100::Color, bool, bool) {
        let p = self.parser.lock().unwrap();
        let c = p.screen().cell(row, col).expect("cell on screen");
        (c.fgcolor(), c.bgcolor(), c.bold(), c.inverse())
    }

    pub fn alternate_screen(&self) -> bool {
        self.parser.lock().unwrap().screen().alternate_screen()
    }

    /// Whether `text` was ever written to the terminal in one piece (it
    /// may have been overwritten since).
    pub fn was_shown(&self, text: &str) -> bool {
        let out = self.output.lock().unwrap();
        out.windows(text.len()).any(|w| w == text.as_bytes())
    }

    pub fn output_text(&self) -> String {
        String::from_utf8_lossy(&self.output.lock().unwrap()).replace('\x1b', "<ESC>")
    }

    /// Waits until the screen contains `text`.
    pub fn wait_for(&self, text: &str) {
        self.wait_until(&format!("screen to contain {text:?}"), |s| s.contains(text));
    }

    /// Waits until the screen contains the words of `text` one after the
    /// other, whatever lines a dialog wraps them at: what precedes them,
    /// such as a path, may be of any length.
    pub fn wait_for_words(&self, text: &str) {
        self.wait_until(&format!("screen to contain the words {text:?}"), |s| {
            let words: Vec<&str> = s
                .split(|c: char| c.is_whitespace() || c == '│')
                .filter(|w| !w.is_empty())
                .collect();
            words.join(" ").contains(text)
        });
    }

    pub fn wait_until(&self, what: &str, pred: impl Fn(&str) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let screen = self.screen();
            if pred(&screen) {
                return;
            }
            if Instant::now() > deadline {
                panic!("timed out waiting for {what}; screen:\n{screen}");
            }
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// Waits for the program to exit and returns its exit code.
    pub fn wait_exit(&mut self) -> u32 {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status.exit_code();
            }
            if Instant::now() > deadline {
                self.child.kill().ok();
                panic!("program did not exit; screen:\n{}", self.screen());
            }
            thread::sleep(Duration::from_millis(20));
        }
    }

    pub fn resize(&mut self, rows: u16, cols: u16) {
        self._master
            .resize(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .unwrap();
        self.parser
            .lock()
            .unwrap()
            .screen_mut()
            .set_size(rows, cols);
    }

    pub fn pid(&self) -> i32 {
        self.child.process_id().expect("child pid") as i32
    }

    /// Waits until the screen no longer contains `text`.
    pub fn wait_gone(&self, text: &str) {
        self.wait_until(&format!("{text:?} to disappear"), |s| !s.contains(text));
    }

    pub fn exited(&mut self) -> bool {
        self.child.try_wait().unwrap().is_some()
    }
}

impl Drop for Tui {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            self.child.kill().ok();
        }
    }
}

pub const UP: &str = "\x1b[A";
pub const DOWN: &str = "\x1b[B";
pub const RIGHT: &str = "\x1b[C";
pub const LEFT: &str = "\x1b[D";
pub const ENTER: &str = "\r";
