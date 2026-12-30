//! The real [`Backend`]: `kiln-client` connections to T3 servers (this computer's own and remote
//! ones) mapped into the view-model.
//!
//! One watcher task per environment mirrors its connection state and shell into
//! [`Update`]s (as diffs, so the UI never rebuilds everything); one more task mirrors the
//! *selected* thread's projection into transcript updates. Commands are mapped to protocol
//! commands and dispatched on the tokio runtime.

mod editor;
mod git_actions;
mod import;
pub mod map;
pub mod network;
mod provider_updates;
mod pull_requests;
mod retained;
mod usage;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use chrono::Utc;
use kiln_client::environment::{EnvironmentClient, LinkedThreadSubscription, ThreadSubscription};
use kiln_client::pairing::{ClientIdentity, PairingTarget};
use kiln_client::registry::EnvironmentRegistry;
use kiln_client::shell::ShellState;
use kiln_client::terminal::{LaunchOptions, TerminalClientError, TerminalRef};
use kiln_domain::pull_request_watch::Told;
use kiln_protocol::ids as wire_ids;
use kiln_protocol::terminal::{
    AGENT_TERMINAL_ID, TerminalAttachStreamEvent as TerminalEvent, TerminalError,
};
use kiln_protocol::terminal_thread;
use tokio::runtime::Handle;
use tokio::task::JoinHandle;

use crate::backend::{Backend, TerminalRequest};
use crate::model::{
    Catalog, Command, Environment, EnvironmentId, EnvironmentKind, ItemId, ItemKind, LaunchTarget,
    LinkAccess, Project, ProjectId, Surface, Task, TaskAction, ThreadCheckpoints, ThreadId,
    ThreadShell, TranscriptItem, Update,
};
use crate::terminal::remote::{RemoteCommand, RemoteEvent, RemoteLink};
use retained::Retained;

/// Label of this computer's server's environment.
pub const LOCAL_LABEL: &str = "Local";

// ---- pure mirroring --------------------------------------------------------------------

/// What the UI has been told about one environment, so a new shell state becomes a diff.
#[derive(Default)]
pub struct EnvMirror {
    environment: Option<Environment>,
    projects: HashMap<ProjectId, Project>,
    has_project_snapshot: bool,
    threads: HashMap<ThreadId, ThreadShell>,
}

impl EnvMirror {
    /// The updates that bring the UI from what it last saw to `environment` + `shell`.
    pub fn sync(&mut self, environment: Environment, shell: &ShellState) -> Vec<Update> {
        let mut updates = Vec::new();
        if self.environment.as_ref() != Some(&environment) {
            self.environment = Some(environment.clone());
            updates.push(Update::EnvironmentUpserted(environment.clone()));
        }

        let projects: HashMap<ProjectId, Project> = shell
            .projects
            .values()
            .map(|p| map::project(&environment.id, p))
            .map(|p| (p.id.clone(), p))
            .collect();
        if !self.has_project_snapshot && shell.cursor.is_some() {
            self.has_project_snapshot = true;
            updates.push(Update::InitialProjects {
                environment_id: environment.id.clone(),
                projects: projects.values().cloned().collect(),
            });
        } else {
            for (id, project) in &projects {
                if self.projects.get(id) != Some(project) {
                    updates.push(Update::ProjectUpserted(project.clone()));
                }
            }
        }
        for id in self
            .projects
            .keys()
            .filter(|id| !projects.contains_key(*id))
        {
            updates.push(Update::ProjectRemoved(id.clone()));
        }
        self.projects = projects;

        let threads: HashMap<ThreadId, ThreadShell> = shell
            .threads
            .values()
            .map(|t| map::thread_shell(t, false))
            .chain(
                shell
                    .archived_threads
                    .values()
                    .map(|t| map::thread_shell(t, true)),
            )
            .map(|t| (t.id.clone(), t))
            .collect();
        for (id, thread) in &threads {
            if self.threads.get(id) != Some(thread) {
                updates.push(Update::ThreadUpserted(thread.clone()));
            }
        }
        for id in self.threads.keys().filter(|id| !threads.contains_key(*id)) {
            updates.push(Update::ThreadRemoved(id.clone()));
        }
        self.threads = threads;
        updates
    }
}

/// Diff the mapped transcript and retain shared items wherever their values are unchanged.
fn transcript_updates(
    thread_id: &ThreadId,
    prev: Option<&[Arc<TranscriptItem>]>,
    next: &mut [Arc<TranscriptItem>],
) -> Vec<Update> {
    let appended_only = prev.is_some_and(|prev| {
        prev.len() <= next.len() && prev.iter().zip(next.iter()).all(|(a, b)| a.id == b.id)
    });
    let prev_items = prev.unwrap_or_default();
    if !appended_only {
        if !prev_items.is_empty() {
            let by_id: HashMap<_, _> = prev_items.iter().map(|item| (&item.id, item)).collect();
            for item in next.iter_mut() {
                if let Some(&previous) = by_id.get(&item.id)
                    && previous == item
                {
                    *item = Arc::clone(previous);
                }
            }
        }
        return vec![Update::TranscriptLoaded {
            thread_id: thread_id.clone(),
            items: next.to_vec(),
        }];
    }
    let mut updates = Vec::new();
    for (index, item) in next.iter_mut().enumerate() {
        if let Some(previous) = prev_items.get(index)
            && previous == item
        {
            *item = Arc::clone(previous);
        } else {
            updates.push(Update::ItemUpserted {
                thread_id: thread_id.clone(),
                item: Arc::clone(item),
            });
        }
    }
    updates
}

// ---- the backend -----------------------------------------------------------------------

