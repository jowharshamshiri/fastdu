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

fn start(args: &[&str], dir: &Path) -> Tui {
    let mut all = args.to_vec();
    all.push(".");
    let t = Tui::spawn(&all, dir, 24, 80);
    t.wait_for("for help");
    t
}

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
    assert!(t.row(23).starts_with(" Total disk usage:"));
    assert!(t.row(23).ends_with("Items: 7"));
    t.send(ENTER);
    t.wait_for(" f1");
    assert!(t.row(1).contains("/big"));
    assert!(t.row(2).ends_with("/.."));
    assert!(t.row(23).ends_with("Items: 3"));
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
    assert!(t.row(23).ends_with("Items: 3"), "{}", t.row(23));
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
    // The directory is still listed, now empty.
    t.wait_for("e   4.0 KiB [###########] /dir");
    t.send("q");
    t.wait_exit();
}

#[test]
fn refresh_rescans_the_current_directory() {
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
    t.wait_for("/big");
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
    t.wait_for("Press any key to continue.");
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
    t.wait_until("footer on the last row", |_| {
        t.row(29).starts_with(" Total disk usage:")
    });
    t.resize(12, 40);
    t.wait_for("Warning: terminal too small,");
    t.resize(24, 80);
    t.wait_gone("terminal too small");
    t.wait_until("footer on the last row", |_| {
        t.row(23).starts_with(" Total disk usage:")
    });
    t.send("q");
    t.wait_exit();
}

#[test]
fn scan_errors_are_shown_and_exit_with_failure() {
    let d = sample();
    let mut t = Tui::spawn(&["/nonexistent/dir"], d.path(), 24, 80);
    t.wait_for("Error!");
    t.wait_for("could not open /nonexistent/dir");
    t.wait_for("Error obtaining full path: No such file or directory");
    t.send(" ");
    assert_eq!(t.wait_exit(), 1);
    assert!(!t.alternate_screen());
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

/// Writes an export slowly through a FIFO so the import can be watched and
/// interrupted.
fn fifo_with_items(
    dir: &Path,
) -> (
    std::path::PathBuf,
    thread::JoinHandle<()>,
    std::sync::mpsc::Sender<()>,
) {
    let fifo = dir.join("pipe");
    let c = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
    // SAFETY: valid path.
    assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
    let (tx, rx) = std::sync::mpsc::channel::<()>();
    let path = fifo.clone();
    let writer = thread::spawn(move || {
        let mut f = fs::OpenOptions::new().write(true).open(&path).unwrap();
        let batch = |f: &mut fs::File, start: usize| {
            let mut s = String::new();
            for i in start..start + 40 {
                s.push_str(&format!(
                    ",\n{{\"name\":\"file{i}\",\"asize\":10,\"dsize\":4096}}"
                ));
            }
            // The reader may have gone away (aborted); that is expected.
            let _ = f.write_all(s.as_bytes());
        };
        let _ = f.write_all(b"[1,1,{},\n[{\"name\":\"/imported\"}");
        batch(&mut f, 0);
        // Wait for the test to tell us to continue, then send more items so
        // the reader wakes up and processes pending keys.
        while rx.recv().is_ok() {
            batch(&mut f, 1000);
        }
    });
    (fifo, writer, tx)
}

fn feed_until(t: &Tui, more: &std::sync::mpsc::Sender<()>, done: impl Fn(&str) -> bool) {
    for _ in 0..100 {
        if done(&t.screen()) {
            return;
        }
        more.send(()).unwrap();
        thread::sleep(Duration::from_millis(50));
    }
    panic!("condition not reached; screen:\n{}", t.screen());
}

#[test]
fn import_progress_and_confirmed_abort() {
    let d = tempfile::tempdir().unwrap();
    let (_fifo, writer, more) = fifo_with_items(d.path());
    let mut t = Tui::spawn(&["--confirm-quit", "-f", "pipe"], d.path(), 24, 80);
    t.wait_for("Loading...");
    t.wait_for("Total items: 3");
    t.wait_for("Press q to abort");
    // The import only looks at the keyboard between items, and keystrokes
    // reach the program asynchronously; keep data flowing until each key
    // has been seen.
    t.send("q");
    feed_until(&t, &more, |s| s.contains("Press y to confirm abort"));
    t.send("y");
    let mut exited = false;
    for _ in 0..100 {
        if t.exited() {
            exited = true;
            break;
        }
        let _ = more.send(());
        thread::sleep(Duration::from_millis(50));
    }
    assert!(exited, "import was not aborted:\n{}", t.screen());
    assert_eq!(t.wait_exit(), 0);
    drop(more);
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
