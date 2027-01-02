//! The orchestrator service: commands in, events out.
//!
//! Every command takes its thread's lock, answers a retried command id from its receipt, runs the
//! pure `kiln_domain::decide`, commits events, projections, effects and receipt in one
//! `Store::commit`, then publishes the stored events on one lane so subscribers see sequences in
//! order. Provider reports ([`Orchestrator::ingest`]) take the same path without a receipt.
//! See `docs/reference/orchestration.md` §0 and §2.6.

mod fork;
mod ingest_map;
mod launch;
mod locks;
mod managed;
mod prepare;
mod projects;
mod remote;
mod restore_safety;
mod streams;

pub(crate) use ingest_map::{EventMapper, failure};
pub(crate) use launch::NewTerminal;
pub use launch::{InitialMessage, LaunchError, LaunchInput, LaunchOutcome};
pub(crate) use prepare::{settle_script, setup_script};
pub use projects::ProjectError;
pub(crate) use projects::ProjectErrorKind;
pub(crate) use streams::{shell_stream, thread_stream};

use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

use kiln_domain::{
    Caps, HandoffCaps, IdSource, InstanceCaps, PendingEffect, Plan, ProviderInput, TurnCaps,
    TurnOutcome,
};
use kiln_mcp::{CallerContext, McpFailure, McpTokens};
use kiln_protocol::ids::{ProviderSessionId, RunId, ThreadId, encode_part};
use kiln_protocol::orchestration::{ChatAttachment, Command, ThreadProjection};
use kiln_protocol::server_config::ExecutionEnvironmentDescriptor;
use kiln_protocol::time::Timestamp;
use kiln_store::{
    AggregateKind, Clock, CommandReceipt, Commit, Committed, EffectCancel, LoggedEvent, NewEffect,
    NewEvent, Store, StoreError, TerminalThread,
};
use serde_json::Value;
use tokio::sync::{Notify, broadcast, mpsc};

use crate::providers::ProviderRegistry;
use crate::sessions::Sessions;

/// Why a command did not commit.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum DispatchError {
    /// The domain (or the receipt of an earlier attempt) refused it; the text goes to the client.
    #[error("{0}")]
    Rejected(String),
    /// Refused because a turn runs that the thread's provider must finish first
    /// ([`kiln_domain::Rejection::ProviderSelectionBusy`]); it can be sent again.
    #[error("{0}")]
    ProviderBusy(String),
    #[error(transparent)]
    McpDenied(#[from] McpFailure),
    #[error("{0}")]
    Internal(String),
}

impl From<StoreError> for DispatchError {
    fn from(error: StoreError) -> Self {
        match error {
            StoreError::CommandPreviouslyRejected { .. } | StoreError::CommandIdConflict { .. } => {
                DispatchError::Rejected(error.to_string())
            }
            other => DispatchError::Internal(other.to_string()),
        }
    }
}

/// Checked on the commit lane while the dispatch locks are held. The returned guard
/// keeps the caller's authority stable through the store write.
pub(crate) type CommitPrecondition =
    Arc<dyn Fn(&Store) -> Result<Box<dyn Send>, DispatchError> + Send + Sync>;

/// The result of a committed (or replayed) command.
#[derive(Debug, Clone, PartialEq)]
pub struct Dispatched {
    pub sequence: u64,
    pub replayed: bool,
}

pub(crate) struct UuidIds;

impl IdSource for UuidIds {
    fn uuid(&mut self) -> String {
        uuid::Uuid::new_v4().to_string()
    }
}

pub(crate) type EventBatch = Arc<Vec<LoggedEvent>>;

pub(crate) struct Inner {
    pub attachments: crate::attachments::AttachmentStore,
    pub store: Store,
    pub clock: Arc<dyn Clock>,
    pub environment_id: String,
    pub worktrees_dir: PathBuf,
    /// The server's state directory: scratch folders and new projects live under it.
    pub home: PathBuf,
    pub descriptor: ExecutionEnvironmentDescriptor,
    pub providers: ProviderRegistry,
    /// Where CLI sessions are looked for (the session import); `None`: this computer's own.
    pub session_env: Option<crate::import::sessions::SessionEnv>,
    /// The server's terminals: worktrunk runs in a thread's (see [`Orchestrator::worktree_manager_for`]).
    pub terminals: crate::terminal::TerminalManager,
    pub launch_pauses: crate::telegram::pauses::Pauses,
    pub work_gate: crate::work::Gate,
    /// Told of every settlement, in order, with what keeps the server until its script has run.
    pub settled: OnceLock<mpsc::UnboundedSender<crate::settle_scripts::Settled>>,
    pub sessions: Sessions,
    /// The Terminal threads' CLIs that run.
    pub recordings: crate::terminal_threads::Recordings,
    pub mcp_tokens: McpTokens,
    /// Answers to `request_secret` cards, until the asking call takes them.
    pub secrets: crate::secrets::SecretRequests,
    /// Set once the server knows where it listens.
    pub mcp_endpoint: OnceLock<String>,
    /// Names new worktree branches. Set before the server takes requests.
    pub branch_namer: OnceLock<crate::branch_names::BranchNamer>,
    /// Whether this home may hold scratch folders (it must not sit inside a git work tree).
    pub scratch_available: OnceLock<bool>,
    bus: broadcast::Sender<EventBatch>,
    /// Commit and publish happen under this, so batches reach the bus in sequence order.
    lane: Mutex<()>,
    locks: locks::KeyedLocks,
    project_locks: locks::KeyedLocks,
    project_workspace_locks: locks::KeyedLocks,
    pub wake: Arc<Notify>,
}

#[derive(Clone)]
pub struct Orchestrator {
    pub(crate) inner: Arc<Inner>,
}

