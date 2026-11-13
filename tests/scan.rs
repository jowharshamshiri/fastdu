//! Scanning, exporting, importing, verifying and deleting real directory
//! trees through the library API.
//!
//! Scans use two threads (the machines running these tests are shared);
//! tests that compare thread counts say so explicitly.

use std::ffi::{CString, OsStr};
use std::fs;
use std::io::{self, Write};
use std::num::NonZeroUsize;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, symlink};
use std::path::Path;
use std::time::Duration;

use fastdu::build::{self, TreeBuilder};
use fastdu::delete::{self, Decision, DeletePlan, DeleteReport};
use fastdu::export::Exporter;
use fastdu::model::{Flags, NodeId, Tree};
use fastdu::scan::{self, Cancel, Item, Outcome, Output, ScanOptions};
use fastdu::verify::{Focus, Verifier};

fn threads(n: usize) -> ScanOptions {
    ScanOptions {
        threads: NonZeroUsize::new(n).unwrap(),
        ..ScanOptions::default()
    }
}

fn two_threads() -> ScanOptions {
    threads(2)
}

fn scan_tree(path: &Path, opts: &ScanOptions) -> Tree {
    let (tree, outcome) = build::collect(true, |c, out| scan::scan(path, opts, c, out));
    assert_eq!(outcome, Outcome::Complete);
    tree
}

fn find(tree: &Tree, path: &str) -> NodeId {
    let mut id = tree.root().unwrap();
    for part in path.split('/').filter(|p| !p.is_empty()) {
        id = tree
            .children(id)
            .find(|&c| tree[c].name() == part.as_bytes())
            .unwrap_or_else(|| panic!("{path}: no {part}"));
    }
    id
}

/// The flags a scan determined (without the tree's own bookkeeping).
fn flags(t: &Tree, id: NodeId) -> Flags {
    t[id].flags() & Flags::ITEM
}

fn disk(path: &Path) -> u64 {
    fs::symlink_metadata(path).unwrap().blocks() * 512
}

fn apparent(path: &Path) -> u64 {
    fs::symlink_metadata(path).unwrap().len()
}

fn is_root() -> bool {
    // SAFETY: geteuid has no preconditions.
    unsafe { libc::geteuid() == 0 }
}

#[test]
fn sizes_match_the_filesystem() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path();
    fs::create_dir(p.join("sub")).unwrap();
    fs::write(p.join("sub/data"), vec![7u8; 100_000]).unwrap();
    let sparse = fs::File::create(p.join("sparse")).unwrap();
    sparse.set_len(50 * 1024 * 1024).unwrap();
    fs::write(p.join("small"), b"abc").unwrap();

    let t = scan_tree(p, &two_threads());
    let root = t.root().unwrap();
    assert_eq!(
        t[root].name(),
        fs::canonicalize(p).unwrap().as_os_str().as_bytes()
    );

    let data = find(&t, "sub/data");
    assert_eq!(t[data].size(), disk(&p.join("sub/data")));
    assert_eq!(t[data].asize(), 100_000);
    assert_eq!(flags(&t, data), Flags::FILE);

    let sp = find(&t, "sparse");
    assert_eq!(t[sp].asize(), 50 * 1024 * 1024);
    assert!(t[sp].size() < t[sp].asize());

    let sub = find(&t, "sub");
    assert_eq!(
        t[sub].size(),
        disk(&p.join("sub")) + disk(&p.join("sub/data"))
    );
    assert_eq!(t[sub].items(), 1);

    let all = ["", "sub", "sub/data", "sparse", "small"];
    let expected: u64 = all.iter().map(|f| disk(&p.join(f))).sum();
    assert_eq!(t[root].size(), expected);
    let expected_a: u64 = all.iter().map(|f| apparent(&p.join(f))).sum();
    assert_eq!(t[root].asize(), expected_a);
    assert_eq!(t[root].items(), 4);
    // Extended information is recorded.
    let meta = fs::metadata(p.join("small")).unwrap();
    let ext = t.ext(find(&t, "small")).copied().unwrap();
    assert_eq!(ext.mtime, meta.mtime() as u64);
    assert_eq!(u32::from(ext.mode), meta.mode());
    assert_eq!(ext.uid, meta.uid());
}

