//! The interactive interface, driven through a pseudo terminal.

mod common;

use std::fs;
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::thread;
use std::time::Duration;

use common::{DOWN, ENTER, LEFT, RIGHT, Tui};

/// big/ (three 100 kB files), small (4 kB), .hidden, empty/
fn sample() -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    let p = d.path();
    fs::create_dir(p.join("big")).unwrap();
    for i in 1..=3 {
        fs::write(p.join(format!("big/f{i}")), vec![b'x'; 100_000]).unwrap();
    }
    fs::write(p.join("small"), vec![b'y'; 4000]).unwrap();
    fs::write(p.join(".hidden"), b"h").unwrap();
    fs::create_dir(p.join("empty")).unwrap();
    d
}

/// Starts the browser on `dir` and waits until everything is read.
fn start(args: &[&str], dir: &Path) -> Tui {
    let mut all = args.to_vec();
    all.push(".");
    let t = Tui::spawn(&all, dir, 24, 80);
    t.wait_for("for help");
    t.wait_for("Up to date");
    t
}

/// The row of the browser's footer on a 24-row screen with the panel at
/// the bottom.
const FOOTER: u16 = 18;

#[test]
fn listing_navigation_and_quit() {
    let d = sample();
    let mut t = start(&[], d.path());
    let real = fs::canonicalize(d.path()).unwrap();
    assert_eq!(
        t.row(0),
        format!(
            "fastdu {} ~ Use the arrow keys to navigate, press ? for help",
            env!("CARGO_PKG_VERSION")
        )
    );
    assert!(t.row(1).starts_with(&format!("--- {} ---", real.display())));
    assert!(t.row(2).ends_with("/big"));
    assert!(t.row(FOOTER).starts_with(" Total disk usage:"));
    assert!(t.row(FOOTER).ends_with("Items: 7"));
    // The status panel below.
    assert_eq!(t.row(19), "─".repeat(80));
    assert!(t.row(20).starts_with(" Up to date  8 items"));
    assert!(t.row(23).starts_with(" Disk "));
    t.send(ENTER);
    t.wait_for(" f1");
    assert!(t.row(1).contains("/big"));
    assert!(t.row(2).ends_with("/.."));
    assert!(t.row(FOOTER).ends_with("Items: 3"));
    t.send(LEFT);
    t.wait_until("parent listing", |s| s.contains(" small"));
    t.send("q");
    assert_eq!(t.wait_exit(), 0);
    assert!(!t.alternate_screen());
}

#[test]
fn help_window_pages() {
    let d = sample();
    let mut t = start(&[], d.path());
    t.send("?");
    t.wait_for("fastdu help");
    t.wait_for("Move cursor up");
    t.send("2");
    t.wait_for("Empty directory");
    t.send("3");
    t.wait_for("directories left below this one (read first)");
    t.send("4");
    t.wait_for("An interactive disk usage analyzer");
    t.send("q");
    t.wait_gone("fastdu help");
    // q closed the help window only.
    thread::sleep(Duration::from_millis(100));
    assert!(!t.exited());
    t.send("q");
    assert_eq!(t.wait_exit(), 0);
}

#[test]
fn hidden_items_can_be_hidden() {
    let d = sample();
    let mut t = start(&[], d.path());
    t.wait_for(" .hidden");
    t.send("e");
    t.wait_gone(".hidden");
    t.send("e");
    t.wait_for(" .hidden");
    t.send("q");
    t.wait_exit();
}

#[test]
fn keys_typed_after_opening_a_directory_apply_inside_it() {
    let d = sample();
    let mut t = start(&[], d.path());
    // In one go: into `big`, sort by name, down from `..` to the first
    // file, then the info window. The listing of `big` comes from the
    // engine after the keys are read; the keys after Enter still apply to
    // it, not to the directory left.
    t.send(&format!("{ENTER}nji"));
    t.wait_for("Item info");
    t.wait_for("Name: f1");
    assert!(t.row(1).contains("/big "), "{}", t.row(1));
    t.send("q");
    t.send("q");
    t.wait_exit();
}