pub(crate) struct OrchestratorParts {
    pub attachments: crate::attachments::AttachmentStore,
    pub store: Store,
    pub clock: Arc<dyn Clock>,
    pub environment_id: String,
    pub worktrees_dir: PathBuf,
    pub home: PathBuf,
    pub descriptor: ExecutionEnvironmentDescriptor,
    pub providers: ProviderRegistry,
    pub session_env: Option<crate::import::sessions::SessionEnv>,
    pub terminals: crate::terminal::TerminalManager,
    pub launch_pauses: crate::telegram::pauses::Pauses,
}

impl Orchestrator {
    /// What makes and removes a worktree for `thread_id`: the `worktreeManager` setting, and with
    /// worktrunk, `wt` run in the thread's `worktrunk` terminal, so hooks get the user's shell
    /// environment.
    pub(crate) fn worktree_manager_for(
        &self,
        thread_id: &str,
    ) -> kiln_git::worktree::WorktreeManager {
        use kiln_git::worktree::WorktreeManager;
        match crate::server_settings::worktree_manager(&self.inner.home) {
            WorktreeManager::Worktrunk(mut wt) => {
                wt.shell = Some(Arc::new(
                    crate::worktrunk_terminal::ThreadTerminalShell::new(
                        self.inner.terminals.clone(),
                        thread_id,
                    ),
                ));
                WorktreeManager::Worktrunk(wt)
            }
            git => git,
        }
    }

    pub(crate) fn new(parts: OrchestratorParts) -> Self {
        let (bus, _) = broadcast::channel(4096);
        Orchestrator {
            inner: Arc::new(Inner {
                attachments: parts.attachments,
                store: parts.store,
                clock: parts.clock,
                environment_id: parts.environment_id,
                worktrees_dir: parts.worktrees_dir,
                descriptor: parts.descriptor,
                providers: parts.providers,
                session_env: parts.session_env,
                terminals: parts.terminals,
                launch_pauses: parts.launch_pauses,
                work_gate: Default::default(),
                settled: OnceLock::new(),
                sessions: Sessions::default(),
                recordings: Default::default(),
                mcp_tokens: McpTokens::new(),
                secrets: crate::secrets::SecretRequests::new(&parts.home),
                home: parts.home,
                mcp_endpoint: OnceLock::new(),
                scratch_available: OnceLock::new(),
                branch_namer: OnceLock::new(),
                bus,
                lane: Mutex::new(()),
                locks: locks::KeyedLocks::default(),
                project_locks: locks::KeyedLocks::default(),
                project_workspace_locks: locks::KeyedLocks::default(),
                wake: Arc::new(Notify::new()),
            }),
        }
    }

    pub fn store(&self) -> &Store {
        &self.inner.store
    }

    pub fn environment_id(&self) -> &str {
        &self.inner.environment_id
    }

    pub fn mcp_tokens(&self) -> &McpTokens {
        &self.inner.mcp_tokens
    }

    pub(crate) fn now(&self) -> Timestamp {
        Timestamp::new(self.inner.clock.now())
    }

    pub(crate) fn subscribe(&self) -> broadcast::Receiver<EventBatch> {
        self.inner.bus.subscribe()
    }

    /// Wakes the effect worker.
    pub(crate) fn wake_effects(&self) {
        self.inner.wake.notify_waiters();
    }

    pub(crate) async fn lock_thread(&self, thread_id: &str) -> locks::KeyGuard {
        self.inner.locks.lock(thread_id).await
    }

    /// Where a thread's provider session is bound: one session id per thread and instance.
    pub(crate) fn provider_session_id(
        thread_id: &ThreadId,
        instance_id: &str,
    ) -> ProviderSessionId {
        ProviderSessionId::new(format!(
            "provider-session:thread:{}:instance:{}",
            encode_part(thread_id.as_str()),
            encode_part(instance_id)
        ))
    }

    /// What `decide`/`ingest` need to know about the thread's provider and workspace.
    pub(crate) async fn caps(
        &self,
        thread_id: &ThreadId,
        instance_id: &str,
        workspace_root: String,
    ) -> Result<Caps, DispatchError> {
        let id = thread_id.clone();
        let terminal = self
            .blocking(move |store| store.terminal_thread(&id))
            .await?
            .is_some();
        let (driver, turns, can_rollback_thread) = match self.inner.providers.get(instance_id) {
            Some(spec) => {
                let capabilities = spec.instance.adapter().capabilities().clone();
                let turns = serde_json::to_value(&capabilities.turns)
                    .ok()
                    .and_then(|v| {
                        serde_json::from_value::<kiln_protocol::orchestration::TurnCapabilities>(v)
                            .ok()
                    })
                    .map(|t| TurnCaps::from(&t))
                    .unwrap_or_default();
                (
                    spec.driver.clone(),
                    turns,
                    capabilities.threads.can_rollback_thread,
                )
            }
            None => ("unknown".to_owned(), TurnCaps::default(), false),
        };
        Ok(Caps {
            driver: driver.into(),
            provider_session_id: Self::provider_session_id(thread_id, instance_id),
            workspace_root,
            turns,
            can_rollback_thread,
            checkpoint_restore_isolated: false,
            fork_from: None,
            transfer_source: None,
            session_busy: false,
            terminal,
            instances: self
                .inner
                .providers
                .usable_instances()
                .into_iter()
                .map(|(id, driver, instance)| {
                    let context = &instance.adapter().capabilities().context;
                    let takes_text = context.can_consume_handoff_summaries
                        && context.accepts_synthetic_user_context;
                    let caps = InstanceCaps {
                        driver: driver.as_str().into(),
                        provider_session_id: Self::provider_session_id(thread_id, &id),
                        handoff: HandoffCaps {
                            full: takes_text && context.supports_full_thread_handoff,
                            delta: takes_text && context.supports_delta_handoff,
                        },
                    };
                    (id.as_str().into(), caps)
                })
                .collect(),
        })
    }

