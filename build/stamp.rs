//! What a build of fastdu says it is, `fastdu --build-info`: the commit it is
//! built from and, for a release build, the release line it was released on.
//! `build.rs` reads both here and stamps them into the program; the library's
//! tests hold the rules.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;

/// The commit a build whose tree carries no git metadata is built from, as
/// the release builder gives it: forty lower-case hexadecimal digits. A tree
/// with git metadata must be exactly that commit.
pub const SOURCE_COMMIT: &str = "FASTDU_SOURCE_COMMIT";

/// The release line a release build is given, all three or none.
pub const CHANNEL: &str = "BAHRAMJ_RELEASE_CHANNEL";
pub const REGISTRY: &str = "BAHRAMJ_RELEASES_REGISTRY_URL";
pub const ENVIRONMENT: &str = "BAHRAMJ_SIGNING_ENVIRONMENT";
pub const RELEASE_INPUTS: [&str; 3] = [CHANNEL, REGISTRY, ENVIRONMENT];

/// The commit a build names, and the files whose change changes it.
pub struct Commit {
    /// The commit, when the build is exactly one: none for a tree with
    /// changes nobody committed, or for one whose commit nothing says.
    pub named: Option<String>,
    pub watch: Vec<PathBuf>,
}

/// The release line a release build follows.
#[derive(Debug, PartialEq, Eq)]
pub struct ReleaseLine {
    pub channel: String,
    pub registry: String,
    pub environment: String,
}

fn is_commit(text: &str) -> bool {
    text.len() == 40
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// The commit the checkout at `root` is built from: `given` (the value of
/// [`SOURCE_COMMIT`]), which a checkout with git metadata must be exactly,
/// else what git says, when the tree holds nothing uncommitted.
pub fn commit_of(root: &Path, given: Option<&str>) -> Result<Commit, String> {
    let described = describe(root)?;
    let Some(given) = given.filter(|given| !given.is_empty()) else {
        let named = described.head.filter(|_| !described.dirty);
        return Ok(Commit {
            named,
            watch: described.watch,
        });
    };
    if !is_commit(given) {
        return Err(format!(
            "{SOURCE_COMMIT} must be a commit as forty lower-case hexadecimal digits, got {given:?}"
        ));
    }
    if let Some(head) = &described.head {
        if head != given {
            return Err(format!(
                "{SOURCE_COMMIT} names {given}, and the checkout at {} is {head}: a build names the commit it is built from",
                root.display()
            ));
        }
        if described.dirty {
            return Err(format!(
                "{SOURCE_COMMIT} names {given}, and the checkout at {} holds changes nobody committed",
                root.display()
            ));
        }
    }
    Ok(Commit {
        named: Some(given.to_owned()),
        watch: described.watch,
    })
}

/// The release line `get` (the build's environment) gives: none when it
/// names no channel; the channel, the registry and the environment
/// otherwise, each as a release build has it.
pub fn release_line(get: &dyn Fn(&str) -> Option<String>) -> Result<Option<ReleaseLine>, String> {
    let value = |name: &str| get(name).unwrap_or_default().trim().to_owned();
    let channel = value(CHANNEL);
    if channel.is_empty() {
        let given: Vec<&str> = RELEASE_INPUTS
            .iter()
            .copied()
            .filter(|name| !value(name).is_empty())
            .collect();
        if !given.is_empty() {
            return Err(format!(
                "{} is given without {CHANNEL}: a release line is all three or none",
                given.join(" and ")
            ));
        }
        return Ok(None);
    }
    let missing: Vec<&str> = RELEASE_INPUTS
        .iter()
        .copied()
        .filter(|name| value(name).is_empty())
        .collect();
    if !missing.is_empty() {
        return Err(format!(
            "a release build of fastdu ({CHANNEL} is set) is not given {}",
            missing.join(" or ")
        ));
    }
    if !matches!(channel.as_str(), "release" | "nightly") {
        return Err(format!(
            "{CHANNEL} must be `release` or `nightly`, got {channel:?}"
        ));
    }
    let registry = value(REGISTRY);
    if !registry.starts_with("https://")
        || registry.ends_with('/')
        || registry
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || c == '"' || c == '\\')
    {
        return Err(format!(
            "{REGISTRY} must be an https URL with no trailing slash, spaces or quotes, got {registry:?}"
        ));
    }
    let environment = value(ENVIRONMENT);
    if !matches!(environment.as_str(), "prod" | "staging") {
        return Err(format!(
            "{ENVIRONMENT} must be `prod` or `staging`, got {environment:?}"
        ));
    }
    Ok(Some(ReleaseLine {
        channel,
        registry,
        environment,
    }))
}