/// What a refused command was about, so the server's view of it can be shown again.
enum Failed<'a> {
    Thread(&'a ThreadId),
    Project(&'a ProjectId),
}

/// Sends updates to every subscriber, and knows which environment a thread or project is in.
#[derive(Default)]
struct Hub {
    subscribers: Vec<async_channel::Sender<Update>>,
    /// What a late subscriber needs to see the same world.
    retained: Retained,
    /// Where each known thread lives. An archived thread leaves the live stream but can still be
    /// unarchived or deleted, and those commands go to its environment, so it stays here.
    thread_env: HashMap<ThreadId, EnvironmentId>,
}

impl Hub {
    /// Publishes `update`: a retained value equal to the one held is dropped.
    fn broadcast(&mut self, update: Update) {
        // Locates only threads of held projects, so none of an environment not admitted.
        self.locate_threads(&update);
        if self.retained.publish(&update) {
            self.send(update);
        }
    }

    /// Publishes what a watcher says of `environment`, unless that has been removed.
    fn broadcast_from(&mut self, environment: &EnvironmentId, update: Update) {
        self.locate_threads(&update);
        if self.retained.publish_from(environment, &update) {
            self.send(update);
        }
    }

    /// Sends a retained value even if it is the one held, to undo what the window shows.
    fn reassert(&mut self, update: Update) {
        if self.retained.reassert(&update) {
            self.send(update);
        }
    }

    fn send(&mut self, update: Update) {
        self.subscribers
            .retain(|tx| tx.try_send(update.clone()).is_ok());
    }

    /// A subscriber that is sent the retained state, then everything broadcast from now on.
    fn subscribe(&mut self) -> async_channel::Receiver<Update> {
        let (tx, rx) = async_channel::unbounded();
        for update in self.retained.replay() {
            let _ = tx.try_send(update);
        }
        self.subscribers.push(tx);
        rx
    }

    fn project_env(&self, id: &ProjectId) -> Option<&EnvironmentId> {
        Some(&self.retained.project(id)?.environment_id)
    }

    /// Keeps `thread_env` up to date. Runs before `update` is retained: a removed project's
    /// threads are still held.
    fn locate_threads(&mut self, update: &Update) {
        match update {
            Update::ThreadUpserted(shell) => {
                if let Some(env) = self.project_env(&shell.project_id).cloned() {
                    self.thread_env.insert(shell.id.clone(), env);
                }
            }
            Update::ProjectRemoved(id) => {
                for thread in self.retained.threads_in(id) {
                    self.thread_env.remove(&thread.id);
                }
            }
            Update::EnvironmentRemoved(id) => self.thread_env.retain(|_, env| env != id),
            _ => {}
        }
    }
}

/// The thread the UI shows, and the live subscription feeding its transcript.
#[derive(Default)]
struct Selection {
    wanted: Option<ThreadId>,
    active: Option<ActiveThread>,
}

struct ActiveThread {
    thread_id: ThreadId,
    task: JoinHandle<()>,
    /// Dropping the last handle interrupts the server stream.
    subscription: ActiveSubscription,
}

enum ActiveSubscription {
    Thread(#[allow(dead_code)] ThreadSubscription),
    /// A thread read through the environment that holds the link to its own.
    Linked(LinkedThreadSubscription),
}

/// A thread of a linked environment the UI asked to read: where, and through which environment.
#[derive(Clone)]
struct LinkedTarget {
    via: EnvironmentId,
    environment_id: String,
    thread_id: ThreadId,
}

impl Drop for Shared {
    fn drop(&mut self) {
        if let Some(task) = self.network_task.get_mut().unwrap().take() {
            task.abort();
        }
    }
}

impl Drop for ActiveThread {
    fn drop(&mut self) {
        self.task.abort();
    }
}

struct Shared {
    handle: Handle,
    registry: Arc<EnvironmentRegistry>,
    local_environment_id: Option<String>,
    identity: ClientIdentity,
    hub: Mutex<Hub>,
    /// The reads of the open thread's waiting children, by thread.
    request_watches: Mutex<HashMap<ThreadId, tokio::task::JoinHandle<()>>>,
    selection: Mutex<Selection>,
    /// The stand-in threads the UI shows reads of linked threads under.
    linked_targets: Mutex<HashMap<ThreadId, LinkedTarget>>,
    watchers: Mutex<HashMap<String, JoinHandle<()>>>,
    /// The app's own server, when there is one.
    host: std::sync::OnceLock<Arc<crate::host::ServerControl>>,
    /// Mirrors [`Shared::host`] into the view; stopped with the backend.
    network_task: Mutex<Option<JoinHandle<()>>>,
    /// The state directory (`KILN_HOME`), where imported server settings are written.
    home: std::sync::OnceLock<std::path::PathBuf>,
    /// The import wizard's open source.
    import: Mutex<Option<import::ImportSession>>,
    /// Settings → Usage's recent answers.
    usage: kiln_client::usage::UsageStore,
}

impl Shared {
    /// This computer's server's client.
    fn local_client(&self) -> Option<Arc<EnvironmentClient>> {
        self.registry.get(self.local_environment_id.as_deref()?)
    }

    fn broadcast(&self, update: Update) {
        self.hub.lock().unwrap().broadcast(update);
    }

    fn reassert(&self, update: Update) {
        self.hub.lock().unwrap().reassert(update);
    }

    /// Sends the access requests held, even if unchanged. Read under the hub's lock, so a newer
    /// value from the watcher is never followed by an older one.
    fn reassert_access_requests(&self) {
        let mut hub = self.hub.lock().unwrap();
        if let Some(held) = hub.retained.access_requests().cloned() {
            hub.reassert(held);
        }
    }

    /// Sends what the config says of `client`'s providers, even if unchanged. Read under the
    /// hub's lock, so it cannot overtake a later value from the watcher.
    fn reassert_provider_settings(&self, client: &EnvironmentClient) {
        let mut hub = self.hub.lock().unwrap();
        if let Some(settings) = provider_settings(client) {
            hub.reassert(Update::ProviderSettings {
                environment_id: EnvironmentId::new(client.environment_id()),
                settings,
            });
        }
    }

    fn environment_of(&self, thread_id: &ThreadId) -> Option<Arc<EnvironmentClient>> {
        let env = self.hub.lock().unwrap().thread_env.get(thread_id)?.clone();
        self.registry.get(env.as_str())
    }

    /// A child's answer that failed: says so where the user is (the child's transcript is not on
    /// screen), and reads its requests afresh, so the card the answer removed comes back.
    fn reassert_requests(self: &Arc<Self>, thread_id: &ThreadId, message: String) {
        let mut watched = self.request_watches.lock().unwrap();
        let Some(task) = watched.remove(thread_id) else {
            return;
        };
        task.abort();
        self.broadcast(Update::ActionFailed { message });
        if let Some(task) = self.watch_thread_requests(thread_id) {
            watched.insert(thread_id.clone(), task);
        }
    }

    fn watch_thread_requests(
        self: &Arc<Self>,
        thread_id: &ThreadId,
    ) -> Option<tokio::task::JoinHandle<()>> {
        // `subscribe_thread` spawns on the ambient runtime.
        let _runtime = self.handle.enter();
        let client = self.environment_of(thread_id)?;
        let subscription = client.subscribe_thread(&wire_ids::ThreadId::new(thread_id.as_str()));
        Some(self.handle.spawn(mirror_requests(
            self.clone(),
            thread_id.clone(),
            subscription,
        )))
    }

    /// Reads the pending requests of exactly these threads, the open thread's waiting children.
    fn watch_requests(self: &Arc<Self>, threads: Vec<ThreadId>) {
        let mut watched = self.request_watches.lock().unwrap();
        watched.retain(|id, task| {
            let keep = threads.contains(id);
            if !keep {
                task.abort();
                self.broadcast(Update::RequestsLoaded {
                    thread_id: id.clone(),
                    items: Vec::new(),
                });
            }
            keep
        });
        for thread_id in threads {
            if watched.contains_key(&thread_id) {
                continue;
            }
            // Not known yet: asked again when the set next changes.
            if let Some(task) = self.watch_thread_requests(&thread_id) {
                watched.insert(thread_id, task);
            }
        }
    }

    /// Starts the subscription for the wanted thread once its environment's shell knows it.
    fn ensure_subscription(self: &Arc<Self>) {
        // Called from the UI thread too, and `subscribe_thread` spawns on the ambient runtime.
        let _runtime = self.handle.enter();
        let mut selection = self.selection.lock().unwrap();
        let Some(wanted) = selection.wanted.clone() else {
            selection.active = None;
            return;
        };
        if selection
            .active
            .as_ref()
            .is_some_and(|a| a.thread_id == wanted)
        {
            return;
        }
        selection.active = None;
        let linked = self.linked_targets.lock().unwrap().get(&wanted).cloned();
        if let Some(target) = linked {
            let Some(client) = self.registry.get(target.via.as_str()) else {
                return;
            };
            let subscription = client.subscribe_linked_thread(
                &target.environment_id,
                &wire_ids::ThreadId::new(target.thread_id.as_str()),
            );
            let task = self.handle.spawn(mirror_linked(
                self.clone(),
                wanted.clone(),
                subscription.clone(),
            ));
            selection.active = Some(ActiveThread {
                thread_id: wanted,
                task,
                subscription: ActiveSubscription::Linked(subscription),
            });
            return;
        }
        let Some(client) = self.environment_of(&wanted) else {
            return;
        };
        let wire_id = wire_ids::ThreadId::new(wanted.as_str());
        let known = {
            let shell = client.shell().read();
            shell.threads.contains_key(&wire_id) || shell.archived_threads.contains_key(&wire_id)
        };
        if !known {
            // A thread we just asked the server to create: the shell watcher retries.
            return;
        }
        let subscription = client.subscribe_thread(&wire_id);
        let task = self.handle.spawn(mirror_thread(
            self.clone(),
            wanted.clone(),
            subscription.clone(),
        ));
        selection.active = Some(ActiveThread {
            thread_id: wanted,
            task,
            subscription: ActiveSubscription::Thread(subscription),
        });
    }

    /// The read of a linked thread the UI has on screen.
    fn active_linked(&self, id: &ThreadId) -> Option<LinkedThreadSubscription> {
        let selection = self.selection.lock().unwrap();
        let active = selection.active.as_ref().filter(|a| &a.thread_id == id)?;
        match &active.subscription {
            ActiveSubscription::Linked(subscription) => Some(subscription.clone()),
            ActiveSubscription::Thread(_) => None,
        }
    }

    /// Starts (or stops) a watcher per registered environment.
    fn sync_watchers(self: &Arc<Self>) {
        let current = self.registry.environments().get();
        let mut watchers = self.watchers.lock().unwrap();
        let gone: Vec<String> = watchers
            .keys()
            .filter(|id| !current.contains_key(*id))
            .cloned()
            .collect();
        for id in gone {
            if let Some(task) = watchers.remove(&id) {
                task.abort();
            }
            self.broadcast(Update::EnvironmentRemoved(EnvironmentId::new(id)));
        }
        for (id, client) in current {
            watchers.entry(id).or_insert_with_key(|id| {
                // Before the watcher starts: anything it publishes has to be accepted.
                let mut hub = self.hub.lock().unwrap();
                hub.retained.admit(EnvironmentId::new(id));
                drop(hub);
                self.handle.spawn(watch_environment(self.clone(), client))
            });
        }
    }

    fn facts(&self, thread_id: &ThreadId) -> map::ThreadFacts {
        let Some(client) = self.environment_of(thread_id) else {
            return map::ThreadFacts::default();
        };
        let id = wire_ids::ThreadId::new(thread_id.as_str());
        let shell = client.shell().read();
        match shell.threads.get(&id) {
            Some(thread) => map::ThreadFacts {
                active_run_id: thread.active_run_id.clone(),
                untitled: thread.title == "New thread",
                model_selection: Some(thread.model_selection.clone()),
                runtime_mode: Some(thread.runtime_mode),
            },
            None => map::ThreadFacts::default(),
        }
    }

    /// A thread or project command the server refused: tell the user, and re-assert the
    /// server's view of the thread so an optimistic change does not stay on screen.
    fn report_action_failure(&self, what: Failed<'_>, title: &str, error: impl std::fmt::Display) {
        tracing::warn!("{title}: {error}");
        self.broadcast(Update::ActionFailed {
            message: format!("{title}: {error}"),
        });
        match what {
            Failed::Thread(id) => {
                let known = {
                    let hub = self.hub.lock().unwrap();
                    hub.retained
                        .thread(id)
                        .or_else(|| hub.retained.archived_thread(id))
                        .cloned()
                };
                if let Some(shell) = known {
                    self.broadcast(Update::ThreadUpserted(shell));
                }
            }
            Failed::Project(id) => {
                let known = self.hub.lock().unwrap().retained.project(id).cloned();
                if let Some(project) = known {
                    self.broadcast(Update::ProjectUpserted(project));
                }
            }
        }
    }

    fn report_failure(
        self: &Arc<Self>,
        thread_id: &ThreadId,
        what: &str,
        error: impl std::fmt::Display,
    ) {
        tracing::warn!(thread = thread_id.as_str(), "{what}: {error}");
        self.broadcast(Update::ItemUpserted {
            thread_id: thread_id.clone(),
            item: Arc::new(TranscriptItem {
                turn: Default::default(),
                id: ItemId::new(format!("error-{}", uuid::Uuid::new_v4())),
                created_at: Utc::now(),
                kind: ItemKind::Error {
                    message: format!("{what}: {error}"),
                    usage_limit: None,
                },
            }),
        });
        self.reassert_thread(thread_id);
        self.reassert_requests(thread_id, format!("{what}: {error}"));
    }

    /// The server would not take a message: says why beside the composer.
    fn refuse_send(&self, thread_id: &ThreadId, message_id: &ItemId, text: &str, message: &str) {
        tracing::warn!(thread = thread_id.as_str(), "message refused: {message}");
        self.broadcast(Update::SendRefused {
            thread_id: thread_id.clone(),
            message_id: message_id.clone(),
            text: text.to_owned(),
            message: message.to_owned(),
        });
        self.reassert_thread(thread_id);
    }

    /// Repeats the server's view, so a failed send does not leave the thread "running".
    fn reassert_thread(&self, thread_id: &ThreadId) {
        let known = self.hub.lock().unwrap().retained.thread(thread_id).cloned();
        if let Some(shell) = known {
            self.broadcast(Update::ThreadUpserted(shell));
        }
    }
}

/// Stops its task when dropped.
struct AbortOnDrop(JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Publishes the environment's scheduled tasks each time the server's list changes.
async fn mirror_scheduled_tasks(shared: Arc<Shared>, client: Arc<EnvironmentClient>) {
    let environment_id = EnvironmentId::new(client.environment_id().as_str());
    let subscription = client.subscribe_scheduled_tasks();
    let mut changes = subscription.state().subscribe();
    loop {
        let tasks = map::scheduled_tasks(&subscription.state().read());
        shared.broadcast(Update::ScheduledTasksChanged {
            environment_id: environment_id.clone(),
            tasks,
        });
        if !changes.changed().await {
            return;
        }
    }
}

async fn watch_environment(shared: Arc<Shared>, client: Arc<EnvironmentClient>) {
    let id = client.environment_id();
    let kind = if shared.local_environment_id.as_deref() == Some(id.as_str()) {
        EnvironmentKind::Local
    } else {
        EnvironmentKind::Remote
    };
    // Mirrors the environment's scheduled tasks for as long as this watcher lives.
    let _tasks = AbortOnDrop(tokio::spawn(mirror_scheduled_tasks(
        shared.clone(),
        client.clone(),
    )));
    // This computer's access requests (Kiln-only), for the approval prompt and Settings.
    let _access_requests = (kind == EnvironmentKind::Local).then(|| {
        AbortOnDrop(tokio::spawn(mirror_access_requests(
            shared.clone(),
            client.clone(),
        )))
    });
    let mut connection = client.connection_state().subscribe();
    let mut shell = client.shell().subscribe();
    let mut config = client.config().subscribe();
    let mut mirror = EnvMirror::default();
    let mut catalog: Option<Catalog> = None;
    let mut read_access_for: Option<(bool, Option<bool>)> = None;
    loop {
        // Once connected (and when its Linked environments switch turns), read what this app may
        // do there, for Settings → Connections → Machines.
        let ready = client.connection_state().get()
            == kiln_client::supervisor::ConnectionState::Ready
            && client.config().read().is_some();
        let seen = (ready, linked_environments_setting(&client));
        if !ready {
            read_access_for = None;
        } else if read_access_for != Some(seen) {
            read_access_for = Some(seen);
            let (shared, client) = (shared.clone(), client.clone());
            tokio::spawn(async move { read_machine_access(&shared, &client).await });
        }
        let label = match kind {
            EnvironmentKind::Local => LOCAL_LABEL.to_owned(),
            EnvironmentKind::Remote => client.record().label,
        };
        let can = |name: &str| {
            let config = client.config().read();
            let capabilities = config.as_ref().map(|c| &c.environment.capabilities.other);
            capabilities.is_some_and(|capabilities| map::capability(capabilities, name))
        };
        let environment = Environment {
            scratch_root: client.config().read().as_ref().and_then(|c| {
                let root = c.other.get("scratchWorkspaceRoot")?.as_str()?;
                Some(root.to_owned())
            }),
            telegram: can(kiln_protocol::telegram::CAPABILITY),
            pull_request_watch: can("threadPullRequestWatch"),
            pull_request_checks: can("pullRequestChecks"),
            terminal_threads: client
                .config()
                .read()
                .as_ref()
                .and_then(|c| map::terminal_threads(&c.environment.capabilities.other)),
            scheduled_tasks: client
                .config()
                .read()
                .as_ref()
                .map(|c| map::task_support(&c.environment.capabilities.other))
                .unwrap_or_default(),
            ..map::environment(&id, &label, kind, &client.connection_state().get())
        };
        let updates = {
            let state = client.shell().read();
            mirror.sync(environment, &state)
        };
        {
            let environment_id = EnvironmentId::new(id.as_str());
            let mut hub = shared.hub.lock().unwrap();
            for update in updates {
                hub.broadcast_from(&environment_id, update);
            }
        }
        let next_editors = client
            .config()
            .read()
            .as_ref()
            .map(|config| crate::model::editor::EditorConfig {
                installed: config.available_editors.clone(),
                targets: config.remote_open_targets.clone().unwrap_or_default(),
            })
            .unwrap_or_default();
        shared.broadcast(Update::EditorConfig {
            environment_id: EnvironmentId::new(id.as_str()),
            config: next_editors,
        });
        let next = client.config().read().as_ref().map(|c| {
            let mut catalog = Catalog::from_wire(&c.providers);
            catalog.preferences =
                crate::model::model_picker::Preferences::from_settings(&c.settings);
            catalog
        });
        if let Some(next) = next
            && catalog.as_ref() != Some(&next)
        {
            catalog = Some(next.clone());
            shared.broadcast(Update::ProvidersUpdated {
                environment_id: EnvironmentId::new(id.as_str()),
                catalog: next,
            });
        }
        if kind == EnvironmentKind::Local {
            for update in local_settings(&client, ready) {
                shared.broadcast(update);
            }
        }
        // Settings → Providers keeps a snapshot for each environment.
        if let Some(settings) = provider_settings(&client) {
            shared.broadcast(Update::ProviderSettings {
                environment_id: EnvironmentId::new(id.as_str()),
                settings,
            });
        }
        shared.ensure_subscription();
        tokio::select! {
            more = connection.changed() => if !more { break },
            more = shell.changed() => if !more { break },
            more = config.changed() => if !more { break },
        }
    }
}

/// What Settings shows of this computer's server's settings. A switch is left out until the
/// config has it (a T3 server has no worktrunk one); text generation says it is unavailable.
fn local_settings(client: &EnvironmentClient, ready: bool) -> impl Iterator<Item = Update> {
    let text_generation = ready.then(|| text_generation_settings(client)).flatten();
    [
        linked_environments_setting(client).map(Update::LinkedEnvironmentsSetting),
        limit_recovery_settings(client).map(Update::LimitRecoverySettings),
        worktrunk_setting_of(client).map(Update::WorktrunkSetting),
        Some(Update::TextGenerationSettings(text_generation)),
    ]
    .into_iter()
    .flatten()
}

/// The usage-limit settings in an environment's config, once it is known.
fn limit_recovery_settings(
    client: &EnvironmentClient,
) -> Option<crate::model::LimitRecoverySettings> {
    crate::model::LimitRecoverySettings::from_settings(&client.config().read().as_ref()?.settings)
}

/// Whether an environment's `config.settings.worktreeManager` is `"worktrunk"` (Kiln servers
/// only; `None` when the server has no such setting).
fn worktrunk_setting_of(client: &EnvironmentClient) -> Option<bool> {
    let config = client.config().read();
    let manager = config
        .as_ref()?
        .settings
        .get(WORKTREE_MANAGER_KEY)?
        .as_str()?;
    Some(manager == WORKTRUNK)
}

const WORKTREE_MANAGER_KEY: &str = kiln_server::server_settings::WORKTREE_MANAGER_KEY;
const WORKTRUNK: &str = kiln_server::server_settings::WORKTREE_MANAGERS[1];

const TEXT_GENERATION_MODEL: &str = kiln_server::settings_store::TEXT_GENERATION_MODEL;

fn text_generation_settings(
    client: &EnvironmentClient,
) -> Option<crate::model::TextGenerationSettings> {
    let config = client.config().read();
    let config = config.as_ref()?;
    let selection =
        serde_json::from_value(config.settings.get(TEXT_GENERATION_MODEL)?.clone()).ok()?;
    let mut catalog = Catalog::from_wire(&config.providers).for_text_generation();
    catalog.preferences = crate::model::model_picker::Preferences::from_settings(&config.settings);
    Some(crate::model::TextGenerationSettings {
        selection: map::model_selection(&selection),
        catalog,
        environment: EnvironmentId::new(client.record().environment_id.as_str()),
    })
}

/// Settings → Providers: an environment's provider instances and statuses, once its config is
/// known.
fn provider_settings(
    client: &EnvironmentClient,
) -> Option<crate::model::providers::ProviderSettings> {
    let config = client.config().read();
    let config = config.as_ref()?;
    Some(crate::model::providers::ProviderSettings::from_config(
        &config.settings,
        &config.providers,
    ))
}

/// `config.settings.linkedEnvironmentsEnabled` of an environment, once its config is known.
fn linked_environments_setting(client: &EnvironmentClient) -> Option<bool> {
    client
        .config()
        .read()
        .as_ref()?
        .settings
        .get("linkedEnvironmentsEnabled")?
        .as_bool()
}

async fn mirror_access_requests(shared: Arc<Shared>, client: Arc<EnvironmentClient>) {
    let subscription = client.subscribe_access_requests();
    let state = subscription.state().clone();
    let mut changes = state.subscribe();
    let mut collecting: std::collections::HashSet<String> = Default::default();
    loop {
        let next = state
            .read()
            .snapshot
            .as_ref()
            .map(crate::model::discovery::parse_access_requests);
        if let Some(next) = next {
            // "Show in this app" was granted: collect the client pairing and save it.
            for request in &next.outgoing {
                let ready = request
                    .parts
                    .environment
                    .as_ref()
                    .is_some_and(|p| p.status == "ready");
                if ready && collecting.insert(request.request_id.clone()) {
                    shared.handle.spawn(save_granted_environment(
                        shared.clone(),
                        client.clone(),
                        request.request_id.clone(),
                    ));
                }
            }
            shared.broadcast(Update::AccessRequestsChanged(next));
        }
        if !changes.changed().await {
            return;
        }
    }
}

/// Collects the client pairing an approved access request brought (`kiln.accessRequests.collect`,
/// only for the session that asked) and pairs with it, as "Add environment" would.
async fn save_granted_environment(
    shared: Arc<Shared>,
    client: Arc<EnvironmentClient>,
    request_id: String,
) {
    let granted = client
        .call(
            "kiln.accessRequests.collect",
            serde_json::json!({"requestId": request_id}),
        )
        .await;
    // Another of this computer's apps asked: it collects its own.
    let Ok(granted) = granted else { return };
    let (Some(url), Some(credential)) = (granted["url"].as_str(), granted["credential"].as_str())
    else {
        return;
    };
    let target = match PairingTarget::from_host_and_code(url, credential) {
        Ok(target) => target,
        Err(error) => {
            shared.broadcast(Update::ActionFailed {
                message: format!("Could not add the machine to this app: {error}"),
            });
            return;
        }
    };
    if let Err(error) = shared.registry.pair(&target, &shared.identity).await {
        shared.broadcast(Update::ActionFailed {
            message: format!("Could not add the machine to this app: {error}"),
        });
    }
}

/// What this app can read of `client`'s environment with its session there: its scopes, its
/// links (with `access:read`), whether it offers links, and whether it is a Kiln.
async fn read_machine_access(shared: &Arc<Shared>, client: &Arc<EnvironmentClient>) {
    use kiln_client::peer_links::session_scopes;
    let scopes = session_scopes(client).await.ok().map(|scopes| {
        scopes
            .iter()
            .map(|s| s.as_str().to_owned())
            .collect::<Vec<_>>()
    });
    let readable = scopes
        .as_ref()
        .is_some_and(|s| s.iter().any(|s| s == "access:read"));
    let links = if readable {
        client
            .call("peerLinks.list", serde_json::json!({}))
            .await
            .ok()
            .map(|result| crate::model::links::parse_links(&result))
    } else {
        None
    };
    let kiln = client.config().read().as_ref().map(|config| {
        config
            .environment
            .capabilities
            .other
            // Kiln's descriptor capability (LINK2); a T3 server has none.
            .contains_key("kilnRemoteWorktreeTasks")
    });
    // Removed and added again while this was reading: the answer is about the old client.
    let current = shared.registry.get(&client.environment_id());
    if current.is_some_and(|current| !Arc::ptr_eq(&current, client)) {
        return;
    }
    shared.broadcast(Update::MachineAccess {
        environment_id: EnvironmentId::new(client.environment_id()),
        access: crate::model::EnvironmentAccess {
            scopes,
            links,
            links_enabled: linked_environments_setting(client),
            kiln,
        },
    });
}

async fn mirror_thread(shared: Arc<Shared>, thread_id: ThreadId, subscription: ThreadSubscription) {
    let state = subscription.state().clone();
    let mut changes = state.subscribe();
    let mut prev: Option<Vec<Arc<TranscriptItem>>> = None;
    let mut checkpoints: Option<ThreadCheckpoints> = None;
    // A failure that was already there when the thread opened is old news.
    let mut told_failure: Option<Option<String>> = None;
    let mut tasks: Option<Vec<Task>> = None;
    let mut subagent_run: Option<Option<crate::model::subagent_bar::SubagentRun>> = None;
    let mut queue: Option<crate::model::ThreadQueue> = None;
    let mut watch_told: Option<Told> = None;
    let mut context: Option<Option<crate::model::usage::ContextWindow>> = None;
    let mut background: Option<Vec<crate::model::background::BackgroundTask>> = None;
    loop {
        let next_checkpoints = state.read().projection.as_ref().map(map::checkpoints);
        if let Some(next) = next_checkpoints
            && checkpoints.as_ref() != Some(&next)
        {
            checkpoints = Some(next.clone());
            shared.broadcast(Update::Checkpoints {
                thread_id: thread_id.clone(),
                checkpoints: next,
            });
        }
        // A rewind the server could not do: the message stays in the composer, so say why.
        let failure = state
            .read()
            .projection
            .as_ref()
            .and_then(map::rollback_failure);
        if let (Some(known), Some(message)) = (&told_failure, &failure)
            && &failure != known
        {
            shared.broadcast(Update::ActionFailed {
                message: format!("Failed to rewind thread: {message}"),
            });
        }
        if state.read().projection.is_some() {
            told_failure = Some(failure);
        }
        let next_tasks = state.read().projection.as_ref().map(map::tasks);
        if let Some(next_tasks) = next_tasks
            && tasks.as_ref() != Some(&next_tasks)
        {
            tasks = Some(next_tasks.clone());
            shared.broadcast(Update::TasksLoaded {
                thread_id: thread_id.clone(),
                tasks: next_tasks,
            });
        }
        let next_run = state.read().projection.as_ref().map(map::subagent_run);
        if let Some(next_run) = next_run
            && subagent_run.as_ref() != Some(&next_run)
        {
            subagent_run = Some(next_run.clone());
            shared.broadcast(Update::SubagentRunLoaded {
                thread_id: thread_id.clone(),
                run: next_run,
            });
        }
        let next_context = state.read().projection.as_ref().map(usage::context_window);
        if let Some(next_context) = next_context
            && context.as_ref() != Some(&next_context)
        {
            context = Some(next_context.clone());
            shared.broadcast(Update::ContextLoaded {
                thread_id: thread_id.clone(),
                context: next_context,
            });
        }
        let next_background = state.read().projection.as_ref().map(map::background_work);
        if let Some(next_background) = next_background
            && background.as_ref() != Some(&next_background)
        {
            background = Some(next_background.clone());
            shared.broadcast(Update::BackgroundWorkLoaded {
                thread_id: thread_id.clone(),
                tasks: next_background,
            });
        }
        let next_queue = state.read().projection.as_ref().map(map::queue);
        if let Some(next_queue) = next_queue
            && queue.as_ref() != Some(&next_queue)
        {
            queue = Some(next_queue.clone());
            shared.broadcast(Update::QueueLoaded {
                thread_id: thread_id.clone(),
                queue: next_queue,
            });
        }
        let next_told = state.read().projection.as_ref().map(map::watch_told);
        if let Some(next_told) = next_told
            && watch_told.as_ref() != Some(&next_told)
        {
            watch_told = Some(next_told.clone());
            shared.broadcast(Update::WatchTold {
                thread_id: thread_id.clone(),
                told: next_told,
            });
        }
        let next = state.read().projection.as_ref().map(map::shared_transcript);
        if let Some(mut next) = next {
            for update in transcript_updates(&thread_id, prev.as_deref(), &mut next) {
                shared.broadcast(update);
            }
            prev = Some(next);
        }
        if !changes.changed().await {
            break;
        }
    }
}

async fn mirror_requests(
    shared: Arc<Shared>,
    thread_id: ThreadId,
    subscription: ThreadSubscription,
) {
    let mut changes = subscription.state().subscribe();
    let mut prev: Option<Vec<Arc<TranscriptItem>>> = None;
    loop {
        let next = subscription
            .state()
            .read()
            .projection
            .as_ref()
            .map(|projection| {
                let mut items = map::shared_transcript(projection);
                items.retain(|item| crate::model::child_requests::needs_the_user(item));
                items
            });
        if let Some(next) = next
            && prev.as_ref() != Some(&next)
        {
            prev = Some(next.clone());
            shared.broadcast(Update::RequestsLoaded {
                thread_id: thread_id.clone(),
                items: next,
            });
        }
        if !changes.changed().await {
            break;
        }
    }
}

/// Keeps the UI's stand-in for a linked environment's thread current: its transcript, and how
/// the read is going.
async fn mirror_linked(
    shared: Arc<Shared>,
    thread_id: ThreadId,
    subscription: LinkedThreadSubscription,
) {
    let state = subscription.state().clone();
    let mut changes = state.subscribe();
    let mut prev: Option<Vec<Arc<TranscriptItem>>> = None;
    let mut told: Option<crate::model::LinkedRead> = None;
    loop {
        // Of one moment, and the transcript told first: "no earlier turns left" must not be told
        // before the last page is.
        let (next, read) = {
            let now = state.read();
            let next = now.projection.as_ref().map(map::shared_transcript);
            (next, map::linked_read(&now))
        };
        if let Some(mut next) = next {
            for update in transcript_updates(&thread_id, prev.as_deref(), &mut next) {
                shared.broadcast(update);
            }
            prev = Some(next);
        }
        if told.as_ref() != Some(&read) {
            told = Some(read.clone());
            shared.broadcast(Update::LinkedRead {
                thread_id: thread_id.clone(),
                read,
            });
        }
        if !changes.changed().await {
            break;
        }
    }
}

pub struct ClientBackend {
    shared: Arc<Shared>,
    /// Commands run one after another, so a new thread's `thread.create` always reaches the
    /// server before the first message sent to it.
    commands: tokio::sync::mpsc::UnboundedSender<Command>,
    _tasks: [JoinHandle<()>; 2],
}

impl ClientBackend {
    /// `local_environment_id` is this computer's server's environment, labelled "Local".
    pub fn new(
        handle: Handle,
        registry: Arc<EnvironmentRegistry>,
        local_environment_id: Option<String>,
    ) -> Self {
        let shared = Arc::new(Shared {
            handle: handle.clone(),
            registry,
            local_environment_id,
            identity: ClientIdentity::default(),
            hub: Mutex::default(),
            selection: Mutex::default(),
            request_watches: Mutex::default(),
            linked_targets: Mutex::default(),
            watchers: Mutex::default(),
            host: std::sync::OnceLock::new(),
            network_task: Mutex::new(None),
            home: std::sync::OnceLock::new(),
            import: Mutex::new(None),
            usage: Default::default(),
        });
        let watcher = handle.spawn({
            let shared = shared.clone();
            async move {
                let mut changes = shared.registry.environments().subscribe();
                loop {
                    shared.sync_watchers();
                    if !changes.changed().await {
                        break;
                    }
                }
            }
        });
        let (commands, mut queue) = tokio::sync::mpsc::unbounded_channel();
        let worker = handle.spawn({
            let shared = shared.clone();
            async move {
                while let Some(command) = queue.recv().await {
                    run_command(&shared, command).await;
                }
            }
        });
        ClientBackend {
            shared,
            commands,
            _tasks: [watcher, worker],
        }
    }

    /// Where server settings are written by an import.
    pub fn with_home(self, home: std::path::PathBuf) -> Self {
        let _ = self.shared.home.set(home);
        self
    }

    fn import(&self, request: crate::model::import::ImportRequest) {
        use crate::model::import::ImportRequest;
        let shared = self.shared.clone();
        match request {
            ImportRequest::Load(source) => {
                self.shared.handle.spawn(import::load(shared, source));
            }
            ImportRequest::Run { plan, settings } => {
                self.shared
                    .handle
                    .spawn(import::run(shared, plan, settings));
            }
            ImportRequest::Cancel => import::cancel(&shared),
        }
    }

    fn add_environment(&self, target: String, code: Option<String>) {
        let shared = self.shared.clone();
        self.shared.handle.spawn(async move {
            let parsed = match code.as_deref().map(str::trim).filter(|c| !c.is_empty()) {
                Some(code) => PairingTarget::from_host_and_code(&target, code),
                None => PairingTarget::parse(&target),
            };
            let result = match parsed {
                Ok(target) => shared
                    .registry
                    .pair(&target, &shared.identity)
                    .await
                    .map(|_| ())
                    .map_err(|e| e.to_string()),
                Err(error) => Err(error.to_string()),
            };
            shared.broadcast(Update::AddEnvironmentFinished {
                error: result.err(),
            });
        });
    }

    /// This computer's server, which holds this computer's links.
    fn local_client(&self) -> Option<Arc<EnvironmentClient>> {
        self.shared
            .registry
            .get(self.shared.local_environment_id.as_deref()?)
    }

    /// Settings → Labs → Linked environments: `server.updateSettings` on this computer's server,
    /// as T3's switch does. Its config stream brings the change back; a failure puts back what
    /// the server still holds.
    fn set_linked_environments(&self, enabled: bool) {
        let shared = self.shared.clone();
        let client = self.local_client();
        self.shared.handle.spawn(async move {
            let Some(client) = client else {
                shared.broadcast(Update::ActionFailed {
                    message: "Could not change Linked environments: this computer's server is not connected".into(),
                });
                return;
            };
            let patch = serde_json::json!({"patch": {"linkedEnvironmentsEnabled": enabled}});
            if let Err(error) = client.call("server.updateSettings", patch).await {
                shared.broadcast(Update::ActionFailed {
                    message: format!("Could not change Linked environments: {error}"),
                });
                if let Some(held) = linked_environments_setting(&client) {
                    shared.reassert(Update::LinkedEnvironmentsSetting(held));
                }
            }
        });
    }

    /// Settings → Threads → Usage limits: `server.updateSettings` on this computer's server, as
    /// T3's switches do. Its config stream brings the change back; a failure puts back what the
    /// server still holds.
    fn set_limit_recovery_setting(
        &self,
        setting: crate::model::LimitRecoverySetting,
        enabled: bool,
    ) {
        let shared = self.shared.clone();
        let client = self.local_client();
        self.shared.handle.spawn(async move {
            let label = setting.label();
            let Some(client) = client else {
                shared.broadcast(Update::ActionFailed {
                    message: format!(
                        "Could not change {label}: this computer's server is not connected"
                    ),
                });
                return;
            };
            let patch = serde_json::json!({"patch": {setting.key(): enabled}});
            if let Err(error) = client.call("server.updateSettings", patch).await {
                shared.broadcast(Update::ActionFailed {
                    message: format!("Could not change {label}: {error}"),
                });
                if let Some(held) = limit_recovery_settings(&client) {
                    shared.reassert(Update::LimitRecoverySettings(held));
                }
            }
        });
    }

    /// Settings → Threads → Worktrees: `server.updateSettings` `worktreeManager` on this computer's
    /// server. Its config stream brings the change back; a failure puts back what the server
    /// still holds.
    fn set_worktrunk(&self, enabled: bool) {
        let shared = self.shared.clone();
        let client = self.local_client();
        self.shared.handle.spawn(async move {
            let Some(client) = client else {
                shared.broadcast(Update::ActionFailed {
                    message: "Could not change Worktrunk: this computer's server is not connected"
                        .into(),
                });
                return;
            };
            let manager = kiln_server::server_settings::WORKTREE_MANAGERS[usize::from(enabled)];
            let patch = serde_json::json!({"patch": {WORKTREE_MANAGER_KEY: manager}});
            if let Err(error) = client.call("server.updateSettings", patch).await {
                shared.broadcast(Update::ActionFailed {
                    message: format!("Could not change Worktrunk: {error}"),
                });
                if let Some(held) = worktrunk_setting_of(&client) {
                    shared.reassert(Update::WorktrunkSetting(held));
                }
            }
        });
    }

    fn set_text_generation_model(&self, selection: crate::model::ModelSelection) {
        let shared = self.shared.clone();
        let client = self.local_client();
        self.shared.handle.spawn(async move {
            let result = if let Some(client) = client {
                client.call("server.updateSettings", serde_json::json!({
                    "patch": {TEXT_GENERATION_MODEL: map::wire_model_selection(&selection, None)}
                })).await.map(|_| ()).map_err(|error| error.to_string())
            } else {
                Err("this computer's server is not connected".into())
            };
            if let Err(error) = result {
                shared.broadcast(Update::TextGenerationModelSaveFailed(format!(
                    "Could not change the text generation model: {error}"
                )));
            }
        });
    }

    /// Settings → Providers: `server.updateSettings` with a `providerInstanceMutation` on this
    /// computer's server, as T3's Providers page sends it. Its config stream brings the change
    /// back (settings and provider statuses).
    fn mutate_provider_instance(&self, mutation: serde_json::Value) {
        let shared = self.shared.clone();
        let client = self.local_client();
        self.shared.handle.spawn(async move {
            let Some(client) = client else {
                shared.broadcast(Update::ActionFailed {
                    message:
                        "Could not change the provider: this computer's server is not connected"
                            .into(),
                });
                return;
            };
            let payload = serde_json::json!({"patch": {}, "providerInstanceMutation": mutation});
            if let Err(error) = client.call("server.updateSettings", payload).await {
                shared.broadcast(Update::ActionFailed {
                    message: format!("Could not change the provider: {error}"),
                });
                shared.reassert_provider_settings(&client);
            }
        });
    }

    /// Settings → Providers' refresh: the server looks for the CLIs again and re-checks them.
    /// Always ends with [`Update::ProvidersRefreshed`], which ends the page's "refreshing" state.
    fn refresh_providers(&self) {
        let shared = self.shared.clone();
        let client = self.local_client();
        self.shared.handle.spawn(async move {
            let result = async {
                let client = client.ok_or("this computer's server is not connected")?;
                // As the config stream is subscribed, so the answer's providers list the same
                // commands.
                let input = serde_json::json!({"usageLimitsCommand": true});
                let answer = client
                    .call("server.refreshProviders", input)
                    .await
                    .map_err(|error| error.to_string())?;
                if let Some(providers) = answer["providers"].as_array() {
                    client.apply_refreshed_providers(providers);
                    shared.reassert_provider_settings(&client);
                }
                Ok::<_, String>(())
            }
            .await;
            shared.broadcast(Update::ProvidersRefreshed(
                result.map_err(|error| format!("Could not refresh providers: {error}")),
            ));
        });
    }

    /// The limits strip opened on a stale reading: the thread's environment re-reads the
    /// provider's allowance. Fresh windows come back on its config stream (`providerStatuses`);
    /// T3 answers a `limitsOnly` refresh with no providers. A failure keeps the old reading.
    fn refresh_usage_limits(&self, thread_id: &ThreadId, instance_id: String) {
        let Some(client) = self.shared.environment_of(thread_id) else {
            return;
        };
        self.shared.handle.spawn(async move {
            let input = serde_json::json!({
                "limitsOnly": true,
                "instanceId": instance_id,
                "fresh": true,
            });
            if let Err(error) = client.call("server.refreshProviders", input).await {
                tracing::warn!(%error, "usage limits refresh failed");
            }
        });
    }

    /// The composer's popup opened: the environment reads the skills the provider offers in the
    /// composer's folder. They come back on its config stream; a failure keeps the ones shown.
    fn refresh_workspace_skills(
        &self,
        environment_id: &EnvironmentId,
        instance_id: String,
        cwd: String,
    ) {
        let Some(client) = self.shared.registry.get(environment_id.as_str()) else {
            return;
        };
        self.shared.handle.spawn(async move {
            let input = serde_json::json!({"instanceId": instance_id, "cwd": cwd});
            if let Err(error) = client.call("server.refreshProviders", input).await {
                tracing::warn!(%error, "reading the folder's skills failed");
            }
        });
    }

    /// Settings → Usage: reads a window from each environment at once, passing on each state.
    fn read_usage(
        &self,
        environment_ids: Vec<EnvironmentId>,
        window: kiln_protocol::usage::UsageSummaryInput,
        refresh: bool,
    ) {
        use kiln_client::usage::{ReadMode, Reading, UsageFailure};
        let mode = if refresh {
            ReadMode::Refresh
        } else {
            ReadMode::Open
        };
        for environment_id in environment_ids {
            let shared = self.shared.clone();
            let window = window.clone();
            self.shared.handle.spawn(async move {
                let publish = |reading| {
                    shared.broadcast(Update::UsageRead {
                        environment_id: environment_id.clone(),
                        window: window.clone(),
                        reading,
                    });
                };
                match shared.registry.get(environment_id.as_str()) {
                    Some(client) => {
                        shared
                            .usage
                            .read(environment_id.as_str(), &*client, &window, mode, publish)
                            .await;
                    }
                    None => publish(Reading {
                        failure: Some(UsageFailure::NotConnected),
                        ..Reading::default()
                    }),
                }
            });
        }
    }

    /// Settings → Usage → Limits. Fresh windows come back on each environment's config stream.
    fn refresh_limits(&self, environment_ids: Vec<EnvironmentId>, automatic: bool) {
        for environment_id in environment_ids {
            let shared = self.shared.clone();
            self.shared.handle.spawn(async move {
                if let Some(client) = shared.registry.get(environment_id.as_str()) {
                    shared
                        .usage
                        .refresh_limits(environment_id.as_str(), &*client, automatic)
                        .await;
                }
                shared.broadcast(Update::LimitsRead {
                    environment_id,
                    automatic,
                });
            });
        }
    }

    /// Reads the links of this computer's server into the view.
    fn refresh_links(&self) {
        let shared = self.shared.clone();
        let client = self.local_client();
        self.shared.handle.spawn(async move {
            refresh_links(&shared, client).await;
        });
    }

    /// Reads again what this app knows of every environment (scopes, links).
    fn refresh_machines(&self) {
        let shared = self.shared.clone();
        let clients: Vec<_> = self
            .shared
            .registry
            .environments()
            .read()
            .values()
            .cloned()
            .collect();
        for client in clients.into_iter().filter(|c| c.session().is_some()) {
            let shared = shared.clone();
            self.shared
                .handle
                .spawn(async move { read_machine_access(&shared, &client).await });
        }
    }

    /// Links this computer and a saved environment with this app's sessions on both, as T3's
    /// `linkWithMintedCode`: a code minted on the machine linked to, `peerLinks.link` on the
    /// other.
    fn link_machine(
        &self,
        environment_id: String,
        direction: crate::model::LinkDirection,
        access: LinkAccess,
    ) {
        use kiln_client::peer_links::{LinkTarget, link_with_minted_code, reachable_urls};
        let shared = self.shared.clone();
        let local = self.local_client();
        let remote = self.shared.registry.get(&environment_id);
        // The addresses this computer's server answers on beyond itself.
        let local_urls: Vec<String> = self
            .shared
            .host
            .get()
            .map(|host| {
                host.status()
                    .endpoints
                    .iter()
                    .map(|e| e.url.clone())
                    .collect()
            })
            .unwrap_or_default();
        self.shared.handle.spawn(async move {
            let (Some(local), Some(remote)) = (local, remote) else {
                shared.broadcast(Update::ActionFailed {
                    message: "Could not link: this app is not connected to both machines.".into(),
                });
                return;
            };
            let Some(access) = kiln_protocol::peer::McpClientAccess::ALL
                .into_iter()
                .find(|a| a.as_str() == access.wire())
            else {
                return;
            };
            fn target_of<'a>(client: &'a EnvironmentClient, extra: &[String]) -> LinkTarget<'a> {
                LinkTarget {
                    client,
                    environment_id: client.environment_id(),
                    label: client.record().label,
                    urls: reachable_urls(client, extra),
                }
            }
            let result = match direction {
                crate::model::LinkDirection::HereToIt => {
                    link_with_minted_code(&local, target_of(&remote, &[]), access).await
                }
                crate::model::LinkDirection::ItToHere => {
                    let mut target = target_of(&local, &local_urls);
                    target.label = local
                        .config()
                        .read()
                        .as_ref()
                        .map(|c| c.environment.label.clone())
                        .unwrap_or(target.label);
                    link_with_minted_code(&remote, target, access).await
                }
            };
            if let Err(error) = result {
                shared.broadcast(Update::ActionFailed {
                    message: format!("Could not link {}: {error}", remote.record().label),
                });
            }
            refresh_links(&shared, Some(local.clone())).await;
            read_machine_access(&shared, &remote).await;
        });
    }

    /// Forgets a saved environment's link to this computer, with this app's session there.
    fn unlink_machine(&self, environment_id: String) {
        let shared = self.shared.clone();
        let remote = self.shared.registry.get(&environment_id);
        let local_id = self.shared.local_environment_id.clone();
        self.shared.handle.spawn(async move {
            let (Some(remote), Some(local_id)) = (remote, local_id) else {
                return;
            };
            if let Err(error) = remote
                .call(
                    "peerLinks.unlink",
                    serde_json::json!({"environmentId": local_id}),
                )
                .await
            {
                shared.broadcast(Update::ActionFailed {
                    message: format!(
                        "Could not forget {}'s link: {}",
                        remote.record().label,
                        map::peer_link_error(&error)
                    ),
                });
            }
            read_machine_access(&shared, &remote).await;
        });
    }

    /// Registers a folder as a project; the server's shell stream brings the project back.
    fn create_project(
        &self,
        environment_id: EnvironmentId,
        project_id: ProjectId,
        title: String,
        workspace_root: String,
    ) {
        let shared = self.shared.clone();
        let client = self.shared.registry.get(environment_id.as_str());
        self.shared.handle.spawn(async move {
            let failure = match client {
                None => Some("The environment is not available.".to_owned()),
                Some(client) => {
                    let mutation =
                        map::create_project_mutation(&project_id, &title, &workspace_root);
                    match serde_json::to_value(&mutation) {
                        Ok(payload) => client
                            .call(kiln_protocol::project::PROJECTS_MUTATE, payload)
                            .await
                            .err()
                            .map(|error| map::project_error(&error)),
                        Err(error) => Some(error.to_string()),
                    }
                }
            };
            if let Some(message) = failure {
                tracing::warn!("adding project {workspace_root}: {message}");
                shared.broadcast(Update::ProjectCreateFailed {
                    project_id,
                    message,
                });
            }
        });
    }

    /// Creates a thread from a new-thread draft's first send. The thread shows up through the
    /// shell stream; a refusal comes back as [`Update::LaunchFailed`].
    fn launch_thread(&self, command: Command) {
        let Command::LaunchThread {
            thread_id,
            environment_id,
            ..
        } = &command
        else {
            return;
        };
        let (thread_id, client) = (
            thread_id.clone(),
            self.shared.registry.get(environment_id.as_str()),
        );
        let shared = self.shared.clone();
        self.shared.handle.spawn(async move {
            let update = match launch(client, &command).await {
                Ok(None) => return,
                Ok(Some(launched)) => Update::CliLaunched {
                    thread_id,
                    start_error: launched.start_error,
                },
                Err(message) => {
                    tracing::warn!("starting thread {}: {message}", thread_id.as_str());
                    Update::LaunchFailed { thread_id, message }
                }
            };
            shared.broadcast(update);
        });
    }

    /// Reads what a thread runs in (Kiln-only).
    fn load_surface(&self, thread_id: ThreadId) {
        let shared = self.shared.clone();
        let client = shared.environment_of(&thread_id);
        self.shared.handle.spawn(async move {
            let surface = match client {
                Some(client) => read_surface(&client, &thread_id).await,
                None => None,
            };
            shared.broadcast(Update::SurfaceLoaded { thread_id, surface });
        });
    }

    /// The pane follows the CLI by itself; the answer matters when there is none.
    fn resume_cli(&self, thread_id: ThreadId) {
        let shared = self.shared.clone();
        let client = shared.environment_of(&thread_id);
        self.shared.handle.spawn(async move {
            let input = serde_json::json!({"threadId": thread_id.as_str()});
            let error = match client {
                Some(client) => client
                    .call(terminal_thread::RESUME, input)
                    .await
                    .err()
                    .map(|error| map::project_error(&error)),
                None => Some("The environment is not available.".into()),
            };
            shared.broadcast(Update::CliResumed { thread_id, error });
        });
    }

    /// Sends a project command (rename, archive, remove); the shell stream brings the change
    /// back. A refusal is reported to the user.
    fn mutate_project(&self, command: Command) {
        let (Some(title), Some(payload)) = (
            map::action_failure_title(&command),
            map::project_mutation(&command),
        ) else {
            return;
        };
        let project_id = match &command {
            Command::RenameProject { project_id, .. }
            | Command::SetProjectArchived { project_id, .. }
            | Command::SetProjectPinned { project_id, .. }
            | Command::UpdateProject { project_id, .. }
            | Command::DeleteProject { project_id } => project_id.clone(),
            _ => return,
        };
        let shared = self.shared.clone();
        let client = {
            let hub = shared.hub.lock().unwrap();
            hub.project_env(&project_id)
                .and_then(|env| shared.registry.get(env.as_str()))
        };
        self.shared.handle.spawn(async move {
            let failure = match client {
                None => Some("The environment is not available.".to_owned()),
                Some(client) => client
                    .call(kiln_protocol::project::PROJECTS_MUTATE, payload)
                    .await
                    .err()
                    .map(|error| map::project_error(&error)),
            };
            if let Some(message) = failure {
                shared.report_action_failure(Failed::Project(&project_id), title, message);
            }
        });
    }

    /// Fetches an image a message carries, for its thumbnail.
    fn load_attachment(&self, thread_id: ThreadId, attachment: crate::model::MessageAttachment) {
        let shared = self.shared.clone();
        let client = shared.environment_of(&thread_id);
        self.shared.handle.spawn(async move {
            let result = match client {
                None => Err("The environment is not available.".to_owned()),
                Some(client) => {
                    let wire = kiln_protocol::orchestration::ChatAttachment {
                        kind: "image".into(),
                        id: wire_ids::ChatAttachmentId::new(attachment.id.as_str()),
                        name: attachment.name.clone(),
                        mime_type: attachment.mime_type.clone(),
                        size_bytes: attachment.size_bytes,
                        source: None,
                    };
                    client
                        .fetch_attachment(&wire)
                        .await
                        .map(Arc::<[u8]>::from)
                        .map_err(|error| error.to_string())
                }
            };
            shared.broadcast(Update::AttachmentLoaded {
                attachment_id: attachment.id,
                result,
            });
        });
    }

    /// Fetches a page `html_render` showed and draws it with this machine's headless Chrome at
    /// the reply column's width, twice as sharp, in the app's appearance.
    fn load_html_render(
        &self,
        thread_id: ThreadId,
        attachment_id: String,
        title: String,
        appearance: kiln_html::Appearance,
    ) {
        let shared = self.shared.clone();
        let client = shared.environment_of(&thread_id);
        self.shared.handle.spawn(async move {
            let result = match client {
                None => Err("The environment is not available.".to_owned()),
                Some(client) => match client
                    .fetch_html_render(&attachment_id, &kiln_html::reference::file_name(&title))
                    .await
                {
                    Ok(bytes) => {
                        draw_html_render(String::from_utf8_lossy(&bytes).into_owned(), appearance)
                            .await
                            .map(Arc::<[u8]>::from)
                    }
                    Err(error) => Err(error.to_string()),
                },
            };
            shared.broadcast(Update::AttachmentLoaded {
                attachment_id: crate::model::html_render_key(&attachment_id, appearance),
                result,
            });
        });
    }

    /// Opens a page `html_render` showed in the browser, served sandboxed by its environment.
    fn open_html_render(&self, thread_id: ThreadId, attachment_id: String, title: String) {
        let shared = self.shared.clone();
        let client = shared.environment_of(&thread_id);
        self.shared.handle.spawn(async move {
            let result = match client {
                None => Err("The environment is not available.".to_owned()),
                Some(client) => client
                    .html_render_url(&attachment_id, &kiln_html::reference::file_name(&title))
                    .await
                    .map_err(|error| error.to_string()),
            };
            shared.broadcast(Update::OpenUrl(result));
        });
    }

    /// Fetches an image a message names by path, as a `media-file` asset of its thread's
    /// environment (the same way for a local or a remote one).
    fn load_markdown_image(&self, thread_id: ThreadId, source: String) {
        let shared = self.shared.clone();
        let client = shared.environment_of(&thread_id);
        self.shared.handle.spawn(async move {
            let path = crate::model::markdown_images::media_path(&source);
            let result = match client {
                None => Err("The environment is not available.".to_owned()),
                Some(client) => client
                    .fetch_media_image(thread_id.as_str(), &path, crate::model::IMAGE_MAX_BYTES)
                    .await
                    .map(Arc::<[u8]>::from)
                    .map_err(|error| error.to_string()),
            };
            shared.broadcast(Update::AttachmentLoaded {
                attachment_id: crate::model::markdown_image_key(&thread_id, &source),
                result,
            });
        });
    }

    /// Reads the archived threads of an environment (the archived browser).
    fn load_archived(&self, environment_id: EnvironmentId) {
        let shared = self.shared.clone();
        let client = self.shared.registry.get(environment_id.as_str());
        self.shared.handle.spawn(async move {
            let result = match client {
                None => Err("The environment is not available.".to_owned()),
                Some(client) => match client
                    .call(
                        "orchestration.getArchivedShellSnapshot",
                        serde_json::json!({}),
                    )
                    .await
                {
                    Ok(value) => map::archived_snapshot(&environment_id, &value),
                    Err(error) => Err(map::project_error(&error)),
                },
            };
            shared.broadcast(Update::ArchivedLoaded {
                environment_id,
                result,
            });
        });
    }

    /// Runs one `scheduledTasks.*` request and reports how it went. The list itself follows
    /// the subscription, so nothing here sends it back.
    fn scheduled_call(
        &self,
        environment_id: EnvironmentId,
        action: TaskAction,
        tag: &'static str,
        input: serde_json::Value,
    ) {
        let shared = self.shared.clone();
        let client = self.shared.registry.get(environment_id.as_str());
        self.shared.handle.spawn(async move {
            let result = match client {
                None => Err("The environment is not available.".to_owned()),
                Some(client) => client
                    .call(tag, input)
                    .await
                    .map(|_| ())
                    .map_err(|error| map::project_error(&error)),
            };
            shared.broadcast(Update::ScheduledTaskActionDone { action, result });
        });
    }

    /// Reads a linked issue's live state (`issues.detail`): the sidebar badge's colour and the
    /// header chip's hover card.
    fn load_issue(&self, environment_id: EnvironmentId, link: crate::model::IssueRef) {
        let shared = self.shared.clone();
        let client = self.shared.registry.get(environment_id.as_str());
        self.shared.handle.spawn(async move {
            let result = match client {
                None => Err("The environment is not available.".to_owned()),
                Some(client) => client
                    .call("issues.detail", map::issue_detail_input(&link))
                    .await
                    .map_err(|error| map::project_error(&error))
                    .and_then(|value| map::issue_status(&value)),
            };
            shared.broadcast(Update::IssueLoaded {
                id: link.id,
                result,
            });
        });
    }

    /// Reads a project folder's git refs (the draft's base-branch picker).
    fn load_refs(&self, environment_id: EnvironmentId, cwd: String, query: String, cursor: u64) {
        let shared = self.shared.clone();
        let client = self.shared.registry.get(environment_id.as_str());
        self.shared.handle.spawn(async move {
            let result = match client {
                None => Err("The environment is not available.".to_owned()),
                Some(client) => client
                    .call("vcs.listRefs", map::list_refs_input(&cwd, &query, cursor))
                    .await
                    .map(|value| map::ref_list(&value))
                    .map_err(|error| map::project_error(&error)),
            };
            shared.broadcast(Update::RefsLoaded {
                environment_id,
                cwd,
                query,
                cursor,
                result,
            });
        });
    }

    fn read_draft_worktrees(
        &self,
        request_id: uuid::Uuid,
        environment_id: EnvironmentId,
        cwd: String,
        cursor: u64,
        branch: Option<String>,
    ) {
        let shared = self.shared.clone();
        let client = self.shared.registry.get(environment_id.as_str());
        self.shared.handle.spawn(async move {
            let mut input = serde_json::json!({"cwd": cwd, "refKind": "local"});
            if let Some(branch) = branch {
                input["query"] = branch.into();
                input["limit"] = 1.into();
            } else {
                input["limit"] = 200.into();
                if cursor > 0 {
                    input["cursor"] = cursor.into();
                }
            }
            let result = match client {
                None => Err("The environment is not available.".to_owned()),
                Some(client) => client
                    .call("vcs.listRefs", input)
                    .await
                    .map(|value| map::ref_list(&value))
                    .map_err(|error| map::project_error(&error)),
            };
            shared.broadcast(Update::DraftWorktreesRead { request_id, result });
        });
    }

    /// Reads a thread folder's git status (the header's Git actions).
    fn load_git_status(&self, thread_id: ThreadId, environment_id: EnvironmentId, cwd: String) {
        let shared = self.shared.clone();
        let client = self.shared.registry.get(environment_id.as_str());
        self.shared.handle.spawn(async move {
            let result = match client {
                None => Err("The environment is not available.".to_owned()),
                Some(client) => client
                    .call("vcs.refreshStatus", serde_json::json!({"cwd": cwd}))
                    .await
                    .map(|value| git_actions::status(&value))
                    .map_err(|error| map::project_error(&error)),
            };
            shared.broadcast(Update::GitStatusLoaded { thread_id, result });
        });
    }

    /// Runs a stacked git action and reports each step it takes.
    fn run_git_action(&self, command: Command) {
        let Command::RunGitAction {
            thread_id,
            environment_id,
            cwd,
            project_id,
            action_id,
            action,
            commit_message,
            feature_branch,
            file_paths,
        } = command
        else {
            return;
        };
        let shared = self.shared.clone();
        let client = self.shared.registry.get(environment_id.as_str());
        self.shared.handle.spawn(async move {
            let finish = |result| {
                shared.broadcast(Update::GitActionFinished {
                    thread_id: thread_id.clone(),
                    action_id: action_id.clone(),
                    result,
                });
            };
            let Some(session) = client.as_ref().and_then(|c| c.session()) else {
                return finish(Err("Not connected to the server.".to_owned()));
            };
            let request = crate::model::RunRequest {
                action,
                commit_message,
                feature_branch,
                file_paths,
            };
            let input = git_actions::run_input(
                &action_id,
                &cwd,
                &request,
                thread_id.as_str(),
                project_id.as_str(),
            );
            let mut stream = session.stream("git.runStackedAction", input);
            let mut failed = None;
            let mut done = None;
            while let Some(item) = stream.next().await {
                match item {
                    Ok(event) => match git_actions::progress(&event) {
                        git_actions::Progress::Step { label, output } => {
                            shared.broadcast(Update::GitActionProgress {
                                thread_id: thread_id.clone(),
                                action_id: action_id.clone(),
                                label,
                                output,
                            });
                        }
                        git_actions::Progress::Finished(result) => done = Some(result),
                        git_actions::Progress::Failed(message) => failed = Some(message),
                        git_actions::Progress::Ignored => {}
                    },
                    // The stream's own failure repeats `action_failed`, which said more.
                    Err(error) => {
                        failed.get_or_insert_with(|| git_actions::failure_message(&error));
                        break;
                    }
                }
            }
            finish(match (done, failed) {
                (Some(result), _) => Ok(result),
                (None, Some(message)) => Err(message),
                (None, None) => Err("The action ended without a result.".to_owned()),
            });
        });
    }

    /// Fast-forwards a thread folder's branch (`vcs.pull`).
    fn pull_git_branch(
        &self,
        thread_id: ThreadId,
        environment_id: EnvironmentId,
        cwd: String,
        action_id: String,
    ) {
        let shared = self.shared.clone();
        let client = self.shared.registry.get(environment_id.as_str());
        self.shared.handle.spawn(async move {
            let result = match client {
                None => Err("The environment is not available.".to_owned()),
                Some(client) => client
                    .call("vcs.pull", serde_json::json!({"cwd": cwd}))
                    .await
                    .map(|value| git_actions::pulled(&value))
                    .map_err(|error| {
                        match &error {
                            kiln_client::environment::MutationError::Rejected {
                                error: value,
                                ..
                            } => value["detail"].as_str().map(str::to_owned),
                            _ => None,
                        }
                        .unwrap_or_else(|| map::project_error(&error))
                    }),
            };
            shared.broadcast(Update::GitActionFinished {
                thread_id,
                action_id,
                result,
            });
        });
    }

    /// Lists one folder of a workspace (the file tree).
    fn list_directory(&self, environment_id: EnvironmentId, cwd: String, directory: String) {
        let shared = self.shared.clone();
        let client = self.shared.registry.get(environment_id.as_str());
        self.shared.handle.spawn(async move {
            let result = match client {
                None => Err("The environment is not available.".to_owned()),
                Some(client) => client
                    .call(
                        "projects.listEntries",
                        map::list_entries_input(&cwd, &directory),
                    )
                    .await
                    .map(|value| map::file_entries(&value))
                    .map_err(|error| map::file_error(&error)),
            };
            shared.broadcast(Update::DirectoryListed {
                environment_id,
                cwd,
                directory,
                result,
            });
        });
    }

    /// Searches a workspace for matching paths (`projects.searchEntries`).
    fn search_entries(
        &self,
        environment_id: EnvironmentId,
        input: serde_json::Value,
        reply: impl FnOnce(Result<Vec<crate::model::FileEntry>, String>) -> Update + Send + 'static,
    ) {
        let shared = self.shared.clone();
        let client = self.shared.registry.get(environment_id.as_str());
        self.shared.handle.spawn(async move {
            let result = match client {
                None => Err("The environment is not available.".to_owned()),
                Some(client) => client
                    .call("projects.searchEntries", input)
                    .await
                    .map(|value| map::file_entries(&value))
                    .map_err(|error| map::file_error(&error)),
            };
            shared.broadcast(reply(result));
        });
    }

    /// Searches every message of each environment (`orchestration.searchThreads`); each answers on
    /// its own, so a slow machine does not hold up the rest.
    fn search_threads(&self, query: String, environment_ids: Vec<EnvironmentId>) {
        for environment_id in environment_ids {
            let shared = self.shared.clone();
            let client = self.shared.registry.get(environment_id.as_str());
            let query = query.clone();
            let environment = environment_id.clone();
            self.shared.handle.spawn(async move {
                let result = match client {
                    None => Err("The environment is not available.".to_owned()),
                    Some(client) => client
                        .call(
                            "orchestration.searchThreads",
                            map::search_threads_input(&query),
                        )
                        .await
                        .map(|value| map::search_hits(&environment, &value))
                        .map_err(|error| error.to_string()),
                };
                shared.broadcast(Update::ThreadsSearched {
                    query,
                    environment_id,
                    result,
                });
            });
        }
    }

    /// Reads a workspace file (the file viewer). A file that is not text is reported with its
    /// size instead of failing.
    fn read_file(&self, environment_id: EnvironmentId, cwd: String, path: String) {
        let shared = self.shared.clone();
        let client = self.shared.registry.get(environment_id.as_str());
        self.shared.handle.spawn(async move {
            let result = match client {
                None => Err("The environment is not available.".to_owned()),
                Some(client) => match client
                    .call("projects.readFile", map::read_file_input(&cwd, &path))
                    .await
                {
                    Ok(value) => map::file_text(&value),
                    Err(error) if map::is_binary_failure(&error) => {
                        let byte_length = client
                            .call("filesystem.getMetadata", map::metadata_input(&cwd, &path))
                            .await
                            .ok()
                            .and_then(|value| map::metadata_size(&value));
                        Ok(crate::model::FileBody::Binary { byte_length })
                    }
                    Err(error) => Err(map::file_error(&error)),
                },
            };
            shared.broadcast(Update::FileRead {
                environment_id,
                cwd,
                path,
                result,
            });
        });
    }

    /// Fetches an image of a thread's workspace for the file viewer, through a signed asset URL.
    fn read_image(
        &self,
        environment_id: EnvironmentId,
        cwd: String,
        thread_id: ThreadId,
        path: String,
    ) {
        let shared = self.shared.clone();
        let client = self.shared.registry.get(environment_id.as_str());
        self.shared.handle.spawn(async move {
            let result = match (client, crate::model::image_mime(&path)) {
                (None, _) => Err("The environment is not available.".to_owned()),
                (_, None) => Err("This file is not an image.".to_owned()),
                (Some(client), Some(mime)) => {
                    match client
                        .fetch_workspace_image(
                            thread_id.as_str(),
                            &path,
                            crate::model::IMAGE_MAX_BYTES,
                        )
                        .await
                    {
                        Ok(bytes) => Ok(crate::model::FileBody::Image {
                            bytes: Arc::from(bytes),
                            mime,
                        }),
                        Err(kiln_client::attachments::AttachmentError::TooLarge(byte_length)) => {
                            Ok(crate::model::FileBody::TooLarge { byte_length })
                        }
                        Err(error) => Err(error.to_string()),
                    }
                }
            };
            shared.broadcast(Update::FileRead {
                environment_id,
                cwd,
                path,
                result,
            });
        });
    }

    /// Lists the folders on an environment's machine under a partly typed path.
    fn browse_directory(&self, environment_id: EnvironmentId, partial_path: String) {
        let shared = self.shared.clone();
        let client = self.shared.registry.get(environment_id.as_str());
        self.shared.handle.spawn(async move {
            let result = match client {
                None => Err("The environment is not available.".to_owned()),
                Some(client) => {
                    let payload = serde_json::to_value(map::browse_input(&partial_path))
                        .expect("browse input serializes");
                    match client
                        .call(kiln_protocol::project::FILESYSTEM_BROWSE, payload)
                        .await
                    {
                        Ok(value) => serde_json::from_value::<
                            kiln_protocol::project::FilesystemBrowseResult,
                        >(value)
                        .map(|result| map::directory_listing(&result))
                        .map_err(|error| error.to_string()),
                        Err(error) => Err(map::project_error(&error)),
                    }
                }
            };
            shared.broadcast(Update::DirectoryBrowsed {
                environment_id,
                partial_path,
                result,
            });
        });
    }

    fn link_environment(
        &self,
        target: String,
        code: Option<String>,
        access: LinkAccess,
        link_back: Option<LinkAccess>,
    ) {
        let shared = self.shared.clone();
        let client = self.local_client();
        self.shared.handle.spawn(async move {
            let result = match (
                &client,
                map::peer_link_request(&target, code.as_deref(), access),
            ) {
                (_, Err(error)) => Err(error),
                (None, _) => Err("This computer's server is not running.".to_owned()),
                (Some(client), Ok(payload)) => client
                    .call("peerLinks.link", payload)
                    .await
                    .map_err(|e| map::peer_link_error(&e)),
            };
            // Linking back never changes how the link itself went.
            let notice = match (&result, &client, link_back) {
                (Ok(link), Some(client), Some(back)) => {
                    let environment_id = link["environmentId"].as_str().unwrap_or_default();
                    let answer = client
                        .call(
                            "kiln.peerLinks.linkBack",
                            serde_json::json!({"environmentId": environment_id, "access": back.wire()}),
                        )
                        .await;
                    Some(map::link_back_notice(&answer))
                }
                _ => None,
            };
            shared.broadcast(Update::LinkEnvironmentFinished {
                error: result.err(),
                notice,
            });
            refresh_links(&shared, client).await;
        });
    }

    /// Looks for machines nearby (Tailscale, SSH config), leaving this one out.
    fn discover_machines(&self) {
        let shared = self.shared.clone();
        let mut options = kiln_client::discovery::DiscoveryOptions::system();
        options.own_environment_id = self.shared.local_environment_id.clone();
        self.shared.handle.spawn(async move {
            let found = kiln_client::discovery::discover(&options).await;
            shared.broadcast(Update::MachinesDiscovered(
                found
                    .into_iter()
                    .map(crate::model::AvailableMachine::from_discovered)
                    .collect(),
            ));
        });
    }

    /// Access requests go to this computer's server, which sends, answers and follows them. A
    /// failure to turn them on or off puts the switch back.
    fn access_request_command(&self, command: Command) {
        let shared = self.shared.clone();
        let client = self.local_client();
        let switching = matches!(command, Command::SetAccessRequestsEnabled(_));
        self.shared.handle.spawn(async move {
            let Some(client) = client else {
                shared.broadcast(Update::ActionFailed {
                    message: "This computer's server is not running.".into(),
                });
                if switching {
                    shared.reassert_access_requests();
                }
                return;
            };
            let (tag, payload, what) = match command {
                Command::RequestAccess {
                    url,
                    environment_id,
                    parts,
                } => (
                    "kiln.accessRequests.request",
                    serde_json::json!({"url": url, "environmentId": environment_id, "parts": parts.to_wire()}),
                    "Could not request access",
                ),
                Command::AnswerAccessRequest {
                    request_id,
                    approve,
                    parts,
                } => (
                    "kiln.accessRequests.answer",
                    serde_json::json!({"requestId": request_id, "approve": approve, "parts": parts.to_wire()}),
                    "Could not answer the access request",
                ),
                Command::SetAccessRequestsEnabled(enabled) => (
                    "kiln.accessRequests.setEnabled",
                    serde_json::json!({"enabled": enabled}),
                    "Could not change Allow access requests",
                ),
                _ => return,
            };
            if let Err(error) = client.call(tag, payload).await {
                let detail = match &error {
                    kiln_client::environment::MutationError::Rejected { error, message } => {
                        error["message"].as_str().unwrap_or(message).to_owned()
                    }
                    kiln_client::environment::MutationError::Defect(_) => {
                        "this computer's server does not support it".to_owned()
                    }
                    other => other.to_string(),
                };
                shared.broadcast(Update::ActionFailed {
                    message: format!("{what}: {detail}"),
                });
                if switching {
                    shared.reassert_access_requests();
                }
            }
        });
    }

    fn unlink_environment(&self, linked_environment_id: String) {
        let shared = self.shared.clone();
        let client = self.local_client();
        self.shared.handle.spawn(async move {
            if let Some(client) = &client
                && let Err(error) = client
                    .call(
                        "peerLinks.unlink",
                        serde_json::json!({"environmentId": linked_environment_id}),
                    )
                    .await
            {
                tracing::warn!("unlinking: {}", map::peer_link_error(&error));
            }
            refresh_links(&shared, client).await;
        });
    }

    /// Renames a remote environment (this computer's server's "Local" label is fixed).
    fn rename_environment(&self, id: &EnvironmentId, label: String) {
        let label = label.trim().to_owned();
        if label.is_empty() || self.shared.local_environment_id.as_deref() == Some(id.as_str()) {
            return;
        }
        if let Err(error) = self.shared.registry.rename(id.as_str(), &label) {
            tracing::warn!("renaming environment: {error}");
            return;
        }
        let known = {
            let hub = self.shared.hub.lock().unwrap();
            hub.retained.environment(id).cloned()
        };
        if let Some(environment) = known {
            self.shared
                .broadcast(Update::EnvironmentUpserted(Environment {
                    label,
                    ..environment
                }));
        }
    }

    fn dispatch(&self, command: Command) {
        let _ = self.commands.send(command);
    }
}

/// Asks this computer's server for its links and tells the view. A server that cannot answer
/// (not running, or too old for linked environments) leaves the list empty.
async fn refresh_links(shared: &Arc<Shared>, client: Option<Arc<EnvironmentClient>>) {
    let links = match client {
        Some(client) => match client.call("peerLinks.list", serde_json::json!({})).await {
            Ok(result) => crate::model::links::parse_links(&result),
            Err(error) => {
                tracing::debug!("listing links: {}", map::peer_link_error(&error));
                Vec::new()
            }
        },
        None => Vec::new(),
    };
    shared.broadcast(Update::LinksLoaded(links));
}

/// `orchestration.launchThread` for a draft's first send; with no project, into the machine's
/// "No project" project (`projects.ensureScratch` makes it on first use). A Terminal thread goes
/// through Kiln's own RPC, which answers how its CLI started once the workspace is ready: that
/// can take minutes, and nothing here gives up on it sooner.
async fn launch(
    client: Option<Arc<EnvironmentClient>>,
    command: &Command,
) -> Result<Option<terminal_thread::Launched>, String> {
    let Command::LaunchThread {
        target,
        attachments,
        surface,
        ..
    } = command
    else {
        return Ok(None);
    };
    let client = client.ok_or("The environment is not available.")?;
    let uploaded = upload_all(&client, attachments).await?;
    let project_id = match target {
        LaunchTarget::Project(project) => project.clone(),
        LaunchTarget::NoProject => {
            let made = client
                .call("projects.ensureScratch", serde_json::json!({}))
                .await
                .map_err(|error| map::project_error(&error))?;
            let id = made.get("projectId").and_then(serde_json::Value::as_str);
            ProjectId::new(id.ok_or("This server did not say where to put the thread.")?)
        }
    };
    if *surface == Surface::Terminal {
        let input = map::terminal_launch_input(command, &project_id)
            .and_then(|input| serde_json::to_value(input).ok())
            .ok_or("The thread could not be described.")?;
        let answer = client
            .call(terminal_thread::LAUNCH, input)
            .await
            .map_err(|error| map::project_error(&error))?;
        return serde_json::from_value(answer)
            .map(Some)
            .map_err(|error| error.to_string());
    }
    let payload = map::launch_input(command, &project_id, &uploaded)
        .ok_or("The thread could not be described.")?;
    let launched = client
        .call("orchestration.launchThread", payload)
        .await
        .map(|_| None)
        .map_err(|error| map::project_error(&error));
    if launched.is_err() {
        discard_all(&client, &uploaded).await;
    }
    launched
}

async fn read_surface(client: &EnvironmentClient, thread_id: &ThreadId) -> Option<Surface> {
    let input = serde_json::json!({"threadId": thread_id.as_str()});
    let answer = client.call(terminal_thread::SURFACE, input).await;
    let read = answer
        .map_err(|error| error.to_string())
        .and_then(|value| {
            serde_json::from_value::<terminal_thread::SurfaceResult>(value)
                .map_err(|error| error.to_string())
        })
        .inspect_err(|error| tracing::warn!("what {} runs in: {error}", thread_id.as_str()));
    Some(read.ok()?.surface)
}

/// Puts a message's files on the server before the message is sent. All or nothing: when one
/// fails the ones already up are dropped again and the message is not sent.
async fn upload_all(
    client: &EnvironmentClient,
    attachments: &[kiln_client::attachments::OutgoingAttachment],
) -> Result<Vec<kiln_protocol::orchestration::ChatAttachment>, String> {
    let mut uploaded = Vec::new();
    for attachment in attachments {
        match client.upload_attachment(attachment).await {
            Ok(done) => uploaded.push(done),
            Err(error) => {
                discard_all(client, &uploaded).await;
                return Err(format!("Could not upload {}: {error}", attachment.name));
            }
        }
    }
    Ok(uploaded)
}

async fn discard_all(
    client: &EnvironmentClient,
    uploaded: &[kiln_protocol::orchestration::ChatAttachment],
) {
    for attachment in uploaded {
        client.discard_attachment(attachment).await;
    }
}

/// A picture of a published page (it already carries T3's bootstrap): drawn at the reply
/// column's width in the app's appearance, at twice the pixels for a sharp card.
pub async fn draw_html_render(
    html: String,
    appearance: kiln_html::Appearance,
) -> Result<Vec<u8>, String> {
    use kiln_html::Renderer as _;
    kiln_html::chrome::ChromeRenderer::system()
        .capture(kiln_html::CaptureRequest {
            html,
            width: kiln_html::reference::HTML_RENDER_COLUMN_WIDTH,
            appearance,
            url_fragment: kiln_html::theme::theme_fragment(
                appearance,
                kiln_html::theme::DEFAULT_FONTS,
            ),
            scale: 2.0,
        })
        .await
        .map(|capture| capture.png)
        .map_err(|error| error.to_string())
}

/// Maps one thread command to protocol commands and dispatches them in order.
async fn run_command(shared: &Arc<Shared>, command: Command) {
    let thread_id = match &command {
        Command::SendMessage { thread_id, .. }
        | Command::LoadAttachment { thread_id, .. }
        | Command::Stop { thread_id }
        | Command::EditQueuedRun { thread_id, .. }
        | Command::CancelQueuedRun { thread_id, .. }
        | Command::SteerQueuedRun { thread_id, .. }
        | Command::StartQueuedRun { thread_id, .. }
        | Command::RespondToApproval { thread_id, .. }
        | Command::RespondToQuestion { thread_id, .. }
        | Command::DismissQuestion { thread_id, .. }
        | Command::AnswerSecret { thread_id, .. }
        | Command::AnswerLinkRequest { thread_id, .. }
        | Command::StartMcpSignIn { thread_id, .. }
        | Command::CompleteMcpSignIn { thread_id, .. }
        | Command::LoadDiff { thread_id, .. }
        | Command::RevertToTurn { thread_id, .. }
        | Command::ArchiveThread { thread_id }
        | Command::UnarchiveThread { thread_id }
        | Command::VisitThread { thread_id, .. }
        | Command::SetThreadSettled { thread_id, .. }
        | Command::SetThreadPinned { thread_id, .. }
        | Command::SnoozeThread { thread_id, .. }
        | Command::WakeThread { thread_id }
        | Command::MarkThreadUnread { thread_id }
        | Command::RegenerateThreadTitle { thread_id }
        | Command::SetThreadAutoSettle { thread_id, .. }
        | Command::UnlinkPullRequest { thread_id, .. }
        | Command::SetPullRequestWatching { thread_id, .. }
        | Command::UnlinkIssue { thread_id, .. }
        | Command::DeleteThread { thread_id }
        | Command::SetThreadBranch { thread_id, .. }
        | Command::RenameThread { thread_id, .. } => thread_id.clone(),
        Command::AddEnvironment { .. }
        | Command::OpenEditor(_)
        | Command::Import(_)
        | Command::CreateProject { .. }
        | Command::LaunchThread { .. }
        | Command::LoadSurface { .. }
        | Command::ResumeCli { .. }
        | Command::LoadIssue { .. }
        | Command::ReadPullRequest { .. }
        | Command::SaveScheduledTask { .. }
        | Command::SetScheduledTaskEnabled { .. }
        | Command::RunScheduledTask { .. }
        | Command::DeleteScheduledTask { .. }
        | Command::ReadDraftWorktrees { .. }
        | Command::LoadRefs { .. }
        | Command::LoadGitStatus { .. }
        | Command::RunGitAction { .. }
        | Command::PullGitBranch { .. }
        | Command::ListDirectory { .. }
        | Command::ReadFile { .. }
        | Command::ReadImage { .. }
        | Command::SearchEntries { .. }
        | Command::SearchPaletteFiles { .. }
        | Command::SearchThreads { .. }
        | Command::RenameProject { .. }
        | Command::SetProjectArchived { .. }
        | Command::SetProjectPinned { .. }
        | Command::UpdateProject { .. }
        | Command::LoadArchived { .. }
        | Command::LoadMarkdownImage { .. }
        | Command::LoadHtmlRender { .. }
        | Command::OpenHtmlRender { .. }
        | Command::DeleteProject { .. }
        | Command::BrowseDirectory { .. }
        | Command::RemoveEnvironment { .. }
        | Command::RenameEnvironment { .. }
        | Command::ReconnectEnvironment { .. }
        | Command::RefreshLinks
        | Command::RefreshNetworkAccess
        | Command::SetRemoteAccess { .. }
        | Command::AskServerWork
        | Command::StopServer { .. }
        | Command::SetBuiltInTailscale { .. }
        | Command::ControlServer { .. }
        | Command::RestartServerWhenIdle(_)
        | Command::SetTailscaleHostname { .. }
        | Command::SetLinkedEnvironments { .. }
        | Command::SetLimitRecoverySetting { .. }
        | Command::SetWorktrunk { .. }
        | Command::SetTextGenerationModel { .. }
        | Command::MutateProviderInstance { .. }
        | Command::UpdateModelFavorites { .. }
        | Command::RefreshProviders
        | Command::UpdateProvider(_)
        | Command::UpdateAllProviders(_)
        | Command::RefreshUsageLimits { .. }
        | Command::RefreshWorkspaceSkills { .. }
        | Command::ReadUsage { .. }
        | Command::RefreshLimits { .. }
        | Command::CreatePairingLink { .. }
        | Command::RevokeDevice { .. }
        | Command::RevokePairingLink { .. }
        | Command::RevokeOtherDevices
        | Command::LinkEnvironment { .. }
        | Command::UnlinkEnvironment { .. }
        | Command::DiscoverMachines
        | Command::RequestAccess { .. }
        | Command::RefreshMachines
        | Command::LinkMachine { .. }
        | Command::UnlinkMachine { .. }
        | Command::AnswerAccessRequest { .. }
        | Command::SetAccessRequestsEnabled(_)
        | Command::OpenLinkedThread { .. }
        | Command::RetryLinkedThread { .. }
        | Command::LoadEarlierLinked { .. } => return,
    };
    if let Command::StartMcpSignIn { server, .. } | Command::CompleteMcpSignIn { server, .. } =
        &command
    {
        let callback_url = match &command {
            Command::CompleteMcpSignIn { callback_url, .. } => Some(callback_url.as_str()),
            _ => None,
        };
        let result = mcp_sign_in_call(shared, &thread_id, server, callback_url).await;
        shared.broadcast(match callback_url {
            None => Update::McpSignInStarted {
                thread_id,
                server: server.clone(),
                result,
            },
            Some(_) => Update::McpSignInCompleted {
                thread_id,
                server: server.clone(),
                result: result.map(|_| ()),
            },
        });
        return;
    }
    let Some(client) = shared.environment_of(&thread_id) else {
        shared.report_failure(&thread_id, "Could not send", "environment unavailable");
        return;
    };
    if let Command::AnswerSecret {
        turn_item_id,
        answer,
        ..
    } = &command
    {
        let payload = map::secret_answer_payload(thread_id.as_str(), turn_item_id, answer);
        if let Err(error) = client.call("secrets.answerRequest", payload).await {
            shared.report_failure(&thread_id, "Could not answer the secret request", error);
        }
        return;
    }
    if let Command::AnswerLinkRequest {
        turn_item_id,
        answer,
        ..
    } = &command
    {
        let payload = map::link_answer_payload(thread_id.as_str(), turn_item_id, answer);
        if let Err(error) = client.call("peerLinks.answerRequest", payload).await {
            shared.report_failure(&thread_id, "Could not answer the link request", error);
        }
        // A new link shows in Settings.
        refresh_links(shared, shared.local_client()).await;
        return;
    }
    if let Command::LoadDiff { scope, request, .. } = &command {
        let (tag, payload) = map::diff_rpc(&thread_id, *request);
        let result = match client.call(tag, payload).await {
            Ok(value) => Ok(map::diff_text(&value)),
            Err(error) => Err(map::diff_error(&error)),
        };
        shared.broadcast(Update::DiffLoaded {
            thread_id,
            scope: *scope,
            result,
        });
        return;
    }
    let facts = shared.facts(&thread_id);
    let mut outgoing = Vec::new();
    outgoing.extend(map::runtime_mode_update(&command, &facts));
    outgoing.extend(map::dispatch_command(&command, &facts));
    let mut uploaded = Vec::new();
    if let Command::SendMessage { attachments, .. } = &command
        && !attachments.is_empty()
    {
        match upload_all(&client, attachments).await {
            Ok(done) => uploaded = done,
            Err(error) => {
                shared.report_failure(&thread_id, "Could not send", error);
                return;
            }
        }
    }
    for mut wire_command in outgoing {
        if let kiln_protocol::orchestration::Command::MessageDispatch(message) = &mut wire_command {
            message.attachments = std::mem::take(&mut uploaded);
        }
        let result = client.dispatch(&wire_command).await;
        match result {
            Ok(commit) => {
                if let kiln_protocol::orchestration::Command::ThreadMetadataUpdate {
                    command_id,
                    regenerate_title: Some(true),
                    ..
                } = wire_command
                {
                    let (shared, client, thread_id) =
                        (shared.clone(), client.clone(), thread_id.clone());
                    tokio::spawn(async move {
                        watch_title_outcome(
                            &shared,
                            &client,
                            &thread_id,
                            &command_id,
                            commit.sequence,
                        )
                        .await;
                    });
                }
            }
            Err(error) => {
                // Reading a thread is bookkeeping: a refusal is nothing to tell the user.
                if matches!(command, Command::VisitThread { .. }) {
                    return;
                }
                if let Command::SendMessage {
                    message_id, text, ..
                } = &command
                    && let kiln_client::environment::MutationError::Rejected { message, .. } =
                        &error
                {
                    shared.refuse_send(&thread_id, message_id, text, message);
                    return;
                }
                match map::action_failure_title(&command) {
                    Some(title) => {
                        shared.report_action_failure(Failed::Thread(&thread_id), title, error)
                    }
                    None => shared.report_failure(
                        &thread_id,
                        &format!("{} failed", wire_command.command_type()),
                        error,
                    ),
                }
                return;
            }
        }
    }
}

async fn watch_title_outcome(
    shared: &Shared,
    client: &EnvironmentClient,
    thread_id: &ThreadId,
    request_id: &wire_ids::CommandId,
    sequence: u64,
) {
    let shell = client.shell();
    let id = wire_ids::ThreadId::new(thread_id.as_str());
    let mut changes = shell.subscribe();
    let mut connection = client.connection_state().subscribe();
    loop {
        {
            let state = shell.read();
            if state.cursor.is_some_and(|cursor| cursor >= sequence) {
                let Some(thread) = state
                    .threads
                    .get(&id)
                    .or_else(|| state.archived_threads.get(&id))
                else {
                    return;
                };
                if let Some(result) = thread
                    .last_title_regeneration
                    .as_ref()
                    .and_then(Option::as_ref)
                    && result["requestId"].as_str() == Some(request_id.as_str())
                {
                    let message = match result["status"].as_str() {
                        Some("failed") => Some(
                            result["message"]
                                .as_str()
                                .unwrap_or("Title generation failed."),
                        ),
                        Some("unchanged") => Some("The thread title was kept."),
                        _ => None,
                    };
                    if let Some(message) = message {
                        shared.broadcast(Update::TitleRegenerationNotice(message.to_owned()));
                    }
                    return;
                }
                if thread
                    .title_regeneration
                    .as_ref()
                    .and_then(Option::as_ref)
                    .is_none_or(|pending| &pending.request_id != request_id)
                {
                    return;
                }
            }
        }
        if client.connection_state().get() == kiln_client::supervisor::ConnectionState::Offline {
            return;
        }
        let updated = tokio::select! {
            updated = changes.changed() => updated,
            updated = connection.changed() => updated,
        };
        if !updated {
            return;
        }
    }
}

impl Backend for ClientBackend {
    fn telegram_session(
        &self,
        environment: &EnvironmentId,
    ) -> Option<kiln_client::session::RpcSession> {
        self.shared.registry.get(environment.as_str())?.session()
    }

    fn subscribe(&self) -> async_channel::Receiver<Update> {
        self.shared.hub.lock().unwrap().subscribe()
    }

    fn execute(&self, command: Command) {
        match command {
            Command::AddEnvironment { target, code } => self.add_environment(target, code),
            Command::OpenEditor(effect) => self.open_editor(effect),
            Command::Import(request) => self.import(request),
            Command::RemoveEnvironment { environment_id } => {
                if self.shared.local_environment_id.as_deref() != Some(environment_id.as_str())
                    && let Err(error) = self.shared.registry.remove(environment_id.as_str())
                {
                    tracing::warn!("removing environment: {error}");
                }
            }
            Command::RenameEnvironment {
                environment_id,
                label,
            } => self.rename_environment(&environment_id, label),
            Command::RefreshLinks => self.refresh_links(),
            Command::RefreshMachines => self.refresh_machines(),
            Command::LinkMachine {
                environment_id,
                direction,
                access,
            } => self.link_machine(environment_id, direction, access),
            Command::UnlinkMachine { environment_id } => self.unlink_machine(environment_id),
            Command::OpenLinkedThread {
                id,
                via,
                environment_id,
                thread_id,
            } => {
                self.shared.linked_targets.lock().unwrap().insert(
                    id,
                    LinkedTarget {
                        via,
                        environment_id,
                        thread_id,
                    },
                );
                self.shared.ensure_subscription();
            }
            Command::RetryLinkedThread { id } => {
                if let Some(subscription) = self.shared.active_linked(&id) {
                    subscription.retry();
                }
            }
            Command::LoadEarlierLinked { id } => {
                if let Some(subscription) = self.shared.active_linked(&id) {
                    let _runtime = self.shared.handle.enter();
                    subscription.load_earlier();
                }
            }
            Command::SetLinkedEnvironments { enabled } => self.set_linked_environments(enabled),
            Command::SetWorktrunk { enabled } => self.set_worktrunk(enabled),
            Command::SetTextGenerationModel { selection } => {
                self.set_text_generation_model(selection)
            }
            Command::SetLimitRecoverySetting { setting, enabled } => {
                self.set_limit_recovery_setting(setting, enabled)
            }
            Command::MutateProviderInstance { mutation } => self.mutate_provider_instance(mutation),
            Command::UpdateModelFavorites {
                environment_id,
                patch,
            } => {
                let shared = self.shared.clone();
                let client = shared.registry.get(environment_id.as_str());
                self.shared.handle.spawn(async move {
                    let message = match client {
                        Some(client) => match client
                            .call("server.updateSettings", serde_json::json!({"patch": patch}))
                            .await
                        {
                            Ok(_) => return,
                            Err(error) => format!("Could not update favorite: {error}"),
                        },
                        None => "Could not update favorite: the environment is disconnected".into(),
                    };
                    shared.broadcast(Update::ActionFailed { message });
                });
            }
            Command::RefreshProviders => self.refresh_providers(),
            Command::UpdateProvider(target) => self.update_provider(target),
            Command::UpdateAllProviders(targets) => self.update_all_providers(targets),
            Command::RefreshUsageLimits {
                thread_id,
                instance_id,
            } => self.refresh_usage_limits(&thread_id, instance_id),
            Command::RefreshWorkspaceSkills {
                environment_id,
                instance_id,
                cwd,
            } => self.refresh_workspace_skills(&environment_id, instance_id, cwd),
            Command::ReadUsage {
                environment_ids,
                window,
                refresh,
            } => self.read_usage(environment_ids, window, refresh),
            Command::RefreshLimits {
                environment_ids,
                automatic,
            } => self.refresh_limits(environment_ids, automatic),
            command @ (Command::RefreshNetworkAccess
            | Command::SetRemoteAccess { .. }
            | Command::AskServerWork
            | Command::StopServer { .. }
            | Command::SetBuiltInTailscale { .. }
            | Command::ControlServer { .. }
            | Command::RestartServerWhenIdle(_)
            | Command::SetTailscaleHostname { .. }
            | Command::CreatePairingLink { .. }
            | Command::RevokeDevice { .. }
            | Command::RevokePairingLink { .. }
            | Command::RevokeOtherDevices) => self.network_command(command),
            Command::LinkEnvironment {
                target,
                code,
                access,
                link_back,
            } => self.link_environment(target, code, access, link_back),
            Command::UnlinkEnvironment {
                linked_environment_id,
            } => self.unlink_environment(linked_environment_id),
            Command::DiscoverMachines => self.discover_machines(),
            command @ (Command::RequestAccess { .. }
            | Command::AnswerAccessRequest { .. }
            | Command::SetAccessRequestsEnabled(_)) => self.access_request_command(command),
            Command::ReconnectEnvironment { environment_id } => {
                if let Some(client) = self.shared.registry.get(environment_id.as_str()) {
                    client.wake();
                }
            }
            Command::CreateProject {
                environment_id,
                project_id,
                title,
                workspace_root,
            } => self.create_project(environment_id, project_id, title, workspace_root),
            Command::BrowseDirectory {
                environment_id,
                partial_path,
            } => self.browse_directory(environment_id, partial_path),
            Command::LoadIssue {
                environment_id,
                link,
            } => self.load_issue(environment_id, link),
            Command::ReadPullRequest {
                target,
                reads,
                invalidate,
            } => self.read_pull_request(target, reads, invalidate),
            Command::SaveScheduledTask {
                environment_id,
                request,
                input,
            } => self.scheduled_call(
                environment_id,
                TaskAction::Save(request),
                "scheduledTasks.upsert",
                input,
            ),
            Command::SetScheduledTaskEnabled {
                environment_id,
                id,
                enabled,
            } => self.scheduled_call(
                environment_id,
                TaskAction::Toggle,
                "scheduledTasks.setEnabled",
                serde_json::json!({"id": id, "enabled": enabled}),
            ),
            Command::RunScheduledTask { environment_id, id } => self.scheduled_call(
                environment_id,
                TaskAction::RunNow,
                "scheduledTasks.runNow",
                serde_json::json!({"id": id}),
            ),
            Command::DeleteScheduledTask { environment_id, id } => self.scheduled_call(
                environment_id,
                TaskAction::Delete,
                "scheduledTasks.delete",
                serde_json::json!({"id": id}),
            ),
            Command::ReadDraftWorktrees {
                request_id,
                environment_id,
                cwd,
                cursor,
                branch,
            } => self.read_draft_worktrees(request_id, environment_id, cwd, cursor, branch),
            Command::LoadRefs {
                environment_id,
                cwd,
                query,
                cursor,
            } => self.load_refs(environment_id, cwd, query, cursor),
            Command::LoadGitStatus {
                thread_id,
                environment_id,
                cwd,
            } => self.load_git_status(thread_id, environment_id, cwd),
            run @ Command::RunGitAction { .. } => self.run_git_action(run),
            Command::PullGitBranch {
                thread_id,
                environment_id,
                cwd,
                action_id,
            } => self.pull_git_branch(thread_id, environment_id, cwd, action_id),
            Command::ListDirectory {
                environment_id,
                cwd,
                directory,
            } => self.list_directory(environment_id, cwd, directory),
            Command::ReadFile {
                environment_id,
                cwd,
                path,
            } => self.read_file(environment_id, cwd, path),
            Command::ReadImage {
                environment_id,
                cwd,
                thread_id,
                path,
            } => self.read_image(environment_id, cwd, thread_id, path),
            Command::SearchEntries {
                target,
                environment_id,
                cwd,
                query,
            } => self.search_entries(
                environment_id,
                map::search_entries_input(&cwd, &query),
                move |result| Update::EntriesSearched {
                    target,
                    query,
                    result,
                },
            ),
            Command::SearchPaletteFiles {
                request_id,
                root,
                query,
            } => {
                let mut input = map::search_entries_input(&root.cwd, &query);
                input["kind"] = serde_json::json!("file");
                self.search_entries(root.environment_id, input, move |result| {
                    Update::PaletteFilesSearched { request_id, result }
                });
            }
            Command::SearchThreads {
                query,
                environment_ids,
            } => self.search_threads(query, environment_ids),
            launch @ Command::LaunchThread { .. } => self.launch_thread(launch),
            Command::LoadSurface { thread_id } => self.load_surface(thread_id),
            Command::ResumeCli { thread_id } => self.resume_cli(thread_id),
            Command::LoadAttachment {
                thread_id,
                attachment,
            } => self.load_attachment(thread_id, attachment),
            Command::LoadMarkdownImage { thread_id, source } => {
                self.load_markdown_image(thread_id, source)
            }
            Command::LoadHtmlRender {
                thread_id,
                attachment_id,
                title,
                appearance,
            } => self.load_html_render(thread_id, attachment_id, title, appearance),
            Command::OpenHtmlRender {
                thread_id,
                attachment_id,
                title,
            } => self.open_html_render(thread_id, attachment_id, title),
            command @ (Command::RenameProject { .. }
            | Command::SetProjectArchived { .. }
            | Command::SetProjectPinned { .. }
            | Command::UpdateProject { .. }
            | Command::DeleteProject { .. }) => self.mutate_project(command),
            Command::LoadArchived { environment_id } => self.load_archived(environment_id),
            other => self.dispatch(other),
        }
    }

    fn select_thread(&self, thread: Option<ThreadId>) {
        self.shared.selection.lock().unwrap().wanted = thread;
        self.shared.ensure_subscription();
    }

    fn watch_requests(&self, threads: Vec<ThreadId>) {
        self.shared.watch_requests(threads);
    }

    fn open_terminal(&self, request: TerminalRequest) -> Option<RemoteLink> {
        let client = self.shared.registry.get(request.environment_id.as_str())?;
        let (event_tx, events) = async_channel::unbounded();
        let (commands, command_rx) = async_channel::unbounded();
        self.shared
            .handle
            .spawn(run_terminal(client, request, event_tx, command_rx));
        Some(RemoteLink { events, commands })
    }
}

/// Serves one remote terminal: attaches to the server's terminal and forwards events to the pane
/// and the pane's input back. Re-attaches after a reconnect; ends when the pane goes away (the
/// terminal keeps running on the server) or closes the terminal.
///
/// A thread's agent terminal is only ever started by the server, maybe later than this: while
/// there is none the pane is told so, and the server is asked again.
async fn run_terminal(
    client: Arc<EnvironmentClient>,
    request: TerminalRequest,
    events: async_channel::Sender<RemoteEvent>,
    commands: async_channel::Receiver<RemoteCommand>,
) {
    let terminal = TerminalRef::new(request.thread_id.as_str(), request.terminal_id.clone());
    let mut size = (request.cols, request.rows);
    let mut resume = false;
    let agent = request.terminal_id == AGENT_TERMINAL_ID;
    let mut missing = false;
    let failure = |message: String| TerminalEvent::Error {
        thread_id: terminal.thread_id.clone(),
        terminal_id: terminal.terminal_id.clone(),
        sequence: None,
        message,
    };
    loop {
        let Some(terminals) = client.terminals() else {
            // Not connected: wait for the supervisor to bring a session back.
            tokio::select! {
                () = tokio::time::sleep(std::time::Duration::from_millis(300)) => continue,
                command = commands.recv() => match command {
                    Ok(RemoteCommand::Resize { cols, rows }) => { size = (cols, rows); continue }
                    Ok(RemoteCommand::Close) | Err(_) => return,
                    Ok(_) => continue,
                },
            }
        };
        let options = if agent {
            LaunchOptions::default()
        } else {
            LaunchOptions::in_dir(request.cwd.clone())
        };
        let mut options = options.size(size.0, size.1);
        options.resume = resume && !agent;
        options.max_history_bytes = Some(512 * 1024);
        let mut stream = terminals.attach(&terminal, &options);
        resume = true;
        loop {
            tokio::select! {
                item = stream.next() => match item {
                    Some(Ok(event)) => {
                        missing = false;
                        if events.send(RemoteEvent::Stream(Box::new(event))).await.is_err() {
                            return;
                        }
                    }
                    Some(Err(TerminalClientError::Terminal(
                        TerminalError::TerminalSessionLookupError { .. },
                    ))) if agent => {
                        if !std::mem::replace(&mut missing, true)
                            && events.send(RemoteEvent::Missing).await.is_err()
                        {
                            return;
                        }
                        break;
                    }
                    Some(Err(TerminalClientError::Terminal(error))) => {
                        let failure = RemoteEvent::Stream(Box::new(failure(error.to_string())));
                        let _ = events.send(failure).await;
                        return;
                    }
                    // The session dropped or the stream ended: attach again on the next one.
                    Some(Err(_)) | None => break,
                },
                command = commands.recv() => match command {
                    Ok(RemoteCommand::Write(bytes)) => {
                        if let Err(error) = terminals.write_bytes(&terminal, &bytes, false).await {
                            tracing::warn!(%error, "terminal input was refused");
                        }
                    }
                    Ok(RemoteCommand::Reply(bytes)) => {
                        let _ = terminals.write_bytes(&terminal, &bytes, true).await;
                    }
                    Ok(RemoteCommand::Resize { cols, rows }) => {
                        size = (cols, rows);
                        if let Err(error) = terminals.resize(&terminal, cols, rows).await {
                            tracing::warn!(%error, "terminal resize was refused");
                        }
                    }
                    Ok(RemoteCommand::Close) => {
                        let _ = terminals.close(&terminal).await;
                        return;
                    }
                    // The pane is gone; the terminal lives on.
                    Err(_) => return,
                },
            }
        }
        if events.is_closed() {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    }
}

/// Lets the UI and the launcher share one backend.
impl Backend for Arc<ClientBackend> {
    fn telegram_session(
        &self,
        environment: &EnvironmentId,
    ) -> Option<kiln_client::session::RpcSession> {
        (**self).telegram_session(environment)
    }

    fn subscribe(&self) -> async_channel::Receiver<Update> {
        (**self).subscribe()
    }

    fn execute(&self, command: Command) {
        (**self).execute(command)
    }

    fn select_thread(&self, thread: Option<ThreadId>) {
        (**self).select_thread(thread)
    }

    fn watch_requests(&self, threads: Vec<ThreadId>) {
        (**self).watch_requests(threads)
    }

    fn open_terminal(&self, request: TerminalRequest) -> Option<RemoteLink> {
        (**self).open_terminal(request)
    }
}

#[cfg(test)]
mod tests;

/// `provider.mcpSignIn.start` (no `callback_url`) or `.complete` on the thread's live agent
/// session. `Ok` carries the address to sign in at, if the server still needs one. `Err` is a
/// sentence for the card.
async fn mcp_sign_in_call(
    shared: &Shared,
    thread_id: &ThreadId,
    server: &str,
    callback_url: Option<&str>,
) -> Result<Option<String>, String> {
    let Some(client) = shared.environment_of(thread_id) else {
        return Err("The environment is not available.".to_owned());
    };
    let provider_thread_id = {
        let id = wire_ids::ThreadId::new(thread_id.as_str());
        let shell = client.shell().read();
        shell
            .threads
            .get(&id)
            .and_then(|thread| thread.active_provider_thread_id.clone())
    };
    let Some(provider_thread_id) = provider_thread_id else {
        return Err(map::MCP_SESSION_ENDED.to_owned());
    };
    let (tag, payload) = map::mcp_sign_in_rpc(
        thread_id.as_str(),
        provider_thread_id.as_str(),
        server,
        callback_url,
    );
    client
        .call(tag, payload)
        .await
        .map(|value| map::mcp_sign_in_authorization_url(&value))
        .map_err(|error| map::mcp_sign_in_error(server, &error))
}
