//! The open thread, and the one way it changes.
//!
//! Every move, to a thread or to none, goes through [`AppState::move_selection`], which applies
//! the rules for leaving one thread and opening another. The id is private to this module, so no
//! other part of the model can move the selection around them.

use chrono::{DateTime, Utc};

use super::{AppState, Command, ThreadId, ThreadShell};

/// Which thread is open. Only this module can set it.
#[derive(Default)]
pub(super) struct Selection(Option<ThreadId>);

/// Where a move goes.
pub(super) enum Destination {
    /// `pick` is the search the thread was opened from, reported with its visit.
    Thread {
        id: ThreadId,
        pick: Option<String>,
        now: DateTime<Utc>,
    },
    Nothing,
}

impl Destination {
    /// `id` if there is one, with no search behind it.
    pub(super) fn of(id: Option<ThreadId>, now: DateTime<Utc>) -> Self {
        id.map_or(Self::Nothing, |id| Self::Thread {
            id,
            pick: None,
            now,
        })
    }
}

/// What a move does with an open new-thread draft.
pub(super) enum OpenDraft {
    /// Keeps it for later, if it holds anything worth keeping.
    SetAside,
    /// It is finished with (its thread launched).
    Discard,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Cause {
    /// The user asked: the server is told of the visit, whatever the window says.
    User,
    /// An update moved it: the visit waits for [`AppState::pending_visit`].
    Update,
}

/// What moving the selection asks of the view. Every intent that can move it returns one, even
/// when nothing moved.
#[must_use = "a selection outcome holds commands to send and says when to refill the composer"]
#[derive(Debug, Default, PartialEq)]
pub struct SelectionOutcome {
    /// The intent's own commands: sent before the backend is pointed at the open thread.
    pub commands: Vec<Command>,
    /// What the move itself calls for, sent after: the visit, then the issue reads.
    pub follow_ups: Vec<Command>,
    /// The composer now belongs to another thread or draft: its text field must be refilled.
    pub composer_retargeted: bool,
}

impl SelectionOutcome {
    /// This move and then `next`, as one.
    pub fn then(mut self, next: Self) -> Self {
        self.commands.extend(next.commands);
        self.follow_ups.extend(next.follow_ups);
        self.composer_retargeted |= next.composer_retargeted;
        self
    }

    /// Nothing moved; `command` is all there is to do.
    pub(super) fn sending(command: Option<Command>) -> Self {
        Self {
            commands: command.into_iter().collect(),
            ..Self::default()
        }
    }
}

impl AppState {
    pub fn selected(&self) -> Option<&ThreadId> {
        self.selection.0.as_ref()
    }

    pub fn selected_thread(&self) -> Option<&ThreadShell> {
        self.selected().and_then(|id| self.threads.get(id))
    }

    /// Moves the selection. A move to the thread already open runs too: it refreshes stale
    /// issues and reports a run that finished unseen.
    pub(super) fn move_selection(
        &mut self,
        to: Destination,
        draft: OpenDraft,
        cause: Cause,
    ) -> SelectionOutcome {
        let had_draft = self.new_draft.is_some();
        match draft {
            OpenDraft::SetAside => self.stash_draft(),
            OpenDraft::Discard => self.new_draft = None,
        }
        self.menu = None;
        let (id, visit) = match to {
            Destination::Thread { id, pick, now } => (Some(id), Some((pick, now))),
            Destination::Nothing => (None, None),
        };
        let changed = self.selection.0 != id;
        self.selection.0 = id;
        if changed {
            self.dismiss_citation_notice();
            // A refill still owed to the thread being left would land in the next composer.
            self.composer_reset = None;
            // Also after a linked thread, which is never reported itself.
            self.visit_opened = None;
        }
        let mut outcome = SelectionOutcome {
            composer_retargeted: changed || had_draft,
            ..SelectionOutcome::default()
        };
        let (Some(id), Some((pick, now))) = (self.selected().cloned(), visit) else {
            return outcome;
        };
        self.terminal_threads.ask_again(&id);
        self.close_toasts_of(&id);
        // Opening a thread reads its issues again once the last read is stale.
        let reads = self.issue_reads(&id, now);
        if cause == Cause::User {
            outcome.follow_ups.extend(self.visit(now, pick));
        }
        outcome.follow_ups.extend(reads);
        outcome
    }

    pub fn select(&mut self, id: &ThreadId, now: DateTime<Utc>) -> SelectionOutcome {
        if !self.threads.contains_key(id) {
            return SelectionOutcome::default();
        }
        let to = Destination::of(Some(id.clone()), now);
        self.move_selection(to, OpenDraft::SetAside, Cause::User)
    }

