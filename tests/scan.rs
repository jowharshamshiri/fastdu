//! Scanning, exporting, importing, refreshing and deleting real directory
//! trees through the library API.

use std::ffi::OsStr;
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, symlink};
use std::path::Path;

use fastdu::delete::{self, DeleteUi, OnError};
use fastdu::export::Exporter;
use fastdu::mem::{self, TreeBuilder};
use fastdu::model::{Flags, NodeId, Tree};
use fastdu::scan::{self, Flow, Host, Item, Outcome, Progress, ScanOptions};

fn scan_tree(path: &Path, opts: &ScanOptions) -> Tree {
    let (tree, outcome) = mem::build(true, |h| scan::scan(path, opts, h)).unwrap();
    assert_eq!(outcome, Outcome::Complete);
    tree
}

fn find(tree: &Tree, path: &str) -> NodeId {
    let mut id = tree.root().unwrap();
    for part in path.split('/').filter(|p| !p.is_empty()) {
        id = *tree[id]
            .children()
            .iter()
            .find(|&&c| tree[c].name() == part.as_bytes())
            .unwrap_or_else(|| panic!("{path}: no {part}"));
    }
    id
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

    let t = scan_tree(p, &ScanOptions::default());
    let root = t.root().unwrap();
    assert_eq!(
        t[root].name(),
        fs::canonicalize(p).unwrap().as_os_str().as_bytes()
    );

    let data = find(&t, "sub/data");
    assert_eq!(t[data].size(), disk(&p.join("sub/data")));
    assert_eq!(t[data].asize(), 100_000);
    assert_eq!(t[data].flags(), Flags::FILE);

    let sp = find(&t, "sparse");
    assert_eq!(t[sp].asize(), 50 * 1024 * 1024);
    assert!(t[sp].size() < t[sp].asize());

    let sub = find(&t, "sub");
    assert_eq!(
        t[sub].size(),
        disk(&p.join("sub")) + disk(&p.join("sub/data"))
    );
    assert_eq!(t[sub].items(), 1);

    let expected: u64 = ["", "sub", "sub/data", "sparse", "small"]
        .iter()
        .map(|f| disk(&p.join(f)))
        .sum();
    assert_eq!(t[root].size(), expected);
    let expected_a: u64 = ["", "sub", "sub/data", "sparse", "small"]
        .iter()
        .map(|f| apparent(&p.join(f)))
        .sum();
    assert_eq!(t[root].asize(), expected_a);
    assert_eq!(t[root].items(), 4);
    // Extended information is recorded.
    let meta = fs::metadata(p.join("small")).unwrap();
    let ext = t[find(&t, "small")].ext().copied().unwrap();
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

    let t = scan_tree(p, &ScanOptions::default());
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

    let t = scan_tree(p, &ScanOptions::default());
    let l = find(&t, "to_file");
    assert_eq!(t[l].flags(), Flags::NONE);
    assert_eq!(t[l].asize(), apparent(&p.join("to_file")));

    let opts = ScanOptions {
        follow_symlinks: true,
        ..ScanOptions::default()
    };
    let t = scan_tree(p, &opts);
    let l = find(&t, "to_file");
    assert_eq!(t[l].flags(), Flags::FILE);
    assert_eq!(t[l].asize(), 20_000);
    assert_eq!(t[l].ino(), fs::metadata(p.join("target")).unwrap().ino());
    // Directories and dangling links stay symlinks.
    assert_eq!(t[find(&t, "to_dir")].flags(), Flags::NONE);
    assert!(t[find(&t, "to_dir")].children().is_empty());
    assert_eq!(t[find(&t, "dangling")].flags(), Flags::NONE);
}

