//! Managing what the sidebar lists: renaming, archiving and removing projects and threads, with
//! the confirmations T3's web client asks for (`Sidebar.tsx`, `ProjectSettingsPanel.tsx`).
//!
//! Renames, archiving a project and removing things wait for the server's answer (it arrives
//! through the shell stream); archiving or unarchiving a thread, and unarchiving a project by
//! adding its folder again, are shown at once and put back if the server refuses. Deleting a
//! live thread only moves the selection away: the row goes when the server says it is gone.
//!
//! Deleting, archiving and unpinning a thread ask first only when the device's confirmation
//! settings say so ([`Confirmations`](super::Confirmations), T3's defaults: delete yes, the
//! others no); removing a project or an environment always asks.

use chrono::{DateTime, Utc};

use super::selection::{Cause, Destination, OpenDraft, SelectionOutcome};
use super::{
    AppState, Command, Confirmations, EnvironmentId, ProjectChange, ProjectId, PullRequestState,
    ThreadId,
};

/// Something destructive the user must confirm, and what to do once they have.
#[derive(Clone, Debug, PartialEq)]
pub struct Confirmation {
    pub title: String,
    /// One line per paragraph under the title.
    pub detail: Vec<String>,
    pub confirm_label: String,
    pub action: ConfirmedAction,
    /// Shown as a warning (red button) rather than a plain question.
    pub destructive: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum ConfirmedAction {
    DeleteProject(ProjectId),
    DeleteWorkspace(String),
    DeleteThread(ThreadId),
    /// A thread in the archived browser (it is not in the live list).
    DeleteArchivedThread(ThreadId),
    ArchiveThread(ThreadId),
    UnpinThread(ThreadId),
    RemoveEnvironment(EnvironmentId),
    /// Forget a link between this computer and a machine (Settings → Connections → Machines).
    ForgetLink {
        environment_id: String,
        direction: super::LinkDirection,
    },
    /// Stop or restart this computer's server.
    ControlServer(super::network::ServerAction),
}

/// T3's delete prompt, for a live or an archived thread.
pub(super) fn thread_deletion_confirmation(title: &str, action: ConfirmedAction) -> Confirmation {
    Confirmation {
        title: format!("Delete thread \"{title}\"?"),
        detail: vec!["This permanently clears conversation history for this thread.".into()],
        confirm_label: "Delete thread".into(),
        action,
        destructive: true,
    }
}

pub(super) fn plural(count: usize, one: &str, other: &str) -> String {
    format!("{count} {}", if count == 1 { one } else { other })
}

impl AppState {
    /// Renames a project. `Ok(None)` when the name did not change.
    pub fn rename_project(&self, id: &ProjectId, title: &str) -> Result<Option<Command>, String> {
        let title = title.trim();
        if title.is_empty() {
            return Err("Project title cannot be empty.".into());
        }
        let project = self.project(id).ok_or("That project no longer exists.")?;
        Ok((project.name != title).then(|| Command::RenameProject {
            project_id: id.clone(),
            title: title.to_owned(),
        }))
    }

    /// Archives or unarchives a project; threads and files are kept. Archiving the project of
    /// the selected thread selects something else.
    pub fn set_project_archived(
        &mut self,
        id: &ProjectId,
        archived: bool,
        now: DateTime<Utc>,
    ) -> SelectionOutcome {
        if self.project(id).is_none_or(|p| p.archived == archived) {
            return SelectionOutcome::default();
        }
        let mut outcome = if archived && !self.show_archived {
            self.select_outside_project(id, now)
        } else {
            self.stay_on_thread(now)
        };
        outcome.commands.push(Command::SetProjectArchived {
            project_id: id.clone(),
            archived,
        });
        outcome
    }