#[test]
fn hard_links_are_counted_once_per_directory() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path();
    fs::create_dir_all(p.join("a")).unwrap();
    fs::create_dir_all(p.join("b")).unwrap();
    fs::write(p.join("a/f"), vec![1u8; 64 * 1024]).unwrap();
    fs::hard_link(p.join("a/f"), p.join("a/f2")).unwrap();
    fs::hard_link(p.join("a/f"), p.join("b/f3")).unwrap();
    let file = disk(&p.join("a/f"));
    let dir = disk(&p.join("a"));

    let t = scan_tree(p, &two_threads());
    let a = find(&t, "a");
    let b = find(&t, "b");
    assert_eq!(t[a].size(), dir + file);
    assert_eq!(t[b].size(), disk(&p.join("b")) + file);
    let root = t.root().unwrap();
    assert_eq!(t[root].size(), disk(p) + dir + disk(&p.join("b")) + file);
    let f = find(&t, "a/f");
    assert!(t[f].flags().contains(Flags::HLNKC));
    assert_eq!(t.other_links(f).len(), 2);
}

#[test]
fn symlinks_are_only_followed_to_files_with_follow_symlinks() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path();
    fs::write(p.join("target"), vec![0u8; 20_000]).unwrap();
    fs::create_dir(p.join("dir")).unwrap();
    fs::write(p.join("dir/inner"), b"x").unwrap();
    symlink("target", p.join("to_file")).unwrap();
    symlink("dir", p.join("to_dir")).unwrap();
    symlink("missing", p.join("dangling")).unwrap();

    let t = scan_tree(p, &two_threads());
    let l = find(&t, "to_file");
    assert_eq!(flags(&t, l), Flags::NONE);
    assert_eq!(t[l].asize(), apparent(&p.join("to_file")));

    let opts = ScanOptions {
        follow_symlinks: true,
        ..two_threads()
    };
    let t = scan_tree(p, &opts);
    let l = find(&t, "to_file");
    assert_eq!(flags(&t, l), Flags::FILE);
    assert_eq!(t[l].asize(), 20_000);
    assert_eq!(t[l].ino(), fs::metadata(p.join("target")).unwrap().ino());
    // Directories and dangling links stay symlinks.
    assert_eq!(flags(&t, find(&t, "to_dir")), Flags::NONE);
    assert!(!t[find(&t, "to_dir")].has_children());
    assert_eq!(flags(&t, find(&t, "dangling")), Flags::NONE);
}

#[test]
fn exclude_patterns_skip_items_and_their_contents() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path();
    fs::create_dir_all(p.join("keep/node_modules/pkg")).unwrap();
    fs::write(p.join("keep/node_modules/pkg/index.js"), vec![0u8; 9000]).unwrap();
    fs::write(p.join("keep/a.log"), vec![0u8; 9000]).unwrap();
    fs::write(p.join("keep/a.txt"), vec![0u8; 9000]).unwrap();

    let mut opts = two_threads();
    opts.excludes.add(b"node_modules");
    opts.excludes.add(b"*.log");
    let t = scan_tree(p, &opts);
    let nm = find(&t, "keep/node_modules");
    assert_eq!(flags(&t, nm), Flags::EXL);
    assert_eq!((t[nm].size(), t[nm].asize()), (0, 0));
    assert!(!t[nm].has_children());
    assert_eq!(flags(&t, find(&t, "keep/a.log")), Flags::EXL);
    let keep = find(&t, "keep");
    assert_eq!(
        t[keep].size(),
        disk(&p.join("keep")) + disk(&p.join("keep/a.txt"))
    );
    assert_eq!(t[keep].items(), 3);
}

#[test]
fn cache_directories_are_excluded_only_with_a_valid_tag() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path();
    fs::create_dir_all(p.join("cache")).unwrap();
    fs::write(
        p.join("cache/CACHEDIR.TAG"),
        b"Signature: 8a477f597d28d172789f06886806bc55\n# comment",
    )
    .unwrap();
    fs::write(p.join("cache/blob"), vec![0u8; 50_000]).unwrap();
    fs::create_dir_all(p.join("fake")).unwrap();
    fs::write(p.join("fake/CACHEDIR.TAG"), b"Signature: wrong").unwrap();

    let opts = ScanOptions {
        exclude_caches: true,
        ..two_threads()
    };
    let t = scan_tree(p, &opts);
    let cache = find(&t, "cache");
    assert_eq!(flags(&t, cache), Flags::DIR | Flags::EXL);
    assert_eq!(t[cache].size(), 0);
    assert!(!t[cache].has_children());
    let fake = find(&t, "fake");
    assert_eq!(flags(&t, fake), Flags::DIR);
    assert_eq!(t.children(fake).count(), 1);

    // Without the option the tag means nothing.
    let t = scan_tree(p, &two_threads());
    assert_eq!(t.children(find(&t, "cache")).count(), 2);
}