#[test]
fn exclude_patterns_skip_items_and_their_contents() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path();
    fs::create_dir_all(p.join("keep/node_modules/pkg")).unwrap();
    fs::write(p.join("keep/node_modules/pkg/index.js"), vec![0u8; 9000]).unwrap();
    fs::write(p.join("keep/a.log"), vec![0u8; 9000]).unwrap();
    fs::write(p.join("keep/a.txt"), vec![0u8; 9000]).unwrap();

    let mut opts = ScanOptions::default();
    opts.excludes.add(b"node_modules");
    opts.excludes.add(b"*.log");
    let t = scan_tree(p, &opts);
    let nm = find(&t, "keep/node_modules");
    assert_eq!(t[nm].flags(), Flags::EXL);
    assert_eq!((t[nm].size(), t[nm].asize()), (0, 0));
    assert!(t[nm].children().is_empty());
    assert_eq!(t[find(&t, "keep/a.log")].flags(), Flags::EXL);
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
        ..ScanOptions::default()
    };
    let t = scan_tree(p, &opts);
    let cache = find(&t, "cache");
    assert_eq!(t[cache].flags(), Flags::DIR | Flags::EXL);
    assert_eq!(t[cache].size(), 0);
    assert!(t[cache].children().is_empty());
    let fake = find(&t, "fake");
    assert_eq!(t[fake].flags(), Flags::DIR);
    assert_eq!(t[fake].children().len(), 1);

    // Without the option the tag means nothing.
    let t = scan_tree(p, &ScanOptions::default());
    assert_eq!(t[find(&t, "cache")].children().len(), 2);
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
    let t = scan_tree(p, &ScanOptions::default());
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
    let (_, outcome) = mem::build(false, |h| {
        scan::scan(&d.path().join("missing"), &ScanOptions::default(), h)
    })
    .unwrap();
    assert_eq!(
        outcome,
        Outcome::Failed {
            path: d.path().join("missing").as_os_str().as_bytes().to_vec(),
            message: "Error obtaining full path: No such file or directory".to_owned()
        }
    );
    let (tree, outcome) = mem::build(false, |h| {
        scan::scan(&d.path().join("file"), &ScanOptions::default(), h)
    })
    .unwrap();
    match outcome {
        Outcome::Failed { message, .. } => {
            assert_eq!(message, "Error changing directory: Not a directory")
        }
        other => panic!("{other:?}"),
    }
    assert!(tree.is_empty());
}

/// Devices of /dev and of a filesystem mounted inside it, if any.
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
        ..ScanOptions::default()
    };
    let t = scan_tree(Path::new("/dev"), &opts);
    let m = find(&t, mount);
    assert!(t[m].flags().contains(Flags::DIR | Flags::OTHFS));
    assert!(t[m].children().is_empty());
    assert_eq!(t[m].size(), 0);

    // devpts is a pseudo filesystem; tmpfs and mqueue are not on the list.
    if fs::metadata("/dev/pts").is_ok_and(|md| md.dev() != fs::metadata("/dev").unwrap().dev()) {
        let opts = ScanOptions {
            exclude_kernfs: true,
            ..ScanOptions::default()
        };
        let t = scan_tree(Path::new("/dev"), &opts);
        let pts = find(&t, "pts");
        assert!(t[pts].flags().contains(Flags::KERNFS));
        assert!(t[pts].children().is_empty());
        if let Some(shm) = t[t.root().unwrap()]
            .children()
            .iter()
            .find(|&&c| t[c].name() == b"shm")
        {
            assert!(!t[*shm].flags().contains(Flags::KERNFS));
        }
    }
}

/// Collects a comparable description of every node.
fn describe(t: &Tree) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack = vec![t.root().unwrap()];
    while let Some(id) = stack.pop() {
        let n = &t[id];
        let mut names: Vec<NodeId> = n.children().to_vec();
        names.sort_by_key(|&c| t[c].name().to_vec());
        stack.extend(names);
        out.push(format!(
            "{} {:?} {} {} {} {} {:?}",
            String::from_utf8_lossy(&t.path_of(id)),
            n.flags(),
            n.size(),
            n.asize(),
            n.items(),
            n.ino(),
            n.ext()
        ));
    }
    out.sort();
    out
}