    /// What to ask before removing a project (T3's `planProjectRemoval`).
    pub fn project_removal_prompt(&self, id: &ProjectId) -> Option<Confirmation> {
        let project = self.project(id)?;
        let threads = self
            .threads
            .values()
            .filter(|t| &t.project_id == id && !t.archived)
            .count();
        let title = if threads > 0 {
            format!(
                "Remove project \"{}\" and delete its {}?",
                project.name,
                plural(threads, "thread", "threads")
            )
        } else {
            format!("Remove project \"{}\"?", project.name)
        };
        let environment = self
            .environments
            .iter()
            .find(|e| e.id == project.environment_id)
            .map(|e| e.label.clone());
        let mut detail = vec![format!("Path: {}", project.workspace_root)];
        detail.extend(environment.map(|label| format!("Environment: {label}")));
        detail.push(if threads > 0 {
            "Those threads and any archived threads are deleted from Kiln. Provider sessions are kept."
        } else {
            "Any archived threads are deleted from Kiln. Provider sessions are kept."
        }
        .into());
        detail.push("This removes only the project entry, not the files on disk.".into());
        detail.push("This action cannot be undone.".into());
        Some(Confirmation {
            title,
            detail,
            confirm_label: "Remove project".into(),
            action: ConfirmedAction::DeleteProject(id.clone()),
            destructive: true,
        })
    }

    /// What to ask before forgetting a paired environment (its projects and threads leave the
    /// sidebar; the machine itself is untouched).
    pub fn environment_removal_prompt(&self, id: &EnvironmentId) -> Option<Confirmation> {
        let environment = self.environments.iter().find(|e| &e.id == id)?;
        Some(Confirmation {
            title: format!("Remove environment \"{}\"?", environment.label),
            detail: vec![
                "This computer forgets the pairing; its projects and threads leave the sidebar. Nothing on that machine is deleted."
                    .into(),
            ],
            confirm_label: "Remove environment".into(),
            action: ConfirmedAction::RemoveEnvironment(id.clone()),
            destructive: true,
        })
    }

    /// What to ask before deleting a thread.
    pub fn thread_deletion_prompt(&self, id: &ThreadId) -> Option<Confirmation> {
        let thread = self.threads.get(id)?;
        let mut prompt =
            thread_deletion_confirmation(&thread.title, ConfirmedAction::DeleteThread(id.clone()));
        prompt.detail.extend(self.ends_working_cli(id, "Deleting"));
        Some(prompt)
    }

    /// What a prompt adds for a thread whose CLI is in the middle of a turn.
    fn ends_working_cli(&self, id: &ThreadId, doing: &str) -> Option<String> {
        self.cli_is_working(id).then(|| {
            let name = self.cli_name(id);
            format!("{name} is still working in this thread. {doing} the thread stops it.")
        })
    }

    /// What to ask before archiving a thread (T3: `Archive thread "title"?`).
    pub fn thread_archive_prompt(&self, id: &ThreadId) -> Option<Confirmation> {
        let thread = self.threads.get(id)?;
        let detail = self.ends_working_cli(id, "Archiving");
        Some(Confirmation {
            title: format!("Archive thread \"{}\"?", thread.title),
            destructive: detail.is_some(),
            detail: detail.into_iter().collect(),
            confirm_label: "Archive thread".into(),
            action: ConfirmedAction::ArchiveThread(id.clone()),
        })
    }

    /// What to ask before unpinning a thread.
    pub fn thread_unpin_prompt(&self, id: &ThreadId) -> Option<Confirmation> {
        let thread = self.threads.get(id)?;
        Some(Confirmation {
            title: format!("Unpin thread \"{}\"?", thread.title),
            detail: vec!["This will move the thread out of your pinned section.".into()],
            confirm_label: "Unpin thread".into(),
            action: ConfirmedAction::UnpinThread(id.clone()),
            destructive: false,
        })
    }

    /// Whether `action` waits for a yes: removing projects and environments always does; the
    /// thread actions follow the device's confirmation settings, except that ending a CLI in the
    /// middle of a turn always asks.
    pub fn requires_confirmation(&self, action: &ConfirmedAction) -> bool {
        match action {
            ConfirmedAction::DeleteThread(id) | ConfirmedAction::ArchiveThread(id)
                if self.cli_is_working(id) =>
            {
                true
            }
            ConfirmedAction::DeleteThread(_) | ConfirmedAction::DeleteArchivedThread(_) => {
                self.confirmations.thread_delete
            }
            ConfirmedAction::ArchiveThread(_) => self.confirmations.thread_archive,
            ConfirmedAction::UnpinThread(_) => self.confirmations.thread_unpin,
            ConfirmedAction::DeleteProject(_)
            | ConfirmedAction::DeleteWorkspace(_)
            | ConfirmedAction::RemoveEnvironment(_)
            | ConfirmedAction::ForgetLink { .. }
            | ConfirmedAction::ControlServer(_) => true,
        }
    }

