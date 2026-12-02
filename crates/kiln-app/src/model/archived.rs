//! The archived threads browser, after T3's *Settings → Archive* (`ArchivedThreadsPanel.tsx`).
//!
//! Archived threads leave the live shell stream, so they are read on demand
//! (`orchestration.getArchivedShellSnapshot`) from every connected environment and listed under
//! the project they belong to, newest archived first. Each can be brought back or deleted.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};

use super::{
    AppState, Command, Confirmation, ConfirmedAction, Environment, EnvironmentId, Project,
    ProjectId, ThreadId, ThreadShell,
};

/// An environment's archived projects and threads, as one read of its server.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ArchivedSnapshot {
    pub projects: Vec<Project>,
    pub threads: Vec<ThreadShell>,
}

/// Where the read of an environment's archive stands.
#[derive(Clone, Debug, PartialEq)]
pub enum ArchivedView {
    Loading,
    Loaded(ArchivedSnapshot),
    Failed(String),
}

/// One project's archived threads in the browser.
pub struct ArchivedGroup<'a> {
    pub project: &'a Project,
    pub environment: &'a Environment,
    /// Newest archived first.
    pub threads: Vec<&'a ThreadShell>,
}

/// What the browser shows.
pub struct ArchivedList<'a> {
    pub groups: Vec<ArchivedGroup<'a>>,
    /// Environments still being read.
    pub loading: usize,
    /// Environments that could not be read, with why.
    pub failed: Vec<(&'a Environment, &'a str)>,
    /// More than one environment has archived threads, so rows say which machine.
    pub several_machines: bool,
}

impl AppState {
    /// Starts reading the archive of every connected environment. Environments already read
    /// keep showing what they have until the new answer arrives.
    pub fn load_archived(&mut self) -> Vec<Command> {
        let ids: Vec<EnvironmentId> = self
            .connected_environments()
            .into_iter()
            .map(|e| e.id.clone())
            .collect();
        ids.into_iter()
            .map(|environment_id| {
                self.archived
                    .entry(environment_id.clone())
                    .or_insert(ArchivedView::Loading);
                Command::LoadArchived { environment_id }
            })
            .collect()
    }

    pub(super) fn finish_archived_load(
        &mut self,
        environment_id: EnvironmentId,
        result: Result<ArchivedSnapshot, String>,
    ) {
        let view = match result {
            Ok(snapshot) => ArchivedView::Loaded(snapshot),
            Err(message) => ArchivedView::Failed(message),
        };
        self.archived.insert(environment_id, view);
    }

    /// The archived threads, per project (the same repository on two machines stays two
    /// groups, each saying its machine).
    pub fn archived_list(&self) -> ArchivedList<'_> {
        let mut groups: Vec<ArchivedGroup<'_>> = Vec::new();
        let mut loading = 0;
        let mut failed = Vec::new();
        for environment in self.environments() {
            match self.archived.get(&environment.id) {
                None => {}
                Some(ArchivedView::Loading) => loading += 1,
                Some(ArchivedView::Failed(message)) => failed.push((environment, message.as_str())),
                Some(ArchivedView::Loaded(snapshot)) => {
                    let mut by_project: BTreeMap<&ProjectId, Vec<&ThreadShell>> = BTreeMap::new();
                    // Tasks and subagents are kept under their parent, as in the thread list.
                    for thread in snapshot.threads.iter().filter(|t| t.lineage.is_listed()) {
                        by_project
                            .entry(&thread.project_id)
                            .or_default()
                            .push(thread);
                    }
                    for project in &snapshot.projects {
                        let Some(mut threads) = by_project.remove(&project.id) else {
                            continue;
                        };
                        threads.sort_by(|a, b| {
                            archived_key(b)
                                .cmp(&archived_key(a))
                                .then_with(|| b.id.cmp(&a.id))
                        });
                        groups.push(ArchivedGroup {
                            project,
                            environment,
                            threads,
                        });
                    }
                }
            }
        }
        groups.sort_by(|a, b| {
            a.project
                .name
                .to_lowercase()
                .cmp(&b.project.name.to_lowercase())
                .then_with(|| a.environment.label.cmp(&b.environment.label))
        });
        let machines: std::collections::HashSet<&EnvironmentId> =
            groups.iter().map(|g| &g.environment.id).collect();
        ArchivedList {
            several_machines: machines.len() > 1,
            groups,
            loading,
            failed,
        }
    }

    fn archived_thread(&self, id: &ThreadId) -> Option<(&EnvironmentId, &ThreadShell)> {
        self.archived
            .iter()
            .find_map(|(environment, view)| match view {
                ArchivedView::Loaded(snapshot) => snapshot
                    .threads
                    .iter()
                    .find(|t| &t.id == id)
                    .map(|t| (environment, t)),
                _ => None,
            })
    }

    /// Brings an archived thread back. It leaves the browser at once; the server's shell stream
    /// puts it in the sidebar.
    pub fn unarchive_archived_thread(&mut self, id: &ThreadId) -> Option<Command> {
        self.archived_thread(id)?;
        self.drop_archived_thread(id);
        Some(Command::UnarchiveThread {
            thread_id: id.clone(),
        })
    }

    /// What to ask before deleting an archived thread (the same words as for a live one).
    pub fn archived_deletion_prompt(&self, id: &ThreadId) -> Option<Confirmation> {
        let (_, thread) = self.archived_thread(id)?;
        Some(super::manage::thread_deletion_confirmation(
            &thread.title,
            ConfirmedAction::DeleteArchivedThread(id.clone()),
        ))
    }

    pub(super) fn delete_archived_thread(&mut self, id: &ThreadId) -> Option<Command> {
        self.archived_thread(id)?;
        self.drop_archived_thread(id);
        Some(Command::DeleteThread {
            thread_id: id.clone(),
        })
    }

    fn drop_archived_thread(&mut self, id: &ThreadId) {
        for view in self.archived.values_mut() {
            if let ArchivedView::Loaded(snapshot) = view {
                snapshot.threads.retain(|t| &t.id != id);
            }
        }
    }
}

/// When the thread was archived, else when it was created (T3's `archivedAt ?? createdAt`).
fn archived_key(thread: &ThreadShell) -> DateTime<Utc> {
    thread.activity.archived_at.unwrap_or(thread.created_at)
}
