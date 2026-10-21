//! Bringing cached data up to date: reading directories again, in the
//! order that matters to the user, and applying what changed.
//!
//! The [`Verifier`] lives on the interface thread next to the tree. It
//! picks the directories to read next from what is on screen (see
//! [`pick`]), hands them to a pool of reader threads, and merges the
//! results into the tree. Once everything is current it keeps re-reading
//! the tree in the background, slowly, so changes nobody reported still
//! show up.

pub mod merge;
pub mod pool;
pub mod probe;

use std::collections::{HashSet, VecDeque};
use std::io;
use std::time::{Duration, Instant};

use crate::model::{Flags, NewNode, NodeId, NodeRef, Tree};
use crate::scan::{Cancel, DirRead, DirReader, ScanOptions};
use pool::{Pool, Request, Response};
use probe::{Entries, Probe, ProbeMsg};

/// What the user is looking at.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Focus {
    /// The directory being browsed.
    pub dir: NodeId,
    /// The directories among the rows on screen, top to bottom.
    pub visible: Vec<NodeId>,
}

/// Directories handed to the reader threads at a time, per thread. Small
/// enough that a change of focus takes effect almost at once, large enough
/// to keep the threads busy between two turns of the interface loop.
const IN_FLIGHT_PER_THREAD: usize = 16;

/// How many directories are planned ahead from one focus; planning walks
/// the tree, so it is not redone for every directory.
const PLAN_SIZE: usize = 4096;

/// Pause between two background passes over the whole tree.
const REFRESH_PAUSE: Duration = Duration::from_secs(60);

/// Background passes read one directory at a time, at most one per
/// interval, so an idle browser costs next to nothing.
const REFRESH_STEP: Duration = Duration::from_millis(5);

/// How long one call to [`Verifier::collect`] may spend merging results,
/// so the engine soon looks at its commands again.
const COLLECT_BUDGET: Duration = Duration::from_millis(10);

/// How long one call to [`Verifier::pump`] may spend collecting the
/// directories for the stamp probe.
const PROBE_COLLECT_STEP: Duration = Duration::from_millis(5);

fn needs_reading(tree: &Tree, id: NodeId) -> bool {
    let f = tree[id].flags();
    f.is_walkable_dir() && !f.contains(Flags::VERIFIED)
}

/// Collects unverified directories of the subtree at `start` into `out`
/// (up to `k` in total), depth first and largest subtree first.
fn collect_subtree(
    tree: &Tree,
    start: NodeId,
    skip: &dyn Fn(NodeId) -> bool,
    seen: &mut HashSet<NodeId>,
    out: &mut Vec<NodeId>,
    k: usize,
) {
    let mut stack = vec![start];
    while let Some(id) = stack.pop() {
        if out.len() >= k {
            return;
        }
        if tree[id].pending() == 0 {
            continue;
        }
        if needs_reading(tree, id) && !skip(id) && seen.insert(id) {
            out.push(id);
        }
        let mut children: Vec<NodeId> = tree
            .children(id)
            .filter(|&c| tree[c].flags().is_walkable_dir() && tree[c].pending() > 0)
            .collect();
        // The largest ends up on top of the stack.
        children.sort_by_key(|&c| tree[c].size());
        stack.extend(children);
    }
}

/// The next directories to read, at most `k`, in this order: the
/// directory on screen, the subtrees of the rows on screen (top to bottom),
/// directories known to have changed, the rest of the directory on screen
/// (largest first), then its ancestors and their other subtrees.
/// Directories for which `skip` is true are left out.
pub fn pick(
    tree: &Tree,
    focus: &Focus,
    changed: &[NodeId],
    skip: &dyn Fn(NodeId) -> bool,
    k: usize,
) -> Vec<NodeId> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    if needs_reading(tree, focus.dir) && !skip(focus.dir) && seen.insert(focus.dir) {
        out.push(focus.dir);
    }
    for &row in &focus.visible {
        collect_subtree(tree, row, skip, &mut seen, &mut out, k);
    }
    for &c in changed {
        if out.len() < k && needs_reading(tree, c) && !skip(c) && seen.insert(c) {
            out.push(c);
        }
    }
    collect_subtree(tree, focus.dir, skip, &mut seen, &mut out, k);
    let mut cur = focus.dir;
    while let Some(parent) = tree[cur].parent() {
        if out.len() >= k {
            break;
        }
        collect_subtree(tree, parent, skip, &mut seen, &mut out, k);
        cur = parent;
    }
    out.truncate(k);
    out
}