    pub fn confirmations(&self) -> Confirmations {
        self.confirmations
    }

    pub fn set_confirmations(&mut self, confirmations: Confirmations) {
        self.confirmations = confirmations;
    }

    /// Does what the user confirmed.
    pub fn confirmed(&mut self, action: &ConfirmedAction, now: DateTime<Utc>) -> SelectionOutcome {
        let command = match action {
            ConfirmedAction::DeleteProject(id) => return self.delete_project(id, now),
            ConfirmedAction::DeleteWorkspace(id) => {
                self.delete_workspace(id);
                None
            }
            ConfirmedAction::DeleteThread(id) => return self.delete_thread(id, now),
            ConfirmedAction::DeleteArchivedThread(id) => {
                let Some(command) = self.delete_archived_thread(id) else {
                    return SelectionOutcome::default();
                };
                // A locally archived thread can still be open in the sidebar.
                if self.thread(id).is_some_and(|thread| thread.archived) {
                    return self.delete_thread(id, now);
                }
                Some(command)
            }
            ConfirmedAction::ArchiveThread(id) => return self.archive_thread(id, now),
            ConfirmedAction::UnpinThread(id) => self.set_thread_pinned(id, false),
            ConfirmedAction::RemoveEnvironment(id) => Some(Command::RemoveEnvironment {
                environment_id: id.clone(),
            }),
            ConfirmedAction::ForgetLink {
                environment_id,
                direction,
            } => self.forget_link(environment_id, *direction),
            ConfirmedAction::ControlServer(action) => Some(Command::ControlServer {
                action: *action,
                confirmed: true,
            }),
        };
        let mut outcome = self.stay_on_thread(now);
        outcome.commands.extend(command);
        outcome
    }

    /// A management action can acknowledge a finished run without changing composers.
    pub(super) fn stay_on_thread(&mut self, now: DateTime<Utc>) -> SelectionOutcome {
        SelectionOutcome {
            follow_ups: self.pending_visit(now).into_iter().collect(),
            ..SelectionOutcome::default()
        }
    }

    fn delete_project(&mut self, id: &ProjectId, now: DateTime<Utc>) -> SelectionOutcome {
        if self.project(id).is_none() {
            return SelectionOutcome::default();
        }
        let mut outcome = self.select_outside_project(id, now);
        outcome.commands.push(Command::DeleteProject {
            project_id: id.clone(),
        });
        outcome
    }

    fn delete_thread(&mut self, id: &ThreadId, now: DateTime<Utc>) -> SelectionOutcome {
        let Some(archived) = self.threads.get(id).map(|t| t.archived) else {
            return SelectionOutcome::default();
        };
        let mut outcome = if self.selected() == Some(id) {
            let to = Destination::of(self.neighbour_of(id, |_| true), now);
            self.move_selection(to, OpenDraft::SetAside, Cause::User)
        } else {
            self.stay_on_thread(now)
        };
        if archived {
            // The live stream no longer lists it, so it will not report its removal.
            self.remove_thread(id);
        } else {
            self.deleting.insert(id.clone());
        }
        outcome.commands.push(Command::DeleteThread {
            thread_id: id.clone(),
        });
        outcome
    }

    // ---- organizing threads -------------------------------------------------------------

    /// Pins a thread to the top of the sidebar, or unpins it. Pinning also brings a settled or
    /// snoozed thread back (the server does that).
    pub fn set_thread_pinned(&self, id: &ThreadId, pinned: bool) -> Option<Command> {
        let thread = self.threads.get(id).filter(|t| !t.archived)?;
        (thread.activity.pinned_at.is_some() != pinned).then(|| Command::SetThreadPinned {
            thread_id: id.clone(),
            pinned,
        })
    }