struct ExportHost<W: io::Write>(Exporter<W>);

impl<W: io::Write> Host for ExportHost<W> {
    fn item(&mut self, item: &Item<'_>) -> io::Result<()> {
        self.0.item(item)
    }
    fn leave(&mut self) -> io::Result<()> {
        self.0.leave()
    }
    fn tick(&mut self, _: &Progress<'_>) -> io::Result<Flow> {
        Ok(Flow::Continue)
    }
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
    let raw = OsStr::from_bytes(b"bad\xffutf8");
    fs::write(p.join(raw), b"z").unwrap();
    let mut opts = ScanOptions::default();
    opts.excludes.add(b"*.skip");
    fs::write(p.join("a.skip"), b"zz").unwrap();

    let scanned = scan_tree(p, &opts);
    let mut host = ExportHost(Exporter::new(Vec::new(), true));
    assert_eq!(scan::scan(p, &opts, &mut host).unwrap(), Outcome::Complete);
    let json = host.0.into_inner().unwrap();
    let (imported, outcome) = mem::build(true, |h| scan::import(&json[..], b"-", h)).unwrap();
    assert_eq!(outcome, Outcome::Complete);
    assert_eq!(describe(&imported), describe(&scanned));

    // Exporting the import again reproduces the export, apart from the
    // timestamp in the header.
    let mut again = ExportHost(Exporter::new(Vec::new(), true));
    assert_eq!(
        scan::import(&json[..], b"-", &mut again).unwrap(),
        Outcome::Complete
    );
    let json2 = again.0.into_inner().unwrap();
    let body = |j: &[u8]| j[j.iter().position(|&b| b == b'\n').unwrap()..].to_vec();
    assert_eq!(body(&json), body(&json2));
}

/// A deletion interface that records calls and answers failures with a
/// fixed choice.
struct Answer {
    on_error: OnError,
    progress: Vec<String>,
    failures: Vec<(String, i32)>,
}

impl Answer {
    fn new(on_error: OnError) -> Answer {
        Answer {
            on_error,
            progress: Vec::new(),
            failures: Vec::new(),
        }
    }
}

impl DeleteUi for Answer {
    fn progress(&mut self, tree: &Tree, current: NodeId) -> io::Result<Flow> {
        self.progress
            .push(String::from_utf8_lossy(tree[current].name()).into_owned());
        Ok(Flow::Continue)
    }
    fn failed(&mut self, tree: &Tree, current: NodeId, error: &io::Error) -> io::Result<OnError> {
        self.failures.push((
            String::from_utf8_lossy(tree[current].name()).into_owned(),
            error.raw_os_error().unwrap_or(0),
        ));
        Ok(self.on_error)
    }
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

    let mut t = scan_tree(p, &ScanOptions::default());
    let root = t.root().unwrap();
    let victim = find(&t, "victim");
    let mut ui = Answer::new(OnError::Abort);
    let mut ignore_all = false;
    let outcome = delete::delete(&mut t, victim, &mut ui, &mut ignore_all).unwrap();
    assert_eq!(outcome, delete::Outcome::Finished);
    assert!(ui.failures.is_empty());
    assert!(!p.join("victim").exists());
    assert!(fs::metadata("/etc/passwd").is_ok());
    assert!(!t.contains(victim));
    assert_eq!(t[root].size(), disk(p) + disk(&p.join("keep")));
    assert_eq!(t[root].items(), 1);
    assert_eq!(ui.progress.len(), 6);
}