/// What applying results did to the tree.
#[derive(Debug, Default)]
pub struct Collected {
    /// Directories whose entries were added, removed or replaced; listings
    /// of them refer to nodes that may be gone.
    pub structure: Vec<NodeId>,
    /// Anything in the tree changed (sizes, flags or entries).
    pub updated: bool,
    /// The top-level directory itself can no longer be read.
    pub root_lost: Option<io::Error>,
}

/// Background re-reading once everything is current.
struct Refresh {
    /// Directories still to read in this pass, the next one last.
    queue: Vec<NodeRef>,
    /// When the next pass starts.
    next_pass: Instant,
    /// When the next directory of this pass may be read.
    next_step: Instant,
}

pub struct Verifier {
    pool: Pool,
    probe: Option<Probe>,
    /// The directories for the probe, while they are being collected.
    probe_entries: Option<Entries>,
    /// Results received but not applied yet.
    ready: VecDeque<Response>,
    in_flight: HashSet<NodeRef>,
    /// Directories in flight whose reading may predate a change reported
    /// since; their results are dropped and they are read again.
    void: HashSet<NodeRef>,
    max_in_flight: usize,
    /// Directories that could not be read on their own; their parent's
    /// reading decides what they are, so they wait for it.
    deferred: HashSet<NodeRef>,
    /// Directories known to have changed, in the order they were reported.
    changed: Vec<NodeRef>,
    /// The directories to read next, in order.
    plan: VecDeque<NodeRef>,
    /// The focus `plan` was made for; `None` when it must be made again.
    planned_for: Option<Focus>,
    refresh: Refresh,
    /// The tree changed since [`Verifier::take_dirty`] was last called.
    dirty: bool,
    /// Directories reported changed, while a history of changes is being
    /// replayed (see [`Verifier::trust_unreported`]).
    reported: Option<HashSet<NodeRef>>,
    /// The directory whose reading was applied last.
    last_read: Option<NodeRef>,
}

impl Verifier {
    /// Starts keeping the tree current. It must have been produced by
    /// scanning with `opts` (now or in an earlier run). With `probe`,
    /// every directory is first checked for a changed stamp, so changed
    /// directories are read early.
    pub fn start(tree: &Tree, opts: &ScanOptions, probe: bool) -> io::Result<Verifier> {
        let root = tree.root().expect("verifying an empty tree");
        let threads = opts.threads.get();
        let cancel = Cancel::new();
        let reader = DirReader::new(opts.clone(), tree[root].dev(), cancel.clone());
        let pool = Pool::spawn(threads, reader, cancel)?;
        let (probe, probe_entries) = if probe {
            (Some(Probe::spawn()?), Some(Entries::new(tree, root)))
        } else {
            (None, None)
        };
        let now = Instant::now();
        Ok(Verifier {
            pool,
            probe,
            probe_entries,
            ready: VecDeque::new(),
            in_flight: HashSet::new(),
            void: HashSet::new(),
            max_in_flight: threads * IN_FLIGHT_PER_THREAD,
            deferred: HashSet::new(),
            changed: Vec::new(),
            plan: VecDeque::new(),
            planned_for: None,
            refresh: Refresh {
                queue: Vec::new(),
                next_pass: now + REFRESH_PAUSE,
                next_step: now,
            },
            dirty: false,
            reported: None,
            last_read: None,
        })
    }

