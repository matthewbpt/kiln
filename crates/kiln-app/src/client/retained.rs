//! Retained state: the latest value of everything a late subscriber needs to see the same world
//! as one that was there from the start.
//!
//! [`classify`] sorts every [`Update`]: part of the snapshot, retained under a
//! [`Key`], or one-off. A keyed value is stored as the update that carried it and replayed as
//! stored, so recording and replay cannot disagree.

use std::collections::{BTreeMap, HashMap, HashSet};

use crate::model::editor::EditorConfig;
use crate::model::providers::ProviderSettings;
use crate::model::{
    AccessRequests, Catalog, Environment, EnvironmentAccess, EnvironmentId, EnvironmentTasks,
    LimitRecoverySettings, NetworkAccess, Project, ProjectId, Snapshot, TextGenerationSettings,
    ThreadId, ThreadShell, Update,
};

#[cfg(test)]
mod tests;

/// Declares the retained kinds, each with the type of its value.
macro_rules! kinds {
    (
        computer { $($local:ident($local_value:ty)),* $(,)? }
        environment { $($each:ident($each_value:ty)),* $(,)? }
    ) => {
        /// The updates retained outside the snapshot, in replay order.
        #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
        enum Kind { $($local,)* $($each),* }

        /// What a retained update says, to tell a repeat of it. Comparison is derived, so a
        /// kind whose value cannot be compared does not compile.
        #[derive(PartialEq)]
        enum Value<'a> { $($local(&'a $local_value),)* $($each(&'a $each_value)),* }

        impl Value<'_> {
            fn kind(&self) -> Kind {
                match self {
                    $(Value::$local(_) => Kind::$local,)*
                    $(Value::$each(_) => Kind::$each,)*
                }
            }
        }

        #[cfg(test)]
        const KINDS: &[Kind] = &[$(Kind::$local,)* $(Kind::$each),*];

        #[cfg(test)]
        const PER_ENVIRONMENT: [Kind; [$(Kind::$each),*].len()] = [$(Kind::$each),*];
    };
}

kinds!(
    // This computer's server.
    computer {
        NetworkAccess(NetworkAccess),
        LinkedEnvironments(bool),
        LimitRecovery(LimitRecoverySettings),
        Worktrunk(bool),
        TextGeneration(Option<TextGenerationSettings>),
        AccessRequests(AccessRequests),
    }
    // Each environment.
    environment {
        EditorConfig(EditorConfig),
        ProviderSettings(ProviderSettings),
        MachineAccess(EnvironmentAccess),
        ScheduledTasks(EnvironmentTasks),
    }
);

/// What a retained value replaces: the earlier one of its kind, from the same environment.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Key {
    kind: Kind,
    /// `None` for a value of this computer's server.
    environment: Option<EnvironmentId>,
}

