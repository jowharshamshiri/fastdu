//! Builds a [`Tree`] from the items of a scan or import.

use std::io;

use crate::model::{Attach, NewNode, NodeId, Tree};
use crate::scan::{Flow, Host, Item, Outcome, Progress};

/// Turns a depth-first item stream into tree nodes.
///
/// When replacing an existing directory (refresh), the new subtree is built
/// detached under the original's parent and swapped in by [`finish`] only if
/// the scan completed.
///
/// [`finish`]: TreeBuilder::finish
#[derive(Debug)]
pub struct TreeBuilder {
    extended: bool,
    replacing: Option<NodeId>,
    root: Option<NodeId>,
    stack: Vec<NodeId>,
}

impl TreeBuilder {
    /// Builds the root of an empty tree.
    pub fn new(extended: bool) -> TreeBuilder {
        TreeBuilder {
            extended,
            replacing: None,
            root: None,
            stack: Vec::new(),
        }
    }

    /// Builds a replacement for the directory `orig`.
    pub fn replacing(orig: NodeId, extended: bool) -> TreeBuilder {
        TreeBuilder {
            replacing: Some(orig),
            ..TreeBuilder::new(extended)
        }
    }

    pub fn root(&self) -> Option<NodeId> {
        self.root
    }

    pub fn item(&mut self, tree: &mut Tree, item: &Item<'_>) -> NodeId {
        let (attach, name) = match (self.root, self.replacing) {
            (None, None) => (Attach::Root, item.name.to_vec()),
            // The replacement keeps the original's name; the scanned path may
            // be spelled differently after resolving symlinks.
            (None, Some(orig)) => (
                Attach::Detached {
                    under: tree[orig].parent(),
                },
                tree[orig].name().to_vec(),
            ),
            (Some(_), _) => (
                Attach::Child(*self.stack.last().expect("item after the root was closed")),
                item.name.to_vec(),
            ),
        };
        let id = tree.insert(
            attach,
            NewNode {
                name,
                flags: item.flags,
                size: item.size,
                asize: item.asize,
                ino: item.ino,
                dev: item.dev,
                ext: if self.extended { item.ext } else { None },
            },
        );
        if self.root.is_none() {
            self.root = Some(id);
        }
        if tree[id].is_dir() {
            self.stack.push(id);
        }
        id
    }

    pub fn leave(&mut self) {
        self.stack.pop().expect("leave without an open directory");
    }

    /// Number of items below the root and the root's disk usage so far.
    pub fn progress(&self, tree: &Tree) -> (u64, u64) {
        self.root
            .map_or((0, 0), |r| (tree[r].items(), tree[r].size()))
    }

    /// Completes the build. On success returns the new root (which has taken
    /// the original's place when replacing); otherwise removes whatever was
    /// built and returns `None`.
    pub fn finish(self, tree: &mut Tree, success: bool) -> Option<NodeId> {
        let root = self.root?;
        if !success {
            tree.remove_subtree(root);
            return None;
        }
        assert!(
            self.stack.is_empty(),
            "scan completed with open directories"
        );
        if let Some(orig) = self.replacing {
            tree.commit_replacement(orig, root);
        }
        Some(root)
    }
}

/// Runs a producer without any user interface and returns the resulting
/// tree. The tree is empty unless the producer completed.
pub fn build(
    extended: bool,
    produce: impl FnOnce(&mut dyn Host) -> io::Result<Outcome>,
) -> io::Result<(Tree, Outcome)> {
    struct Plain {
        tree: Tree,
        builder: TreeBuilder,
    }
    impl Host for Plain {
        fn item(&mut self, item: &Item<'_>) -> io::Result<()> {
            self.builder.item(&mut self.tree, item);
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
    let mut host = Plain {
        tree: Tree::new(),
        builder: TreeBuilder::new(extended),
    };
    let outcome = produce(&mut host)?;
    let Plain { mut tree, builder } = host;
    builder.finish(&mut tree, outcome == Outcome::Complete);
    Ok((tree, outcome))
}