    /// Directories of the tree still to be verified.
    pub fn pending(tree: &Tree) -> u32 {
        tree.root().map_or(0, |r| tree[r].pending())
    }

    /// Returns whether the tree changed since the last call.
    pub fn take_dirty(&mut self) -> bool {
        std::mem::take(&mut self.dirty)
    }

    fn unverify(&mut self, tree: &mut Tree, id: NodeId) {
        tree.set_verified(id, false);
        let r = tree.node_ref(id);
        if let Some(reported) = &mut self.reported {
            reported.insert(r);
        }
        if self.in_flight.contains(&r) {
            self.void.insert(r);
        }
    }

    /// Something changed in directory `dir`: read it again soon.
    pub fn mark_changed(&mut self, tree: &mut Tree, dir: NodeId) {
        if tree[dir].flags().is_walkable_dir() {
            self.unverify(tree, dir);
            self.changed.push(tree.node_ref(dir));
            self.planned_for = None;
        }
    }

    /// Anything below `dir` may have changed: read the whole subtree again.
    pub fn mark_subtree(&mut self, tree: &mut Tree, dir: NodeId) {
        let mut stack = vec![dir];
        while let Some(id) = stack.pop() {
            if tree[id].flags().is_walkable_dir() {
                self.unverify(tree, id);
                stack.extend(tree.children(id).filter(|&c| tree[c].is_dir()));
            }
        }
        self.planned_for = None;
    }

    /// The system's history of changes since the data was produced is
    /// about to be reported (through [`Verifier::mark_changed`] and
    /// [`Verifier::mark_subtree`]); see [`Verifier::trust_unreported`].
    pub fn track_reports(&mut self) {
        self.reported = Some(HashSet::new());
    }

    /// The history of changes has been reported completely: directories it
    /// did not report are as the data says.
    pub fn trust_unreported(&mut self, tree: &mut Tree) {
        let Some(reported) = self.reported.take() else {
            return;
        };
        let Some(root) = tree.root() else {
            return;
        };
        let mut trusted = Vec::new();
        let mut stack = vec![root];
        while let Some(id) = stack.pop() {
            if tree[id].pending() == 0 {
                continue;
            }
            let r = tree.node_ref(id);
            // Directories that could not be read wait for their parent.
            if needs_reading(tree, id) && !reported.contains(&r) && !self.deferred.contains(&r) {
                trusted.push(id);
            }
            stack.extend(
                tree.children(id)
                    .filter(|&c| tree[c].flags().is_walkable_dir()),
            );
        }
        for id in trusted {
            tree.set_verified(id, true);
        }
        self.planned_for = None;
    }

    /// The directory whose reading was applied last, if it is still in the
    /// tree.
    pub fn last_read(&self, tree: &Tree) -> Option<NodeId> {
        self.last_read.and_then(|r| tree.resolve(r))
    }

    /// Whether directories are being read.
    pub fn reading(&self) -> bool {
        !self.in_flight.is_empty() || !self.ready.is_empty()
    }

    /// Waits at most `timeout` for a result; returns whether one is ready.
    pub fn wait(&mut self, timeout: Duration) -> bool {
        if self.ready.is_empty()
            && let Some(r) = self.pool.recv_timeout(timeout)
        {
            self.ready.push_back(r);
        }
        !self.ready.is_empty()
    }

    /// While nothing is being read: how long until [`Verifier::pump`] has
    /// work again (the next background step).
    pub fn idle_time(&self, tree: &Tree) -> Duration {
        assert!(
            Verifier::pending(tree) == 0,
            "directories wait for verification but none is being read"
        );
        let next = if self.refresh.queue.is_empty() {
            self.refresh.next_pass
        } else {
            self.refresh.next_step
        };
        next.saturating_duration_since(Instant::now())
    }