    /// Whether the thread's open session still runs background agents or commands. A roster left
    /// by a session that is gone does not count.
    fn session_busy(&self, projection: &ThreadProjection) -> bool {
        let thread = &projection.thread;
        crate::sessions::is_open_on(self, &thread.id, &thread.provider_instance_id)
            && projection
                .provider_threads
                .iter()
                .find(|pt| Some(&pt.id) == thread.active_provider_thread_id.as_ref())
                .and_then(|pt| pt.pending_background_tasks.as_ref())
                .is_some_and(|tasks| !tasks.is_empty())
    }

    pub(crate) async fn workspace_root_of(
        &self,
        project_id: &str,
    ) -> Result<String, DispatchError> {
        let id: kiln_protocol::ids::ProjectId = project_id.into();
        Ok(self
            .blocking(move |store| store.project(&id))
            .await?
            .map(|p| p.workspace_root)
            .unwrap_or_default())
    }

    /// Commits and publishes on the lane (blocking work off the async threads).
    pub(crate) async fn commit(&self, commit: Commit) -> Result<Committed, DispatchError> {
        self.commit_with(commit, true, None).await
    }

    /// [`Self::commit`] without the settlement look: an imported thread's finished runs must not
    /// settle delegations a second time.
    pub(crate) async fn commit_quiet(&self, commit: Commit) -> Result<Committed, DispatchError> {
        self.commit_with(commit, false, None).await
    }

    async fn commit_with(
        &self,
        commit: Commit,
        settle: bool,
        precondition: Option<CommitPrecondition>,
    ) -> Result<Committed, DispatchError> {
        let this = self.clone();
        let committed = tokio::task::spawn_blocking(move || {
            let _lane = this.lock_lane();
            if this.inner.work_gate.is_closed() && starts_work(&commit) {
                return Err(DispatchError::Internal(crate::work::CLOSED.into()));
            }
            let committed = {
                let _permit = precondition
                    .map(|check| check(&this.inner.store))
                    .transpose()?;
                this.inner.store.commit(commit)?
            };
            if !committed.replayed && !committed.events.is_empty() {
                // Still in the lane, so that the server doesn't stop between the two.
                if let Some(settled) = this.inner.settled.get() {
                    crate::settle_scripts::tell(settled, &this.inner.work_gate, &committed.events);
                }
                // Nobody listening is fine.
                let _ = this.inner.bus.send(Arc::new(committed.events.clone()));
            }
            Ok::<_, DispatchError>(committed)
        })
        .await
        .map_err(|e| DispatchError::Internal(e.to_string()))??;
        self.wake_effects();
        if settle {
            self.after_commit(&committed);
        }
        Ok(committed)
    }

    /// A run that changed may settle a delegated task or end a wake: look, off the commit path.
    fn after_commit(&self, committed: &Committed) {
        use kiln_protocol::orchestration::EventBody;
        if committed.replayed {
            return;
        }
        crate::terminal_threads::after_commit(self, &committed.events);
        // A run created `preparing` is waiting for its workspace: prepare it.
        let preparing: Vec<(ThreadId, kiln_protocol::ids::RunId)> = committed
            .events
            .iter()
            .filter_map(|logged| match &logged.event {
                NewEvent::Thread(e) => match &e.body {
                    EventBody::RunCreated(run)
                        if run.status == kiln_protocol::orchestration::RunStatus::Preparing =>
                    {
                        Some((e.thread_id.clone(), run.id.clone()))
                    }
                    _ => None,
                },
                _ => None,
            })
            .collect();
        if !preparing.is_empty() {
            self.schedule_preparations(preparing);
        }
        let triggers: std::collections::BTreeSet<ThreadId> = committed
            .events
            .iter()
            .filter_map(|logged| match &logged.event {
                NewEvent::Thread(e)
                    if matches!(
                        e.body,
                        EventBody::RunUpdated(_) | EventBody::CheckpointCaptured(_)
                    ) =>
                {
                    Some(e.thread_id.clone())
                }
                _ => None,
            })
            .collect();
        if triggers.is_empty() {
            return;
        }
        let this = self.clone();
        tokio::spawn(async move {
            for thread_id in triggers {
                this.settle_delegation(&thread_id).await;
            }
        });
    }

    /// Delegation bookkeeping after a thread's runs changed: a finished child records its result
    /// on the parent (which wakes it), and a finished wake settles the tasks it delivered.
    ///
    /// Takes the parent's lock and then the thread's, as dispatching does, so each projection is
    /// read once and re-read only after this commits to it.
    async fn settle_delegation(&self, thread_id: &ThreadId) {
        let id = thread_id.clone();
        let Ok(parent_id) = self.blocking(move |store| store.parent_thread(&id)).await else {
            return;
        };
        let parent_guard = match &parent_id {
            Some(parent_id) => Some(self.lock_thread(parent_id.as_str()).await),
            None => None,
        };
        let _guard = self.lock_thread(thread_id.as_str()).await;
        let Ok(Some(mut thread)) = self.projection(thread_id).await else {
            return;
        };
        if let Some(parent_id) = parent_id
            && let Ok(Some(parent)) = self.projection(&parent_id).await
            && let Ok(caps) = self.caps_of(&parent).await
        {
            match kiln_domain::child_settled(&parent, &thread, &caps, self.now(), &mut UuidIds) {
                Ok(plan) if !plan.events.is_empty() || !plan.effects.is_empty() => {
                    if let Err(error) = self.commit(Self::plan_commit(plan, &parent_id, None)).await
                    {
                        tracing::warn!(%parent_id, %error, "recording a delegated result failed");
                    }
                }
                Ok(_) => {}
                Err(rejection) => {
                    tracing::warn!(%parent_id, %rejection, "delegated result rejected")
                }
            }
        }
        drop(parent_guard);
        let Ok(caps) = self.caps_of(&thread).await else {
            return;
        };
        let wakes: Vec<_> = thread
            .runs
            .iter()
            .filter(|run| {
                thread
                    .messages
                    .iter()
                    .any(|m| m.id == run.user_message_id && m.delegated_completion.is_some())
            })
            .map(|run| run.id.clone())
            .collect();
        for run_id in wakes {
            match kiln_domain::wake_settled(&thread, &run_id, &caps, self.now(), &mut UuidIds) {
                Ok(plan) if !plan.events.is_empty() || !plan.effects.is_empty() => {
                    if let Err(error) = self.commit(Self::plan_commit(plan, thread_id, None)).await
                    {
                        tracing::warn!(%thread_id, %error, "settling a wake failed");
                    }
                    let Ok(Some(current)) = self.projection(thread_id).await else {
                        return;
                    };
                    thread = current;
                }
                Ok(_) => {}
                Err(rejection) => tracing::warn!(%thread_id, %rejection, "wake settle rejected"),
            }
        }
    }