#[test]
fn delete_after_confirmation() {
    let d = sample();
    let mut t = start(&[], d.path());
    // Sorted by size, `big` is first and selected.
    t.send("d");
    t.wait_for("Confirm delete");
    t.wait_for("Are you sure you want to delete \"big\"");
    t.wait_for("and all of its contents?");
    // The default answer is "no".
    t.send(ENTER);
    t.wait_gone("Confirm delete");
    assert!(d.path().join("big").exists());

    t.send("d");
    t.wait_for("Confirm delete");
    t.send(LEFT);
    t.send(ENTER);
    t.wait_gone("/big");
    assert!(!d.path().join("big").exists());
    assert!(t.row(FOOTER).ends_with("Items: 3"), "{}", t.row(FOOTER));
    t.send("q");
    t.wait_exit();
}

#[test]
fn delete_without_asking_again() {
    let d = sample();
    let mut t = start(&[], d.path());
    t.send("n"); // by name: .hidden, big, empty, small
    t.send(DOWN);
    t.send(DOWN);
    t.send(DOWN);
    t.send("d");
    t.wait_for("delete \"small\"?");
    t.send(RIGHT);
    t.send(RIGHT);
    t.send(ENTER);
    t.wait_gone(" small");
    assert!(!d.path().join("small").exists());
    // The cursor moved to the previous item, which is deleted right away.
    t.send("d");
    t.wait_gone("/empty");
    assert!(!d.path().join("empty").exists());
    t.send("q");
    t.wait_exit();
}

#[test]
fn delete_error_can_be_ignored() {
    let d = tempfile::tempdir().unwrap();
    fs::create_dir(d.path().join("dir")).unwrap();
    fs::write(d.path().join("dir/known"), b"k").unwrap();
    let mut t = start(&[], d.path());
    fs::write(d.path().join("dir/unknown"), b"u").unwrap();
    t.send("d");
    t.wait_for("Confirm delete");
    t.send(LEFT);
    t.send(ENTER);
    t.wait_for("Can't delete");
    t.wait_for("Directory not empty");
    t.send(RIGHT);
    t.send(ENTER);
    t.wait_gone("Can't delete");
    assert!(!d.path().join("dir/known").exists());
    assert!(d.path().join("dir/unknown").exists());
    // The directory is read again after the deletion, which finds the
    // file the deletion did not know about.
    t.wait_for(" /dir");
    t.send(ENTER);
    t.wait_for(" unknown");
    t.wait_gone(" known");
    t.send("q");
    t.wait_exit();
}

#[test]
fn refresh_checks_the_current_directory_again() {
    let d = sample();
    let mut t = start(&[], d.path());
    fs::write(d.path().join("fresh"), vec![0u8; 50_000]).unwrap();
    fs::remove_file(d.path().join("small")).unwrap();
    t.send("r");
    t.wait_for(" fresh");
    t.wait_gone(" small");
    t.send("q");
    t.wait_exit();
}

#[test]
fn quit_confirmation() {
    let d = sample();
    let mut t = start(&["--confirm-quit"], d.path());
    t.send("q");
    t.wait_for("Really quit? (y/N)");
    t.send("n");
    t.wait_gone("Really quit");
    t.send("q");
    t.wait_for("Really quit? (y/N)");
    t.send("y");
    assert_eq!(t.wait_exit(), 0);
}

#[test]
fn imported_trees_are_not_modified() {
    let d = sample();
    let export = d.path().join("export.json");
    let status = std::process::Command::new(common::BIN)
        .args(["-0", "-o"])
        .arg(&export)
        .arg(d.path())
        .status()
        .unwrap();
    assert!(status.success());
    let mut t = Tui::spawn(&["-f", "export.json"], d.path(), 24, 80);
    t.wait_for("[imported]");
    t.wait_for("/big");
    // The data may be of another system: its file system is not asked.
    t.wait_for("Imported");
    assert_eq!(t.row(23), " Disk        -");
    t.send("d");
    t.wait_for("File deletion not available for imported directories.");
    t.send(" ");
    t.wait_gone("File deletion");
    t.send("r");
    t.wait_for("Directory imported from file, won't refresh.");
    t.send(" ");
    t.send("b");
    t.wait_for("Shell feature not available for imported directories.");
    t.send(" ");
    t.send("q");
    assert_eq!(t.wait_exit(), 0);
    assert!(d.path().join("big").exists());
}

