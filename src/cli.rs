//! Command line parsing.
//!
//! The grammar: short options may be clustered (`-1xo-`), a short option's
//! argument may be attached (`-ofile`) or follow as the next argument, long
//! options take `--opt=value` or `--opt value`, `--` ends option processing
//! and anything else is the directory to scan. Options are processed strictly
//! left to right; `--help` and `--version` act as soon as they are seen.

use std::ffi::{OsStr, OsString};
use std::num::NonZeroUsize;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::PathBuf;
use std::time::Duration;

use crate::scan::ScanOptions;
use crate::scan::exclude::ExcludeFileError;

pub const PROGRAM: &str = "fastdu";
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// A file name argument where `-` means standard input/output.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FileArg {
    Stdio,
    Path(PathBuf),
}

impl FileArg {
    fn from_arg(arg: OsString) -> FileArg {
        if arg == "-" {
            FileArg::Stdio
        } else {
            FileArg::Path(PathBuf::from(arg))
        }
    }

    pub fn is_stdio(&self) -> bool {
        matches!(self, FileArg::Stdio)
    }

    /// The argument as given on the command line.
    pub fn display(&self) -> std::borrow::Cow<'_, str> {
        match self {
            FileArg::Stdio => "-".into(),
            FileArg::Path(p) => p.to_string_lossy(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Input {
    /// Scan a directory.
    Scan(PathBuf),
    /// Load a previously exported scan.
    Import(FileArg),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Output {
    /// Open the interactive browser.
    Browse,
    /// Write the scan to a file instead of browsing, with `ui` as feedback.
    Export {
        file: FileArg,
        format: ExportFormat,
        ui: ScanUi,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExportFormat {
    Json,
    Binary,
}

/// Where the scan cache lives.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CacheChoice {
    /// The user's cache directory (`$XDG_CACHE_HOME` or `~/.cache`).
    Default,
    Dir(PathBuf),
    Off,
}

/// Feedback shown while scanning or importing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
/// Feedback while exporting.
pub enum ScanUi {
    /// Nothing except fatal errors.
    None,
    /// A single status line on standard error.
    Line,
    /// The full-screen interface.
    Full,
}

/// Where the status panel of the browser goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PanelSide {
    Top,
    Bottom,
    Left,
    Right,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColorScheme {
    Off,
    Dark,
}

/// How much of the destructive functionality is disabled.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ReadOnly {
    Off,
    /// No deletion.
    NoDelete,
    /// No deletion and no shell.
    NoShell,
}

#[derive(Clone, Debug)]
pub struct Config {
    pub input: Input,
    pub output: Output,
    pub update_delay: Duration,
    pub read_only: ReadOnly,
    pub si: bool,
    pub confirm_quit: bool,
    pub extended: bool,
    pub color: ColorScheme,
    pub panel: PanelSide,
    pub scan: ScanOptions,
    pub cache: CacheChoice,
}

#[derive(Debug)]
pub enum Command {
    Run(Box<Config>),
    Help,
    Version,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Opt {
    Help,
    Quiet,
    Version,
    SameFs,
    Extended,
    ReadOnly,
    Export,
    ExportBinary,
    Import,
    Ui0,
    Ui1,
    Ui2,
    Exclude,
    ExcludeFrom,
    FollowSymlinks,
    ExcludeCaches,
    ExcludeKernfs,
    FollowFirmlinks,
    ExcludeFirmlinks,
    Si,
    ConfirmQuit,
    Color,
    Threads,
    NoCache,
    CacheDir,
    Panel,
}

/// (option, takes an argument, names)
const OPTIONS: &[(Opt, bool, &[&str])] = &[
    (Opt::Help, false, &["-h", "-?", "--help"]),
    (Opt::Quiet, false, &["-q"]),
    (Opt::Version, false, &["-v", "-V", "--version"]),
    (Opt::SameFs, false, &["-x"]),
    (Opt::Extended, false, &["-e"]),
    (Opt::ReadOnly, false, &["-r"]),
    (Opt::Export, true, &["-o"]),
    (Opt::ExportBinary, true, &["-O"]),
    (Opt::Import, true, &["-f"]),
    (Opt::Ui0, false, &["-0"]),
    (Opt::Ui1, false, &["-1"]),
    (Opt::Ui2, false, &["-2"]),
    (Opt::Exclude, true, &["--exclude"]),
    (Opt::ExcludeFrom, true, &["-X", "--exclude-from"]),
    (Opt::FollowSymlinks, false, &["-L", "--follow-symlinks"]),
    (Opt::ExcludeCaches, false, &["--exclude-caches"]),
    (Opt::ExcludeKernfs, false, &["--exclude-kernfs"]),
    (Opt::FollowFirmlinks, false, &["--follow-firmlinks"]),
    (Opt::ExcludeFirmlinks, false, &["--exclude-firmlinks"]),
    (Opt::Si, false, &["--si"]),
    (Opt::ConfirmQuit, false, &["--confirm-quit"]),
    (Opt::Color, true, &["--color"]),
    (Opt::Threads, true, &["-t", "--threads"]),
    (Opt::NoCache, false, &["--no-cache"]),
    (Opt::CacheDir, true, &["--cache-dir"]),
    (Opt::Panel, true, &["--panel"]),
];

fn find_option(name: &[u8]) -> Option<(Opt, bool)> {
    OPTIONS
        .iter()
        .find(|(_, _, names)| names.iter().any(|n| n.as_bytes() == name))
        .map(|&(opt, arg, _)| (opt, arg))
}

enum Event {
    Arg(OsString),
    Opt(Opt, Option<OsString>),
}

struct Lexer {
    args: std::vec::IntoIter<OsString>,
    after_separator: bool,
    /// Remaining characters of a short option cluster.
    cluster: Vec<u8>,
}

impl Lexer {
    fn next(&mut self) -> Option<Result<Event, String>> {
        if !self.cluster.is_empty() {
            return Some(self.short());
        }
        let mut arg = self.args.next()?;
        if !self.after_separator && arg == "--" {
            self.after_separator = true;
            arg = self.args.next()?;
        }
        let bytes = arg.as_bytes();
        if self.after_separator || bytes.first() != Some(&b'-') {
            return Some(Ok(Event::Arg(arg)));
        }
        if bytes.get(1) != Some(&b'-') {
            self.cluster = bytes[1..].to_vec();
            if self.cluster.is_empty() {
                return Some(Err("Unknown option '-'".to_owned()));
            }
            return Some(self.short());
        }
        Some(self.long(arg))
    }

    fn long(&mut self, arg: OsString) -> Result<Event, String> {
        let bytes = arg.as_bytes();
        let (name, value) = match bytes.iter().position(|&b| b == b'=') {
            Some(eq) => (&bytes[..eq], Some(OsStr::from_bytes(&bytes[eq + 1..]))),
            None => (bytes, None),
        };
        let shown = arg.to_string_lossy();
        let Some((opt, takes_arg)) = find_option(name) else {
            return Err(format!("Unknown option '{shown}'"));
        };
        match (takes_arg, value) {
            (false, Some(_)) => Err(format!("Option '{shown}' does not accept an argument")),
            (false, None) => Ok(Event::Opt(opt, None)),
            (true, Some(v)) => Ok(Event::Opt(opt, Some(v.to_owned()))),
            (true, None) => match self.args.next() {
                Some(v) => Ok(Event::Opt(opt, Some(v))),
                None => Err(format!("Option '{shown}' requires an argument")),
            },
        }
    }

    fn short(&mut self) -> Result<Event, String> {
        let c = self.cluster.remove(0);
        let name = [b'-', c];
        let shown = String::from_utf8_lossy(&name).into_owned();
        let Some((opt, takes_arg)) = find_option(&name) else {
            self.cluster.clear();
            return Err(format!("Unknown option '{shown}'"));
        };
        if !takes_arg {
            return Ok(Event::Opt(opt, None));
        }
        if !self.cluster.is_empty() {
            let value = OsString::from_vec(std::mem::take(&mut self.cluster));
            return Ok(Event::Opt(opt, Some(value)));
        }
        match self.args.next() {
            Some(v) => Ok(Event::Opt(opt, Some(v))),
            None => Err(format!("Option '{shown}' requires an argument")),
        }
    }
}

fn unsupported() -> String {
    "This feature is not supported on your platform".to_owned()
}

/// Parses the arguments (without the program name). On error, returns the
/// complete message to print on standard error before exiting with status 1.
pub fn parse(args: impl IntoIterator<Item = OsString>) -> Result<Command, String> {
    let mut lexer = Lexer {
        args: args.into_iter().collect::<Vec<_>>().into_iter(),
        after_separator: false,
        cluster: Vec::new(),
    };
    let mut dir: Option<PathBuf> = None;
    let mut export: Option<(FileArg, ExportFormat)> = None;
    let mut cache = CacheChoice::Default;
    let mut import: Option<FileArg> = None;
    let mut ui: Option<ScanUi> = None;
    let mut update_delay = Duration::from_millis(100);
    let mut read_only = ReadOnly::Off;
    let mut si = false;
    let mut confirm_quit = false;
    let mut extended = false;
    let mut color = ColorScheme::Off;
    let mut panel = PanelSide::Bottom;
    let mut scan = ScanOptions::default();

    while let Some(event) = lexer.next() {
        let (opt, value) = match event.map_err(|msg| format!("{PROGRAM}: {msg}."))? {
            Event::Arg(arg) => {
                dir = Some(PathBuf::from(arg));
                continue;
            }
            Event::Opt(opt, value) => (opt, value),
        };
        let value = || value.clone().expect("option takes an argument");
        match opt {
            Opt::Help => return Ok(Command::Help),
            Opt::Version => return Ok(Command::Version),
            Opt::Quiet => update_delay = Duration::from_millis(2000),
            Opt::SameFs => scan.same_fs = true,
            Opt::Extended => extended = true,
            Opt::ReadOnly => {
                read_only = match read_only {
                    ReadOnly::Off => ReadOnly::NoDelete,
                    ReadOnly::NoDelete | ReadOnly::NoShell => ReadOnly::NoShell,
                }
            }
            Opt::Si => si = true,
            Opt::Export | Opt::ExportBinary => {
                let format = if opt == Opt::Export {
                    ExportFormat::Json
                } else {
                    ExportFormat::Binary
                };
                if export.as_ref().is_some_and(|(_, f)| *f != format) {
                    return Err("Options -o and -O cannot be combined".to_owned());
                }
                export = Some((FileArg::from_arg(value()), format));
            }
            Opt::NoCache => cache = CacheChoice::Off,
            Opt::CacheDir => cache = CacheChoice::Dir(PathBuf::from(value())),
            Opt::Import => import = Some(FileArg::from_arg(value())),
            Opt::Ui0 => ui = Some(ScanUi::None),
            Opt::Ui1 => ui = Some(ScanUi::Line),
            Opt::Ui2 => ui = Some(ScanUi::Full),
            Opt::ConfirmQuit => confirm_quit = true,
            Opt::Exclude => scan.excludes.add(value().as_bytes()),
            Opt::ExcludeFrom => {
                let path = PathBuf::from(value());
                scan.excludes.add_file(&path).map_err(|e| match e {
                    ExcludeFileError::Io(_) => {
                        format!("Can't open {}: {e}", path.to_string_lossy())
                    }
                    ExcludeFileError::NulByte { .. } => {
                        format!("Invalid exclude file {}: {e}", path.to_string_lossy())
                    }
                })?;
            }
            Opt::FollowSymlinks => scan.follow_symlinks = true,
            Opt::ExcludeCaches => scan.exclude_caches = true,
            Opt::ExcludeKernfs => {
                if !cfg!(target_os = "linux") {
                    return Err(unsupported());
                }
                scan.exclude_kernfs = true;
            }
            Opt::FollowFirmlinks => {
                if !cfg!(target_os = "macos") {
                    return Err(unsupported());
                }
                scan.exclude_firmlinks = false;
            }
            Opt::ExcludeFirmlinks => {
                if !cfg!(target_os = "macos") {
                    return Err(unsupported());
                }
                scan.exclude_firmlinks = true;
            }
            Opt::Threads => {
                let v = value();
                scan.threads = v
                    .to_str()
                    .and_then(|t| t.parse::<NonZeroUsize>().ok())
                    .ok_or_else(|| format!("Invalid number of threads: {}", v.to_string_lossy()))?;
            }
            Opt::Color => {
                let v = value();
                color = match v.as_bytes() {
                    b"off" => ColorScheme::Off,
                    b"dark" => ColorScheme::Dark,
                    _ => {
                        return Err(format!("Unknown --color option: {}", v.to_string_lossy()));
                    }
                }
            }
            Opt::Panel => {
                let v = value();
                panel = match v.as_bytes() {
                    b"top" => PanelSide::Top,
                    b"bottom" => PanelSide::Bottom,
                    b"left" => PanelSide::Left,
                    b"right" => PanelSide::Right,
                    _ => {
                        return Err(format!("Unknown --panel option: {}", v.to_string_lossy()));
                    }
                }
            }
        }
    }

    if export.is_none() && ui.is_some() {
        return Err("Options -0, -1 and -2 only apply to exports (-o, -O)".to_owned());
    }
    let input = match import {
        Some(file) => Input::Import(file),
        None => Input::Scan(dir.unwrap_or_else(|| PathBuf::from("."))),
    };
    let output = match export {
        Some((file, format)) => {
            let ui = ui.unwrap_or(match file {
                FileArg::Stdio => ScanUi::None,
                FileArg::Path(_) => ScanUi::Line,
            });
            Output::Export { file, format, ui }
        }
        None => Output::Browse,
    };
    Ok(Command::Run(Box::new(Config {
        input,
        output,
        update_delay,
        read_only,
        si,
        confirm_quit,
        extended,
        color,
        panel,
        scan,
        cache,
    })))
}

/// The `--help` text.
pub fn help_text() -> String {
    let mut s = format!("{PROGRAM} <options> <directory>\n\n");
    let mut line = |opt: &str, desc: &str| s.push_str(&format!("  {opt:<27}{desc}\n"));
    line("-h,--help", "This help message");
    line("-q", "Quiet mode, refresh interval 2 seconds");
    line("-v,-V,--version", "Print version");
    line("-x", "Same filesystem");
    line("-e", "Enable extended information");
    line("-r", "Read only");
    line("-o FILE", "Export scanned directory to FILE");
    line("-O FILE", "Export in the faster, compact binary format");
    line("-f FILE", "Import scanned directory from FILE");
    line("-0,-1,-2", "Feedback when exporting (0=none,2=full-screen)");
    line("--si", "Use base 10 (SI) prefixes instead of base 2");
    line("--exclude PATTERN", "Exclude files that match PATTERN");
    line(
        "-X, --exclude-from FILE",
        "Exclude files that match any pattern in FILE",
    );
    line(
        "-L, --follow-symlinks",
        "Follow symbolic links (excluding directories)",
    );
    line(
        "--exclude-caches",
        "Exclude directories containing CACHEDIR.TAG",
    );
    line(
        "-t, --threads N",
        "Read directories with N threads (default: one per CPU)",
    );
    if cfg!(target_os = "linux") {
        line(
            "--exclude-kernfs",
            "Exclude Linux pseudo filesystems (procfs,sysfs,cgroup,...)",
        );
    }
    if cfg!(target_os = "macos") {
        line("--exclude-firmlinks", "Exclude firmlinks on macOS");
    }
    line("--no-cache", "Do not read or write the scan cache");
    line("--cache-dir DIR", "Keep the scan cache in DIR");
    line("--confirm-quit", "Confirm quitting");
    line("--color SCHEME", "Set color scheme (off/dark)");
    line(
        "--panel SIDE",
        "Status panel at the top/bottom/left/right (default bottom)",
    );
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(args: &[&str]) -> Result<Config, String> {
        match parse(args.iter().map(OsString::from))? {
            Command::Run(c) => Ok(*c),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn defaults() {
        let c = run(&[]).unwrap();
        assert_eq!(c.input, Input::Scan(PathBuf::from(".")));
        assert_eq!(c.output, Output::Browse);
        assert_eq!(c.panel, PanelSide::Bottom);
        assert_eq!(c.update_delay, Duration::from_millis(100));
        assert_eq!(c.read_only, ReadOnly::Off);
        assert!(!c.scan.exclude_firmlinks);
    }

    #[test]
    fn clustered_short_options_with_trailing_argument() {
        let c = run(&["-1xo-", "/data"]).unwrap();
        assert!(c.scan.same_fs);
        assert_eq!(
            c.output,
            Output::Export {
                file: FileArg::Stdio,
                format: ExportFormat::Json,
                ui: ScanUi::Line,
            }
        );
        assert_eq!(c.input, Input::Scan(PathBuf::from("/data")));
    }

    #[test]
    fn attached_and_separate_option_arguments() {
        let c = run(&["-ofile.json", "-f", "in.json"]).unwrap();
        assert_eq!(
            c.output,
            Output::Export {
                file: FileArg::Path("file.json".into()),
                format: ExportFormat::Json,
                ui: ScanUi::Line,
            }
        );
        assert_eq!(c.input, Input::Import(FileArg::Path("in.json".into())));
    }

    #[test]
    fn export_feedback_depends_on_the_target() {
        let ui = |args: &[&str]| match run(args).unwrap().output {
            Output::Export { ui, .. } => ui,
            Output::Browse => panic!("not an export"),
        };
        assert_eq!(ui(&["-o", "-"]), ScanUi::None);
        assert_eq!(ui(&["-o", "x"]), ScanUi::Line);
        assert_eq!(ui(&["-o", "x", "-2"]), ScanUi::Full);
        // The browser shows its progress in the status panel.
        assert_eq!(
            run(&["-1", "."]).unwrap_err(),
            "Options -0, -1 and -2 only apply to exports (-o, -O)"
        );
    }

    #[test]
    fn panel_side() {
        assert_eq!(run(&["--panel", "top"]).unwrap().panel, PanelSide::Top);
        assert_eq!(run(&["--panel=left"]).unwrap().panel, PanelSide::Left);
        assert_eq!(run(&["--panel", "right"]).unwrap().panel, PanelSide::Right);
        assert_eq!(
            run(&["--panel", "middle"]).unwrap_err(),
            "Unknown --panel option: middle"
        );
    }

    #[test]
    fn read_only_counts() {
        assert_eq!(run(&["-r"]).unwrap().read_only, ReadOnly::NoDelete);
        assert_eq!(run(&["-rr"]).unwrap().read_only, ReadOnly::NoShell);
        assert_eq!(
            run(&["-r", "-r", "-r"]).unwrap().read_only,
            ReadOnly::NoShell
        );
    }

    #[test]
    fn long_options_with_equals_and_separate_values() {
        let c = run(&["--exclude=*.o", "--exclude", "tmp", "--color=dark", "--si"]).unwrap();
        assert!(c.scan.excludes.matches(b"/x/a.o"));
        assert!(c.scan.excludes.matches(b"/x/tmp"));
        assert_eq!(c.color, ColorScheme::Dark);
        assert!(c.si);
    }

    #[test]
    fn double_dash_ends_options() {
        let c = run(&["--", "-weird-dir"]).unwrap();
        assert_eq!(c.input, Input::Scan(PathBuf::from("-weird-dir")));
    }

    #[test]
    fn binary_export_and_cache_options() {
        let c = run(&["-O", "out.bin"]).unwrap();
        assert_eq!(
            c.output,
            Output::Export {
                file: FileArg::Path("out.bin".into()),
                format: ExportFormat::Binary,
                ui: ScanUi::Line,
            }
        );
        assert_eq!(
            run(&["-o", "a", "-O", "b"]).unwrap_err(),
            "Options -o and -O cannot be combined"
        );
        assert_eq!(run(&[]).unwrap().cache, CacheChoice::Default);
        assert_eq!(run(&["--no-cache"]).unwrap().cache, CacheChoice::Off);
        assert_eq!(
            run(&["--cache-dir", "/c"]).unwrap().cache,
            CacheChoice::Dir("/c".into())
        );
    }

    #[test]
    fn thread_count() {
        assert_eq!(run(&["-t", "3"]).unwrap().scan.threads.get(), 3);
        assert_eq!(run(&["--threads=1"]).unwrap().scan.threads.get(), 1);
        assert_eq!(
            run(&[]).unwrap().scan.threads,
            crate::scan::default_threads()
        );
        assert_eq!(run(&["-t0"]).unwrap_err(), "Invalid number of threads: 0");
        assert_eq!(
            run(&["-t", "x"]).unwrap_err(),
            "Invalid number of threads: x"
        );
    }

    #[test]
    fn last_directory_wins() {
        assert_eq!(
            run(&["a", "b"]).unwrap().input,
            Input::Scan(PathBuf::from("b"))
        );
    }

    #[test]
    fn errors_are_reported_with_program_prefix() {
        assert_eq!(run(&["-z"]).unwrap_err(), "fastdu: Unknown option '-z'.");
        assert_eq!(
            run(&["--nope=1"]).unwrap_err(),
            "fastdu: Unknown option '--nope=1'."
        );
        assert_eq!(
            run(&["-o"]).unwrap_err(),
            "fastdu: Option '-o' requires an argument."
        );
        assert_eq!(
            run(&["--color"]).unwrap_err(),
            "fastdu: Option '--color' requires an argument."
        );
        assert_eq!(
            run(&["--si=1"]).unwrap_err(),
            "fastdu: Option '--si=1' does not accept an argument."
        );
        assert_eq!(run(&["-"]).unwrap_err(), "fastdu: Unknown option '-'.");
        assert_eq!(
            run(&["--color=red"]).unwrap_err(),
            "Unknown --color option: red"
        );
    }

    #[test]
    fn help_and_version_stop_parsing() {
        let args = ["-x", "-h", "--bogus"].map(OsString::from);
        assert!(matches!(parse(args).unwrap(), Command::Help));
        let args = ["-?"].map(OsString::from);
        assert!(matches!(parse(args).unwrap(), Command::Help));
        let args = ["-qV"].map(OsString::from);
        assert!(matches!(parse(args).unwrap(), Command::Version));
    }

    #[test]
    fn missing_exclude_file() {
        let err = run(&["-X", "/nonexistent/excludes"]).unwrap_err();
        assert_eq!(
            err,
            "Can't open /nonexistent/excludes: No such file or directory"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn platform_specific_options() {
        assert!(run(&["--exclude-kernfs"]).unwrap().scan.exclude_kernfs);
        assert_eq!(
            run(&["--exclude-firmlinks"]).unwrap_err(),
            "This feature is not supported on your platform"
        );
    }
}