#[test]
fn unreadable_directories_are_flagged() {
    if is_root() {
        eprintln!("skipped: permission checks do not apply to root");
        return;
    }
    use std::os::unix::fs::PermissionsExt;
    let d = tempfile::tempdir().unwrap();
    let p = d.path();
    fs::create_dir_all(p.join("outer/locked")).unwrap();
    fs::write(p.join("outer/locked/secret"), b"x").unwrap();
    fs::set_permissions(p.join("outer/locked"), fs::Permissions::from_mode(0o000)).unwrap();
    let t = scan_tree(p, &two_threads());
    fs::set_permissions(p.join("outer/locked"), fs::Permissions::from_mode(0o755)).unwrap();
    let locked = find(&t, "outer/locked");
    assert!(t[locked].flags().contains(Flags::DIR | Flags::ERR));
    assert!(t[find(&t, "outer")].flags().contains(Flags::SERR));
    assert!(t[t.root().unwrap()].flags().contains(Flags::SERR));
}

#[test]
fn fatal_errors_for_the_top_level_path() {
    let d = tempfile::tempdir().unwrap();
    fs::write(d.path().join("file"), b"x").unwrap();
    let missing = d.path().join("missing");
    let (_, outcome) = build::collect(false, |c, out| scan::scan(&missing, &two_threads(), c, out));
    assert_eq!(
        outcome,
        Outcome::Failed {
            path: missing.as_os_str().as_bytes().to_vec(),
            message: "Error obtaining full path: No such file or directory".to_owned()
        }
    );
    let file = d.path().join("file");
    let (tree, outcome) = build::collect(false, |c, out| scan::scan(&file, &two_threads(), c, out));
    match outcome {
        Outcome::Failed { message, .. } => {
            assert_eq!(message, "Error changing directory: Not a directory")
        }
        other => panic!("{other:?}"),
    }
    assert!(tree.is_empty());
}

/// A filesystem mounted inside /dev, if any.
#[cfg(target_os = "linux")]
fn dev_submount() -> Option<&'static str> {
    let dev = fs::metadata("/dev").ok()?.dev();
    ["pts", "shm", "mqueue"]
        .into_iter()
        .find(|m| fs::metadata(format!("/dev/{m}")).is_ok_and(|md| md.dev() != dev))
}

#[cfg(target_os = "linux")]
#[test]
fn same_filesystem_and_kernfs_exclusion() {
    let Some(mount) = dev_submount() else {
        eprintln!("skipped: no filesystem is mounted inside /dev");
        return;
    };
    let opts = ScanOptions {
        same_fs: true,
        ..two_threads()
    };
    let t = scan_tree(Path::new("/dev"), &opts);
    let m = find(&t, mount);
    assert!(t[m].flags().contains(Flags::DIR | Flags::OTHFS));
    assert!(!t[m].has_children());
    assert_eq!(t[m].size(), 0);

    // devpts is a pseudo filesystem; tmpfs and mqueue are not on the list.
    let dev = fs::metadata("/dev").unwrap().dev();
    if fs::metadata("/dev/pts").is_ok_and(|md| md.dev() != dev) {
        let opts = ScanOptions {
            exclude_kernfs: true,
            ..two_threads()
        };
        let t = scan_tree(Path::new("/dev"), &opts);
        let pts = find(&t, "pts");
        assert!(t[pts].flags().contains(Flags::KERNFS));
        assert!(!t[pts].has_children());
        let root = t.root().unwrap();
        if let Some(shm) = t.children(root).find(|&c| t[c].name() == b"shm") {
            assert!(!t[shm].flags().contains(Flags::KERNFS));
        }
    }
}

/// A comparable description of every node.
fn describe(t: &Tree) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack = vec![t.root().unwrap()];
    while let Some(id) = stack.pop() {
        let n = &t[id];
        stack.extend(t.children(id));
        out.push(format!(
            "{} {:?} {} {} {} {} {:?}",
            String::from_utf8_lossy(&t.path_of(id)),
            n.flags(),
            n.size(),
            n.asize(),
            n.items(),
            n.ino(),
            t.ext(id)
        ));
    }
    out.sort();
    out
}

