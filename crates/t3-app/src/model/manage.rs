//! Managing what the sidebar lists: renaming, archiving and removing projects and threads, with
//! the confirmations T3's web client asks for (`Sidebar.tsx`, `ProjectSettingsPanel.tsx`).
//!
//! Renames, archiving a project and removing things wait for the server's answer (it arrives
//! through the shell stream); archiving or unarchiving a thread, and unarchiving a project by
//! adding its folder again, are shown at once and put back if the server refuses. Deleting a
//! live thread only moves the selection away: the row goes when the server says it is gone.

use super::{AppState, Command, EnvironmentId, ProjectId, ThreadId};

/// Something destructive the user must confirm, and what to do once they have.
#[derive(Clone, Debug, PartialEq)]
pub struct Confirmation {
    pub title: String,
    /// One line per paragraph under the title.
    pub detail: Vec<String>,
    pub confirm_label: String,
    pub action: ConfirmedAction,
}

#[derive(Clone, Debug, PartialEq)]
pub enum ConfirmedAction {
    DeleteProject(ProjectId),
    DeleteThread(ThreadId),
    RemoveEnvironment(EnvironmentId),
}

fn plural(count: usize, one: &str, other: &str) -> String {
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
    pub fn set_project_archived(&mut self, id: &ProjectId, archived: bool) -> Option<Command> {
        if self.project(id)?.archived == archived {
            return None;
        }
        if archived && !self.show_archived {
            self.select_outside_project(id);
        }
        Some(Command::SetProjectArchived {
            project_id: id.clone(),
            archived,
        })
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
            "Those threads and any archived threads are deleted from T3 Code. Provider sessions are kept."
        } else {
            "Any archived threads are deleted from T3 Code. Provider sessions are kept."
        }
        .into());
        detail.push("This removes only the project entry, not the files on disk.".into());
        detail.push("This action cannot be undone.".into());
        Some(Confirmation {
            title,
            detail,
            confirm_label: "Remove project".into(),
            action: ConfirmedAction::DeleteProject(id.clone()),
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
        })
    }

    /// What to ask before deleting a thread.
    pub fn thread_deletion_prompt(&self, id: &ThreadId) -> Option<Confirmation> {
        let thread = self.threads.get(id)?;
        Some(Confirmation {
            title: format!("Delete thread \"{}\"?", thread.title),
            detail: vec!["This permanently clears conversation history for this thread.".into()],
            confirm_label: "Delete thread".into(),
            action: ConfirmedAction::DeleteThread(id.clone()),
        })
    }

    /// Does what the user confirmed.
    pub fn confirmed(&mut self, action: &ConfirmedAction) -> Option<Command> {
        match action {
            ConfirmedAction::DeleteProject(id) => self.delete_project(id),
            ConfirmedAction::DeleteThread(id) => self.delete_thread(id),
            ConfirmedAction::RemoveEnvironment(id) => Some(Command::RemoveEnvironment {
                environment_id: id.clone(),
            }),
        }
    }

    fn delete_project(&mut self, id: &ProjectId) -> Option<Command> {
        self.project(id)?;
        self.select_outside_project(id);
        Some(Command::DeleteProject {
            project_id: id.clone(),
        })
    }

    fn delete_thread(&mut self, id: &ThreadId) -> Option<Command> {
        let archived = self.threads.get(id)?.archived;
        if self.selected.as_ref() == Some(id) {
            self.selected = self.neighbour_of(id, |_| true);
        }
        if archived {
            // The live stream no longer lists it, so it will not report its removal.
            self.remove_thread(id);
        } else {
            self.deleting.insert(id.clone());
        }
        Some(Command::DeleteThread {
            thread_id: id.clone(),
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
        let at = order.iter().position(|o| o == id)?;
        order[at + 1..]
            .iter()
            .chain(order[..at].iter().rev())
            .find(|candidate| keep(candidate))
            .cloned()
    }

    /// When the selected thread belongs to `project`, selects one outside it.
    fn select_outside_project(&mut self, project: &ProjectId) {
        let Some(selected) = self.selected.clone() else {
            return;
        };
        if self
            .threads
            .get(&selected)
            .is_none_or(|t| &t.project_id != project)
        {
            return;
        }
        self.selected = self.neighbour_of(&selected, |candidate| {
            self.threads
                .get(candidate)
                .is_some_and(|t| &t.project_id != project)
        });
    }
}