    /// Replays delegation bookkeeping after a restart. Settling runs off a commit, so a process
    /// that died between a run ending and that follow-up left the parent never told (or a
    /// finished wake's tasks never marked delivered). Both steps are idempotent; only threads
    /// the store says may still have work are offered to them, so a home full of delivered
    /// delegations reads none of them in full.
    pub(crate) async fn settle_delegations_after_restart(&self) {
        let mut threads = std::collections::BTreeSet::new();
        match self
            .blocking(|store| store.threads_awaiting_settlement())
            .await
        {
            Ok(awaiting) => threads.extend(awaiting),
            Err(error) => tracing::warn!(%error, "could not list delegations to settle"),
        }
        // A parent whose delegated tasks are all remote has no local child to lead it here.
        if let Ok(parents) = self
            .blocking(|store| store.threads_with_finished_remote_tasks())
            .await
        {
            threads.extend(parents);
        }
        for thread_id in threads {
            self.settle_delegation(&thread_id).await;
        }
    }

    /// The domain context for a thread as it stands.
    async fn caps_of(&self, projection: &ThreadProjection) -> Result<Caps, DispatchError> {
        let root = self
            .workspace_root_of(projection.thread.project_id.as_str())
            .await
            .unwrap_or_default();
        Ok(Caps {
            session_busy: self.session_busy(projection),
            ..self
                .caps(
                    &projection.thread.id,
                    projection.thread.provider_instance_id.as_str(),
                    root,
                )
                .await?
        })
    }

    /// What the provider told only this server about a request a live session waits on.
    pub(crate) fn private_details(
        &self,
        request: &kiln_protocol::orchestration::RuntimeRequest,
    ) -> Option<kiln_providers::events::PrivateDetails> {
        use kiln_protocol::orchestration::ResponseCapability;
        let ResponseCapability::Live {
            provider_session_id,
            ..
        } = &request.response_capability
        else {
            return None;
        };
        let session = &self.inner.sessions;
        session
            .private_details(provider_session_id, &request.id)
            .or_else(|| self.inner.recordings.private_details(&request.id))
    }