/// Writes items straight into an export.
struct ExportOut(Exporter<Vec<u8>>);

impl Output for ExportOut {
    fn item(&mut self, item: Item) -> io::Result<()> {
        self.0.item(&item)
    }
    fn leave(&mut self) -> io::Result<()> {
        self.0.leave()
    }
    fn progress(&mut self, _: &[u8], _: Option<&[u8]>) {}
    fn flush(&mut self, _: &[u8], _: Option<&[u8]>) {}
}

fn export(path: &Path, opts: &ScanOptions) -> Vec<u8> {
    let mut out = ExportOut(Exporter::new(Vec::new(), true));
    assert_eq!(
        scan::scan(path, opts, &Cancel::new(), &mut out),
        Outcome::Complete
    );
    out.0.into_inner().unwrap()
}

/// The export without its first line, which holds a timestamp.
fn body(json: &[u8]) -> &[u8] {
    &json[json.iter().position(|&b| b == b'\n').unwrap()..]
}

#[test]
fn export_and_import_reproduce_the_scanned_tree() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path();
    fs::create_dir_all(p.join("x/y")).unwrap();
    fs::write(p.join("x/y/f"), vec![0u8; 12345]).unwrap();
    fs::hard_link(p.join("x/y/f"), p.join("x/hl")).unwrap();
    fs::write(p.join("we\"ird\nname\\"), b"q").unwrap();
    symlink("x", p.join("lnk")).unwrap();
    // APFS refuses names that are not UTF-8 (EILSEQ).
    if cfg!(not(target_os = "macos")) {
        fs::write(p.join(OsStr::from_bytes(b"bad\xffutf8")), b"z").unwrap();
    }
    let mut opts = two_threads();
    opts.excludes.add(b"*.skip");
    fs::write(p.join("a.skip"), b"zz").unwrap();

    let scanned = scan_tree(p, &opts);
    let json = export(p, &opts);
    let (imported, outcome) = build::collect(true, |c, out| scan::import(&json[..], b"-", c, out));
    assert_eq!(outcome, Outcome::Complete);
    assert_eq!(describe(&imported), describe(&scanned));

    // Exporting the import again reproduces the export.
    let mut again = ExportOut(Exporter::new(Vec::new(), true));
    assert_eq!(
        scan::import(&json[..], b"-", &Cancel::new(), &mut again),
        Outcome::Complete
    );
    let json2 = again.0.into_inner().unwrap();
    assert_eq!(body(&json), body(&json2));
}

/// A tree wide and deep enough to keep several threads busy, with hard
/// links, symlinks, excluded and cache-tagged directories.
fn busy_tree(p: &Path) {
    for a in 0..12 {
        for b in 0..6 {
            let dir = p.join(format!("a{a}/b{b}"));
            fs::create_dir_all(dir.join("c")).unwrap();
            for f in 0..5 {
                fs::write(
                    dir.join(format!("f{f}")),
                    vec![b'x'; (a * 100 + b * 10 + f) as usize],
                )
                .unwrap();
            }
            fs::write(dir.join("c/deep"), b"d").unwrap();
            fs::hard_link(dir.join("f0"), p.join(format!("link-{a}-{b}"))).unwrap();
            symlink("f1", dir.join("sym")).unwrap();
        }
        fs::create_dir_all(p.join(format!("a{a}/tmp.skip/inner"))).unwrap();
    }
    fs::create_dir_all(p.join("a3/cache")).unwrap();
    fs::write(
        p.join("a3/cache/CACHEDIR.TAG"),
        b"Signature: 8a477f597d28d172789f06886806bc55",
    )
    .unwrap();
}

#[test]
fn output_does_not_depend_on_the_number_of_threads() {
    let d = tempfile::tempdir().unwrap();
    busy_tree(d.path());
    let with = |n: usize| {
        let mut opts = threads(n);
        opts.excludes.add(b"*.skip");
        opts.exclude_caches = true;
        export(d.path(), &opts)
    };
    let single = with(1);
    assert!(single.len() > 10_000);
    for n in [2, 4] {
        assert_eq!(body(&single), body(&with(n)), "{n} threads");
    }
}

