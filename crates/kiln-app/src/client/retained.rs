//! Retained state: the latest value of everything a late subscriber needs to see the same world
//! as one that was there from the start.
//!
//! [`Retained::publish`] classifies every [`Update`]: part of the snapshot, retained under a
//! [`Key`], or one-off. A keyed value is stored as the update that carried it and replayed as
//! stored, so recording and replay cannot disagree.

use std::collections::{BTreeMap, HashMap, HashSet};

use crate::model::{
    Environment, EnvironmentId, Project, ProjectId, Snapshot, ThreadId, ThreadShell, Update,
};

#[cfg(test)]
mod tests;

/// Declares [`Kind`] with the list of its variants, so a test can require a case for each.
macro_rules! kinds {
    ($($kind:ident),* $(,)?) => {
        /// The updates retained outside the snapshot, in replay order.
        #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
        enum Kind { $($kind),* }

        #[cfg(test)]
        const KINDS: &[Kind] = &[$(Kind::$kind),*];
    };
}

kinds!(
    // This computer's server.
    NetworkAccess,
    LinkedEnvironments,
    LimitRecovery,
    Worktrunk,
    TextGeneration,
    AccessRequests,
    // Each environment.
    EditorConfig,
    ProviderSettings,
    MachineAccess,
    ScheduledTasks,
);

/// What a retained value replaces: the earlier one of its kind, from the same environment.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Key {
    kind: Kind,
    /// `None` for a value of this computer's server.
    environment: Option<EnvironmentId>,
}

impl Key {
    fn local(kind: Kind) -> Self {
        Self {
            kind,
            environment: None,
        }
    }

    fn of(kind: Kind, environment: &EnvironmentId) -> Self {
        Self {
            kind,
            environment: Some(environment.clone()),
        }
    }
}

#[derive(Default)]
pub(super) struct Retained {
    snapshot: Snapshot,
    /// Threads the live stream dropped because they were archived (T3 lists those separately),
    /// as archived shells: what to show again when un-archiving one fails.
    archived: HashMap<ThreadId, ThreadShell>,
    values: BTreeMap<Key, Update>,
}

impl Retained {
    /// Keeps what a late subscriber needs of `update` and says whether to send it: a retained
    /// value equal to the one held is not.
    pub fn publish(&mut self, update: &Update) -> bool {
        let repeat = self.values.values().any(|held| same_value(held, update));
        if !repeat {
            self.reassert(update);
        }
        !repeat
    }

    /// Keeps `update`, which is to be sent even if it repeats the held value: the window shows a
    /// change before the server answers, so after a refusal it has to hear the value again.
    pub fn reassert(&mut self, update: &Update) {
        // No catch-all arm: a new update has to be classified here to compile.
        let key = match update {
            // In the snapshot.
            Update::EnvironmentUpserted(environment) => {
                upsert(&mut self.snapshot.environments, environment, |e| &e.id);
                return;
            }
            Update::EnvironmentRemoved(id) => return self.forget_environment(id),
            Update::InitialProjects { projects, .. } => {
                for project in projects {
                    upsert(&mut self.snapshot.projects, project, |p| &p.id);
                }
                return;
            }
            Update::ProjectUpserted(project) => {
                upsert(&mut self.snapshot.projects, project, |p| &p.id);
                return;
            }
            Update::ProjectRemoved(id) => {
                return self.forget_projects(&HashSet::from([id.clone()]));
            }
            Update::ThreadUpserted(shell) => {
                self.archived.remove(&shell.id);
                upsert(&mut self.snapshot.threads, shell, |t| &t.id);
                return;
            }
            Update::ThreadRemoved(id) => return self.archive_thread(id),
            Update::ProvidersUpdated {
                environment_id,
                catalog,
            } => {
                let entry = (environment_id.clone(), catalog.clone());
                upsert(&mut self.snapshot.catalogs, &entry, |(id, _)| id);
                return;
            }

            // Retained for each environment.
            Update::EditorConfig { environment_id, .. } => {
                Key::of(Kind::EditorConfig, environment_id)
            }
            Update::ProviderSettings { environment_id, .. } => {
                Key::of(Kind::ProviderSettings, environment_id)
            }
            Update::MachineAccess { environment_id, .. } => {
                Key::of(Kind::MachineAccess, environment_id)
            }
            Update::ScheduledTasksChanged { environment_id, .. } => {
                Key::of(Kind::ScheduledTasks, environment_id)
            }

            // Retained for this computer's server.
            Update::NetworkAccessChanged(_) => Key::local(Kind::NetworkAccess),
            Update::LinkedEnvironmentsSetting(_) => Key::local(Kind::LinkedEnvironments),
            Update::LimitRecoverySettings(_) => Key::local(Kind::LimitRecovery),
            Update::WorktrunkSetting(_) => Key::local(Kind::Worktrunk),
            Update::TextGenerationSettings(_) => Key::local(Kind::TextGeneration),
            Update::AccessRequestsChanged(_) => Key::local(Kind::AccessRequests),

            // One-off. The snapshot is what `replay` makes; nobody publishes one.
            Update::Snapshot(_)
            // The selected thread's details, streamed once the window selects it.
            | Update::TranscriptLoaded { .. }
            | Update::ItemUpserted { .. }
            | Update::AssistantDelta { .. }
            | Update::TasksLoaded { .. }
            | Update::SubagentRunLoaded { .. }
            | Update::ContextLoaded { .. }
            | Update::BackgroundWorkLoaded { .. }
            | Update::Checkpoints { .. }
            | Update::QueueLoaded { .. }
            | Update::LinkedRead { .. }
            // Answers, errors, notices and progress.
            | Update::EditorOpened { .. }
            | Update::UsageRead { .. }
            | Update::LimitsRead { .. }
            | Update::IssueLoaded { .. }
            | Update::DiffLoaded { .. }
            | Update::Import(_)
            | Update::AddEnvironmentFinished { .. }
            | Update::ProjectCreateFailed { .. }
            | Update::ActionFailed { .. }
            | Update::DirectoryBrowsed { .. }
            | Update::LinksLoaded(_)
            | Update::TextGenerationModelSaveFailed(_)
            | Update::TitleRegenerationNotice(_)
            | Update::PairingLinkCreated(_)
            | Update::MachinesDiscovered(_)
            | Update::LinkEnvironmentFinished { .. }
            | Update::DraftWorktreesRead { .. }
            | Update::RefsLoaded { .. }
            | Update::DirectoryListed { .. }
            | Update::FileRead { .. }
            | Update::ScheduledTaskActionDone { .. }
            | Update::ArchivedLoaded { .. }
            | Update::GitStatusLoaded { .. }
            | Update::GitActionProgress { .. }
            | Update::GitActionFinished { .. }
            | Update::McpSignInStarted { .. }
            | Update::McpSignInCompleted { .. }
            | Update::OpenUrl(_)
            | Update::AttachmentLoaded { .. }
            | Update::EntriesSearched { .. }
            | Update::PaletteFilesSearched { .. }
            | Update::ThreadsSearched { .. }
            | Update::LaunchFailed { .. }
            | Update::ProviderUpdateFinished { .. } => return,
        };
        self.values.insert(key, update.clone());
    }