#[test]
fn read_only_levels() {
    let d = sample();
    let mut t = start(&["-r"], d.path());
    t.wait_for("[read-only]");
    t.send("d");
    t.wait_for("File deletion disabled in read-only mode.");
    t.send(" ");
    t.send("q");
    t.wait_exit();

    let mut t = start(&["-rr"], d.path());
    t.send("b");
    t.wait_for("Shell feature disabled in read-only mode.");
    t.send(" ");
    t.send("q");
    t.wait_exit();
}

#[test]
fn shell_runs_in_the_current_directory() {
    let d = sample();
    let mut t = Tui::spawn_env(
        &["."],
        d.path(),
        24,
        80,
        &[("FASTDU_SHELL", "pwd > shell-was-here")],
    );
    t.wait_for("Up to date");
    t.send(ENTER);
    t.wait_for(" f1");
    t.send("b");
    let marker = d.path().join("big/shell-was-here");
    for _ in 0..200 {
        if marker.exists() {
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    let pwd = fs::read_to_string(&marker).unwrap();
    assert_eq!(
        Path::new(pwd.trim_end()),
        fs::canonicalize(d.path().join("big")).unwrap()
    );
    t.wait_for("for help");
    t.wait_for(" f1");
    t.send("q");
    assert_eq!(t.wait_exit(), 0);
}

#[test]
fn shell_failure_is_reported() {
    let d = sample();
    let mut t = Tui::spawn_env(&["."], d.path(), 24, 80, &[("FASTDU_SHELL", "exit 127")]);
    t.wait_for("/big");
    t.send("b");
    t.wait_for("ERROR: Can't execute shell interpreter: exit 127");
    t.wait_for("Press any key to continue");
    // The key that dismisses the message does nothing else.
    t.send("q");
    t.wait_for("for help");
    thread::sleep(Duration::from_millis(100));
    assert!(!t.exited());
    t.send("q");
    assert_eq!(t.wait_exit(), 0);
}

#[test]
fn small_terminal_warning() {
    let d = sample();
    let mut t = Tui::spawn(&["."], d.path(), 10, 40);
    t.wait_for("Warning: terminal too small,");
    t.wait_for("press i to ignore, or press q to quit.");
    t.send("i");
    t.wait_for("fastdu");
    t.wait_gone("terminal too small");
    t.send("q");
    assert_eq!(t.wait_exit(), 0);

    let mut t = Tui::spawn(&["."], d.path(), 10, 40);
    t.wait_for("Warning: terminal too small,");
    t.send("q");
    assert_eq!(t.wait_exit(), 0);
    assert!(!t.alternate_screen());

    // Every view still works on a tiny terminal once the warning is ignored.
    let mut t = Tui::spawn(&["-e", "."], d.path(), 3, 12);
    t.wait_for("Warning");
    t.send("i");
    for keys in [
        "j", "i", "g", "c", "m", "a", "?", "x", "d", "\x1b", "r", ENTER, "i",
    ] {
        t.send(keys);
        thread::sleep(Duration::from_millis(30));
        assert!(!t.exited(), "exited after {keys:?}");
    }
    t.resize(1, 1);
    thread::sleep(Duration::from_millis(100));
    assert!(!t.exited());
    // The info window is open: the first q closes it, the second quits.
    t.send("q");
    thread::sleep(Duration::from_millis(50));
    assert!(!t.exited());
    t.send("q");
    assert_eq!(t.wait_exit(), 0);
}

#[test]
fn resize_redraws_at_the_new_size() {
    let d = sample();
    let mut t = start(&[], d.path());
    t.resize(30, 100);
    t.wait_until("footer above the panel", |_| {
        t.row(24).starts_with(" Total disk usage:")
    });
    t.resize(12, 40);
    t.wait_for("Warning: terminal too small,");
    t.resize(24, 80);
    t.wait_gone("terminal too small");
    t.wait_until("footer above the panel", |_| {
        t.row(FOOTER).starts_with(" Total disk usage:")
    });
    t.send("q");
    t.wait_exit();
}

#[test]
fn directory_errors_are_reported_before_the_browser_opens() {
    let d = sample();
    let mut t = Tui::spawn(&["/nonexistent/dir"], d.path(), 24, 80);
    assert_eq!(t.wait_exit(), 1);
    assert!(t.was_shown("Error obtaining full path: No such file or directory."));
    assert!(!t.was_shown("for help"));
}

#[test]
fn extended_information_columns() {
    let d = sample();
    let mut t = start(&["-e"], d.path());
    t.send("m");
    let year = |s: &str| s.contains(" +0000 /big");
    t.wait_until("mtime column", year);
    t.send("M");
    t.send("i");
    t.wait_for("Last modified:");
    t.wait_for("Mode: drwx");
    t.send("q");
    t.send("q");
    t.wait_exit();
}

#[test]
fn interrupt_and_termination_restore_the_terminal() {
    let d = sample();
    let mut t = start(&[], d.path());
    assert!(t.alternate_screen());
    t.send("\x03");
    t.wait_exit();
    assert!(!t.alternate_screen());

    let mut t = start(&[], d.path());
    // SAFETY: signalling our own child process.
    unsafe { libc::kill(t.pid(), libc::SIGTERM) };
    t.wait_exit();
    assert!(!t.alternate_screen());
}

/// Starts writing an export into a FIFO and then stalls, keeping the FIFO
/// open until the returned sender is dropped: the import blocks waiting for
/// more input.
fn stalled_import(dir: &Path) -> (thread::JoinHandle<()>, std::sync::mpsc::Sender<()>) {
    let fifo = dir.join("pipe");
    let c = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
    // SAFETY: valid path.
    assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
    let (tx, rx) = std::sync::mpsc::channel::<()>();
    let writer = thread::spawn(move || {
        let mut f = fs::OpenOptions::new().write(true).open(&fifo).unwrap();
        let mut s = String::from("[1,1,{},\n[{\"name\":\"/imported\"}");
        for i in 0..40 {
            s.push_str(&format!(
                ",\n{{\"name\":\"file{i}\",\"asize\":10,\"dsize\":4096}}"
            ));
        }
        f.write_all(s.as_bytes()).unwrap();
        // Hold the FIFO open, sending nothing more, until the test is done.
        let _ = rx.recv();
    });
    (writer, tx)
}

#[test]
fn a_blocked_import_can_be_left() {
    let d = tempfile::tempdir().unwrap();
    let (writer, done) = stalled_import(d.path());
    let mut t = Tui::spawn(&["-f", "pipe"], d.path(), 24, 80);
    // The items show up in the browser as they arrive.
    t.wait_for("Loading     pipe, 41 items");
    t.wait_for(" Reading     /imported/file39");
    t.wait_for("--- /imported ---");
    t.wait_for(" file39");
    // The import waits for input that never comes; the interface still
    // reacts at once.
    t.send("q");
    assert_eq!(t.wait_exit(), 0);
    drop(done);
    writer.join().unwrap();
}

#[test]
fn quit_confirmation_while_the_import_is_blocked() {
    let d = tempfile::tempdir().unwrap();
    let (writer, done) = stalled_import(d.path());
    let mut t = Tui::spawn(&["--confirm-quit", "-f", "pipe"], d.path(), 24, 80);
    t.wait_for("pipe, 41 items");
    t.send("q");
    t.wait_for("Really quit? (y/N)");
    t.send("n");
    t.wait_gone("Really quit");
    t.send("q");
    t.wait_for("Really quit? (y/N)");
    t.send("y");
    assert_eq!(t.wait_exit(), 0);
    drop(done);
    writer.join().unwrap();
}

#[test]
fn export_with_full_interface() {
    let d = sample();
    let out = d.path().join("out.json");
    let mut t = Tui::spawn(&["-2", "-o", "out.json", "."], d.path(), 24, 80);
    assert_eq!(t.wait_exit(), 0);
    let json = fs::read_to_string(out).unwrap();
    assert!(json.contains("{\"name\":\"small\",\"asize\":4000"));
    assert!(json.ends_with("]]"));
}

#[test]
fn piped_export_into_import_uses_the_terminal() {
    let d = sample();
    let mut t = Tui::spawn_shell("fastdu -o- . | fastdu -f-", d.path(), 24, 80);
    t.wait_for("[imported]");
    t.wait_for("/big");
    t.send(ENTER);
    t.wait_for(" f1");
    t.send("q");
    assert_eq!(t.wait_exit(), 0);
}

#[test]
fn color_schemes() {
    let d = sample();
    let mut t = start(&[], d.path());
    // Without colors the header is in reverse video.
    assert_eq!(
        t.cell_style(0, 0),
        (vt100::Color::Default, vt100::Color::Default, false, true)
    );
    // The selected row too.
    assert!(t.cell_style(2, 5).3);
    t.send("q");
    t.wait_exit();

    let mut t = start(&["--color", "dark"], d.path());
    // Header: black on cyan.
    assert_eq!(
        t.cell_style(0, 0),
        (vt100::Color::Idx(0), vt100::Color::Idx(6), false, false)
    );
    // Selected row: the flag in red on green, the name blue on green, bold.
    assert_eq!(
        t.cell_style(2, 0),
        (vt100::Color::Idx(1), vt100::Color::Idx(2), false, false)
    );
    let (fg, bg, bold, _) = t.cell_style(2, 27);
    assert_eq!(
        (fg, bg, bold),
        (vt100::Color::Idx(4), vt100::Color::Idx(2), true)
    );
    t.send("q");
    t.wait_exit();
}

#[test]
fn thousands_separator_follows_the_locale() {
    let d = sample();
    let mut t = Tui::spawn_env(&["."], d.path(), 24, 80, &[("LC_ALL", "en_US.UTF-8")]);
    t.wait_for("/big");
    t.send("i");
    t.wait_for("Disk usage:");
    t.wait_until("comma separated size", |s| {
        s.lines()
            .any(|l| l.contains("Disk usage:") && l.contains(','))
    });
    t.send("q");
    t.send("q");
    t.wait_exit();

    let mut t = start(&[], d.path());
    t.send("i");
    t.wait_until("dot separated size", |s| {
        s.lines()
            .any(|l| l.contains("Disk usage:") && l.contains('.') && !l.contains(','))
    });
    t.send("q");
    t.send("q");
    t.wait_exit();
}

/// Starts the browser with its caches in `cache` and waits until
/// everything is read.
fn start_cached(args: &[&str], dir: &Path, cache: &Path) -> Tui {
    let env = [("XDG_CACHE_HOME", cache.to_str().unwrap())];
    let t = Tui::spawn_env(args, dir, 24, 80, &env);
    t.wait_for("for help");
    t.wait_for("Up to date");
    t
}

fn cache_files(cache: &Path) -> Vec<std::path::PathBuf> {
    match fs::read_dir(cache.join("fastdu")) {
        Ok(entries) => entries.map(|e| e.unwrap().path()).collect(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(e) => panic!("{e}"),
    }
}

fn quit(mut t: Tui) {
    t.send("q");
    assert_eq!(t.wait_exit(), 0);
}

#[test]
fn later_runs_start_from_the_cache_and_check_it() {
    use std::os::unix::fs::PermissionsExt;
    let d = sample();
    let cache = tempfile::tempdir().unwrap();
    let t = start_cached(&["."], d.path(), cache.path());
    // A fresh scan reads everything, with nothing to check.
    assert!(t.was_shown("Scanning"));
    assert!(!t.was_shown("Checking"));
    quit(t);
    let files = cache_files(cache.path());
    assert_eq!(files.len(), 1, "{files:?}");
    let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&files[0]), 0o600);
    assert_eq!(mode(&cache.path().join("fastdu")), 0o700);

    // Between runs a file grows in place, one goes and one appears.
    fs::OpenOptions::new()
        .append(true)
        .open(d.path().join("big/f1"))
        .unwrap()
        .write_all(&vec![b'z'; 500_000])
        .unwrap();
    fs::remove_file(d.path().join("small")).unwrap();
    fs::write(d.path().join("later"), b"l").unwrap();

    let t = start_cached(&["."], d.path(), cache.path());
    t.wait_for(" later");
    t.wait_gone(" small");
    t.wait_until("big to be checked", |s| {
        s.contains("/big") && !s.contains("304.0 KiB")
    });
    // The cached listing came first, marked as not checked yet.
    assert!(t.was_shown("3 directories to check"), "{}", t.output_text());
    assert!(!t.was_shown("Scanning"));
    t.wait_until("no unchecked rows", |s| {
        !s.lines().any(|l| l.starts_with(" ~"))
    });
    quit(t);
    assert_eq!(cache_files(cache.path()).len(), 1);
}

#[test]
fn subdirectories_start_from_the_cache_of_their_parent() {
    let d = sample();
    let cache = tempfile::tempdir().unwrap();
    quit(start_cached(&["."], d.path(), cache.path()));
    let t = start_cached(&["big"], d.path(), cache.path());
    t.wait_for(" f3");
    assert!(t.was_shown("1 directory to check"));
    quit(t);
    // The subdirectory has a cache of its own now.
    assert_eq!(cache_files(cache.path()).len(), 2);
}

#[test]
fn no_cache_neither_reads_nor_writes_one() {
    let d = sample();
    let cache = tempfile::tempdir().unwrap();
    quit(start_cached(&["--no-cache", "."], d.path(), cache.path()));
    assert!(cache_files(cache.path()).is_empty());
    quit(start_cached(&["."], d.path(), cache.path()));
    let t = start_cached(&["--no-cache", "."], d.path(), cache.path());
    t.wait_for("/big");
    assert!(!t.was_shown("Checking"));
    quit(t);
}

#[test]
fn explicit_cache_directory() {
    let d = sample();
    let cache = tempfile::tempdir().unwrap();
    let elsewhere = cache.path().join("mine");
    let dir_arg = elsewhere.to_str().unwrap();
    quit(start_cached(
        &["--cache-dir", dir_arg, "."],
        d.path(),
        cache.path(),
    ));
    assert!(cache_files(cache.path()).is_empty());
    assert_eq!(fs::read_dir(&elsewhere).unwrap().count(), 1);
}

#[test]
fn damaged_caches_are_reported_and_replaced() {
    let d = sample();
    let cache = tempfile::tempdir().unwrap();
    quit(start_cached(&["."], d.path(), cache.path()));
    let file = cache_files(cache.path()).remove(0);
    let mut data = fs::read(&file).unwrap();
    // Damage the compressed body, past the header.
    let n = data.len();
    data[n - 10] ^= 0xff;
    fs::write(&file, &data).unwrap();

    let env = [("XDG_CACHE_HOME", cache.path().to_str().unwrap())];
    let t = Tui::spawn_env(&["."], d.path(), 24, 80, &env);
    t.wait_for("Ignoring the cache");
    t.wait_for("Press any key to continue");
    let mut t = t;
    t.send(" ");
    t.wait_for("Up to date");
    assert!(t.was_shown("Scanning"));
    assert!(!t.was_shown("Checking"));
    quit(t);
    // A good cache took its place.
    let t = start_cached(&["."], d.path(), cache.path());
    assert!(t.was_shown("Checking"));
    assert!(!t.was_shown("Ignoring"));
    quit(t);
}

#[test]
fn a_replaced_directory_is_scanned_instead_of_using_its_cache() {
    let d = sample();
    let cache = tempfile::tempdir().unwrap();
    quit(start_cached(&["big"], d.path(), cache.path()));
    // The new directory exists before the old one goes, so it cannot get
    // the old one's inode number.
    fs::create_dir(d.path().join("big2")).unwrap();
    fs::write(d.path().join("big2/other"), b"o").unwrap();
    fs::remove_dir_all(d.path().join("big")).unwrap();
    fs::rename(d.path().join("big2"), d.path().join("big")).unwrap();
    let env = [("XDG_CACHE_HOME", cache.path().to_str().unwrap())];
    let mut t = Tui::spawn_env(&["big"], d.path(), 24, 80, &env);
    t.wait_for_words("is not the directory that was cached; scanning it.");
    t.send(" ");
    t.wait_for(" other");
    assert!(!t.screen().contains(" f1"));
    quit(t);
}

fn live_changes_show_up(mut t: Tui, d: &Path) {
    t.wait_for("/big");
    fs::write(d.join("appeared"), vec![b'a'; 10_000]).unwrap();
    t.wait_for(" appeared");
    // Also below the directory on screen.
    fs::write(d.join("big/f4"), vec![b'x'; 300_000]).unwrap();
    t.wait_until("big to grow", |s| {
        s.contains("/big") && !s.contains("304.0 KiB")
    });
    t.send(ENTER);
    t.wait_for(" f4");
    fs::remove_file(d.join("big/f1")).unwrap();
    t.wait_gone(" f1");
    quit(t);
}

#[test]
fn changes_made_while_browsing_show_up() {
    let d = sample();
    live_changes_show_up(start(&[], d.path()), d.path());
}

/// Without the privilege to watch whole file systems, directories around
/// the one on screen are watched one by one.
#[test]
fn changes_show_up_without_privileges() {
    let d = sample();
    // On Linux, root watches with fanotify unless CAP_SYS_ADMIN is dropped;
    // elsewhere watching goes by directory anyway.
    // SAFETY: plain call.
    let line = if cfg!(target_os = "linux") && unsafe { libc::geteuid() } == 0 {
        "setpriv --bounding-set -sys_admin --inh-caps -sys_admin fastdu ."
    } else {
        "fastdu ."
    };
    let t = Tui::spawn_shell(line, d.path(), 24, 80);
    t.wait_for("for help");
    live_changes_show_up(t, d.path());
}

#[test]
fn the_status_panel_goes_where_asked() {
    let d = sample();
    let start = |side: &str| {
        let t = Tui::spawn(&["--panel", side, "."], d.path(), 24, 80);
        t.wait_for("Up to date");
        t
    };
    let t = start("top");
    assert!(t.row(0).starts_with(" Up to date  8 items"));
    assert!(t.row(3).starts_with(" Disk "));
    assert_eq!(t.row(4), "─".repeat(80));
    assert!(t.row(5).starts_with("fastdu "));
    assert!(t.row(23).starts_with(" Total disk usage:"));
    quit(t);

    let t = start("left");
    assert!(t.row(0).starts_with(" Up to date"));
    assert!(t.row(0).contains("│fastdu "));
    assert!(t.row(23).contains("│ Total disk usage:"));
    // Text wraps at words. The path read above it takes as many rows as
    // the temporary directory's path needs.
    let here = (0..24)
        .find(|&r| t.row(r).starts_with(" Here "))
        .unwrap_or_else(|| panic!("no Here section:\n{}", t.screen()));
    assert!(
        t.row(here + 1).starts_with(" everything below is   │"),
        "{}",
        t.screen()
    );
    assert!(
        t.row(here + 2).starts_with(" read                  │"),
        "{}",
        t.screen()
    );
    quit(t);

    let t = start("right");
    assert!(t.row(0).starts_with("fastdu "));
    assert!(t.row(0).contains("│ Up to date"));
    quit(t);
}

/// The size and the space available to the user of the file system
/// holding `dir`, in bytes, as `df` reports them.
fn df(dir: &Path) -> (u64, u64) {
    let out = std::process::Command::new("df")
        .args(["-P", "-k"])
        .arg(dir)
        .output()
        .expect("df runs");
    assert!(out.status.success(), "df {}: {out:?}", dir.display());
    let text = String::from_utf8(out.stdout).unwrap();
    let line = text
        .lines()
        .nth(1)
        .expect("df prints a line per file system");
    let fields: Vec<&str> = line.split_whitespace().collect();
    let blocks: u64 = fields[1].parse().unwrap();
    // Space beyond what is reserved for the superuser shows as negative.
    let available: i64 = fields[3].parse().unwrap();
    (blocks * 1024, available.max(0) as u64 * 1024)
}

/// A size as the interface shows it, `12.3 GiB`, in bytes, with the most
/// the rounding to one decimal can be off by.
fn shown_bytes(text: &str) -> (f64, f64) {
    let (value, unit) = text.trim().split_once(' ').expect("value and unit");
    let unit = match unit.trim() {
        "B" => 1.0,
        "KiB" => 1024.0,
        "MiB" => 1024f64.powi(2),
        "GiB" => 1024f64.powi(3),
        "TiB" => 1024f64.powi(4),
        "PiB" => 1024f64.powi(5),
        other => panic!("unit {other:?} in {text:?}"),
    };
    (value.parse::<f64>().unwrap() * unit, 0.05 * unit)
}

/// Waits until the panel's Disk line shows `dir`'s file system, as `df`
/// reports it; returns the line.
fn wait_for_disk_of(t: &Tui, row: u16, dir: &Path) -> String {
    let (size, free) = df(dir);
    // What others write meanwhile moves the free space a little.
    let slack = 16.0 * 1024.0 * 1024.0;
    let close = |text: &str, bytes: u64, slack: f64| {
        let (shown, rounding) = shown_bytes(text);
        (shown - bytes as f64).abs() <= rounding + slack
    };
    t.wait_until(&format!("the Disk line of {}", dir.display()), |_| {
        let line = t.row(row);
        let Some(value) = line.strip_prefix(" Disk").map(str::trim) else {
            return false;
        };
        let Some((f, s)) = value.split_once(" free of ") else {
            return false;
        };
        close(f, free, slack) && close(s, size, 0.0)
    });
    t.row(row)
}

#[test]
fn the_panel_shows_the_size_and_free_space_of_the_file_system_on_screen() {
    let d = sample();
    let t = start(&[], d.path());
    let line = wait_for_disk_of(&t, 23, d.path());
    // The space used is not shown: only the size and what is free.
    assert!(!line.contains("used"), "{line}");
    quit(t);
}

/// /dev is a file system of its own on Linux (devtmpfs, or a tmpfs in a
/// container) and on FreeBSD (devfs).
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
#[test]
fn the_disk_line_follows_the_view_to_another_file_system() {
    use std::os::unix::fs::MetadataExt;
    let root = Path::new("/");
    let dev = Path::new("/dev");
    assert_ne!(
        fs::metadata(root).unwrap().dev(),
        fs::metadata(dev).unwrap().dev(),
        "/dev is expected to be a file system of its own"
    );
    assert_ne!(
        df(root).0,
        df(dev).0,
        "/ and /dev are expected to differ in size"
    );
    // Where `dev` is when the listing is sorted by name.
    let mut names: Vec<String> = fs::read_dir(root)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    let index = names.iter().position(|n| n == "dev").unwrap();
    // Only /dev is read: the rest of the machine is listed as excluded.
    let excludes: Vec<String> = names
        .iter()
        .filter(|n| *n != "dev")
        .map(|n| format!("--exclude=/{n}"))
        .collect();
    let args: Vec<&str> = excludes.iter().map(String::as_str).collect();

    let mut t = start(&args, root);
    wait_for_disk_of(&t, 23, root);
    t.send("n");
    t.send("\x1b[H");
    t.send(&DOWN.repeat(index));
    t.send(ENTER);
    t.wait_until("/dev on screen", |_| t.row(1).contains("--- /dev "));
    wait_for_disk_of(&t, 23, dev);
    t.send(LEFT);
    t.wait_until("/ on screen", |_| t.row(1).contains("--- / "));
    wait_for_disk_of(&t, 23, root);
    quit(t);
}
