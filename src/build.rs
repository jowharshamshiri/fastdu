//! Builds a [`Tree`] from the item stream of a scan or import.

use crate::model::{Attach, NewNode, NodeId, Tree};
use crate::scan::{Cancel, Event, Item, Outcome, Output};

/// Turns a depth-first item stream into tree nodes.
#[derive(Debug)]
pub struct TreeBuilder {
    root: Option<NodeId>,
    stack: Vec<NodeId>,
    /// Whether the items are current (a scan) rather than remembered (a
    /// cache).
    verified: bool,
}

impl Default for TreeBuilder {
    fn default() -> TreeBuilder {
        TreeBuilder::new()
    }
}

impl TreeBuilder {
    /// Builds the root of an empty tree from a scan or import.
    pub fn new() -> TreeBuilder {
        TreeBuilder {
            root: None,
            stack: Vec::new(),
            verified: true,
        }
    }

    /// Builds the root of an empty tree from a cache: every directory is
    /// unverified until it has been read again.
    pub fn cached() -> TreeBuilder {
        TreeBuilder {
            verified: false,
            ..TreeBuilder::new()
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
        let attach = match self.root {
            None => Attach::Root,
            Some(_) => Attach::Child(*self.stack.last().expect("item after the root was closed")),
        };
        let id = tree.insert(
            attach,
            NewNode {
                name: item.name,
                flags: item.flags,
                size: item.size,
                asize: item.asize,
                ino: item.ino,
                dev: item.dev,
                ext: item.ext,
                stamp: item.stamp,
                verified: self.verified,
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

    /// Completes the build. On success returns the root; otherwise removes
    /// whatever was built and returns `None`.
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