struct Described {
    head: Option<String>,
    dirty: bool,
    watch: Vec<PathBuf>,
}

/// What git says of the checkout at `root`: its commit, whether it holds
/// changes, and the files whose change changes either. A tree with no git
/// metadata says nothing.
fn describe(root: &Path) -> Result<Described, String> {
    if !root.join(".git").exists() {
        return Ok(Described {
            head: None,
            dirty: false,
            watch: Vec::new(),
        });
    }
    let head = git(root, &["rev-parse", "--verify", "HEAD^{commit}"])?;
    if !head.bytes().all(|b| b.is_ascii_hexdigit()) || head.len() != 40 {
        return Err(format!(
            "git names the commit of {} as {head:?}, which is no commit",
            root.display()
        ));
    }
    let dirty = !git(root, &["status", "--porcelain", "--untracked-files=normal"])?.is_empty();
    let git_dir = PathBuf::from(git(
        root,
        &["rev-parse", "--path-format=absolute", "--git-dir"],
    )?);
    let common = PathBuf::from(git(
        root,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?);
    let mut watch = vec![
        git_dir.join("HEAD"),
        git_dir.join("index"),
        common.join("packed-refs"),
    ];
    let branch = git(root, &["rev-parse", "--symbolic-full-name", "HEAD"])?;
    if branch != "HEAD" {
        watch.push(common.join(branch));
    }
    watch.retain(|path| path.exists());
    let files = git(
        root,
        &[
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
        ],
    )?;
    let tops: BTreeSet<&str> = files
        .split('\0')
        .filter(|path| !path.is_empty())
        .filter_map(|path| path.split('/').next())
        .collect();
    watch.extend(tops.into_iter().map(|top| root.join(top)));
    Ok(Described {
        head: Some(head),
        dirty,
        watch,
    })
}

fn git(root: &Path, args: &[&str]) -> Result<String, String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .map_err(|e| format!("cannot run git in {}: {e}", root.display()))?;
    if !out.status.success() {
        return Err(format!(
            "git {} in {}: {}",
            args.join(" "),
            root.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    String::from_utf8(out.stdout)
        .map(|text| text.trim().to_owned())
        .map_err(|_| {
            format!(
                "git {} in {} printed what is not UTF-8",
                args.join(" "),
                root.display()
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "-c",
                "init.defaultBranch=main",
            ])
            .args(args)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    /// A repository of one committed file, and its commit.
    fn repository() -> (tempfile::TempDir, String) {
        let dir = tempfile::tempdir().unwrap();
        run(dir.path(), &["init", "-q"]);
        std::fs::write(dir.path().join("file"), "one\n").unwrap();
        run(dir.path(), &["add", "file"]);
        run(dir.path(), &["commit", "-q", "-m", "one"]);
        let head = run(dir.path(), &["rev-parse", "HEAD"]);
        (dir, head)
    }

    #[test]
    fn a_clean_checkout_names_its_commit() {
        let (dir, head) = repository();
        let commit = commit_of(dir.path(), None).unwrap();
        assert_eq!(commit.named, Some(head));
        // A new commit, a staged change or an edit to a tracked file builds again.
        let git = dir.path().join(".git");
        for watched in [
            git.join("HEAD"),
            git.join("index"),
            git.join("refs/heads/main"),
            dir.path().join("file"),
        ] {
            assert!(
                commit.watch.contains(&watched),
                "{} is not watched: {:?}",
                watched.display(),
                commit.watch
            );
        }
    }

    #[test]
    fn a_checkout_with_changes_names_no_commit() {
        let (dir, _) = repository();
        std::fs::write(dir.path().join("file"), "two\n").unwrap();
        assert_eq!(commit_of(dir.path(), None).unwrap().named, None);
        std::fs::write(dir.path().join("file"), "one\n").unwrap();
        std::fs::write(dir.path().join("new"), "untracked\n").unwrap();
        assert_eq!(commit_of(dir.path(), None).unwrap().named, None);
    }

    #[test]
    fn a_tree_without_git_metadata_is_named_only_by_the_given_commit() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(commit_of(dir.path(), None).unwrap().named, None);
        let given = "0123456789abcdef0123456789abcdef01234567";
        assert_eq!(
            commit_of(dir.path(), Some(given)).unwrap().named.as_deref(),
            Some(given)
        );
    }

    #[test]
    fn the_given_commit_must_be_the_checkouts() {
        let (dir, head) = repository();
        assert_eq!(
            commit_of(dir.path(), Some(&head)).unwrap().named,
            Some(head.clone())
        );
        let other = "0123456789abcdef0123456789abcdef01234567";
        let refused = commit_of(dir.path(), Some(other)).err().unwrap();
        assert!(
            refused.contains(other) && refused.contains(&head),
            "{refused}"
        );
        std::fs::write(dir.path().join("file"), "two\n").unwrap();
        let refused = commit_of(dir.path(), Some(&head)).err().unwrap();
        assert!(refused.contains("holds changes"), "{refused}");
    }

    #[test]
    fn the_given_commit_is_forty_lower_case_hexadecimal_digits() {
        let dir = tempfile::tempdir().unwrap();
        for given in [
            "abc",
            "0123456789ABCDEF0123456789ABCDEF01234567",
            "g123456789abcdef0123456789abcdef01234567",
        ] {
            let refused = commit_of(dir.path(), Some(given)).err().unwrap();
            assert!(refused.contains(SOURCE_COMMIT), "{refused}");
        }
    }

    fn line(pairs: &[(&str, &str)]) -> Result<Option<ReleaseLine>, String> {
        let pairs: Vec<(String, String)> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        release_line(&|name| {
            pairs
                .iter()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.clone())
        })
    }

    #[test]
    fn a_build_given_no_channel_follows_no_release_line() {
        assert_eq!(line(&[]).unwrap(), None);
    }

    #[test]
    fn a_release_line_is_all_three() {
        let full = [
            (CHANNEL, "release"),
            (REGISTRY, "https://releases.example"),
            (ENVIRONMENT, "staging"),
        ];
        assert_eq!(
            line(&full).unwrap(),
            Some(ReleaseLine {
                channel: "release".into(),
                registry: "https://releases.example".into(),
                environment: "staging".into()
            })
        );
        for left_out in 0..full.len() {
            let given: Vec<(&str, &str)> = full
                .iter()
                .enumerate()
                .filter(|(i, _)| *i != left_out)
                .map(|(_, pair)| *pair)
                .collect();
            let refused = line(&given).err().unwrap();
            assert!(refused.contains(full[left_out].0), "{refused}");
        }
    }

    #[test]
    fn each_part_of_a_release_line_is_as_a_release_has_it() {
        let with = |channel, registry, environment| {
            line(&[
                (CHANNEL, channel),
                (REGISTRY, registry),
                (ENVIRONMENT, environment),
            ])
        };
        assert!(
            with("beta", "https://r.example", "prod")
                .err()
                .unwrap()
                .contains(CHANNEL)
        );
        for registry in [
            "http://r.example",
            "https://r.example/",
            "https://r.ex ample",
            "https://r\".example",
        ] {
            assert!(
                with("release", registry, "prod")
                    .err()
                    .unwrap()
                    .contains(REGISTRY),
                "{registry}"
            );
        }
        assert!(
            with("nightly", "https://r.example", "dev")
                .err()
                .unwrap()
                .contains(ENVIRONMENT)
        );
    }
}