    /// Hands out more work, following the focus (asked for only when
    /// needed).
    pub fn pump(&mut self, tree: &Tree, focus: impl FnOnce() -> Focus) {
        if let Some(entries) = &mut self.probe_entries
            && entries.step(tree, PROBE_COLLECT_STEP)
        {
            let entries = self.probe_entries.take().expect("collecting");
            self.probe
                .as_mut()
                .expect("entries are collected for the probe")
                .check(entries.into_list());
        }
        while let Some(msg) = self.probe.as_ref().and_then(Probe::try_recv) {
            match msg {
                ProbeMsg::Changed(nodes) => {
                    self.changed.extend(nodes);
                    self.planned_for = None;
                }
                ProbeMsg::Done => self.probe = None,
            }
        }
        self.changed
            .retain(|r| tree.resolve(*r).is_some_and(|id| needs_reading(tree, id)));
        self.deferred.retain(|r| tree.resolve(*r).is_some());

        if Verifier::pending(tree) == 0 {
            if self.in_flight.is_empty() {
                self.pump_refresh(tree);
            }
            return;
        }
        // Refills come in bulk, except when the threads ran dry.
        let room = self.max_in_flight - self.in_flight.len();
        if room < self.max_in_flight / 2 && !self.in_flight.is_empty() {
            return;
        }
        let focus = focus();
        if self.planned_for.as_ref() != Some(&focus) {
            self.replan(tree, &focus);
            self.planned_for = Some(focus.clone());
        }
        let mut batch = Vec::new();
        let mut replanned = false;
        while batch.len() < room {
            let Some(r) = self.plan.pop_front() else {
                if replanned {
                    break;
                }
                self.replan(tree, &focus);
                replanned = true;
                continue;
            };
            let Some(id) = tree.resolve(r) else {
                continue;
            };
            if needs_reading(tree, id)
                && !self.in_flight.contains(&r)
                && !self.deferred.contains(&r)
            {
                batch.push(self.request(tree, id));
            }
        }
        self.pool.submit(batch);
    }

    fn replan(&mut self, tree: &Tree, focus: &Focus) {
        let changed: Vec<NodeId> = self
            .changed
            .iter()
            .filter_map(|r| tree.resolve(*r))
            .collect();
        let in_flight = &self.in_flight;
        let deferred = &self.deferred;
        let skip = |id: NodeId| {
            let r = tree.node_ref(id);
            in_flight.contains(&r) || deferred.contains(&r)
        };
        self.plan = pick(tree, focus, &changed, &skip, PLAN_SIZE)
            .into_iter()
            .map(|id| tree.node_ref(id))
            .collect();
    }

    /// Fits the directories found by reading `dir` into the plan, without
    /// planning again (a scan finds new directories with nearly every
    /// reading): below the directory on screen they come first, largest
    /// first, continuing depth first like [`pick`]; elsewhere they come
    /// after what is planned.
    fn plan_children(&mut self, tree: &Tree, dir: NodeId) {
        // Without a plan for the current focus, the next pump plans anew.
        let Some(focus) = &self.planned_for else {
            return;
        };
        let mut found: Vec<NodeId> = tree
            .children(dir)
            .filter(|&c| needs_reading(tree, c))
            .collect();
        found.sort_by_key(|&c| std::cmp::Reverse(tree[c].size()));
        let in_focus =
            std::iter::successors(Some(dir), |&d| tree[d].parent()).any(|d| d == focus.dir);
        if in_focus {
            for &c in found.iter().rev() {
                self.plan.push_front(tree.node_ref(c));
            }
        } else {
            self.plan
                .extend(found.into_iter().map(|c| tree.node_ref(c)));
        }
    }

    /// A request to read `id`, which counts as in flight from now on.
    fn request(&mut self, tree: &Tree, id: NodeId) -> Request {
        let node = tree.node_ref(id);
        self.in_flight.insert(node);
        Request {
            node,
            path: tree.path_of(id),
        }
    }