    /// Snoozes a thread until `until`. Not offered while the agent waits on an approval, and
    /// not for a time that has passed.
    pub fn snooze_thread(
        &self,
        id: &ThreadId,
        until: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> Option<Command> {
        let thread = self.threads.get(id).filter(|t| !t.archived)?;
        (until > now && thread.can_snooze(now)).then(|| Command::SnoozeThread {
            thread_id: id.clone(),
            until,
        })
    }

    /// Wakes a snoozed thread now.
    pub fn wake_thread(&self, id: &ThreadId, now: DateTime<Utc>) -> Option<Command> {
        let thread = self.threads.get(id).filter(|t| !t.archived)?;
        thread
            .activity
            .snoozed_until
            .is_some_and(|until| until > now)
            .then(|| Command::WakeThread {
                thread_id: id.clone(),
            })
    }

    /// Whether *Mark unread* is offered: the last run finished on its own (a stopped run never
    /// reads as unread) and nothing is running.
    pub fn can_mark_unread(&self, id: &ThreadId) -> bool {
        use super::SessionStatus;
        self.threads.get(id).is_some_and(|t| {
            !t.archived
                && !self.is_working(id)
                && t.activity.run_completed_at.is_some()
                && !matches!(
                    t.session,
                    Some(SessionStatus::Interrupted | SessionStatus::Stopped)
                )
        })
    }

    /// Marks a thread's last run unseen again, so it shows the *Done* tag (shown at once, as
    /// the server will set the read mark just before the run finished).
    pub fn mark_thread_unread(&mut self, id: &ThreadId) -> Option<Command> {
        if !self.can_mark_unread(id) {
            return None;
        }
        let thread = self.threads.get_mut(id)?;
        let completed = thread.activity.run_completed_at?;
        thread.activity.last_visited_at = Some(completed - chrono::Duration::milliseconds(1));
        Some(Command::MarkThreadUnread {
            thread_id: id.clone(),
        })
    }

    /// Asks the server to write the thread a new title (not while it is already doing so).
    pub fn regenerate_thread_title(&self, id: &ThreadId) -> Option<Command> {
        let thread = self.threads.get(id).filter(|t| !t.archived)?;
        (!thread.activity.regenerating_title).then(|| Command::RegenerateThreadTitle {
            thread_id: id.clone(),
        })
    }

    /// Lets a thread settle on its own again (`true`), or never (`false`).
    pub fn set_thread_auto_settle(&self, id: &ThreadId, enabled: bool) -> Option<Command> {
        let thread = self.threads.get(id).filter(|t| !t.archived)?;
        (thread.activity.auto_settle_disabled == enabled).then(|| Command::SetThreadAutoSettle {
            thread_id: id.clone(),
            enabled,
        })
    }

    /// Stops tracking one of the thread's linked pull requests.
    pub fn unlink_pull_request(&self, id: &ThreadId, url: &str) -> Option<Command> {
        let thread = self.threads.get(id).filter(|t| !t.archived)?;
        thread
            .pull_requests
            .links
            .iter()
            .any(|link| link.url == url)
            .then(|| Command::UnlinkPullRequest {
                thread_id: id.clone(),
                url: url.to_owned(),
            })
    }

    /// What the thread menu offers for one of its pull requests (T3's
    /// `ThreadPullRequestsPanel`): `Some(true)` to start watching it, `Some(false)` to stop, `None`
    /// for neither. Only an open pull request on a server that wakes agents from watches has one;
    /// a watch starts only where `canStartThreadPullRequestWatch` allows (a live, unsettled thread
    /// that is no subagent).
    pub fn pull_request_watch_action(&self, id: &ThreadId, url: &str) -> Option<bool> {
        let thread = self.threads.get(id)?;
        self.project(&thread.project_id)
            .and_then(|project| {
                self.environments
                    .iter()
                    .find(|e| e.id == project.environment_id)
            })
            .filter(|environment| environment.pull_request_watch)?;
        let link = thread
            .pull_requests
            .links
            .iter()
            .find(|link| link.url == url)
            .filter(|link| {
                matches!(
                    link.display_state(),
                    PullRequestState::Open | PullRequestState::Draft
                )
            })?;
        if link.watching {
            return Some(false);
        }
        let can_start = !thread.archived && !thread.activity.settled && !thread.lineage.subagent;
        can_start.then_some(true)
    }

    /// Starts or stops watching one of the thread's pull requests: the agent wakes when its checks
    /// finish, someone comments, or its branch conflicts. `None` when the menu would not offer it.
    pub fn set_pull_request_watching(
        &self,
        id: &ThreadId,
        url: &str,
        watching: bool,
    ) -> Option<Command> {
        (self.pull_request_watch_action(id, url)? == watching).then(|| {
            Command::SetPullRequestWatching {
                thread_id: id.clone(),
                url: url.to_owned(),
                watching,
            }
        })
    }

    // ---- project settings ---------------------------------------------------------------

    /// Pins a project (it leads the by-project list and the project pickers), or unpins it.
    pub fn set_project_pinned(&self, id: &ProjectId, pinned: bool) -> Option<Command> {
        let project = self.project(id).filter(|p| !p.archived)?;
        (project.pinned != pinned).then(|| Command::SetProjectPinned {
            project_id: id.clone(),
            pinned,
        })
    }

    /// Saves one setting of a project. `None` when it would not change anything.
    pub fn update_project(&self, id: &ProjectId, change: ProjectChange) -> Option<Command> {
        let project = self.project(id)?;
        let settings = &project.settings;
        let unchanged = match &change {
            ProjectChange::DefaultModel(model) => &settings.default_model == model,
            ProjectChange::DefaultThreadEnvMode(mode) => project.default_workspace == *mode,
            ProjectChange::AutoPull(on) => settings.auto_pull == *on,
            ProjectChange::Scripts(scripts) => &settings.scripts == scripts,
        };
        (!unchanged).then(|| Command::UpdateProject {
            project_id: id.clone(),
            change,
        })
    }

    /// Renames a thread. `Ok(None)` when the title did not change.
    pub fn rename_thread(&self, id: &ThreadId, title: &str) -> Result<Option<Command>, String> {
        let title = title.trim();
        if title.is_empty() {
            return Err("Thread title cannot be empty.".into());
        }
        let thread = self
            .threads
            .get(id)
            .ok_or("That thread no longer exists.")?;
        Ok((thread.title != title).then(|| Command::RenameThread {
            thread_id: id.clone(),
            title: title.to_owned(),
        }))
    }

    /// Brings an archived thread back (shown at once).
    pub fn unarchive_thread(&mut self, id: &ThreadId) -> Option<Command> {
        let thread = self.threads.get_mut(id).filter(|t| t.archived)?;
        thread.archived = false;
        Some(Command::UnarchiveThread {
            thread_id: id.clone(),
        })
    }

    /// The thread next to `id` in sidebar order (after it, else before) that `keep` accepts.
    pub(super) fn neighbour_of(
        &self,
        id: &ThreadId,
        keep: impl Fn(&ThreadId) -> bool,
    ) -> Option<ThreadId> {
        let order = self.navigation_order();
        let Some(at) = order.iter().position(|o| o == id) else {
            // A task is not in the list: its neighbour is the thread that started it.
            let ancestor = self.listed_ancestor(id);
            return (&ancestor != id && keep(&ancestor)).then_some(ancestor);
        };
        order[at + 1..]
            .iter()
            .chain(order[..at].iter().rev())
            .find(|candidate| keep(candidate))
            .cloned()
    }

    /// When the selected thread belongs to `project`, selects one outside it.
    fn select_outside_project(
        &mut self,
        project: &ProjectId,
        now: DateTime<Utc>,
    ) -> SelectionOutcome {
        let Some(selected) = self.selected_thread().filter(|t| &t.project_id == project) else {
            return self.stay_on_thread(now);
        };
        let next = self.neighbour_of(&selected.id, |candidate| {
            self.threads
                .get(candidate)
                .is_some_and(|t| &t.project_id != project)
        });
        let to = Destination::of(next, now);
        self.move_selection(to, OpenDraft::SetAside, Cause::User)
    }
}

#[cfg(test)]
mod tests;