    /// What a new subscriber is sent before anything live: the snapshot, then every retained
    /// value.
    pub fn replay(&self) -> impl Iterator<Item = Update> {
        std::iter::once(Update::Snapshot(self.snapshot.clone()))
            .chain(self.values.values().cloned())
    }

    pub fn environment(&self, id: &EnvironmentId) -> Option<&Environment> {
        self.snapshot.environments.iter().find(|e| &e.id == id)
    }

    pub fn project(&self, id: &ProjectId) -> Option<&Project> {
        self.snapshot.projects.iter().find(|p| &p.id == id)
    }

    /// A thread of the live list.
    pub fn thread(&self, id: &ThreadId) -> Option<&ThreadShell> {
        self.snapshot.threads.iter().find(|t| &t.id == id)
    }

    /// A thread that left the live list, as an archived one.
    pub fn archived_thread(&self, id: &ThreadId) -> Option<&ThreadShell> {
        self.archived.get(id)
    }

    /// The live threads of a project.
    pub fn threads_in(&self, project: &ProjectId) -> impl Iterator<Item = &ThreadShell> {
        self.snapshot
            .threads
            .iter()
            .filter(move |t| &t.project_id == project)
    }

    fn archive_thread(&mut self, id: &ThreadId) {
        let threads = &mut self.snapshot.threads;
        if let Some(ix) = threads.iter().position(|t| &t.id == id) {
            let mut shell = threads.remove(ix);
            shell.archived = true;
            self.archived.insert(id.clone(), shell);
        }
    }

    fn forget_environment(&mut self, id: &EnvironmentId) {
        self.values
            .retain(|key, _| key.environment.as_ref() != Some(id));
        self.snapshot.environments.retain(|e| &e.id != id);
        self.snapshot.catalogs.retain(|(env, _)| env != id);
        let projects = self.snapshot.projects.iter();
        let gone = projects
            .filter(|p| &p.environment_id == id)
            .map(|p| p.id.clone())
            .collect();
        self.forget_projects(&gone);
    }

    fn forget_projects(&mut self, gone: &HashSet<ProjectId>) {
        self.snapshot.projects.retain(|p| !gone.contains(&p.id));
        self.snapshot
            .threads
            .retain(|t| !gone.contains(&t.project_id));
        self.archived.retain(|_, t| !gone.contains(&t.project_id));
    }
}

/// Whether two retained updates carry the same value for the same environment. Anything that
/// cannot be compared is different.
fn same_value(held: &Update, next: &Update) -> bool {
    use Update::*;
    match (held, next) {
        (NetworkAccessChanged(x), NetworkAccessChanged(y)) => x == y,
        (LinkedEnvironmentsSetting(x), LinkedEnvironmentsSetting(y)) => x == y,
        (LimitRecoverySettings(x), LimitRecoverySettings(y)) => x == y,
        (WorktrunkSetting(x), WorktrunkSetting(y)) => x == y,
        (TextGenerationSettings(x), TextGenerationSettings(y)) => x == y,
        (AccessRequestsChanged(x), AccessRequestsChanged(y)) => x == y,
        (
            EditorConfig {
                environment_id: a,
                config: x,
            },
            EditorConfig {
                environment_id: b,
                config: y,
            },
        ) => a == b && x == y,
        (
            ProviderSettings {
                environment_id: a,
                settings: x,
            },
            ProviderSettings {
                environment_id: b,
                settings: y,
            },
        ) => a == b && x == y,
        (
            MachineAccess {
                environment_id: a,
                access: x,
            },
            MachineAccess {
                environment_id: b,
                access: y,
            },
        ) => a == b && x == y,
        (
            ScheduledTasksChanged {
                environment_id: a,
                tasks: x,
            },
            ScheduledTasksChanged {
                environment_id: b,
                tasks: y,
            },
        ) => a == b && x == y,
        _ => false,
    }
}

fn upsert<T: Clone, K: PartialEq>(items: &mut Vec<T>, item: &T, key: impl Fn(&T) -> &K) {
    match items.iter().position(|e| key(e) == key(item)) {
        Some(ix) => items[ix] = item.clone(),
        None => items.push(item.clone()),
    }
}