#[test]
fn deletion_reports_unexpected_contents() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path();
    fs::create_dir_all(p.join("dir")).unwrap();
    fs::write(p.join("dir/known"), b"k").unwrap();
    let mut t = scan_tree(p, &ScanOptions::default());
    // Appears after the scan, so the tree does not know about it.
    fs::write(p.join("dir/unknown"), b"u").unwrap();

    let dir = find(&t, "dir");
    let mut ui = Answer::new(OnError::Ignore);
    let mut ignore_all = false;
    let outcome = delete::delete(&mut t, dir, &mut ui, &mut ignore_all).unwrap();
    assert_eq!(outcome, delete::Outcome::Finished);
    assert_eq!(ui.failures, [("dir".to_owned(), libc::ENOTEMPTY)]);
    assert!(p.join("dir/unknown").exists());
    assert!(!p.join("dir/known").exists());
    // The directory stays, now without the deleted file.
    assert!(t.contains(dir));
    assert!(t[dir].children().is_empty());
    assert!(!ignore_all);
}

#[test]
fn ignore_all_suppresses_further_questions_and_abort_stops() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path();
    for name in ["a", "b"] {
        fs::create_dir_all(p.join(format!("top/{name}"))).unwrap();
    }
    let mut t = scan_tree(p, &ScanOptions::default());
    for name in ["a", "b"] {
        fs::write(p.join(format!("top/{name}/new")), b"n").unwrap();
    }
    let top = find(&t, "top");
    let mut ui = Answer::new(OnError::IgnoreAll);
    let mut ignore_all = false;
    delete::delete(&mut t, top, &mut ui, &mut ignore_all).unwrap();
    // Only the first failure is asked about.
    assert_eq!(ui.failures.len(), 1);
    assert!(ignore_all);

    let mut t = scan_tree(p, &ScanOptions::default());
    fs::write(p.join("top/a/new2"), b"n").unwrap();
    let a = find(&t, "top/a");
    let mut ui = Answer::new(OnError::Abort);
    let mut ignore_all = false;
    let outcome = delete::delete(&mut t, a, &mut ui, &mut ignore_all).unwrap();
    assert_eq!(outcome, delete::Outcome::Aborted);
    assert_eq!(ui.failures.len(), 1);
    // `new` was deleted before rmdir failed on the unknown `new2`.
    assert!(!p.join("top/a/new").exists());
}

#[test]
fn refresh_replaces_a_directory_with_consistent_totals() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path();
    fs::create_dir_all(p.join("a/sub")).unwrap();
    fs::create_dir_all(p.join("b")).unwrap();
    fs::write(p.join("a/sub/old"), vec![0u8; 40_000]).unwrap();
    fs::write(p.join("b/shared"), vec![0u8; 70_000]).unwrap();
    fs::hard_link(p.join("b/shared"), p.join("a/shared")).unwrap();
    let mut t = scan_tree(p, &ScanOptions::default());

    fs::remove_file(p.join("a/sub/old")).unwrap();
    fs::write(p.join("a/new"), vec![0u8; 90_000]).unwrap();

    let a = find(&t, "a");
    let mut builder = TreeBuilder::replacing(a, true);
    struct Refresh<'a> {
        tree: &'a mut Tree,
        builder: &'a mut TreeBuilder,
    }
    impl Host for Refresh<'_> {
        fn item(&mut self, item: &Item<'_>) -> io::Result<()> {
            self.builder.item(self.tree, item);
            Ok(())
        }
        fn leave(&mut self) -> io::Result<()> {
            self.builder.leave();
            Ok(())
        }
        fn tick(&mut self, _: &Progress<'_>) -> io::Result<Flow> {
            Ok(Flow::Continue)
        }
    }
    let outcome = scan::scan(
        &p.join("a"),
        &ScanOptions::default(),
        &mut Refresh {
            tree: &mut t,
            builder: &mut builder,
        },
    )
    .unwrap();
    assert_eq!(outcome, Outcome::Complete);
    let new_a = builder.finish(&mut t, true).unwrap();
    assert!(!t.contains(a));
    assert_eq!(t[new_a].name(), b"a");

    let fresh = scan_tree(p, &ScanOptions::default());
    assert_eq!(describe(&t), describe(&fresh));
}
