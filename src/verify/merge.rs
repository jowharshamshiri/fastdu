//! Applying a directory's fresh reading to the tree.

use std::collections::HashMap;

use crate::model::{Attach, Ext, Flags, NewNode, NodeId, Tree};
use crate::scan::Item;
use crate::sys::Meta;

/// What a merge changed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Merged {
    /// Entries were added, removed or replaced (the listing must be
    /// rebuilt), as opposed to only sizes changing.
    pub structure: bool,
    /// Any size, flag or entry differs from what the tree had.
    pub changed: bool,
    /// The directory's stamp changed (and with it what a cache of the
    /// tree would record), even if nothing else did.
    pub restamped: bool,
}

fn new_node(item: Item, verified: bool) -> NewNode {
    NewNode {
        name: item.name,
        flags: item.flags,
        size: item.size,
        asize: item.asize,
        ino: item.ino,
        dev: item.dev,
        ext: item.ext,
        stamp: item.stamp,
        verified,
    }
}

/// Pairs the entries of a fresh listing with the directory's children.
/// The listing of an unchanged directory comes in the order the tree has
/// its children, so entries are matched by position first; names are
/// hashed only after that fails.
struct Matcher {
    /// The children in listing order; `None` once matched.
    order: Vec<Option<NodeId>>,
    /// Position of the child expected next.
    next: usize,
    /// Positions of the unmatched children by name, once needed.
    by_name: Option<HashMap<Box<[u8]>, usize>>,
}

impl Matcher {
    fn new(tree: &Tree, dir: NodeId) -> Matcher {
        // The tree lists the most recently added child first.
        let mut order: Vec<Option<NodeId>> = tree.children(dir).map(Some).collect();
        order.reverse();
        Matcher {
            order,
            next: 0,
            by_name: None,
        }
    }

    /// The child named `name`, if it has not been matched yet.
    fn take(&mut self, tree: &Tree, name: &[u8]) -> Option<NodeId> {
        if let Some(&Some(id)) = self.order.get(self.next)
            && tree[id].name() == name
        {
            self.order[self.next] = None;
            self.next += 1;
            if let Some(map) = &mut self.by_name {
                map.remove(name);
            }
            return Some(id);
        }
        if self.by_name.is_none() {
            let map = self
                .order
                .iter()
                .enumerate()
                .filter_map(|(i, n)| n.map(|id| (tree[id].name().into(), i)))
                .collect();
            self.by_name = Some(map);
        }
        let i = self.by_name.as_mut().expect("just built").remove(name)?;
        Some(
            self.order[i]
                .take()
                .expect("unmatched children are in the map"),
        )
    }

    /// The children no entry matched.
    fn unmatched(self) -> impl Iterator<Item = NodeId> {
        self.order.into_iter().flatten()
    }
}

/// Whether the tree's view of an item matches a new reading of it.
fn same(tree: &Tree, id: NodeId, item: &Item) -> bool {
    let node = &tree[id];
    let (size, asize) = tree.own_sizes(id);
    node.flags() & Flags::ITEM == item.flags
        && size == item.size
        && asize == item.asize
        && node.ino() == item.ino
        && node.dev() == item.dev
        && tree.ext(id).copied() == item.ext.filter(|_| tree.is_extended())
}