    /// Runs a blocking store call off the async threads.
    pub(crate) async fn blocking<T: Send + 'static>(
        &self,
        f: impl FnOnce(&Store) -> Result<T, StoreError> + Send + 'static,
    ) -> Result<T, DispatchError> {
        let store = self.inner.store.clone();
        tokio::task::spawn_blocking(move || f(&store))
            .await
            .map_err(|e| DispatchError::Internal(e.to_string()))?
            .map_err(DispatchError::from)
    }

    pub(crate) fn plan_commit(
        plan: Plan,
        thread_id: &ThreadId,
        receipt: Option<CommandReceipt>,
    ) -> Commit {
        Commit {
            command_receipt: receipt,
            events: plan.events.into_iter().map(NewEvent::Thread).collect(),
            effects: plan.effects.iter().map(new_effect).collect(),
            terminal_thread: None,
            cancel_effects: plan
                .cancel_unsettled
                .map(|cancel| {
                    vec![EffectCancel {
                        thread_id: thread_id.clone(),
                        effect_types: Some(
                            cancel
                                .effect_types
                                .iter()
                                .map(|t| (*t).to_owned())
                                .collect(),
                        ),
                    }]
                })
                .unwrap_or_default(),
        }
    }

    /// Nothing is committed while this is held. Blocks.
    pub(crate) fn lock_lane(&self) -> std::sync::MutexGuard<'_, ()> {
        // A panic elsewhere under the lane must not wedge every later commit.
        self.inner.lane.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// [`Self::blocking`] for work that needs more than the store.
    pub(crate) async fn blocking_dispatch<T: Send + 'static>(
        &self,
        f: impl FnOnce(&Orchestrator) -> Result<T, DispatchError> + Send + 'static,
    ) -> Result<T, DispatchError> {
        let this = self.clone();
        tokio::task::spawn_blocking(move || f(&this))
            .await
            .map_err(|e| DispatchError::Internal(e.to_string()))?
    }

    /// Decides and commits one public command.
    pub async fn dispatch(&self, command: Command) -> Result<Dispatched, DispatchError> {
        self.dispatch_if(command, None).await
    }

    pub(crate) async fn dispatch_if(
        &self,
        command: Command,
        precondition: Option<CommitPrecondition>,
    ) -> Result<Dispatched, DispatchError> {
        self.dispatch_creating(command, precondition, None, None)
            .await
    }

    pub(crate) async fn dispatch_mcp_merge(
        &self,
        command: Command,
        caller: &CallerContext,
    ) -> Result<Dispatched, DispatchError> {
        debug_assert!(matches!(command, Command::ThreadMergeBack { .. }));
        self.dispatch_creating(command, None, None, Some(caller))
            .await
    }

    /// [`Self::dispatch_if`]; with `terminal`, the thread this creates is a Terminal
    /// thread (see `crate::terminal_threads`) from the start.
    async fn dispatch_creating(
        &self,
        mut command: Command,
        precondition: Option<CommitPrecondition>,
        terminal: Option<NewTerminal>,
        merge_caller: Option<&CallerContext>,
    ) -> Result<Dispatched, DispatchError> {
        if matches!(command, Command::ThreadFork { .. }) {
            return self.dispatch_fork(&command, precondition).await;
        }
        if let Command::ThreadMergeBack {
            source_thread_id,
            source_point: kiln_protocol::orchestration::ForkSourcePoint::LatestStable,
            ..
        } = &command
        {
            self.await_latest_checkpoint(source_thread_id).await?;
        }
        let wire = serde_json::to_value(&command).unwrap_or(Value::Null);
        let command_id = wire["commandId"].as_str().unwrap_or_default().to_owned();
        // Delegation commands act on the parent thread.
        let thread_id = ThreadId::new(
            wire["threadId"]
                .as_str()
                .or(wire["parentThreadId"].as_str())
                // A merge back writes to its target.
                .or(wire["targetThreadId"].as_str())
                .unwrap_or_default(),
        );
        let receipt = CommandReceipt {
            command_id: command_id.clone().into(),
            aggregate_kind: AggregateKind::Thread,
            aggregate_id: thread_id.to_string(),
            command_type: command.command_type().to_owned(),
        };
        // A project deletion checks for threads under the same lock used to create them.
        let _project_guard = match &command {
            Command::ThreadCreate { project_id, .. } => {
                Some(self.inner.project_locks.lock(project_id.as_str()).await)
            }
            _ => None,
        };
        // A message to a delegated child may record a follow-up task on its parent: take the
        // parent's lock first, as settling a child does. Lineage never changes, so reading it
        // before the lock is safe.
        let parent_guard = match &command {
            Command::MessageDispatch(_) => {
                let id = thread_id.clone();
                let parent = self
                    .blocking(move |store| store.thread_shell(&id))
                    .await?
                    .and_then(|shell| shell.lineage.parent_thread_id);
                match parent {
                    Some(parent) => Some((self.lock_thread(parent.as_str()).await, parent)),
                    None => None,
                }
            }
            _ => None,
        };
        let _guard = self.lock_thread(thread_id.as_str()).await;
        let replay_receipt = receipt.clone();
        if let Some(replayed) = self
            .blocking(move |store| store.replay_command(&replay_receipt))
            .await?
        {
            return Ok(Dispatched {
                sequence: replayed.sequence,
                replayed: true,
            });
        }
        let id = thread_id.clone();
        let projection = self
            .blocking(move |store| store.thread_projection(&id))
            .await?;
        let transfer_source = match (&command, &projection) {
            (
                Command::ThreadMergeBack {
                    source_thread_id, ..
                },
                _,
            ) => Some(source_thread_id.clone()),
            (Command::MessageDispatch(_), Some(projection)) => {
                kiln_domain::pending_merges(projection)
                    .next()
                    .map(|transfer| transfer.source_thread_id.clone())
            }
            _ => None,
        };
        let transfer_source = match transfer_source {
            Some(source) => {
                self.blocking(move |store| store.thread_projection(&source))
                    .await?
            }
            None => None,
        };
        if let Some(caller) = merge_caller {
            crate::mcp_transfer::check_merge_access(
                caller,
                transfer_source.as_ref(),
                projection.as_ref(),
            )?;
        }

        let (instance_id, project_id) = match (&projection, &wire["modelSelection"]) {
            // A delegated child runs on the provider the request names, not its parent's.
            (Some(p), selection) if command.command_type() == "delegated_task.request" => (
                selection["instanceId"]
                    .as_str()
                    .map_or_else(|| p.thread.provider_instance_id.to_string(), str::to_owned),
                p.thread.project_id.to_string(),
            ),
            (Some(p), _) => (
                p.thread.provider_instance_id.to_string(),
                p.thread.project_id.to_string(),
            ),
            (None, selection) => (
                selection["instanceId"]
                    .as_str()
                    .or(selection["provider"].as_str())
                    .unwrap_or_default()
                    .to_owned(),
                wire["projectId"].as_str().unwrap_or_default().to_owned(),
            ),
        };
        if projection.is_none() && command.command_type() == "thread.create" {
            if let Err(unavailable) = self.inner.providers.usable(&instance_id) {
                // Not recorded: the client may retry once the instance exists (or is enabled).
                return Err(DispatchError::Rejected(unavailable.message(&instance_id)));
            }
            let id: kiln_protocol::ids::ProjectId = project_id.as_str().into();
            if self
                .blocking(move |store| store.project(&id))
                .await?
                .is_none()
            {
                return Err(DispatchError::Rejected(format!(
                    "Project {project_id} was not found."
                )));
            }
        }
        // Moving to a provider takes one that can start work. Not recorded either.
        if let Some(projection) = &projection
            && let Some(wanted) = wire["modelSelection"]["instanceId"].as_str()
            && wanted != projection.thread.provider_instance_id.as_str()
            && matches!(
                command,
                Command::ProviderSwitch { .. }
                    | Command::ThreadModelSelectionSet { .. }
                    | Command::MessageDispatch(_)
                    | Command::QueuedRunEdit { .. }
            )
            && let Err(unavailable) = self.inner.providers.usable(wanted)
        {
            return Err(DispatchError::Rejected(unavailable.message(wanted)));
        }
        let claimed = match self.claim_attachments(&mut command, &thread_id).await {
            Ok(paths) => paths,
            Err(message) => return self.reject(&receipt, message, precondition).await,
        };
        let mut caps = self
            .caps(
                &thread_id,
                &instance_id,
                self.workspace_root_of(&project_id).await?,
            )
            .await?;
        caps.transfer_source = transfer_source.map(Box::new);
        caps.session_busy = projection.as_ref().is_some_and(|p| self.session_busy(p));
        // A fork's first message records the conversation its own will branch from.
        if let (Command::MessageDispatch(_), Some(projection)) = (&command, &projection) {
            let instance = wire["modelSelection"]["instanceId"]
                .as_str()
                .unwrap_or(&instance_id)
                .into();
            caps.fork_from = self
                .fork_context(projection, &instance)
                .await?
                .and_then(|fork| fork.native)
                .map(|native| native.forked_from);
        }
        if let (
            Command::CheckpointRollback {
                restore_files,
                scope_id,
                ..
            },
            Some(projection),
        ) = (&command, &projection)
            && *restore_files != Some(false)
            && let Some(scope) = projection
                .checkpoint_scopes
                .iter()
                .find(|scope| &scope.id == scope_id)
        {
            caps.checkpoint_restore_isolated = self
                .isolated_restore_cwd(&projection.thread, &scope.cwd)
                .await?
                .is_some();
        }
        // The CLI has moved on, which is about to be recorded.
        if let Command::RuntimeRequestRespond { request_id, .. } = &command
            && caps.terminal
            && projection
                .as_ref()
                .is_some_and(|p| takes_answers(p, request_id))
            && !self.inner.recordings.takes_answer(request_id)
        {
            crate::attachments::release(&claimed);
            let message = format!("Runtime request {request_id} is no longer pending.");
            return self.reject(&receipt, message, precondition).await;
        }
        let plan = kiln_domain::decide(
            &command,
            projection.as_ref(),
            &caps,
            self.now(),
            &mut UuidIds,
        );
        let plan = match plan {
            Ok(plan) => plan,
            Err(rejection) => {
                crate::attachments::release(&claimed);
                let refused = self
                    .reject(&receipt, rejection.to_string(), precondition)
                    .await;
                return match (rejection, refused) {
                    (
                        kiln_domain::Rejection::ProviderSelectionBusy(_),
                        Err(DispatchError::Rejected(text)),
                    ) => Err(DispatchError::ProviderBusy(text)),
                    (_, refused) => refused,
                };
            }
        };
        let plan = match (&parent_guard, &projection) {
            (Some((_, parent_id)), Some(child)) => {
                self.with_follow_up(&command, plan, child, parent_id, &caps)
                    .await?
            }
            _ => plan,
        };
        // Last, as from now on the terminal's own answer no longer counts.
        let answers = match &command {
            Command::RuntimeRequestRespond { request_id, .. } if caps.terminal => Some(request_id),
            _ => None,
        };
        if let Some(request_id) = answers
            && !self.inner.recordings.claim_answer(request_id)
        {
            crate::attachments::release(&claimed);
            let message = format!("Runtime request {request_id} is no longer pending.");
            return self.reject(&receipt, message, precondition).await;
        }
        let guarded = precondition.is_some();
        let commit = Commit {
            terminal_thread: terminal.map(|terminal| TerminalThread {
                thread_id: thread_id.clone(),
                native_session_id: terminal.native_session_id,
                first_message: terminal.first_message,
            }),
            ..Self::plan_commit(plan, &thread_id, Some(receipt))
        };
        let committed = self.commit_with(commit, true, precondition).await;
        if guarded && committed.is_err() {
            crate::attachments::release(&claimed);
        }
        if let Some(request_id) = answers
            && committed.is_err()
        {
            self.inner.recordings.release_answer(request_id);
        }
        let committed = committed?;
        Ok(Dispatched {
            sequence: committed.sequence,
            replayed: committed.replayed,
        })
    }

    /// Adds to a message's plan the follow-up task it starts on a delegated child, if any
    /// ([`kiln_domain::subagent_follow_up`]). The caller holds the parent's lock.
    async fn with_follow_up(
        &self,
        command: &Command,
        mut plan: Plan,
        child: &ThreadProjection,
        parent_id: &ThreadId,
        caps: &Caps,
    ) -> Result<Plan, DispatchError> {
        let id = parent_id.clone();
        let Some(parent) = self
            .blocking(move |store| store.thread_projection(&id))
            .await?
        else {
            return Ok(plan);
        };
        match kiln_domain::subagent_follow_up(
            command,
            &plan,
            child,
            &parent,
            caps,
            self.now(),
            &mut UuidIds,
        ) {
            Ok(follow_up) => {
                plan.events.extend(follow_up.events);
                plan.effects.extend(follow_up.effects);
            }
            // The message itself stands; only its task bookkeeping is lost.
            Err(rejection) => tracing::warn!(%parent_id, %rejection, "follow-up task rejected"),
        }
        Ok(plan)
    }

    /// Moves the pending uploads a message names into its thread (see `crate::attachments`),
    /// rewriting the command to carry the thread's attachment ids. Returns the files made, to
    /// release if the command is not accepted.
    async fn claim_attachments(
        &self,
        command: &mut Command,
        thread_id: &ThreadId,
    ) -> Result<Vec<std::path::PathBuf>, String> {
        // An answer's files hang off its question; claim them as one list and put them back.
        if let Command::RuntimeRequestRespond {
            attachments_by_question_id: Some(by_question),
            ..
        } = command
        {
            let mut counts = Vec::new();
            let mut all = Vec::new();
            for (question, attachments) in by_question.iter() {
                let attachments: Vec<ChatAttachment> =
                    serde_json::from_value(attachments.clone()).map_err(|e| e.to_string())?;
                counts.push((question.clone(), attachments.len()));
                all.extend(attachments);
            }
            let claimed = self.claim(thread_id, &mut all).await?;
            let mut all = all.into_iter();
            for (question, count) in counts {
                let attachments: Vec<_> = all.by_ref().take(count).collect();
                by_question.insert(question, serde_json::json!(attachments));
            }
            return Ok(claimed);
        }
        let attachments = match command {
            Command::MessageDispatch(message) => &mut message.attachments,
            Command::QueuedRunEdit {
                attachments: Some(attachments),
                ..
            } => attachments,
            _ => return Ok(Vec::new()),
        };
        self.claim(thread_id, attachments).await
    }

    async fn claim(
        &self,
        thread_id: &ThreadId,
        attachments: &mut Vec<ChatAttachment>,
    ) -> Result<Vec<std::path::PathBuf>, String> {
        if attachments.is_empty() {
            return Ok(Vec::new());
        }
        let store = self.inner.attachments.clone();
        let (id, incoming) = (thread_id.to_string(), attachments.clone());
        let claimed = tokio::task::spawn_blocking(move || {
            if let Some(missing) = store.first_missing(&incoming) {
                return Err(missing);
            }
            store.claim_pending(&id, &incoming)
        })
        .await
        .map_err(|e| e.to_string())??;
        *attachments = claimed.attachments;
        Ok(claimed.paths)
    }

    async fn reject(
        &self,
        receipt: &CommandReceipt,
        message: String,
        precondition: Option<CommitPrecondition>,
    ) -> Result<Dispatched, DispatchError> {
        let receipt = receipt.clone();
        let error = message.clone();
        if let Some(check) = precondition {
            let this = self.clone();
            tokio::task::spawn_blocking(move || {
                let _lane = this.lock_lane();
                let _permit = check(&this.inner.store)?;
                Ok::<_, DispatchError>(this.inner.store.record_rejected(&receipt, &error)?)
            })
            .await
            .map_err(|e| DispatchError::Internal(e.to_string()))??;
        } else {
            self.blocking(move |store| store.record_rejected(&receipt, &error))
                .await?;
        }
        Err(DispatchError::Rejected(message))
    }

    /// Commits what a provider reported (no command, no receipt).
    pub async fn ingest(
        &self,
        thread_id: &ThreadId,
        input: ProviderInput,
    ) -> Result<(), DispatchError> {
        if let ProviderInput::NativeSubagent(subagent) = &input {
            return self.ingest_subagent(thread_id, subagent).await;
        }
        let _guard = self.lock_thread(thread_id.as_str()).await;
        let id = thread_id.clone();
        let projection = self
            .blocking(move |store| store.thread_projection(&id))
            .await?
            .ok_or_else(|| DispatchError::Rejected(format!("Thread {thread_id} was not found.")))?;
        let caps = Caps {
            session_busy: self.session_busy(&projection),
            ..self
                .caps(
                    thread_id,
                    projection.thread.provider_instance_id.as_str(),
                    self.workspace_root_of(projection.thread.project_id.as_str())
                        .await?,
                )
                .await?
        };
        let plan = kiln_domain::ingest(&input, &projection, &caps, self.now(), &mut UuidIds)
            .map_err(|rejection| DispatchError::Rejected(rejection.to_string()))?;
        if plan.events.is_empty() && plan.effects.is_empty() {
            return Ok(());
        }
        self.commit(Self::plan_commit(plan, thread_id, None))
            .await?;
        Ok(())
    }

    /// Ends a run as failed, with `message` as the provider's reason.
    pub(crate) async fn fail_run(
        &self,
        thread_id: &ThreadId,
        run_id: RunId,
        message: &str,
    ) -> Result<(), DispatchError> {
        let input = ProviderInput::TurnCompleted {
            run_id,
            outcome: TurnOutcome::Failed(failure(message)),
        };
        self.ingest(thread_id, input).await
    }

    /// Commits what a provider reported about one of its own subagents: it writes the parent
    /// and the subagent's child thread, so both are locked, the parent first (as delegated
    /// children are).
    pub(crate) async fn ingest_subagent(
        &self,
        thread_id: &ThreadId,
        input: &kiln_domain::SubagentInput,
    ) -> Result<(), DispatchError> {
        let _guard = self.lock_thread(thread_id.as_str()).await;
        let id = thread_id.clone();
        let parent = self
            .blocking(move |store| store.thread_projection(&id))
            .await?
            .ok_or_else(|| DispatchError::Rejected(format!("Thread {thread_id} was not found.")))?;
        let caps = self
            .caps(
                thread_id,
                parent.thread.provider_instance_id.as_str(),
                self.workspace_root_of(parent.thread.project_id.as_str())
                    .await?,
            )
            .await?;
        let child_id =
            kiln_domain::subagent_child_thread(input, &parent, &caps).ok_or_else(|| {
                DispatchError::Rejected(format!(
                    "A subagent of thread {thread_id} has no child thread."
                ))
            })?;
        let _child_guard = self.lock_thread(child_id.as_str()).await;
        let child = self
            .blocking(move |store| store.thread_projection(&child_id))
            .await?;
        let plan = kiln_domain::ingest_subagent(
            input,
            &parent,
            child.as_ref(),
            &caps,
            self.now(),
            &mut UuidIds,
        )
        .map_err(|rejection| DispatchError::Rejected(rejection.to_string()))?;
        if plan.events.is_empty() {
            return Ok(());
        }
        self.commit(Self::plan_commit(plan, thread_id, None))
            .await?;
        Ok(())
    }

    /// The patch between two turn counts of a thread (`CheckpointDiffQuery.getTurnDiff`): the
    /// checkpoint of turn `from` (0: the thread's start) against turn `to`'s. Turn counts are run
    /// ordinals, so a thread rewound and continued has gaps (1, 3).
    pub(crate) async fn turn_diff(
        &self,
        thread_id: &ThreadId,
        from: u64,
        to: u64,
        ignore_whitespace: bool,
    ) -> Result<String, TurnDiffError> {
        use kiln_protocol::orchestration::{CheckpointScopeKind, CheckpointStatus, RunStatus};
        if from == to {
            return Ok(String::new());
        }
        let projection = self
            .projection(thread_id)
            .await
            .ok()
            .flatten()
            .ok_or_else(|| {
                TurnDiffError::new(
                    "CheckpointThreadNotFoundError",
                    format!(
                        "Checkpoint invariant violation in CheckpointDiffQuery.getTurnDiff: Thread '{thread_id}' not found."
                    ),
                )
            })?;
        let completed: std::collections::HashSet<_> = projection
            .runs
            .iter()
            .filter(|run| run.status == RunStatus::Completed)
            .map(|run| &run.id)
            .collect();
        let turn_checkpoints: Vec<_> = projection
            .checkpoints
            .iter()
            .filter(|c| {
                matches!(
                    c.status,
                    CheckpointStatus::Ready | CheckpointStatus::Missing
                )
            })
            .filter(|c| c.app_run_ordinal.is_some())
            // A tracked repository's checkpoints follow the thread's, they are not turns.
            .filter(|c| {
                projection
                    .checkpoint_scopes
                    .iter()
                    .find(|s| s.id == c.scope_id)
                    .is_none_or(|s| s.repository_path.is_none())
            })
            .filter(|c| c.run_id.as_ref().is_some_and(|id| completed.contains(id)))
            .collect();
        let max = turn_checkpoints
            .iter()
            .filter_map(|c| c.app_run_ordinal)
            .max()
            .unwrap_or(0);
        let unavailable = |turn: u64, reason: &str| {
            TurnDiffError::new(
                "CheckpointTurnRangeUnavailableError",
                format!("Checkpoint unavailable for thread {thread_id} turn {turn}: {reason}"),
            )
        };
        if to > max {
            return Err(unavailable(
                to,
                &format!(
                    "Turn diff range exceeds current turn count: requested {to}, current {max}."
                ),
            ));
        }
        let ref_unavailable = |turn: u64| {
            TurnDiffError::new(
                "CheckpointRefUnavailableError",
                format!(
                    "Checkpoint unavailable for thread {thread_id} turn {turn}: Checkpoint ref is unavailable for turn {turn}."
                ),
            )
        };
        let to_checkpoint = turn_checkpoints
            .iter()
            .find(|c| c.app_run_ordinal == Some(to))
            .ok_or_else(|| ref_unavailable(to))?;
        let scope = projection
            .checkpoint_scopes
            .iter()
            .find(|s| s.id == to_checkpoint.scope_id)
            .ok_or_else(|| {
                TurnDiffError::new(
                    "CheckpointWorkspacePathMissingError",
                    format!(
                        "Checkpoint invariant violation in CheckpointDiffQuery.getTurnDiff: Workspace path missing for thread '{thread_id}' when computing turn diff."
                    ),
                )
            })?;
        // A folder that is not a repository records missing checkpoints: an empty patch.
        if to_checkpoint.status == CheckpointStatus::Missing {
            return Ok(String::new());
        }
        let from_ref = if from == 0 {
            let root = projection
                .checkpoint_scopes
                .iter()
                .find(|s| s.kind == CheckpointScopeKind::RootRun)
                .ok_or_else(|| ref_unavailable(from))?;
            kiln_git::checkpoint::checkpoint_ref(root.id.as_str(), 0)
        } else {
            // The checkpoint just before it in the scope (a baseline counts), else the one of
            // that turn.
            let parent = (from + 1 == to)
                .then(|| {
                    projection.checkpoints.iter().find(|c| {
                        c.status == CheckpointStatus::Ready
                            && c.scope_id == to_checkpoint.scope_id
                            && c.ordinal_within_scope + 1 == to_checkpoint.ordinal_within_scope
                    })
                })
                .flatten();
            parent
                .or_else(|| {
                    turn_checkpoints.iter().copied().find(|c| {
                        c.status == CheckpointStatus::Ready && c.app_run_ordinal == Some(from)
                    })
                })
                .map(|c| c.git_ref.to_string())
                .ok_or_else(|| ref_unavailable(from))?
        };
        kiln_git::checkpoint::diff_checkpoints_with(
            std::path::Path::new(&scope.cwd),
            &from_ref,
            to_checkpoint.git_ref.as_str(),
            ignore_whitespace,
        )
        .await
        .map(|diff| diff.patch)
        .map_err(|error| TurnDiffError::new("VcsProcessExitError", error.to_string()))
    }

    pub(crate) async fn projection(
        &self,
        thread_id: &ThreadId,
    ) -> Result<Option<ThreadProjection>, DispatchError> {
        let id = thread_id.clone();
        self.blocking(move |store| store.thread_projection(&id))
            .await
    }
}