    /// One step of the background pass, when it is due.
    fn pump_refresh(&mut self, tree: &Tree) {
        let now = Instant::now();
        let refresh = &mut self.refresh;
        if refresh.queue.is_empty() {
            if now < refresh.next_pass {
                return;
            }
            // Parents before their children; the next one is popped last.
            let root = tree.root().expect("verifying an empty tree");
            let mut stack = vec![root];
            let mut order = Vec::new();
            while let Some(id) = stack.pop() {
                order.push(tree.node_ref(id));
                stack.extend(
                    tree.children(id)
                        .filter(|&c| tree[c].flags().is_walkable_dir()),
                );
            }
            order.reverse();
            refresh.queue = order;
        }
        if now < refresh.next_step {
            return;
        }
        refresh.next_step = now + REFRESH_STEP;
        let next = loop {
            let Some(r) = refresh.queue.pop() else {
                break None;
            };
            if let Some(id) = tree
                .resolve(r)
                .filter(|&id| tree[id].flags().is_walkable_dir())
            {
                break Some(id);
            }
        };
        if refresh.queue.is_empty() {
            refresh.next_pass = now + REFRESH_PAUSE;
        }
        if let Some(id) = next {
            let request = self.request(tree, id);
            self.pool.submit(vec![request]);
        }
    }

    /// Applies the results that are ready.
    pub fn collect(&mut self, tree: &mut Tree) -> Collected {
        let mut out = Collected::default();
        let start = Instant::now();
        while start.elapsed() < COLLECT_BUDGET {
            let Some(response) = self.ready.pop_front().or_else(|| self.pool.try_recv()) else {
                break;
            };
            self.in_flight.remove(&response.node);
            if self.void.remove(&response.node) {
                continue;
            }
            // Results for directories removed meanwhile are void.
            let Some(id) = tree.resolve(response.node) else {
                continue;
            };
            if !tree[id].flags().is_walkable_dir() {
                continue;
            }
            match response.read {
                DirRead::Read {
                    meta,
                    incomplete,
                    entries,
                } => {
                    let merged = merge::merge(tree, id, &meta, incomplete, entries);
                    self.last_read = Some(tree.node_ref(id));
                    if merged.structure {
                        out.structure.push(id);
                        self.plan_children(tree, id);
                    }
                    out.updated |= merged.changed;
                    self.dirty |= merged.changed || merged.restamped;
                    // Children that waited for this reading may go ahead.
                    self.deferred.retain(|r| {
                        tree.resolve(*r)
                            .is_some_and(|d| tree[d].parent() != Some(id))
                    });
                }
                DirRead::Unavailable(e) if Some(id) == tree.root() => out.root_lost = Some(e),
                DirRead::Excluded if Some(id) == tree.root() => {
                    out.root_lost = Some(io::Error::other("it is excluded now"));
                }
                DirRead::Unavailable(e) => {
                    let parent = tree[id].parent().expect("only the root has no parent");
                    let gone = matches!(
                        e.raw_os_error(),
                        Some(libc::ENOENT | libc::ENOTDIR | libc::ELOOP)
                    );
                    if tree[parent].flags().contains(Flags::VERIFIED) && !gone {
                        // The parent's current listing has it: it exists
                        // but cannot be read.
                        self.make_unreadable(tree, id);
                        out.structure.push(id);
                        out.updated = true;
                        self.dirty = true;
                    } else {
                        self.defer_to_parent(tree, id, parent);
                    }
                }
                DirRead::Excluded => {
                    let parent = tree[id].parent().expect("only the root has no parent");
                    self.defer_to_parent(tree, id, parent);
                }
            }
        }
        out
    }

    fn defer_to_parent(&mut self, tree: &mut Tree, id: NodeId, parent: NodeId) {
        self.deferred.insert(tree.node_ref(id));
        self.mark_changed(tree, parent);
    }

