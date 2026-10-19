//! Deleting the selected item: confirmation, progress and errors.

use super::browse::{App, draw_main};
use super::session::INPUT_INTERVAL;
use super::{AppError, job_error};
use crate::delete::{Decision, DeleteJob, DeleteMsg, DeletePlan, Outcome};
use crate::errors::strerror;
use crate::model::NodeId;
use crate::ui::dialogs::{self, Choice};
use crate::ui::dirlist::TopHint;
use crate::ui::term::{Event, Key};

impl App {
    /// Asks for confirmation (unless the user chose not to be asked) and
    /// deletes `target`; afterwards the cursor goes to `next` if the target
    /// is gone.
    pub(super) fn delete(&mut self, target: NodeId, next: Option<NodeId>) -> Result<(), AppError> {
        if !self.no_confirm && !self.confirm(target)? {
            return Ok(());
        }
        // The tree changes from here on.
        if let Some(saver) = &mut self.saver
            && let Err(message) = saver.finish_encoding(&self.tree)
        {
            self.saver = None;
            self.browser.show_message(message);
            return Ok(());
        }
        let plan = DeletePlan::new(&self.tree, target);
        let mut job = DeleteJob::spawn(plan, self.ignore_all).map_err(|e| job_error(&e))?;
        self.session.reset_timers();
        let mut current = self.tree.path_of(target);
        let mut choice = dialogs::FAILED_ABORT;
        let outcome = loop {
            match job.recv(INPUT_INTERVAL) {
                Some(DeleteMsg::Progress(node)) => current = self.tree.path_of(node),
                Some(DeleteMsg::Removed(nodes)) => self.apply_removals(&nodes),
                Some(DeleteMsg::Failed { node, error, reply }) => {
                    let decision = self.ask(node, &strerror(&error), &mut choice)?;
                    reply
                        .send(decision)
                        .expect("the delete job waits for the decision");
                }
                Some(DeleteMsg::Finished {
                    outcome,
                    ignore_all,
                }) => {
                    self.ignore_all = ignore_all;
                    break outcome;
                }
                None => {}
            }
            if self.session.draw_due() {
                let status = self.status();
                let App {
                    tree,
                    browser,
                    session,
                    panel,
                    ..
                } = self;
                session.frame(&mut |s, o| {
                    draw_main(s, *panel, tree, browser, &status, o);
                    dialogs::draw_delete_progress(s, &current);
                })?;
            }
            if self.session.input_due() {
                while let Some(ev) = self.session.event(Some(std::time::Duration::ZERO))? {
                    if ev == Event::Key(Key::Char('q')) {
                        // The job stops after the current item and still
                        // reports everything it removed.
                        job.cancel();
                    }
                }
            }
        };
        job.finish();

        let list = &mut self.browser.list;
        list.reload(&mut self.tree);
        if !self.tree.contains(target)
            && let Some(n) = next
        {
            list.select_node(&mut self.tree, n);
        }
        let rows = self.browser_rows()?;
        let up = if outcome == Outcome::Aborted {
            TopHint::Keep
        } else {
            TopHint::Up
        };
        self.browser.list.top(up, rows);
        Ok(())
    }

    /// The confirmation dialog; returns whether to go ahead.
    fn confirm(&mut self, target: NodeId) -> Result<bool, AppError> {
        let status = self.status();
        let App {
            tree,
            browser,
            session,
            panel,
            ..
        } = self;
        let node = &tree[target];
        let with_contents = node.is_dir() && node.has_children();
        let mut choice = dialogs::CONFIRM_NO;
        loop {
            let key = session.wait_key(&mut |s, o| {
                draw_main(s, *panel, tree, browser, &status, o);
                dialogs::draw_delete_confirm(s, tree[target].name(), with_contents, choice);
            })?;
            match dialogs::choose(&mut choice, key) {
                Choice::Pending => {}
                Choice::Chosen(dialogs::CONFIRM_YES) => return Ok(true),
                Choice::Chosen(dialogs::CONFIRM_DONT_ASK) => {
                    self.no_confirm = true;
                    return Ok(true);
                }
                Choice::Chosen(_) | Choice::Cancelled => return Ok(false),
            }
        }
    }

    /// Removes deleted nodes from the tree, keeping the listing in sync.
    /// The directories they were in are read again, which records their
    /// new state (and anything else that changed in them).
    fn apply_removals(&mut self, nodes: &[NodeId]) {
        let dir = self.browser.list.dir();
        let mut listed = false;
        let mut parents = Vec::new();
        for &id in nodes {
            let parent = self.tree[id]
                .parent()
                .expect("the top level is not deleted");
            listed |= Some(parent) == dir;
            parents.push(self.tree.node_ref(parent));
            self.tree.remove_subtree(id);
        }
        if listed {
            self.browser.list.reload(&mut self.tree);
        }
        if let Some(saver) = &mut self.saver {
            saver.changed();
        }
        if let Some(verifier) = &mut self.verifier {
            for parent in parents {
                if let Some(p) = self.tree.resolve(parent) {
                    verifier.mark_changed(&mut self.tree, p);
                }
            }
        }
    }

    /// The error dialog after a failed deletion.
    fn ask(&mut self, node: NodeId, error: &str, choice: &mut usize) -> Result<Decision, AppError> {
        let path = self.tree.path_of(node);
        let status = self.status();
        let App {
            tree,
            browser,
            session,
            panel,
            ..
        } = self;
        loop {
            let selected = *choice;
            let key = session.wait_key(&mut |s, o| {
                draw_main(s, *panel, tree, browser, &status, o);
                dialogs::draw_delete_error(s, &path, error, selected);
            })?;
            match dialogs::choose(choice, key) {
                Choice::Pending => {}
                Choice::Chosen(dialogs::FAILED_IGNORE) => return Ok(Decision::Ignore),
                Choice::Chosen(dialogs::FAILED_IGNORE_ALL) => return Ok(Decision::IgnoreAll),
                Choice::Chosen(_) | Choice::Cancelled => return Ok(Decision::Abort),
            }
        }
    }
}