#[test]
fn large_directories_inspected_by_several_threads_keep_their_order() {
    let d = tempfile::tempdir().unwrap();
    let big = d.path().join("big");
    fs::create_dir(&big).unwrap();
    for i in 0..30_000 {
        fs::write(big.join(format!("f{i}")), vec![b'x'; i % 7000]).unwrap();
    }
    for i in 0..50 {
        fs::create_dir(big.join(format!("dir{i}"))).unwrap();
        fs::write(big.join(format!("dir{i}/inner")), b"i").unwrap();
    }
    let single = export(d.path(), &threads(1));
    assert_eq!(body(&single), body(&export(d.path(), &threads(4))));
    let t = scan_tree(d.path(), &threads(4));
    assert_eq!(t[find(&t, "big")].items(), 30_000 + 100);
}

/// Cancels after a number of items.
struct CancelAfter {
    cancel: Cancel,
    left: usize,
    items: usize,
}

impl Output for CancelAfter {
    fn item(&mut self, _: Item) -> io::Result<()> {
        self.items += 1;
        self.left -= 1;
        if self.left == 0 {
            self.cancel.cancel();
        }
        Ok(())
    }
    fn leave(&mut self) -> io::Result<()> {
        Ok(())
    }
    fn progress(&mut self, _: &[u8], _: Option<&[u8]>) {}
    fn flush(&mut self, _: &[u8], _: Option<&[u8]>) {}
}

#[test]
fn cancelled_scans_stop_delivering_items() {
    let d = tempfile::tempdir().unwrap();
    busy_tree(d.path());
    let cancel = Cancel::new();
    let mut out = CancelAfter {
        cancel: cancel.clone(),
        left: 25,
        items: 0,
    };
    let outcome = scan::scan(d.path(), &threads(2), &cancel, &mut out);
    assert_eq!(outcome, Outcome::Aborted);
    assert_eq!(out.items, 25);
}

/// Records the course of a deletion and answers failures with a fixed
/// decision.
struct Answer {
    decision: Decision,
    progress: usize,
    removed: Vec<NodeId>,
    failures: Vec<(NodeId, i32)>,
}

impl Answer {
    fn new(decision: Decision) -> Answer {
        Answer {
            decision,
            progress: 0,
            removed: Vec::new(),
            failures: Vec::new(),
        }
    }

    /// Applies the removals to the tree, as the interface does.
    fn apply(&self, tree: &mut Tree) {
        for &id in &self.removed {
            tree.remove_subtree(id);
        }
    }
}

impl DeleteReport for Answer {
    fn progress(&mut self, _: NodeId) {
        self.progress += 1;
    }
    fn removed(&mut self, node: NodeId) {
        self.removed.push(node);
    }
    fn failed(&mut self, node: NodeId, error: &io::Error) -> Decision {
        self.failures
            .push((node, error.raw_os_error().unwrap_or(0)));
        self.decision
    }
}

fn delete(
    tree: &mut Tree,
    target: NodeId,
    ui: &mut Answer,
    ignore_all: &mut bool,
) -> delete::Outcome {
    let plan = DeletePlan::new(tree, target);
    let outcome = delete::execute(&plan, &Cancel::new(), ignore_all, ui);
    ui.apply(tree);
    outcome
}

#[test]
fn deleting_a_directory_removes_it_from_disk_and_tree() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path();
    fs::create_dir_all(p.join("victim/deep/er")).unwrap();
    fs::write(p.join("victim/deep/er/f"), vec![0u8; 30_000]).unwrap();
    fs::write(p.join("victim/g"), b"g").unwrap();
    symlink("/etc/passwd", p.join("victim/link")).unwrap();
    fs::write(p.join("keep"), vec![0u8; 5000]).unwrap();

    let mut t = scan_tree(p, &two_threads());
    let root = t.root().unwrap();
    let victim = find(&t, "victim");
    let mut ui = Answer::new(Decision::Abort);
    let mut ignore_all = false;
    let outcome = delete(&mut t, victim, &mut ui, &mut ignore_all);
    assert_eq!(outcome, delete::Outcome::Finished);
    assert!(ui.failures.is_empty());
    assert!(!p.join("victim").exists());
    assert!(fs::metadata("/etc/passwd").is_ok());
    assert!(!t.contains(victim));
    assert_eq!(t[root].size(), disk(p) + disk(&p.join("keep")));
    assert_eq!(t[root].items(), 1);
    assert_eq!(ui.progress, 6);
    // Children are reported before their directory.
    assert_eq!(*ui.removed.last().unwrap(), victim);
}