    /// Records that directory `id` exists but cannot be read: no contents,
    /// an error mark, and nothing left to verify.
    fn make_unreadable(&mut self, tree: &mut Tree, id: NodeId) {
        let children: Vec<NodeId> = tree.children(id).collect();
        for c in children {
            tree.remove_subtree(c);
        }
        let node = &tree[id];
        let (size, asize) = tree.own_sizes(id);
        tree.update_dir(
            id,
            NewNode {
                name: node.name().into(),
                flags: (node.flags() & Flags::ITEM) | Flags::ERR,
                size,
                asize,
                ino: node.ino(),
                dev: node.dev(),
                ext: tree.ext(id).copied(),
                stamp: tree.stamp(id),
                verified: true,
            },
        );
        tree.set_verified(id, true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Attach, NewNode};

    fn dir(t: &mut Tree, parent: Option<NodeId>, name: &str, size: u64) -> NodeId {
        let attach = parent.map_or(Attach::Root, Attach::Child);
        t.insert(
            attach,
            NewNode {
                name: name.as_bytes().into(),
                flags: Flags::DIR,
                size,
                asize: size,
                ..NewNode::default()
            },
        )
    }

    fn names(t: &Tree, ids: &[NodeId]) -> Vec<String> {
        ids.iter()
            .map(|&i| String::from_utf8_lossy(t[i].name()).into_owned())
            .collect()
    }

    /// root
    ///   home (focus)
    ///     small  (10)
    ///       deep
    ///     big    (1000)
    ///     shown  (5)   <- on screen
    ///   var
    ///     log
    fn sample() -> (Tree, [NodeId; 8]) {
        let mut t = Tree::new(false);
        let root = dir(&mut t, None, "/", 0);
        let home = dir(&mut t, Some(root), "home", 0);
        let small = dir(&mut t, Some(home), "small", 10);
        let deep = dir(&mut t, Some(small), "deep", 0);
        let big = dir(&mut t, Some(home), "big", 1000);
        let shown = dir(&mut t, Some(home), "shown", 5);
        let var = dir(&mut t, Some(root), "var", 0);
        let log = dir(&mut t, Some(var), "log", 0);
        (t, [root, home, small, deep, big, shown, var, log])
    }

    #[test]
    fn what_is_on_screen_comes_first() {
        let (t, [_, home, _, _, _, shown, _, _]) = sample();
        let focus = Focus {
            dir: home,
            visible: vec![shown],
        };
        let order = pick(&t, &focus, &[], &|_| false, 100);
        assert_eq!(
            names(&t, &order),
            ["home", "shown", "big", "small", "deep", "/", "var", "log"]
        );
    }

    #[test]
    fn changed_directories_come_after_the_screen() {
        let (t, ids) = sample();
        let [_, home, _, _, _, shown, _, log] = ids;
        let focus = Focus {
            dir: home,
            visible: vec![shown],
        };
        let order = pick(&t, &focus, &[log], &|_| false, 100);
        assert_eq!(names(&t, &order[..3]), ["home", "shown", "log"]);
    }

    #[test]
    fn skipped_and_verified_directories_are_left_out_and_k_is_respected() {
        let (mut t, ids) = sample();
        let [_, home, _, deep, big, shown, _, log] = ids;
        for id in [deep, big, log] {
            t.set_verified(id, true);
        }
        let focus = Focus {
            dir: home,
            visible: vec![],
        };
        let order = pick(&t, &focus, &[], &|id| id == shown, 100);
        assert_eq!(names(&t, &order), ["home", "small", "/", "var"]);
        let order = pick(&t, &focus, &[], &|_| false, 2);
        assert_eq!(names(&t, &order), ["home", "small"]);
    }

    #[test]
    fn refocusing_changes_the_next_picks() {
        let (t, ids) = sample();
        let [_, home, _, _, _, _, var, _] = ids;
        let at_home = pick(
            &t,
            &Focus {
                dir: home,
                visible: vec![],
            },
            &[],
            &|_| false,
            1,
        );
        let at_var = pick(
            &t,
            &Focus {
                dir: var,
                visible: vec![],
            },
            &[],
            &|_| false,
            1,
        );
        assert_eq!(names(&t, &at_home), ["home"]);
        assert_eq!(names(&t, &at_var), ["var"]);
    }
}