/// Replaces the contents of directory `dir` with a fresh reading: entries
/// are matched by name; an entry whose type, identity or exclusion changed
/// is replaced (its subtree discarded), others are updated in place and
/// keep their contents. New directories start unverified. `dir` itself is
/// updated from `meta` and marked verified.
pub fn merge(
    tree: &mut Tree,
    dir: NodeId,
    meta: &Meta,
    incomplete: bool,
    entries: Vec<(Item, bool)>,
) -> Merged {
    let mut merged = Merged::default();
    let mut existing = Matcher::new(tree, dir);

    let mut own = Item::blank(tree[dir].name().into());
    own.flags = Flags::DIR;
    if incomplete {
        own.flags.insert(Flags::ERR);
    }
    own.size = meta.blocks.saturating_mul(512);
    own.asize = meta.size;
    own.ino = meta.ino;
    own.dev = meta.dev;
    own.stamp = Some(meta.stamp());
    own.ext = Some(Ext {
        mtime: u64::try_from(meta.mtime).unwrap_or(0),
        uid: meta.uid,
        gid: meta.gid,
        mode: meta.mode,
    });
    merged.changed = !same(tree, dir, &own);
    merged.restamped = tree.stamp(dir) != own.stamp;
    if merged.changed || merged.restamped {
        tree.update_dir(dir, new_node(own, true));
    }

    for (item, descend) in entries {
        let fresh_dir = item.flags.contains(Flags::DIR);
        match existing.take(tree, &item.name) {
            Some(id) => {
                let node = &tree[id];
                let was_dir = node.is_dir();
                let identity = node.ino() == item.ino && node.dev() == item.dev;
                let walkable = node.flags().is_walkable_dir();
                if was_dir && fresh_dir && identity && walkable == descend {
                    if !same(tree, id, &item) {
                        merged.changed = true;
                        tree.update_dir(id, new_node(item, false));
                    }
                } else if !was_dir && !fresh_dir {
                    if !same(tree, id, &item) {
                        merged.changed = true;
                        // A change of hard link identity puts a new node
                        // in its place.
                        merged.structure |= tree.update_leaf(id, new_node(item, false)) != id;
                    }
                } else {
                    merged.changed = true;
                    merged.structure = true;
                    let selected = tree[id].flags().contains(Flags::SELECTED);
                    tree.remove_subtree(id);
                    let new = tree.insert(Attach::Child(dir), new_node(item, false));
                    tree.set_selected(new, selected);
                }
            }
            None => {
                merged.changed = true;
                merged.structure = true;
                tree.insert(Attach::Child(dir), new_node(item, false));
            }
        }
    }
    for gone in existing.unmatched() {
        merged.changed = true;
        merged.structure = true;
        tree.remove_subtree(gone);
    }
    tree.set_verified(dir, true);
    merged
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::build::TreeBuilder;
    use crate::scan::{DirRead, DirReader, ScanOptions};
    use std::fs;
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

    fn opts() -> ScanOptions {
        ScanOptions {
            threads: std::num::NonZeroUsize::new(2).unwrap(),
            ..ScanOptions::default()
        }
    }

    /// Scans `p` and loads the result as an unverified (cached) tree.
    fn cached_tree(p: &Path) -> Tree {
        let (fresh, _) = crate::build::collect(true, |c, o| crate::scan::scan(p, &opts(), c, o));
        let root = fresh.root().unwrap();
        let data = crate::cache::format::encode_tree(
            &fresh,
            root,
            Vec::new(),
            crate::cache::format::HeaderMeta {
                fingerprint: 0,
                created: 0,
                history: None,
            },
        )
        .unwrap();
        let mut tree = Tree::new(true);
        let mut builder = TreeBuilder::cached();
        struct Into<'a>(&'a mut Tree, &'a mut TreeBuilder);
        impl crate::scan::Output for Into<'_> {
            fn item(&mut self, item: Item) -> std::io::Result<()> {
                self.1.item(self.0, item);
                Ok(())
            }
            fn leave(&mut self) -> std::io::Result<()> {
                self.1.leave();
                Ok(())
            }
            fn progress(&mut self, _: &[u8], _: Option<&[u8]>) {}
            fn flush(&mut self, _: &[u8], _: Option<&[u8]>) {}
        }
        let outcome = crate::cache::format::import(
            &data[..],
            b"-",
            &crate::scan::Cancel::new(),
            &mut Into(&mut tree, &mut builder),
        );
        assert_eq!(outcome, crate::scan::Outcome::Complete);
        builder.finish(&mut tree, true).unwrap();
        tree
    }

    /// Verifies every directory, parents before children, like a full pass.
    fn verify_all(tree: &mut Tree, root_dev: u64) -> Vec<Merged> {
        let reader = DirReader::new(opts(), root_dev, crate::scan::Cancel::new());
        let mut results = Vec::new();
        let mut queue = vec![tree.root().unwrap()];
        while let Some(id) = queue.pop() {
            if !tree.contains(id) || !tree[id].flags().is_walkable_dir() {
                continue;
            }
            match reader.read(&tree.path_of(id)) {
                DirRead::Read {
                    meta,
                    incomplete,
                    entries,
                } => results.push(merge(tree, id, &meta, incomplete, entries)),
                other => panic!("unexpected {:?}", matches!(other, DirRead::Excluded)),
            }
            queue.extend(tree.children(id).filter(|&c| tree[c].is_dir()));
        }
        results
    }

    fn describe(t: &Tree) -> Vec<String> {
        let mut out = Vec::new();
        let mut stack = vec![t.root().unwrap()];
        while let Some(id) = stack.pop() {
            stack.extend(t.children(id));
            let n = &t[id];
            out.push(format!(
                "{} {:?} {} {} {} {} {:?}",
                String::from_utf8_lossy(&t.path_of(id)),
                n.flags() & Flags::ITEM,
                n.size(),
                n.asize(),
                n.items(),
                n.ino(),
                t.ext(id).map(|e| (e.uid, e.mode))
            ));
        }
        out.sort();
        out
    }

    fn fresh_scan(p: &Path) -> Tree {
        crate::build::collect(true, |c, o| crate::scan::scan(p, &opts(), c, o)).0
    }

    #[test]
    fn verifying_an_unchanged_tree_changes_nothing_and_makes_it_current() {
        let d = tempfile::tempdir().unwrap();
        fs::create_dir_all(d.path().join("a/b")).unwrap();
        fs::write(d.path().join("a/b/f"), vec![0u8; 5000]).unwrap();
        fs::write(d.path().join("g"), b"g").unwrap();
        let mut tree = cached_tree(d.path());
        let root = tree.root().unwrap();
        assert_eq!(tree[root].pending(), 3);
        let dev = tree[root].dev();
        let results = verify_all(&mut tree, dev);
        assert!(
            results.iter().all(|m| *m == Merged::default()),
            "{results:?}"
        );
        assert_eq!(tree[root].pending(), 0);
        assert!(tree.is_current(root));
        assert_eq!(describe(&tree), describe(&fresh_scan(d.path())));
    }

    #[test]
    fn changes_between_runs_are_found() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path();
        fs::create_dir_all(p.join("a/b")).unwrap();
        fs::write(p.join("a/grows"), vec![0u8; 100]).unwrap();
        fs::write(p.join("a/b/old"), b"o").unwrap();
        fs::create_dir(p.join("becomes_file")).unwrap();
        fs::write(p.join("becomes_file/inside"), b"i").unwrap();
        fs::write(p.join("shared"), vec![0u8; 9000]).unwrap();
        let mut tree = cached_tree(p);

        // A file grows in place: its directory's times do not change.
        let stamp_before = fs::metadata(p.join("a")).unwrap();
        fs::OpenOptions::new()
            .append(true)
            .open(p.join("a/grows"))
            .unwrap()
            .write_all(&vec![1u8; 300_000])
            .unwrap();
        assert_eq!(
            fs::metadata(p.join("a")).unwrap().modified().unwrap(),
            stamp_before.modified().unwrap()
        );
        fs::remove_file(p.join("a/b/old")).unwrap();
        fs::write(p.join("a/b/new"), vec![0u8; 7000]).unwrap();
        fs::remove_dir_all(p.join("becomes_file")).unwrap();
        fs::write(p.join("becomes_file"), b"now a file").unwrap();
        fs::hard_link(p.join("shared"), p.join("a/shared2")).unwrap();

        let dev = tree[tree.root().unwrap()].dev();
        let results = verify_all(&mut tree, dev);
        assert!(results.iter().any(|m| m.structure));
        assert_eq!(describe(&tree), describe(&fresh_scan(p)));
        let root = tree.root().unwrap();
        assert_eq!(
            tree[root].size(),
            fresh_scan(p)[fresh_scan(p).root().unwrap()].size()
        );
    }

    use std::io::Write as _;

    #[test]
    fn excluded_and_vanished_directories_defer_to_their_parent() {
        let d = tempfile::tempdir().unwrap();
        fs::create_dir_all(d.path().join("cache")).unwrap();
        let opts = ScanOptions {
            exclude_caches: true,
            ..opts()
        };
        let meta = fs::metadata(d.path()).unwrap();
        use std::os::unix::fs::MetadataExt;
        let reader = DirReader::new(opts, meta.dev(), crate::scan::Cancel::new());
        let cache = d.path().join("cache");
        assert!(matches!(
            reader.read(cache.as_os_str().as_bytes()),
            DirRead::Read { .. }
        ));
        fs::write(
            cache.join("CACHEDIR.TAG"),
            b"Signature: 8a477f597d28d172789f06886806bc55",
        )
        .unwrap();
        assert!(matches!(
            reader.read(cache.as_os_str().as_bytes()),
            DirRead::Excluded
        ));
        let gone = d.path().join("gone");
        assert!(matches!(
            reader.read(gone.as_os_str().as_bytes()),
            DirRead::Unavailable(_)
        ));
    }
}