#[test]
fn deletion_reports_unexpected_contents() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path();
    fs::create_dir_all(p.join("dir")).unwrap();
    fs::write(p.join("dir/known"), b"k").unwrap();
    let mut t = scan_tree(p, &two_threads());
    // Appears after the scan, so the tree does not know about it.
    fs::write(p.join("dir/unknown"), b"u").unwrap();

    let dir = find(&t, "dir");
    let mut ui = Answer::new(Decision::Ignore);
    let mut ignore_all = false;
    let outcome = delete(&mut t, dir, &mut ui, &mut ignore_all);
    assert_eq!(outcome, delete::Outcome::Finished);
    assert_eq!(ui.failures, [(dir, libc::ENOTEMPTY)]);
    assert!(p.join("dir/unknown").exists());
    assert!(!p.join("dir/known").exists());
    // The directory stays, now without the deleted file.
    assert!(t.contains(dir));
    assert!(!t[dir].has_children());
    assert!(!ignore_all);
}

#[test]
fn ignore_all_suppresses_further_questions_and_abort_stops() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path();
    for name in ["a", "b"] {
        fs::create_dir_all(p.join(format!("top/{name}"))).unwrap();
    }
    let mut t = scan_tree(p, &two_threads());
    for name in ["a", "b"] {
        fs::write(p.join(format!("top/{name}/new")), b"n").unwrap();
    }
    let top = find(&t, "top");
    let mut ui = Answer::new(Decision::IgnoreAll);
    let mut ignore_all = false;
    delete(&mut t, top, &mut ui, &mut ignore_all);
    // Only the first failure is asked about.
    assert_eq!(ui.failures.len(), 1);
    assert!(ignore_all);

    let mut t = scan_tree(p, &two_threads());
    fs::write(p.join("top/a/new2"), b"n").unwrap();
    let a = find(&t, "top/a");
    let mut ui = Answer::new(Decision::Abort);
    let mut ignore_all = false;
    let outcome = delete(&mut t, a, &mut ui, &mut ignore_all);
    assert_eq!(outcome, delete::Outcome::Aborted);
    assert_eq!(ui.failures.len(), 1);
    // `new` was deleted before removing the directory failed on `new2`.
    assert!(!p.join("top/a/new").exists());
    assert!(!t.children(a).any(|c| t[c].name() == b"new"));
}

/// Creates a chain of directories deeper than PATH_MAX allows to name, using
/// directory-relative calls.
fn deep_chain(base: &Path, depth: usize, name: &str) {
    let name = CString::new(name).unwrap();
    let base = CString::new(base.as_os_str().as_bytes()).unwrap();
    // SAFETY: plain system calls on descriptors this function owns.
    unsafe {
        let mut fd = libc::open(base.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY);
        assert!(fd >= 0);
        for _ in 0..depth {
            assert_eq!(libc::mkdirat(fd, name.as_ptr(), 0o755), 0);
            let next = libc::openat(fd, name.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY);
            assert!(next >= 0);
            libc::close(fd);
            fd = next;
        }
        let file = CString::new("leaf").unwrap();
        let f = libc::openat(fd, file.as_ptr(), libc::O_CREAT | libc::O_WRONLY, 0o644);
        assert!(f >= 0);
        libc::close(f);
        libc::close(fd);
    }
}

#[test]
fn trees_deeper_than_path_max_are_scanned_and_deleted() {
    // Deleting holds one descriptor per level.
    fastdu::sys::raise_nofile_limit();
    let d = tempfile::tempdir().unwrap();
    let depth = 3000;
    deep_chain(d.path(), depth, "directory");
    let mut t = scan_tree(d.path(), &two_threads());
    let root = t.root().unwrap();
    assert_eq!(t[root].items(), depth as u64 + 1);
    assert!(!t[root].flags().intersects(Flags::ERR | Flags::SERR));

    let top = t.children(root).next().unwrap();
    let mut ui = Answer::new(Decision::Abort);
    let mut ignore_all = false;
    let outcome = delete(&mut t, top, &mut ui, &mut ignore_all);
    assert_eq!(outcome, delete::Outcome::Finished);
    assert!(ui.failures.is_empty(), "{:?}", ui.failures);
    assert_eq!(fs::read_dir(d.path()).unwrap().count(), 0);
    assert_eq!(t[root].items(), 0);
}