impl Key {
    fn of(environment: Option<&EnvironmentId>, value: &Value<'_>) -> Self {
        Self {
            kind: value.kind(),
            environment: environment.cloned(),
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
    /// The environments whose values are accepted. Every held project belongs to one.
    admitted: HashSet<EnvironmentId>,
    /// The environment of each thread a watcher sent: its project need not be held.
    thread_environments: HashMap<ThreadId, EnvironmentId>,
}

impl Retained {
    /// Accepts values that name `id`, until [`Update::EnvironmentRemoved`] is published for it.
    pub fn admit(&mut self, id: EnvironmentId) {
        self.admitted.insert(id);
    }

    /// Keeps what a late subscriber needs of `update` and says whether to send it. A retained
    /// value equal to the one held is not sent, and see [`Retained::reassert`].
    pub fn publish(&mut self, update: &Update) -> bool {
        if let Class::Retained(environment, value) = classify(update)
            && let Some(held) = self.values.get(&Key::of(environment, &value))
            && matches!(classify(held), Class::Retained(_, held) if held == value)
        {
            return false;
        }
        self.reassert(update)
    }

    /// The held [`Update::AccessRequestsChanged`], to re-assert.
    pub fn access_requests(&self) -> Option<&Update> {
        self.values.get(&Key {
            kind: Kind::AccessRequests,
            environment: None,
        })
    }

    /// As [`Retained::publish`], for what a watcher says of `environment`: nothing once that is
    /// not admitted. A thread sent this way is kept whether or not its project is held.
    pub fn publish_from(&mut self, environment: &EnvironmentId, update: &Update) -> bool {
        if !self.admitted.contains(environment) {
            return false;
        }
        if let Update::ThreadUpserted(shell) = update {
            self.thread_environments
                .insert(shell.id.clone(), environment.clone());
        }
        self.publish(update)
    }

    /// As [`Retained::publish`], but sends a value that repeats the held one: the window shows a
    /// change before the server answers, so after a refusal it has to hear the value again.
    /// `false` when `update` names an environment that is not admitted: it is not kept, and must
    /// not be sent either.
    pub fn reassert(&mut self, update: &Update) -> bool {
        match classify(update) {
            Class::Snapshot(change) => return self.apply(change),
            Class::Retained(environment, value) => {
                if environment.is_some_and(|id| !self.admitted.contains(id)) {
                    return false;
                }
                let key = Key::of(environment, &value);
                self.values.insert(key, update.clone());
            }
            Class::OneOff => {}
        }
        true
    }

    /// Makes a change to the snapshot, unless it is of an environment that is not admitted.
    fn apply(&mut self, change: Change<'_>) -> bool {
        match change {
            // From an environment that is not admitted.
            Change::Environment(Environment {
                id: environment_id, ..
            })
            | Change::Projects(environment_id, _)
            | Change::Project(Project { environment_id, .. })
            | Change::Catalog(environment_id, _)
                if !self.admitted.contains(environment_id) =>
            {
                return false;
            }
            // A thread names only its project. Without that, or a watcher's word for where it
            // is, it could be a removed environment's.
            Change::Thread(shell)
                if self.project(&shell.project_id).is_none()
                    && !self.thread_environments.contains_key(&shell.id) =>
            {
                return false;
            }

            Change::Environment(environment) => {
                upsert(&mut self.snapshot.environments, environment, |e| &e.id);
            }
            Change::EnvironmentRemoved(id) => self.forget_environment(id),
            Change::Projects(environment_id, projects) => {
                if !self.snapshot.project_lists.contains(environment_id) {
                    self.snapshot.project_lists.push(environment_id.clone());
                }
                for project in projects {
                    upsert(&mut self.snapshot.projects, project, |p| &p.id);
                }
            }
            Change::Project(project) => {
                upsert(&mut self.snapshot.projects, project, |p| &p.id);
            }
            Change::ProjectRemoved(id) => self.forget_projects(&HashSet::from([id.clone()])),
            Change::Thread(shell) => {
                self.archived.remove(&shell.id);
                upsert(&mut self.snapshot.threads, shell, |t| &t.id);
            }
            Change::ThreadRemoved(id) => self.archive_thread(id),
            Change::Catalog(environment_id, catalog) => {
                let entry = (environment_id.clone(), catalog.clone());
                upsert(&mut self.snapshot.catalogs, &entry, |(id, _)| id);
            }
        }
        true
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
        self.admitted.remove(id);
        self.values
            .retain(|key, _| key.environment.as_ref() != Some(id));
        self.snapshot.environments.retain(|e| &e.id != id);
        self.snapshot.catalogs.retain(|(env, _)| env != id);
        self.snapshot.project_lists.retain(|e| e != id);
        let projects = self.snapshot.projects.iter();
        let gone = projects
            .filter(|p| &p.environment_id == id)
            .map(|p| p.id.clone())
            .collect();
        self.forget_projects(&gone);
        // Threads whose project was never held.
        let theirs = &self.thread_environments;
        self.snapshot
            .threads
            .retain(|t| theirs.get(&t.id) != Some(id));
        self.archived
            .retain(|thread, _| theirs.get(thread) != Some(id));
        self.thread_environments.retain(|_, env| env != id);
    }

    fn forget_projects(&mut self, gone: &HashSet<ProjectId>) {
        self.snapshot.projects.retain(|p| !gone.contains(&p.id));
        let threads = self.snapshot.threads.iter().chain(self.archived.values());
        for thread in threads.filter(|t| gone.contains(&t.project_id)) {
            self.thread_environments.remove(&thread.id);
        }
        self.snapshot
            .threads
            .retain(|t| !gone.contains(&t.project_id));
        self.archived.retain(|_, t| !gone.contains(&t.project_id));
    }
}

/// What [`Retained`] does with an update.
enum Class<'a> {
    Snapshot(Change<'a>),
    /// Kept in place of the earlier value of its kind, from the same environment (`None` for
    /// this computer's server).
    Retained(Option<&'a EnvironmentId>, Value<'a>),
    OneOff,
}

/// A change to the snapshot.
enum Change<'a> {
    Environment(&'a Environment),
    EnvironmentRemoved(&'a EnvironmentId),
    /// An environment's first set of projects.
    Projects(&'a EnvironmentId, &'a [Project]),
    Project(&'a Project),
    ProjectRemoved(&'a ProjectId),
    Thread(&'a ThreadShell),
    ThreadRemoved(&'a ThreadId),
    Catalog(&'a EnvironmentId, &'a Catalog),
}

fn classify(update: &Update) -> Class<'_> {
    use Class::{OneOff, Retained, Snapshot};
    // No catch-all arm: a new update has to be classified here to compile.
    match update {
        // In the snapshot.
        Update::EnvironmentUpserted(environment) => Snapshot(Change::Environment(environment)),
        Update::EnvironmentRemoved(id) => Snapshot(Change::EnvironmentRemoved(id)),
        Update::InitialProjects {
            environment_id,
            projects,
        } => Snapshot(Change::Projects(environment_id, projects)),
        Update::ProjectUpserted(project) => Snapshot(Change::Project(project)),
        Update::ProjectRemoved(id) => Snapshot(Change::ProjectRemoved(id)),
        Update::ThreadUpserted(shell) => Snapshot(Change::Thread(shell)),
        Update::ThreadRemoved(id) => Snapshot(Change::ThreadRemoved(id)),
        Update::ProvidersUpdated {
            environment_id,
            catalog,
        } => Snapshot(Change::Catalog(environment_id, catalog)),

        // Retained for each environment.
        Update::EditorConfig {
            environment_id,
            config,
        } => Retained(Some(environment_id), Value::EditorConfig(config)),
        Update::ProviderSettings {
            environment_id,
            settings,
        } => Retained(Some(environment_id), Value::ProviderSettings(settings)),
        Update::MachineAccess {
            environment_id,
            access,
        } => Retained(Some(environment_id), Value::MachineAccess(access)),
        Update::ScheduledTasksChanged {
            environment_id,
            tasks,
        } => Retained(Some(environment_id), Value::ScheduledTasks(tasks)),

        // Retained for this computer's server.
        Update::NetworkAccessChanged(access) => Retained(None, Value::NetworkAccess(access)),
        Update::LinkedEnvironmentsSetting(on) => Retained(None, Value::LinkedEnvironments(on)),
        Update::LimitRecoverySettings(settings) => {
            Retained(None, Value::LimitRecovery(settings))
        }
        Update::WorktrunkSetting(on) => Retained(None, Value::Worktrunk(on)),
        Update::TextGenerationSettings(settings) => {
            Retained(None, Value::TextGeneration(settings))
        }
        Update::AccessRequestsChanged(requests) => {
            Retained(None, Value::AccessRequests(requests))
        }

        // One-off. The snapshot is what `replay` makes; nobody publishes one.
        Update::Snapshot(_)
        // The selected thread's details, streamed once the window selects it.
        | Update::TranscriptLoaded { .. }
        | Update::ItemUpserted { .. }
        | Update::AssistantDelta { .. }
        | Update::TasksLoaded { .. }
        | Update::SubagentRunLoaded { .. }
        | Update::RequestsLoaded { .. }
        | Update::ContextLoaded { .. }
        | Update::BackgroundWorkLoaded { .. }
        | Update::Checkpoints { .. }
        | Update::QueueLoaded { .. }
        | Update::WatchTold { .. }
        | Update::LinkedRead { .. }
        // Answers, errors, notices and progress.
        | Update::EditorOpened { .. }
        | Update::UsageRead { .. }
        | Update::LimitsRead { .. }
        | Update::IssueLoaded { .. }
        | Update::PullRequestRead { .. }
        | Update::DiffLoaded { .. }
        | Update::Import(_)
        | Update::AddEnvironmentFinished { .. }
        | Update::ProjectCreateFailed { .. }
        | Update::ActionFailed { .. }
        | Update::DirectoryBrowsed { .. }
        | Update::LinksLoaded(_)
        | Update::TextGenerationModelSaveFailed(_)
        | Update::ProvidersRefreshed(_)
        | Update::TitleRegenerationNotice(_)
        | Update::PairingLinkCreated(_)
        | Update::ConfirmServerAction { .. }
        | Update::ServerWork(_)
        | Update::ServerStopCutsOff(_)
        | Update::ServerStopped(_)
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
        | Update::CliLaunched { .. }
        | Update::CliResumed { .. }
        | Update::SurfaceLoaded { .. }
        | Update::SendRefused { .. }
        | Update::ProviderUpdateFinished { .. } => OneOff,
    }
}

fn upsert<T: Clone, K: PartialEq>(items: &mut Vec<T>, item: &T, key: impl Fn(&T) -> &K) {
    match items.iter().position(|e| key(e) == key(item)) {
        Some(ix) => items[ix] = item.clone(),
        None => items.push(item.clone()),
    }
}
