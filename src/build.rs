//! Builds a [`Tree`] from the item stream of a scan or import.

use crate::model::{Attach, NewNode, NodeId, Tree};
use crate::scan::{Cancel, Event, Item, Outcome, Output};

/// Turns a depth-first item stream into tree nodes.
///
/// When replacing an existing directory (refresh), the new subtree is built
/// detached under the original's parent and swapped in by [`finish`] only if
/// the scan completed.
///
/// [`finish`]: TreeBuilder::finish
#[derive(Debug, Default)]
pub struct TreeBuilder {
    replacing: Option<NodeId>,
    root: Option<NodeId>,
    stack: Vec<NodeId>,
}

impl TreeBuilder {
    /// Builds the root of an empty tree.
    pub fn new() -> TreeBuilder {
        TreeBuilder::default()
    }

    /// Builds a replacement for the directory `orig`.
    pub fn replacing(orig: NodeId) -> TreeBuilder {
        TreeBuilder {
            replacing: Some(orig),
            ..TreeBuilder::default()
        }
    }

    /// The top-level node built so far.
    pub fn root(&self) -> Option<NodeId> {
        self.root
    }

    pub fn apply(&mut self, tree: &mut Tree, event: Event) {
        match event {
            Event::Item(item) => {
                self.item(tree, item);
            }
            Event::Leave => self.leave(),
        }
    }

    pub fn item(&mut self, tree: &mut Tree, item: Item) -> NodeId {
        let (attach, name) = match (self.root, self.replacing) {
            (None, None) => (Attach::Root, item.name),
            // The replacement keeps the original's name; the scanned path may
            // be spelled differently after resolving symlinks.
            (None, Some(orig)) => (
                Attach::Detached {
                    under: tree[orig].parent(),
                },
                tree[orig].name().into(),
            ),
            (Some(_), _) => (
                Attach::Child(*self.stack.last().expect("item after the root was closed")),
                item.name,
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
                ext: item.ext,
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

/// Runs a producer on the current thread without any user interface and
/// returns the resulting tree, which is empty unless the producer completed.
pub fn collect(
    extended: bool,
    produce: impl FnOnce(&Cancel, &mut dyn Output) -> Outcome,
) -> (Tree, Outcome) {
    struct Direct {
        tree: Tree,
        builder: TreeBuilder,
    }
    impl Output for Direct {
        fn item(&mut self, item: Item) -> std::io::Result<()> {
            self.builder.item(&mut self.tree, item);
            Ok(())
        }
        fn leave(&mut self) -> std::io::Result<()> {
            self.builder.leave();
            Ok(())
        }
        fn progress(&mut self, _: &[u8], _: Option<&[u8]>) {}
        fn flush(&mut self, _: &[u8], _: Option<&[u8]>) {}
    }
    let mut out = Direct {
        tree: Tree::new(extended),
        builder: TreeBuilder::new(),
    };
    let outcome = produce(&Cancel::new(), &mut out);
    let Direct { mut tree, builder } = out;
    builder.finish(&mut tree, outcome == Outcome::Complete);
    (tree, outcome)
}