/// The tree as a later run loads it from a cache: every directory is a
/// claim until it is read again.
fn as_cached(scanned: &Tree) -> Tree {
    let data = fastdu::cache::format::encode_tree(
        scanned,
        scanned.root().unwrap(),
        Vec::new(),
        fastdu::cache::format::HeaderMeta {
            fingerprint: 0,
            created: 0,
            history: None,
        },
    )
    .unwrap();
    struct Into<'a>(&'a mut Tree, &'a mut TreeBuilder);
    impl Output for Into<'_> {
        fn item(&mut self, item: Item) -> io::Result<()> {
            self.1.item(self.0, item);
            Ok(())
        }
        fn leave(&mut self) -> io::Result<()> {
            self.1.leave();
            Ok(())
        }
        fn progress(&mut self, _: &[u8], _: Option<&[u8]>) {}
        fn flush(&mut self, _: &[u8], _: Option<&[u8]>) {}
    }
    let mut t = Tree::new(scanned.is_extended());
    let mut builder = TreeBuilder::cached();
    let outcome = fastdu::cache::format::import(
        &data[..],
        b"-",
        &Cancel::new(),
        &mut Into(&mut t, &mut builder),
    );
    assert_eq!(outcome, Outcome::Complete);
    builder.finish(&mut t, true).unwrap();
    t
}

/// Runs verification until everything is current, looking at `focus`.
fn verify_all(t: &mut Tree, v: &mut Verifier, focus: NodeId) {
    loop {
        v.pump(t, || Focus {
            dir: focus,
            visible: Vec::new(),
        });
        if Verifier::pending(t) == 0 && !v.reading() {
            return;
        }
        v.wait(Duration::from_secs(5));
        let c = v.collect(t);
        assert!(c.root_lost.is_none(), "{:?}", c.root_lost);
    }
}

#[test]
fn checking_a_subtree_again_finds_changes_with_consistent_totals() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path();
    fs::create_dir_all(p.join("a/sub/deeper")).unwrap();
    fs::create_dir_all(p.join("b")).unwrap();
    fs::write(p.join("a/sub/old"), vec![0u8; 40_000]).unwrap();
    fs::write(p.join("b/shared"), vec![0u8; 70_000]).unwrap();
    fs::hard_link(p.join("b/shared"), p.join("a/shared")).unwrap();
    let mut t = scan_tree(p, &two_threads());
    let mut v = Verifier::start(&t, &two_threads(), false).unwrap();

    fs::remove_file(p.join("a/sub/old")).unwrap();
    fs::remove_dir(p.join("a/sub/deeper")).unwrap();
    fs::write(p.join("a/new"), vec![0u8; 90_000]).unwrap();
    // What the tree is to show: `a` as it is now, `b` as it was before the
    // change below, which is not asked for. (A file added to `b` also
    // changes the size of `b` itself on some file systems, such as APFS.)
    let expected = describe(&scan_tree(p, &two_threads()));
    fs::write(p.join("b/unseen"), vec![0u8; 5_000]).unwrap();

    let a = find(&t, "a");
    v.mark_subtree(&mut t, a);
    assert_eq!(Verifier::pending(&t), 3);
    assert!(!t.is_current(a) && t.is_current(find(&t, "b")));
    verify_all(&mut t, &mut v, a);
    assert!(t.is_current(t.root().unwrap()));
    assert_eq!(describe(&t), expected);
}

#[test]
fn a_cached_tree_is_brought_up_to_date() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path();
    for dir in ["keep/x", "gone/y", "grows"] {
        fs::create_dir_all(p.join(dir)).unwrap();
    }
    fs::write(p.join("grows/log"), vec![0u8; 1000]).unwrap();
    fs::write(p.join("keep/x/f"), vec![0u8; 3000]).unwrap();
    let mut t = as_cached(&scan_tree(p, &two_threads()));
    let root = t.root().unwrap();

    fs::remove_dir_all(p.join("gone")).unwrap();
    fs::OpenOptions::new()
        .append(true)
        .open(p.join("grows/log"))
        .unwrap()
        .write_all(&vec![1u8; 200_000])
        .unwrap();
    fs::create_dir(p.join("keep/x/new")).unwrap();
    fs::write(p.join("keep/x/new/inside"), vec![0u8; 10_000]).unwrap();

    // Every directory is a claim until it is read.
    assert_eq!(Verifier::pending(&t), 6);
    let mut v = Verifier::start(&t, &two_threads(), true).unwrap();
    let keep = find(&t, "keep");
    verify_all(&mut t, &mut v, keep);
    assert!(t.is_current(root));
    assert_eq!(describe(&t), describe(&scan_tree(p, &two_threads())));
}