/// Why a turn diff could not be produced: the tag of T3's `CheckpointServiceError` and its
/// message, which the wire carries as `cause`.
#[derive(Debug)]
pub(crate) struct TurnDiffError {
    pub name: &'static str,
    pub message: String,
}

impl TurnDiffError {
    fn new(name: &'static str, message: String) -> Self {
        Self { name, message }
    }
}

/// Whether a commit may ask for something to be done, rather than record what has been.
fn starts_work(commit: &Commit) -> bool {
    commit.command_receipt.is_some()
        || commit
            .effects
            .iter()
            .any(|effect| effect.effect_type.starts_with("provider-turn."))
}

fn new_effect(effect: &PendingEffect) -> NewEffect {
    let payload = serde_json::to_value(&effect.request).unwrap_or(Value::Null);
    NewEffect {
        effect_id: effect.id.clone(),
        command_id: effect.command_id.clone(),
        thread_id: effect.thread_id.clone(),
        effect_type: payload["type"].as_str().unwrap_or_default().to_owned(),
        payload,
    }
}

/// Whether the request shows as waiting for an answer from a client.
fn takes_answers(
    projection: &ThreadProjection,
    request_id: &kiln_protocol::ids::RuntimeRequestId,
) -> bool {
    use kiln_protocol::orchestration::{ResponseCapability, RuntimeRequestStatus};
    projection.runtime_requests.iter().any(|request| {
        request.id == *request_id
            && request.status == RuntimeRequestStatus::Pending
            && matches!(request.response_capability, ResponseCapability::Live { .. })
    })
}