    pub fn select_next(&mut self, now: DateTime<Utc>) -> SelectionOutcome {
        self.select_offset(1, now)
    }

    pub fn select_previous(&mut self, now: DateTime<Utc>) -> SelectionOutcome {
        self.select_offset(-1, now)
    }

    /// With nothing selected and no draft open, opens the first listed thread. An update's
    /// doing, not the user's: the visit waits until the window is in front.
    pub fn open_first_thread(&mut self, now: DateTime<Utc>) -> SelectionOutcome {
        if self.selected().is_some() || self.is_drafting() {
            return SelectionOutcome::default();
        }
        let Some(first) = self.navigation_order().into_iter().next() else {
            return SelectionOutcome::default();
        };
        let to = Destination::of(Some(first), now);
        self.move_selection(to, OpenDraft::SetAside, Cause::Update)
    }

    /// Leaves a thread the server no longer has for no thread.
    pub(super) fn leave_removed_thread(&mut self) -> SelectionOutcome {
        if self
            .selected()
            .is_none_or(|id| self.threads.contains_key(id))
        {
            return SelectionOutcome::default();
        }
        self.move_selection(Destination::Nothing, OpenDraft::SetAside, Cause::Update)
    }

    fn select_offset(&mut self, delta: isize, now: DateTime<Utc>) -> SelectionOutcome {
        let order = self.navigation_order();
        if order.is_empty() {
            return SelectionOutcome::default();
        }
        // Inside a task, the list's place is the thread that started it.
        let current = self
            .selected()
            .map(|id| self.listed_ancestor(id))
            .and_then(|id| order.iter().position(|o| *o == id));
        let ix = match current {
            Some(ix) => ix.saturating_add_signed(delta).min(order.len() - 1),
            None if delta > 0 => 0,
            None => order.len() - 1,
        };
        let to = Destination::of(Some(order[ix].clone()), now);
        self.move_selection(to, OpenDraft::SetAside, Cause::User)
    }
}

/// The intents as tests use them: at the present time, with only the command each one sends.
#[cfg(test)]
pub(super) mod testing {
    use chrono::{DateTime, Utc};
    use kiln_protocol::assistant_citation::AssistantCitation;

    use super::super::{
        AddProject, AppState, Command, ConfirmedAction, DraftTarget, EnvironmentId, ProjectId,
        ThreadId,
    };

    impl AppState {
        pub(crate) fn go_to(&mut self, id: &ThreadId) {
            let _ = self.select(id, Utc::now());
        }

        pub(crate) fn open_quote(&mut self, citation: &AssistantCitation) {
            let _ = self.open_citation(citation, Utc::now());
        }

        /// The result of an "add project", without what it moved.
        pub(crate) fn add_folder(
            &mut self,
            environment: &EnvironmentId,
            path: &str,
        ) -> Result<AddProject, String> {
            self.add_project(environment, path, Utc::now()).0
        }

        /// Selects `id` at `now`, returning the visit that reports.
        pub(crate) fn visit_of(&mut self, id: &ThreadId, now: DateTime<Utc>) -> Option<Command> {
            self.select(id, now)
                .follow_ups
                .into_iter()
                .find(|c| matches!(c, Command::VisitThread { .. }))
        }

        pub(crate) fn go_next(&mut self) {
            let _ = self.select_next(Utc::now());
        }

        pub(crate) fn go_previous(&mut self) {
            let _ = self.select_previous(Utc::now());
        }

        pub(crate) fn draft_for(&mut self, target: DraftTarget) -> Option<Command> {
            self.start_draft(target).commands.pop()
        }

        pub(crate) fn move_draft(&mut self, environment: &EnvironmentId) -> Option<Command> {
            self.set_draft_machine(environment).commands.pop()
        }

        pub(crate) fn archive(&mut self, id: &ThreadId) -> Option<Command> {
            self.archive_thread(id, Utc::now()).commands.pop()
        }

        pub(crate) fn confirm(&mut self, action: &ConfirmedAction) -> Option<Command> {
            self.confirmed(action, Utc::now()).commands.pop()
        }

        pub(crate) fn archive_project(
            &mut self,
            id: &ProjectId,
            archived: bool,
        ) -> Option<Command> {
            self.set_project_archived(id, archived, Utc::now())
                .commands
                .pop()
        }
    }
}

#[cfg(test)]
mod tests;