#[test]
fn a_complete_history_of_changes_makes_unreported_directories_current() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path();
    for dir in ["quiet/a", "quiet/b", "busy"] {
        fs::create_dir_all(p.join(dir)).unwrap();
    }
    let mut t = as_cached(&scan_tree(p, &two_threads()));
    let root = t.root().unwrap();
    assert_eq!(Verifier::pending(&t), 5);

    let mut v = Verifier::start(&t, &two_threads(), false).unwrap();
    v.track_reports();
    // The history reports a change in `busy` only.
    fs::write(p.join("busy/new"), b"n").unwrap();
    let busy = find(&t, "busy");
    v.mark_changed(&mut t, busy);
    v.trust_unreported(&mut t);
    assert_eq!(Verifier::pending(&t), 1);
    assert!(!t.is_current(busy));
    assert!(t.is_current(find(&t, "quiet")) && t.is_current(find(&t, "quiet/a")));
    verify_all(&mut t, &mut v, root);
    assert_eq!(describe(&t), describe(&scan_tree(p, &two_threads())));
}

#[test]
fn a_fresh_scan_reads_the_directory_on_screen_first() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path();
    fs::create_dir_all(p.join("seen/one/two/three")).unwrap();
    for i in 0..300 {
        fs::create_dir_all(p.join(format!("other/{i}"))).unwrap();
    }
    let opts = threads(1);
    // The tree starts as the top-level directory alone, as in the browser.
    let top = scan::Root::open(p).unwrap();
    let mut t = Tree::new(true);
    let mut b = TreeBuilder::cached();
    b.item(&mut t, top.item(&opts));
    b.leave();
    let root = b.finish(&mut t, true).unwrap();
    let mut v = Verifier::start(&t, &opts, false).unwrap();
    let focus = |t: &Tree| {
        let seen = t.children(root).find(|&c| t[c].name() == b"seen");
        Focus {
            dir: seen.unwrap_or(root),
            visible: Vec::new(),
        }
    };
    let mut other_left_when_seen_done = None;
    loop {
        v.pump(&t, || focus(&t));
        if Verifier::pending(&t) == 0 && !v.reading() {
            break;
        }
        v.wait(Duration::from_secs(5));
        v.collect(&mut t);
        let seen = focus(&t).dir;
        if seen != root && t[seen].pending() == 0 && other_left_when_seen_done.is_none() {
            let other = t.children(root).find(|&c| t[c].name() == b"other").unwrap();
            other_left_when_seen_done = Some(t[other].pending());
        }
    }
    // `seen` was finished while most of `other` was still to be read: only
    // the few readings in flight at a time went elsewhere.
    let left = other_left_when_seen_done.unwrap();
    assert!(left >= 200, "{left} of 301 directories of `other` left");
    assert_eq!(describe(&t), describe(&scan_tree(p, &opts)));
}

#[test]
fn deletion_does_not_follow_a_directory_replaced_by_a_symlink() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path();
    fs::create_dir_all(p.join("scanned/a/b")).unwrap();
    fs::write(p.join("scanned/a/b/file"), b"f").unwrap();
    fs::create_dir_all(p.join("victim/b")).unwrap();
    fs::write(p.join("victim/b/file"), b"keep me").unwrap();
    let mut t = scan_tree(&p.join("scanned"), &two_threads());
    // After the scan, `a` is replaced by a symlink to another directory
    // that has a `b` too.
    fs::rename(p.join("scanned/a"), p.join("moved")).unwrap();
    symlink(p.join("victim"), p.join("scanned/a")).unwrap();

    let b = find(&t, "a/b");
    let mut ui = Answer::new(Decision::Abort);
    let mut ignore_all = false;
    delete(&mut t, b, &mut ui, &mut ignore_all);
    assert_eq!(fs::read(p.join("victim/b/file")).unwrap(), b"keep me");
    assert_eq!(ui.failures.len(), 1);
    // Refused as a symlink (ELOOP) or as no directory (ENOTDIR), by system.
    assert!([libc::ELOOP, libc::ENOTDIR].contains(&ui.failures[0].1));
    assert!(t.contains(b));
}
