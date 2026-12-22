//! The non-interactive command line behavior of the binary.

mod common;

use std::ffi::CString;
use std::fs;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};

use assert_cmd::Command as Cmd;
use common::BIN;

fn cmd() -> Cmd {
    let mut c = Cmd::new(BIN);
    // Few scanning threads: the test machines are shared.
    c.arg("-t2");
    c.env("LC_ALL", "C");
    c
}

fn stdout_of(args: &[&str]) -> String {
    let out = cmd().args(args).output().unwrap();
    assert!(
        out.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

#[test]
fn version_and_help() {
    assert_eq!(
        stdout_of(&["-v"]),
        format!("fastdu {}\n", env!("CARGO_PKG_VERSION"))
    );
    assert_eq!(stdout_of(&["-V"]), stdout_of(&["--version"]));
    let help = stdout_of(&["--help"]);
    assert!(help.starts_with("fastdu <options> <directory>\n\n"));
    assert!(help.contains("  -o FILE                    Export scanned directory to FILE\n"));
    assert!(help.contains("  --color SCHEME             Set color scheme (off/dark)\n"));
    assert_eq!(help, stdout_of(&["-?"]));
}

/// The commit of the checkout the tests run from, as git names it, when it
/// holds no change nobody committed: what a build of it says it was built
/// from. A copy of the source with no git metadata, such as an unpacked
/// archive, is no checkout, and names none.
fn checkout_commit() -> Option<String> {
    let root = env!("CARGO_MANIFEST_DIR");
    if !std::path::Path::new(root).join(".git").exists() {
        return None;
    }
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .arg("-C")
            .arg(root)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };
    let clean = git(&["status", "--porcelain", "--untracked-files=normal"]).is_empty();
    clean.then(|| git(&["rev-parse", "HEAD"]))
}

#[test]
fn build_info_names_the_program_its_version_and_commit() {
    // Built by the tests, with no release line: nothing names a channel.
    let out = Cmd::new(BIN)
        .arg("--build-info")
        .env_remove("LC_ALL")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let commit = match checkout_commit() {
        Some(commit) => format!("\"{commit}\""),
        None => "null".to_owned(),
    };
    assert_eq!(
        String::from_utf8(out.stdout).unwrap(),
        format!(
            "{{\"program\":\"fastdu\",\"version\":\"{}\",\"commit\":{commit},\"release\":null}}\n",
            env!("CARGO_PKG_VERSION")
        )
    );
    assert!(out.stderr.is_empty());
}

#[test]
fn build_info_is_asked_for_alone() {
    let out = Cmd::new(BIN)
        .args(["--build-info", "-t2"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty());
}

#[test]
fn option_errors_exit_with_status_1() {
    cmd()
        .arg("--frobnicate")
        .assert()
        .code(1)
        .stderr("fastdu: Unknown option '--frobnicate'.\n");
    cmd()
        .args(["-o"])
        .assert()
        .code(1)
        .stderr("fastdu: Option '-o' requires an argument.\n");
    cmd()
        .args(["--color", "neon"])
        .assert()
        .code(1)
        .stderr("Unknown --color option: neon\n");
    cmd()
        .args(["-f", "/nonexistent.json"])
        .assert()
        .code(1)
        .stderr("Can't open /nonexistent.json: No such file or directory\n");
    cmd()
        .args(["-o", "/nonexistent/dir/out.json", "."])
        .assert()
        .code(1)
        .stderr("Can't open /nonexistent/dir/out.json: No such file or directory\n");
}

#[test]
fn export_to_stdout_describes_the_tree() {
    let d = tempfile::tempdir().unwrap();
    fs::create_dir(d.path().join("sub")).unwrap();
    fs::write(d.path().join("sub/f"), b"hello").unwrap();
    let real = fs::canonicalize(d.path()).unwrap();
    let out = stdout_of(&["-o-", d.path().to_str().unwrap()]);
    let lines: Vec<&str> = out.lines().collect();
    assert!(lines[0].starts_with(&format!(
        "[1,1,{{\"progname\":\"fastdu\",\"progver\":\"{}\",\"timestamp\":",
        env!("CARGO_PKG_VERSION")
    )));
    assert!(lines[1].starts_with(&format!("[{{\"name\":\"{}\",", real.display())));
    assert!(lines[1].contains(",\"dev\":"));
    assert!(lines[2].starts_with("[{\"name\":\"sub\",\"asize\":"));
    assert!(lines[3].starts_with("{\"name\":\"f\",\"asize\":5,\"dsize\":"));
    assert!(lines[3].ends_with("}]]]"));
    assert!(!out.contains("\"uid\""));
    // -e adds the extended fields.
    let out = stdout_of(&["-e", "-o-", d.path().to_str().unwrap()]);
    assert!(out.contains("\"uid\":") && out.contains("\"mode\":") && out.contains("\"mtime\":"));
}

#[test]
fn import_to_export_conversion_is_lossless() {
    let d = tempfile::tempdir().unwrap();
    fs::create_dir_all(d.path().join("a/b")).unwrap();
    fs::write(d.path().join("a/b/c"), vec![1u8; 3000]).unwrap();
    fs::write(d.path().join("x.tmp"), b"t").unwrap();
    let export = d.path().join("export.json");
    cmd()
        .args(["-e", "--exclude", "*.tmp", "-o"])
        .arg(&export)
        .arg(d.path())
        .assert()
        .success();
    let original = fs::read(&export).unwrap();
    // `-f file -o -` converts without any user interface.
    let converted = cmd()
        .args(["-e", "-f"])
        .arg(&export)
        .args(["-o", "-"])
        .output()
        .unwrap();
    assert!(converted.status.success());
    let body = |j: &[u8]| j[j.iter().position(|&b| b == b'\n').unwrap()..].to_vec();
    assert_eq!(body(&original), body(&converted.stdout));
    // Reading from standard input works the same.
    let piped = cmd()
        .args(["-e", "-f", "-", "-o", "-"])
        .write_stdin(original.clone())
        .output()
        .unwrap();
    assert_eq!(body(&original), body(&piped.stdout));
}

#[test]
fn export_to_file_shows_a_status_line() {
    let d = tempfile::tempdir().unwrap();
    for i in 0..50 {
        fs::write(d.path().join(format!("f{i}")), b"x").unwrap();
    }
    let target = tempfile::tempdir().unwrap();
    let out = cmd()
        .arg("-o")
        .arg(target.path().join("out.json"))
        .arg(d.path())
        .output()
        .unwrap();
    assert!(out.status.success());
    let err = String::from_utf8(out.stderr).unwrap();
    assert!(err.starts_with('\r'), "{err:?}");
    // The last line is up to date: the directory and its 50 files.
    assert!(err.ends_with("      51 files\n"), "{err:?}");
    // -0 is silent.
    let out = cmd()
        .args(["-0", "-o"])
        .arg(d.path().join("out.json"))
        .arg(d.path())
        .output()
        .unwrap();
    assert!(out.status.success());
    assert!(out.stderr.is_empty());
}

#[test]
fn fatal_scan_errors() {
    cmd()
        .args(["-o-", "/nonexistent/path"])
        .assert()
        .code(1)
        .stdout("")
        .stderr("Error obtaining full path: No such file or directory.\n");
    let d = tempfile::tempdir().unwrap();
    let out = d.path().join("o.json");
    cmd()
        .args(["-1", "-o"])
        .arg(&out)
        .arg("/nonexistent/path")
        .assert()
        .code(1)
        .stderr("\rError obtaining full path: No such file or directory.\n");
}

#[test]
fn import_errors_carry_positions() {
    cmd()
        .args(["-f", "-", "-o", "-"])
        .write_stdin("[1,1,{},\n[{\"name\":\"/x\"},{\"name\":12}]]")
        .assert()
        .code(1)
        .stderr("Line 2 byte 23: Expected string.\n");
    cmd()
        .args(["-f", "-", "-o", "-"])
        .write_stdin("[2,0,{}]")
        .assert()
        .code(1)
        .stderr("Line 1 byte 2: Incompatible major format version.\n");
}

#[test]
fn browsing_requires_a_terminal() {
    let d = tempfile::tempdir().unwrap();
    cmd()
        .arg(d.path())
        .write_stdin("")
        .assert()
        .code(1)
        .stderr("Standard input is not a TTY. Did you mean to import a file using '-f -'?\n");
    // Problems with the directory come first.
    cmd()
        .arg("/nonexistent/path")
        .write_stdin("")
        .assert()
        .code(1)
        .stderr("Error obtaining full path: No such file or directory.\n");
}

#[test]
fn exclude_patterns_from_file() {
    let d = tempfile::tempdir().unwrap();
    fs::write(d.path().join("keep"), b"k").unwrap();
    fs::write(d.path().join("drop.bin"), b"d").unwrap();
    fs::create_dir(d.path().join("cache")).unwrap();
    fs::write(d.path().join("cache/inner"), b"i").unwrap();
    let patterns = d.path().join("patterns");
    fs::write(&patterns, "*.bin\r\n\ncache\n").unwrap();
    let out = cmd()
        .args(["-o-", "-X"])
        .arg(&patterns)
        .arg(d.path())
        .output()
        .unwrap();
    let out = String::from_utf8(out.stdout).unwrap();
    assert!(out.contains("{\"name\":\"drop.bin\",\"dev\":0,\"ino\":0,\"excluded\":\"pattern\"}"));
    assert!(out.contains("{\"name\":\"cache\",\"dev\":0,\"ino\":0,\"excluded\":\"pattern\"}"));
    assert!(!out.contains("inner"));
    assert!(out.contains("{\"name\":\"keep\",\"asize\":1"));
    assert!(out.contains("{\"name\":\"patterns\",\"asize\":"));
}

#[cfg(target_os = "linux")]
#[test]
fn platform_options() {
    cmd()
        .arg("--exclude-firmlinks")
        .assert()
        .code(1)
        .stderr("This feature is not supported on your platform\n");
}

/// Runs an export of `dir` with at most `limit` open files.
fn export_with_fd_limit(dir: &std::path::Path, limit: libc::rlim_t) -> (bool, String) {
    let mut c = Command::new(BIN);
    c.args(["-t4", "-o-"]).arg(dir).stdout(Stdio::piped());
    // SAFETY: setrlimit is async-signal-safe.
    unsafe {
        c.pre_exec(move || {
            let lim = libc::rlimit {
                rlim_cur: limit,
                rlim_max: limit,
            };
            if libc::setrlimit(libc::RLIMIT_NOFILE, &lim) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let out = c.output().unwrap();
    (out.status.success(), String::from_utf8(out.stdout).unwrap())
}

/// Opens a directory below `dir`.
fn open_below(dir: &OwnedFd, name: &str) -> OwnedFd {
    let c = CString::new(name).unwrap();
    // SAFETY: valid descriptor and NUL-terminated name.
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            c.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY,
        )
    };
    assert!(fd >= 0, "{}", std::io::Error::last_os_error());
    // SAFETY: a new descriptor that nothing else owns.
    unsafe { OwnedFd::from_raw_fd(fd) }
}

/// Makes `name` in `dir`.
fn mkdir_below(dir: &OwnedFd, name: &str) {
    let c = CString::new(name).unwrap();
    // SAFETY: valid descriptor and NUL-terminated name.
    let r = unsafe { libc::mkdirat(dir.as_raw_fd(), c.as_ptr(), 0o755) };
    assert_eq!(r, 0, "{}", std::io::Error::last_os_error());
}

/// Makes directories nested in the order of `names` below `base`, one level
/// at a time, so the whole path may be longer than the system allows in one
/// call (1024 bytes on FreeBSD). Returns every level, open, deepest last.
fn nest(base: &std::path::Path, names: impl IntoIterator<Item = String>) -> Vec<OwnedFd> {
    let mut levels = vec![OwnedFd::from(fs::File::open(base).unwrap())];
    for name in names {
        let parent = levels.last().unwrap();
        mkdir_below(parent, &name);
        let next = open_below(parent, &name);
        levels.push(next);
    }
    levels
}

/// A directory is only held open while it still has unread subdirectories,
/// so a chain far deeper than the descriptor limit needs few descriptors.
#[test]
fn deep_chains_need_few_descriptors() {
    let d = tempfile::tempdir().unwrap();
    let levels = nest(d.path(), (0..300).map(|i| format!("d{i}")));
    let leaf = CString::new("leaf").unwrap();
    let deepest = levels.last().unwrap();
    // SAFETY: valid descriptor and NUL-terminated name.
    let fd = unsafe {
        libc::openat(
            deepest.as_raw_fd(),
            leaf.as_ptr(),
            libc::O_WRONLY | libc::O_CREAT,
            0o644,
        )
    };
    assert!(fd >= 0, "{}", std::io::Error::last_os_error());
    // SAFETY: a new descriptor that nothing else owns.
    let file = unsafe { OwnedFd::from_raw_fd(fd) };
    std::io::Write::write_all(&mut fs::File::from(file), b"x").unwrap();
    drop(levels);
    let (ok, out) = export_with_fd_limit(d.path(), 24);
    assert!(ok);
    assert!(!out.contains("read_error"), "{out}");
    assert!(out.contains("{\"name\":\"leaf\""));
    assert_eq!(out.matches("{\"name\":").count(), 1 + 300 + 1);
}

/// When descriptors do run out, the directories that cannot be opened are
/// reported as unreadable and the scan still completes.
#[test]
fn running_out_of_descriptors_is_not_fatal() {
    let d = tempfile::tempdir().unwrap();
    // Each level holds side directories made before its deeper directory
    // and side directories made after it. File systems list entries in the
    // order they were made (most), in the reverse order (tmpfs), or by hash,
    // and in each some side directories come after the deeper one, still
    // unread when the chain is entered: every level stays open while the
    // chain is read.
    let mut level = OwnedFd::from(fs::File::open(d.path()).unwrap());
    for i in 0..100 {
        for s in 0..3 {
            mkdir_below(&level, &format!("before{s}"));
        }
        let deeper = format!("d{i}");
        mkdir_below(&level, &deeper);
        for s in 0..3 {
            mkdir_below(&level, &format!("after{s}"));
        }
        level = open_below(&level, &deeper);
    }
    drop(level);
    let (ok, out) = export_with_fd_limit(d.path(), 10);
    assert!(ok);
    assert!(out.contains("\"read_error\":true"), "{out}");
    assert!(out.ends_with("]]"));
}

#[test]
fn binary_exports_import_like_json() {
    let d = tempfile::tempdir().unwrap();
    fs::create_dir_all(d.path().join("a/b")).unwrap();
    fs::write(d.path().join("a/b/c"), vec![1u8; 3000]).unwrap();
    fs::hard_link(d.path().join("a/b/c"), d.path().join("a/hl")).unwrap();
    fs::write(d.path().join("x.tmp"), b"t").unwrap();
    let out = tempfile::tempdir().unwrap();
    let json = out.path().join("scan.json");
    let bin = out.path().join("scan.bin");
    for (flag, file) in [("-o", &json), ("-O", &bin)] {
        cmd()
            .args(["-e", "--exclude", "*.tmp", flag])
            .arg(file)
            .arg(d.path())
            .assert()
            .success();
    }
    let original = fs::read(&json).unwrap();
    let binary = fs::read(&bin).unwrap();
    assert!(binary.starts_with(b"FASTDU\0B"));
    assert!(binary.len() < original.len());
    let body = |j: &[u8]| j[j.iter().position(|&b| b == b'\n').unwrap()..].to_vec();
    let from_file = cmd()
        .args(["-e", "-f"])
        .arg(&bin)
        .args(["-o", "-"])
        .output()
        .unwrap();
    assert!(
        from_file.status.success(),
        "{}",
        String::from_utf8_lossy(&from_file.stderr)
    );
    assert_eq!(body(&original), body(&from_file.stdout));
    // Through a pipe, recognized by its magic.
    let piped = cmd()
        .args(["-e", "-f", "-", "-o", "-"])
        .write_stdin(binary.clone())
        .output()
        .unwrap();
    assert_eq!(body(&original), body(&piped.stdout));
    // Damage is reported, not silently imported.
    let mut damaged = binary;
    let at = damaged.len() - 10;
    damaged[at] ^= 0xff;
    let out = cmd()
        .args(["-f", "-", "-o", "-"])
        .write_stdin(damaged)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&out.stderr).starts_with("Invalid binary data"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}
