//! The effect worker: claims outbox rows (per-thread FIFO, retried with backoff) and runs them.
//!
//! [`EffectWorker`] is the generic loop over `kiln_store`'s outbox; [`OrchestratorEffects`] is what
//! runs the effects the domain enqueues: provider turns, steers, interrupts, request answers,
//! checkpoints and titles. A turn start finishes once the provider has the prompt; the turn's
//! events then arrive on the session's pump, so the thread's lane is free for an interrupt.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use kiln_domain::{Effect, ForkDelivery, ProviderInput, TitleKind, TurnOutcome};
use kiln_protocol::ids::{self, ProviderTurnId, RunId, ThreadId};
use kiln_protocol::orchestration::{
    Checkpoint, CheckpointFileSummary, CheckpointStatus, RunStatus,
};
use kiln_providers::provider::{RuntimeRequestResponse, TurnMessage};
use kiln_store::{EffectClaim, EffectLane, EffectRecord, REPLAY_SAFE_EFFECT_TYPES, Store};
use serde_json::Value;
use tokio::sync::{Notify, watch};

use crate::orchestrator::{DispatchError, Orchestrator};
use crate::sessions::{self, SessionError};

/// How long another worker must wait after a claim or renewal to take the effect.
const LEASE_SECONDS: i64 = 120;
/// Renew early enough to leave time for another heartbeat if a write fails.
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs((LEASE_SECONDS / 3) as u64);
/// The longest an idle worker waits without a wake. Work that comes due by itself (a retry's
/// backoff, a lease running out) is waited for exactly; this is only a safety net for work that
/// arrives without a wake (a write that bypasses the orchestrator, the wall clock jumping), and
/// bounds such a stall at a few seconds for one indexed read per worker.
const MAX_IDLE_WAIT: Duration = Duration::from_secs(5);
/// How soon a worker tries again after a claim failed (a busy writer, say): there may well be
/// work waiting, and no wake will come for it.
const ERROR_RETRY: Duration = Duration::from_millis(250);

#[async_trait]
pub trait EffectHandler: Send + Sync {
    /// Runs one effect. `Err` retries it with backoff, up to the store's attempt limit.
    async fn run(&self, effect: &EffectRecord) -> Result<(), String>;
    /// Settles an effect that ran out of attempts. An error or lost acknowledgement can cause
    /// redelivery, so the settlement must be idempotent.
    async fn exhausted(&self, _effect: &EffectRecord, _error: &str) -> Result<(), String> {
        Ok(())
    }
}

pub struct EffectWorker {
    store: Store,
    handler: Arc<dyn EffectHandler>,
    name: String,
    lane: EffectLane,
}

impl EffectWorker {
    pub fn new(store: Store, handler: Arc<dyn EffectHandler>, name: impl Into<String>) -> Self {
        EffectWorker {
            store,
            handler,
            name: name.into(),
            lane: EffectLane::Both {
                title_limit: usize::MAX,
            },
        }
    }

    /// Processes at most one outbox job. Returns whether there was one.
    pub async fn step(&self) -> bool {
        self.poll(None).await.is_none()
    }

    /// Processes at most one outbox job. `None` if it did, else how long to wait for work
    /// that comes due by itself.
    async fn poll(&self, shutdown: Option<watch::Receiver<bool>>) -> Option<Duration> {
        let store = self.store.clone();
        let name = self.name.clone();
        let lane = self.lane;
        let claimed = tokio::task::spawn_blocking(move || {
            store.claim_effect_in_lane(&name, chrono::Duration::seconds(LEASE_SECONDS), lane)
        })
        .await;
        let record = match claimed {
            Ok(Ok(EffectClaim::Claimed(record))) => *record,
            Ok(Ok(EffectClaim::Exhausted(record))) => {
                deliver_exhaustion(&self.store, self.handler.as_ref(), *record).await;
                return None;
            }
            Ok(Ok(EffectClaim::Idle { next_due_in })) => {
                // Always after now; should it not be (a clock gone backwards), the cap stands
                // rather than a zero wait that would spin.
                return Some(
                    next_due_in
                        .and_then(|due| due.to_std().ok())
                        .map_or(MAX_IDLE_WAIT, |due| due.min(MAX_IDLE_WAIT)),
                );
            }
            Ok(Err(error)) => {
                tracing::error!(%error, "claiming an effect failed");
                return Some(ERROR_RETRY);
            }
            Err(error) => {
                tracing::error!(%error, "claiming an effect panicked");
                return Some(ERROR_RETRY);
            }
        };
        let outcome = {
            let run = self.handler.run(&record);
            tokio::pin!(run);
            let stop_title = async {
                if record.effect_type == "thread-title.generate"
                    && let Some(mut shutdown) = shutdown
                {
                    let _ = shutdown.wait_for(|stop| *stop).await;
                } else {
                    std::future::pending::<()>().await;
                }
            };
            tokio::select! {
                biased;
                // Keep the claim running. Startup reconciliation requeues it without waiting
                // for its lease. Dropping the generation future stops the one-shot process.
                () = stop_title => return None,
                outcome = &mut run => outcome,
                // Let the handler finish any in-flight side effects after lease loss. The store
                // decides whether its result can still be recorded.
                () = self.heartbeat(&record) => run.await,
            }
        };
        let store = self.store.clone();
        match outcome {
            Ok(()) => {
                let record = record.clone();
                let id = record.effect_id.clone();
                match tokio::task::spawn_blocking(move || store.succeed_effect(&record)).await {
                    Ok(Ok(true)) => {}
                    Ok(Ok(false)) => {
                        tracing::debug!(effect = %id, "ignored completion for a retired effect claim");
                    }
                    Ok(Err(error)) => {
                        tracing::error!(effect = %id, %error, "marking an effect done failed")
                    }
                    Err(error) => {
                        tracing::error!(effect = %id, %error, "marking an effect done panicked")
                    }
                }
            }
            Err(error) => {
                tracing::warn!(effect = %record.effect_id, attempt = record.attempt_count, %error, "effect failed");
                let (failed, message) = (record.clone(), error.clone());
                let retry = tokio::task::spawn_blocking(move || {
                    store.fail_effect_attempt(&failed, &message)
                })
                .await;
                match retry {
                    // The final failure leaves its exhaustion in the outbox; a worker claims it.
                    Ok(Ok(Some(_))) => {}
                    Ok(Ok(None)) => {
                        tracing::debug!(effect = %record.effect_id, "ignored failure for a retired effect claim");
                    }
                    Ok(Err(error)) => {
                        tracing::error!(effect = %record.effect_id, %error, "recording an effect failure failed");
                    }
                    Err(error) => {
                        tracing::error!(effect = %record.effect_id, %error, "recording an effect failure panicked");
                    }
                }
            }
        }
        None
    }

    async fn heartbeat(&self, record: &EffectRecord) {
        loop {
            tokio::time::sleep(HEARTBEAT_INTERVAL).await;
            let store = self.store.clone();
            let claim = record.clone();
            let renewed = tokio::task::spawn_blocking(move || {
                store.renew_effect_lease(&claim, chrono::Duration::seconds(LEASE_SECONDS))
            })
            .await;
            match renewed {
                Ok(Ok(true)) => {}
                Ok(Ok(false)) => {
                    tracing::debug!(effect = %record.effect_id, "stopped renewing a retired effect claim");
                    return;
                }
                Ok(Err(error)) => {
                    tracing::warn!(effect = %record.effect_id, %error, "renewing an effect lease failed");
                }
                Err(error) => {
                    tracing::error!(effect = %record.effect_id, %error, "renewing an effect lease panicked");
                }
            }
        }
    }

    /// Works until shutdown: runs effects back to back, then sleeps until woken (a commit), until
    /// the next effect comes due by itself, or at most [`MAX_IDLE_WAIT`].
    ///
    /// The wake is `notify_waiters`, which keeps no permit, so the worker registers for it before
    /// looking at the outbox: a commit that lands while it looks still wakes it. A worker busy
    /// running an effect misses wakes, but it looks again as soon as it is done.
    pub async fn run(self: Arc<Self>, wake: Arc<Notify>, mut shutdown: watch::Receiver<bool>) {
        loop {
            if *shutdown.borrow() {
                return;
            }
            let notified = wake.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let Some(idle) = self.poll(Some(shutdown.clone())).await else {
                continue;
            };
            tokio::select! {
                () = &mut notified => {}
                () = tokio::time::sleep(idle) => {}
                _ = shutdown.changed() => {}
            }
        }
    }
}

async fn deliver_exhaustion(store: &Store, handler: &dyn EffectHandler, record: EffectRecord) {
    let error = record.last_error.as_deref().unwrap_or("effect exhausted");
    if let Err(error) = handler.exhausted(&record, error).await {
        tracing::error!(effect = %record.effect_id, %error, "settling exhausted effect failed");
        return;
    }
    let id = record.effect_id.clone();
    let store = store.clone();
    let result =
        tokio::task::spawn_blocking(move || store.complete_effect_exhaustion(&record.effect_id))
            .await;
    match result {
        Ok(Ok(())) => {}
        Ok(Err(error)) => {
            tracing::error!(effect = %id, %error, "acknowledging effect exhaustion failed")
        }
        Err(error) => {
            tracing::error!(effect = %id, %error, "acknowledging effect exhaustion panicked")
        }
    }
}

/// Starts the workers for an orchestrator. Returns their join handles.
pub(crate) fn spawn_workers(
    orchestrator: &Orchestrator,
    shutdown: watch::Receiver<bool>,
    count: usize,
    handler: Arc<dyn EffectHandler>,
) -> Vec<tokio::task::JoinHandle<()>> {
    let lanes = if count == 1 {
        [EffectLane::Regular, EffectLane::Titles].to_vec()
    } else {
        vec![
            EffectLane::Both {
                title_limit: count - 1
            };
            count
        ]
    };
    lanes
        .into_iter()
        .enumerate()
        .map(|(n, lane)| {
            let worker = Arc::new(EffectWorker {
                lane,
                ..EffectWorker::new(
                    orchestrator.store().clone(),
                    handler.clone(),
                    format!("worker-{n}"),
                )
            });
            tokio::spawn(worker.run(orchestrator.inner.wake.clone(), shutdown.clone()))
        })
        .collect()
}

/// Startup recovery: settle final attempts, requeue other replay-safe effects that were running,
/// and retire the process-bound ones. Interrupt orphaned runs and start replaying delegation
/// settlement in the returned task, which a shutdown awaits with the other workers.
pub(crate) async fn recover(
    orchestrator: &Orchestrator,
    handler: &dyn EffectHandler,
) -> tokio::task::JoinHandle<()> {
    // Exhaustion can land a checkpoint and start a queued run. Only interrupt runs that were
    // active in the old process.
    let mut orphaned = orchestrator.blocking(|store| store.shell_snapshot()).await;
    match orchestrator
        .blocking(|store| store.reconcile_outbox(REPLAY_SAFE_EFFECT_TYPES))
        .await
    {
        Ok(report) => {
            tracing::info!(
                requeued = report.requeued,
                cancelled = report.cancelled,
                exhausted = report.exhausted.len(),
                "outbox reconciled"
            );
            for record in report.exhausted {
                // The exhaustion handler owns this run's failure, even if delivery needs a retry.
                if let Ok(snapshot) = &mut orphaned
                    && let Ok(Effect::ProviderTurnStart { run_id }) =
                        serde_json::from_value(record.payload.clone())
                {
                    snapshot
                        .threads
                        .retain(|thread| thread.active_run_id.as_ref() != Some(&run_id));
                }
                deliver_exhaustion(orchestrator.store(), handler, record).await;
            }
        }
        Err(error) => tracing::error!(%error, "outbox reconciliation failed"),
    }
    match orphaned {
        Ok(snapshot) => {
            let busy: Vec<_> = snapshot
                .threads
                .iter()
                .filter(|thread| {
                    thread.running_subagent_count.is_some()
                        || thread.pending_runtime_request.is_some()
                        || thread.lineage.relationship_to_parent
                            == Some(kiln_protocol::orchestration::ThreadRelationship::Subagent)
                            && thread.creation_source
                                == kiln_protocol::orchestration::CreationSource::Provider
                            && thread.active_provider_thread_id.is_some()
                })
                .map(|thread| thread.id.clone())
                .collect();
            interrupt_orphaned_runs(orchestrator, snapshot.threads).await;
            cancel_orphaned_subagents(orchestrator, busy).await;
        }
        Err(error) => tracing::error!(%error, "could not list threads to interrupt their runs"),
    }
    // Results that landed just before the old process died, and the wakes they should cause.
    // Not awaited: settling takes the same thread locks live commits do, so it may run alongside
    // the first requests, and a home that crashed with many children running need not wait.
    let orchestrator = orchestrator.clone();
    tokio::spawn(async move { orchestrator.settle_delegations_after_restart().await })
}

/// Ends each thread's active run: its provider turn died with the old process.
async fn interrupt_orphaned_runs(
    orchestrator: &Orchestrator,
    threads: Vec<kiln_protocol::orchestration::ThreadShell>,
) {
    for thread in threads {
        let Some(run_id) = thread.active_run_id else {
            continue;
        };
        let input = ProviderInput::TurnCompleted {
            run_id: run_id.clone(),
            outcome: TurnOutcome::Interrupted,
        };
        match orchestrator.ingest(&thread.id, input).await {
            Ok(()) => {
                tracing::info!(thread = %thread.id, run = %run_id, "interrupted an orphaned run");
                if crate::terminal_threads::is_terminal(orchestrator, &thread.id)
                    .await
                    .unwrap_or(false)
                {
                    crate::terminal_threads::cut_short(orchestrator, &thread.id, &run_id).await;
                }
            }
            Err(error) => {
                tracing::warn!(thread = %thread.id, %error, "could not interrupt an orphaned run")
            }
        }
    }
}

/// Ends `cancelled` the provider-native subagents the old process left running: their provider
/// died with it (`ProviderRuntimeRecoveryService.ts:905-930`). Also those that a thread's last
/// session left running, once another opens.
pub(crate) async fn cancel_orphaned_subagents(
    orchestrator: &Orchestrator,
    threads: Vec<kiln_protocol::ids::ThreadId>,
) {
    for thread_id in threads {
        let Ok(Some(projection)) = orchestrator.projection(&thread_id).await else {
            continue;
        };
        for report in kiln_domain::orphaned_subagents(&projection) {
            let task_id = report.task_id.clone();
            let input = kiln_domain::SubagentInput::Updated(report);
            if let Err(error) = orchestrator.ingest_subagent(&thread_id, &input).await {
                tracing::warn!(thread = %thread_id, task_id, %error, "could not end an orphaned subagent");
            }
        }
        for request in &projection.runtime_requests {
            if request.status == kiln_protocol::orchestration::RuntimeRequestStatus::Pending
                // A question asked by message can still be answered after a restart.
                && !matches!(
                    request.response_capability,
                    kiln_protocol::orchestration::ResponseCapability::Message
                )
                && projection.nodes.iter().any(|node| {
                    node.id == request.node_id
                        && kiln_domain::is_native_subagent_request(&projection, node)
                })
                && let Err(error) = orchestrator
                    .ingest(
                        &thread_id,
                        ProviderInput::RuntimeRequestCancelled {
                            request_id: request.id.clone(),
                        },
                    )
                    .await
            {
                tracing::warn!(%thread_id, %error, "could not cancel an orphaned child request");
            }
        }
        if let Some(active) = projection.provider_threads.iter().find(|thread| {
            thread.driver.as_str() == "codex"
                && Some(&thread.id) == projection.thread.active_provider_thread_id.as_ref()
        }) && let Some(tasks) = active.pending_background_tasks.as_ref()
        {
            let remaining: Vec<_> = tasks
                .iter()
                .filter(|task| {
                    task.kind != kiln_protocol::orchestration::PendingBackgroundTaskKind::Subagent
                })
                .cloned()
                .collect();
            if remaining.len() != tasks.len()
                && let Err(error) = orchestrator
                    .ingest(
                        &thread_id,
                        ProviderInput::BackgroundTasks { tasks: remaining },
                    )
                    .await
            {
                tracing::warn!(%thread_id, %error, "could not clear the orphaned Codex child roster");
            }
        }
    }
}

pub(crate) struct OrchestratorEffects {
    pub(crate) orchestrator: Orchestrator,
    pub(crate) titles: crate::thread_titles::ThreadTitles,
}

/// A run that still owns its thread's provider turn (the domain's `isActiveRun`).
pub(crate) fn run_is_open(run: &kiln_protocol::orchestration::Run) -> bool {
    matches!(
        run.status,
        RunStatus::Preparing | RunStatus::Starting | RunStatus::Running | RunStatus::Waiting
    )
}

fn text(error: impl std::fmt::Display) -> String {
    error.to_string()
}

#[async_trait]
impl EffectHandler for OrchestratorEffects {
    async fn run(&self, record: &EffectRecord) -> Result<(), String> {
        let effect: Effect = serde_json::from_value(record.payload.clone()).map_err(text)?;
        let thread_id = &record.thread_id;
        match effect {
            Effect::ProviderTurnStart { run_id } => {
                let last_attempt = record.attempt_count >= kiln_store::MAX_ATTEMPTS;
                self.turn_start(thread_id, &run_id, last_attempt).await
            }
            Effect::ProviderTurnInterrupt {
                provider_turn_id, ..
            } => self.interrupt(thread_id, provider_turn_id).await,
            Effect::ProviderTurnSteer {
                provider_turn_id,
                message_id,
                ..
            } => self.steer(thread_id, provider_turn_id, message_id).await,
            Effect::RuntimeRequestRespond {
                request_id,
                decision,
                feedback,
                answers,
                ..
            } => {
                self.respond(thread_id, request_id, decision, feedback, answers)
                    .await
            }
            Effect::CheckpointCapture { run_id, scope_id } => {
                self.capture(thread_id, &run_id, &scope_id, false).await
            }
            Effect::ProviderThreadRollback {
                restore_files,
                provider_thread_id,
                checkpoint_id,
                scope_id,
            } => {
                self.rollback(
                    thread_id,
                    record.command_id.clone(),
                    &provider_thread_id,
                    &checkpoint_id,
                    &scope_id,
                    restore_files,
                )
                .await
            }
            Effect::ProviderSessionDetach {
                provider_session_id,
                detail,
            } => {
                sessions::detach_session(
                    &self.orchestrator,
                    thread_id,
                    &provider_session_id,
                    detail,
                )
                .await;
                Ok(())
            }
            Effect::ThreadTitleGenerate { kind } => {
                self.titles.run(&self.orchestrator, record, kind).await
            }
        }
    }

    async fn exhausted(&self, record: &EffectRecord, error: &str) -> Result<(), String> {
        match serde_json::from_value::<Effect>(record.payload.clone()) {
            // The run never reached its provider: end it, or the thread's queue stalls.
            Ok(Effect::ProviderTurnStart { run_id }) => {
                match self
                    .orchestrator
                    .fail_run(&record.thread_id, run_id, error)
                    .await
                {
                    Err(DispatchError::Internal(error)) => Err(error),
                    // A replay can find that the run was already settled or removed.
                    Ok(()) | Err(DispatchError::Rejected(_) | DispatchError::ProviderBusy(_)) => {
                        Ok(())
                    }
                }
            }
            // The domain starts the next queued run once a checkpoint lands, so land a failed one.
            Ok(Effect::CheckpointCapture { run_id, scope_id }) => {
                self.capture(&record.thread_id, &run_id, &scope_id, true)
                    .await
            }
            Ok(Effect::ThreadTitleGenerate { kind }) => {
                crate::thread_titles::failed(
                    &self.orchestrator,
                    record,
                    matches!(kind, TitleKind::Regenerate),
                    error,
                )
                .await
            }
            _ => Ok(()),
        }
    }
}

/// Why a rollback could not be done: the message the thread shows, and the detail for the log.
struct RollbackFailure {
    message: String,
    detail: String,
}

impl RollbackFailure {
    /// A refusal whose reason the user can act on.
    fn invalid(message: &str) -> Self {
        Self {
            message: message.to_owned(),
            detail: message.to_owned(),
        }
    }

    /// Anything else (git, the file system): T3 shows its generic message and logs the rest.
    fn unexpected(error: impl std::fmt::Display) -> Self {
        Self {
            message: ROLLBACK_FAILED_MESSAGE.to_owned(),
            detail: error.to_string(),
        }
    }
}

/// How long a turn waits for the snapshot of the workspace before it.
const BASELINE_BUDGET: Duration = Duration::from_secs(10);

/// `ROLLBACK_FAILED_MESSAGE` in T3's `CheckpointRollbackService`.
const ROLLBACK_FAILED_MESSAGE: &str = "The provider could not roll back this conversation. Try again; if it keeps failing, check the provider and server logs.";

impl OrchestratorEffects {
    async fn turn_start(
        &self,
        thread_id: &ThreadId,
        run_id: &RunId,
        last_attempt: bool,
    ) -> Result<(), String> {
        let orchestrator = &self.orchestrator;
        let projection = orchestrator
            .projection(thread_id)
            .await
            .map_err(text)?
            .ok_or("The thread no longer exists.")?;
        let Some(run) = projection.runs.iter().find(|r| &r.id == run_id).cloned() else {
            return Ok(());
        };
        if run.status != RunStatus::Starting {
            return Ok(()); // stopped or replaced before it began
        }
        // A fork's first message copies the context: the provider's own fork if it can make
        // one, else the history, which is written down before the session is planned.
        let mut fork = None;
        let mut projection = projection;
        if let Some(context) = orchestrator
            .fork_context(&projection, &run.provider_instance_id)
            .await
            .map_err(text)?
        {
            match context.native {
                Some(native) => {
                    fork = Some(sessions::NativeForkTurn {
                        native,
                        source_runs: context.source_runs,
                        last_attempt,
                    });
                }
                None => {
                    let input = ProviderInput::ForkResolved {
                        run_id: run.id.clone(),
                        delivery: ForkDelivery::Portable {
                            source_runs: context.source_runs,
                        },
                    };
                    orchestrator.ingest(thread_id, input).await.map_err(text)?;
                    projection = orchestrator
                        .projection(thread_id)
                        .await
                        .map_err(text)?
                        .ok_or("The thread no longer exists.")?;
                }
            }
        }
        let message = projection
            .messages
            .iter()
            .find(|m| m.id == run.user_message_id)
            .ok_or("The run's message is missing.")?;
        let turn_message = self.turn_message(message)?;
        let thread = &projection.thread;
        let project_id = thread.project_id.clone();
        let root = orchestrator
            .blocking(move |store| store.project(&project_id))
            .await
            .map_err(text)?
            .map(|p| p.workspace_root)
            .ok_or("The thread's project no longer exists.")?;
        let cwd = PathBuf::from(thread.worktree_path.clone().unwrap_or(root));

        // A message the provider made for a turn it began itself is not sent: the turn shows
        // what the provider already does.
        let wake = kiln_domain::is_provider_wake(message);
        let turn = sessions::Turn {
            projection: &projection,
            run: &run,
            cwd: &cwd,
            message: turn_message,
            attachments: &message.attachments,
            wake,
            fork,
        };
        sessions::run_turn(
            orchestrator,
            turn,
            capture_baseline(orchestrator, &projection, &run, BASELINE_BUDGET, None),
        )
        .await
    }

    /// A message as a provider takes it: its text and the attachment files, which must exist.
    fn turn_message(
        &self,
        message: &kiln_protocol::orchestration::ConversationMessage,
    ) -> Result<TurnMessage, String> {
        let store = &self.orchestrator.inner.attachments;
        let mut attachments = Vec::new();
        for attachment in &message.attachments {
            if !matches!(attachment.kind.as_str(), "image" | "file") {
                continue;
            }
            let path = store
                .resolve_path(attachment)
                .filter(|path| path.is_file())
                .ok_or_else(|| {
                    format!("Attachment '{}' is no longer available.", attachment.name)
                })?;
            attachments.push(kiln_providers::provider::TurnAttachment {
                kind: attachment.kind.clone(),
                id: attachment.id.to_string(),
                name: attachment.name.clone(),
                mime_type: attachment.mime_type.clone(),
                path,
            });
        }
        Ok(TurnMessage {
            message_id: message.id.to_string(),
            // The agent reads composer context references as markers and records, not links.
            text: kiln_protocol::composer_context::project_for_provider(
                &message.text,
                message.context.as_ref(),
            ),
            attachments,
        })
    }

    /// The run a provider turn belongs to, if that run still owns the thread's turn. An effect
    /// outlives the run it was meant for (a retry, a lost race, a restart), so every effect that
    /// acts on a turn checks this first and does nothing for a run that is over.
    fn open_run_of_turn(
        projection: &kiln_protocol::orchestration::ThreadProjection,
        provider_turn_id: &ProviderTurnId,
    ) -> Option<kiln_protocol::orchestration::Run> {
        let turn = projection
            .provider_turns
            .iter()
            .find(|turn| &turn.id == provider_turn_id)?;
        let run_id = projection
            .nodes
            .iter()
            .find(|node| node.id == turn.node_id)?
            .run_id
            .as_ref()?;
        projection
            .runs
            .iter()
            .find(|run| &run.id == run_id)
            .filter(|run| run_is_open(run))
            .cloned()
    }

    async fn interrupt(
        &self,
        thread_id: &ThreadId,
        provider_turn_id: ProviderTurnId,
    ) -> Result<(), String> {
        if crate::terminal_threads::is_terminal(&self.orchestrator, thread_id).await? {
            // The CLI's turn: it ends the run, or its exit does. After a crash the recovery has.
            let recordings = &self.orchestrator.inner.recordings;
            recordings.stop(thread_id, provider_turn_id.as_str());
            return Ok(());
        }
        let interrupted =
            sessions::interrupt_turn(&self.orchestrator, thread_id, &provider_turn_id).await;
        match interrupted {
            // A live session reports its own turns' ends; one that no longer owns the turn has
            // already ended it (or is about to commit that), so there is nothing to interrupt.
            Ok(()) | Err(SessionError::TurnOver) => return Ok(()),
            Err(SessionError::NoSession) => {}
            Err(error) => return Err(text(error)),
        }
        // No session at all: its process is gone (a restart). Only that turn's own run is
        // settled, and only if it is still open; a newer run is not ours.
        let projection = self
            .orchestrator
            .projection(thread_id)
            .await
            .map_err(text)?;
        if let Some(run) = projection.and_then(|p| Self::open_run_of_turn(&p, &provider_turn_id)) {
            let input = ProviderInput::TurnCompleted {
                run_id: run.id,
                outcome: TurnOutcome::Interrupted,
            };
            self.orchestrator
                .ingest(thread_id, input)
                .await
                .map_err(text)?;
        }
        Ok(())
    }

    async fn steer(
        &self,
        thread_id: &ThreadId,
        provider_turn_id: ProviderTurnId,
        message_id: kiln_protocol::ids::MessageId,
    ) -> Result<(), String> {
        let Some(projection) = self
            .orchestrator
            .projection(thread_id)
            .await
            .map_err(text)?
        else {
            return Ok(()); // a deleted thread has nobody left to steer
        };
        let message = || {
            let message = projection
                .messages
                .iter()
                .find(|m| m.id == message_id)
                .ok_or("The steering message is missing.")?;
            self.turn_message(message)
        };
        let steered =
            sessions::steer_turn(&self.orchestrator, thread_id, &provider_turn_id, message).await;
        match steered {
            // The turn is over: there is nobody to steer. A turn that should still be running
            // but has no session is worth a retry.
            Err(SessionError::NoSession | SessionError::TurnOver) => {
                match Self::open_run_of_turn(&projection, &provider_turn_id) {
                    Some(_) => Err(
                        "The provider session is gone, so the message cannot be delivered.".into(),
                    ),
                    None => Ok(()),
                }
            }
            steered => steered.map_err(text),
        }
    }

    /// Hands a person's answer to the provider session that asked. An answer for a run that has
    /// ended has nobody to hear it.
    async fn respond(
        &self,
        thread_id: &ThreadId,
        request_id: kiln_protocol::ids::RuntimeRequestId,
        decision: Option<kiln_protocol::orchestration::ApprovalDecision>,
        feedback: Option<String>,
        answers: Option<serde_json::Map<String, Value>>,
    ) -> Result<(), String> {
        let projection = self
            .orchestrator
            .projection(thread_id)
            .await
            .map_err(text)?;
        // A deleted thread has nobody left to hear an answer.
        let can_respond = projection.is_some_and(|p| {
            p.runtime_requests
                .iter()
                .find(|request| request.id == request_id)
                .and_then(|request| p.nodes.iter().find(|node| node.id == request.node_id))
                .is_some_and(|node| {
                    kiln_domain::is_native_subagent_request(&p, node)
                        || node
                            .run_id
                            .as_ref()
                            .and_then(|run_id| p.runs.iter().find(|run| &run.id == run_id))
                            .is_some_and(run_is_open)
                })
        });
        if !can_respond {
            return Ok(());
        }
        let decision = decision
            .and_then(|d| serde_json::to_value(d).ok())
            .and_then(|d| serde_json::from_value(d).ok());
        let response = RuntimeRequestResponse {
            request_id: request_id.to_string(),
            decision,
            feedback,
            answers,
        };
        // A Terminal thread has no session: the hook its CLI waits on takes the answer.
        if crate::terminal_threads::is_terminal(&self.orchestrator, thread_id).await? {
            if !self.orchestrator.inner.recordings.answer(response) {
                let id = request_id.as_str();
                crate::terminal_threads::answer_lost(&self.orchestrator, thread_id, id).await;
            }
            return Ok(());
        }
        sessions::respond_to_request(&self.orchestrator, thread_id, response)
            .await
            .map_err(|error| match error {
                SessionError::NoSession => {
                    "The provider session is gone, so the request cannot be answered.".into()
                }
                error => text(error),
            })
    }

    /// Lands the checkpoint of a finished run. Always lands one, even a failed one: the domain
    /// starts the next queued run only once it has.
    async fn capture(
        &self,
        thread_id: &ThreadId,
        run_id: &RunId,
        scope_id: &kiln_protocol::ids::CheckpointScopeId,
        give_up: bool,
    ) -> Result<(), String> {
        let orchestrator = &self.orchestrator;
        let Some(projection) = orchestrator.projection(thread_id).await.map_err(text)? else {
            return Ok(());
        };
        let Some(run) = projection.runs.iter().find(|r| &r.id == run_id) else {
            return Ok(());
        };
        if run.checkpoint_id.is_some() {
            return Ok(()); // a retry of an effect that already landed
        }
        let scope = projection
            .checkpoint_scopes
            .iter()
            .find(|s| &s.id == scope_id);
        let ordinal = run.ordinal;
        let reference = kiln_git::checkpoint::checkpoint_ref(scope_id.as_str(), ordinal as u32);
        let baseline = kiln_git::checkpoint::checkpoint_ref(
            scope_id.as_str(),
            ordinal.saturating_sub(1) as u32,
        );
        let (node_id, status, files) = if give_up {
            // Landing an error needs no workspace. The effect can outlive its scope, in which
            // case the run's root node still identifies where to land the checkpoint.
            let Some(node_id) = scope
                .map(|scope| &scope.node_id)
                .or(run.root_node_id.as_ref())
            else {
                return Ok(());
            };
            (node_id, CheckpointStatus::Error, Vec::new())
        } else {
            let Some(scope) = scope else {
                return Err("The checkpoint scope is missing.".into());
            };
            let cwd = PathBuf::from(&scope.cwd);
            let work = async {
                kiln_git::checkpoint::capture_checkpoint(&cwd, &reference).await?;
                // The baseline may be missing (no repository at the time); then there is no diff.
                let files = kiln_git::checkpoint::diff_checkpoints(&cwd, &baseline, &reference)
                    .await
                    .map(|diff| {
                        diff.files
                            .into_iter()
                            .map(|f| CheckpointFileSummary {
                                kind: if f.previous_path.is_some() {
                                    "renamed"
                                } else {
                                    "modified"
                                }
                                .to_owned(),
                                path: f.path,
                                additions: f.additions,
                                deletions: f.deletions,
                            })
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                Ok::<_, kiln_git::GitError>(files)
            };
            let (status, files) = match tokio::time::timeout(Duration::from_secs(60), work).await {
                Ok(Ok(files)) => (CheckpointStatus::Ready, files),
                // A folder that is not a repository has no snapshot to take, by design.
                Ok(Err(_)) if kiln_git::repo::repository_root(&cwd).await.is_none() => {
                    (CheckpointStatus::Missing, Vec::new())
                }
                Ok(Err(error)) => {
                    tracing::warn!(%error, "checkpoint capture failed; landing an error checkpoint");
                    (CheckpointStatus::Error, Vec::new())
                }
                Err(_) => {
                    tracing::warn!("checkpoint capture timed out; landing an error checkpoint");
                    (CheckpointStatus::Error, Vec::new())
                }
            };
            (&scope.node_id, status, files)
        };
        // The checkpoint before it: the previous run's, or the baseline taken before this run.
        let parent = projection
            .checkpoints
            .iter()
            .find(|c| {
                &c.scope_id == scope_id
                    && c.ordinal_within_scope + 1 == ordinal
                    && c.status == CheckpointStatus::Ready
            })
            .map(|c| c.id.clone());
        let checkpoint = Checkpoint {
            id: ids::checkpoint(scope_id, &ordinal.to_string()),
            thread_id: thread_id.clone(),
            scope_id: scope_id.clone(),
            run_id: Some(run_id.clone()),
            node_id: node_id.clone(),
            parent_checkpoint_id: parent,
            ordinal_within_scope: ordinal,
            app_run_ordinal: Some(ordinal),
            git_ref: reference.into(),
            status,
            files,
            files_total: None,
            captured_at: orchestrator.now(),
        };
        orchestrator
            .ingest(
                thread_id,
                ProviderInput::CheckpointCaptured {
                    run_id: run_id.clone(),
                    checkpoint,
                },
            )
            .await
            .map_err(text)
    }

    /// `checkpoint.rollback`: rewinds the provider's conversation to the checkpoint's turn and,
    /// unless told not to, the files to what the checkpoint captured. A failure is recorded on
    /// the thread (`rollbackFailure`) instead of retried: a retry would fail the same way.
    async fn rollback(
        &self,
        thread_id: &ThreadId,
        command_id: Option<kiln_protocol::ids::CommandId>,
        provider_thread_id: &kiln_protocol::ids::ProviderThreadId,
        checkpoint_id: &kiln_protocol::ids::CheckpointId,
        scope_id: &kiln_protocol::ids::CheckpointScopeId,
        restore_files: Option<bool>,
    ) -> Result<(), String> {
        let orchestrator = &self.orchestrator;
        let Some(projection) = orchestrator.projection(thread_id).await.map_err(text)? else {
            return Ok(());
        };
        if projection.thread.deleted_at.is_some() {
            return Ok(());
        }
        // The request this effect belongs to; a newer one has superseded it otherwise.
        let Some(request_id) = command_id else {
            return Ok(());
        };
        if projection.thread.rollback_request_id.as_ref() != Some(&request_id) {
            return Ok(());
        }
        // The provider cannot rewind under a turn started since the request.
        if projection.runs.iter().any(|run| {
            matches!(
                run.status,
                RunStatus::Starting | RunStatus::Running | RunStatus::Waiting
            )
        }) {
            return Err("A turn is running; the rollback waits for it.".into());
        }
        match self
            .try_rollback(
                &request_id,
                &projection,
                provider_thread_id,
                checkpoint_id,
                scope_id,
                restore_files != Some(false),
            )
            .await
        {
            Ok(applied) => {
                orchestrator
                    .ingest(thread_id, ProviderInput::RollbackApplied(applied))
                    .await
                    .map_err(text)?;
            }
            Err(failure) => {
                tracing::warn!(%thread_id, %checkpoint_id, detail = %failure.detail, "rollback failed");
                orchestrator
                    .ingest(
                        thread_id,
                        ProviderInput::RollbackFailed {
                            request_id,
                            message: failure.message,
                        },
                    )
                    .await
                    .map_err(text)?;
            }
        }
        Ok(())
    }

    async fn try_rollback(
        &self,
        request_id: &kiln_protocol::ids::CommandId,
        projection: &kiln_protocol::orchestration::ThreadProjection,
        provider_thread_id: &kiln_protocol::ids::ProviderThreadId,
        checkpoint_id: &kiln_protocol::ids::CheckpointId,
        scope_id: &kiln_protocol::ids::CheckpointScopeId,
        restore_files: bool,
    ) -> Result<kiln_domain::RollbackApplied, RollbackFailure> {
        use kiln_protocol::orchestration::{NativeRefStrength, ProviderThreadStatus};
        let thread = &projection.thread;
        let provider_thread = projection
            .provider_threads
            .iter()
            .find(|p| &p.id == provider_thread_id)
            .ok_or_else(|| RollbackFailure::invalid("The provider thread is gone."))?;
        if thread.active_provider_thread_id.as_ref() != Some(&provider_thread.id)
            || provider_thread.provider_instance_id != thread.model_selection.instance_id
        {
            return Err(RollbackFailure::invalid(
                "The thread's provider changed before the rollback could run.",
            ));
        }
        let checkpoint = projection
            .checkpoints
            .iter()
            .find(|c| &c.id == checkpoint_id && &c.scope_id == scope_id)
            .ok_or_else(|| RollbackFailure::invalid("The checkpoint is gone."))?;
        let scope = projection
            .checkpoint_scopes
            .iter()
            .find(|s| &s.id == scope_id)
            .ok_or_else(|| RollbackFailure::invalid("The checkpoint scope is gone."))?;
        let target = checkpoint.app_run_ordinal.unwrap_or(0);
        let rolling_back = projection.runs.iter().any(|run| {
            run.ordinal > target
                && matches!(
                    run.status,
                    RunStatus::Completed
                        | RunStatus::Interrupted
                        | RunStatus::Failed
                        | RunStatus::Cancelled
                )
        });

        // Where the conversation resumes: the kept turn's last message, or a fresh session.
        let mut rewound = provider_thread.clone();
        if rolling_back {
            if target == 0
                && let Some(head) = kiln_domain::fork_head(projection, provider_thread)
            {
                // A native fork goes back to where it was made: the source's conversation stays.
                rewound.native_conversation_head_ref =
                    Some(kiln_protocol::orchestration::ProviderRef {
                        strength: NativeRefStrength::Weak,
                        ..head
                    });
            } else if target == 0 {
                rewound.native_thread_ref = None;
                rewound.native_conversation_head_ref = None;
            } else {
                let kept = projection
                    .runs
                    .iter()
                    .find(|run| run.ordinal == target && run.status != RunStatus::RolledBack)
                    .ok_or_else(|| RollbackFailure::invalid("The target turn is gone."))?;
                if kept.provider_thread_id.as_ref() != Some(&provider_thread.id) {
                    return Err(RollbackFailure::invalid(
                        kiln_domain::OTHER_CONVERSATION_MESSAGE,
                    ));
                }
                let cursor = projection
                    .provider_turns
                    .iter()
                    .find(|turn| {
                        turn.run_attempt_id.is_some()
                            && turn.run_attempt_id == kept.active_attempt_id
                    })
                    .and_then(|turn| turn.native_turn_ref.clone())
                    .and_then(|r| r.native_id)
                    .ok_or_else(|| {
                        RollbackFailure::invalid(
                            "This turn has no recorded resume point (it ran before rewinding was supported), so the conversation cannot be rewound to it.",
                        )
                    })?;
                rewound.native_conversation_head_ref =
                    Some(kiln_protocol::orchestration::ProviderRef {
                        driver: provider_thread.driver.clone(),
                        native_id: Some(cursor),
                        strength: NativeRefStrength::Weak,
                        fingerprint: None,
                        ordinal: None,
                    });
            }
            rewound.status = ProviderThreadStatus::Idle;
        }

        if restore_files {
            let Some(cwd) = self
                .orchestrator
                .isolated_restore_cwd(thread, &scope.cwd)
                .await
                .map_err(RollbackFailure::unexpected)?
            else {
                return Err(RollbackFailure::invalid(
                    kiln_domain::SHARED_WORKSPACE_RESTORE_MESSAGE,
                ));
            };
            if checkpoint.status != CheckpointStatus::Ready {
                return Err(RollbackFailure::invalid(
                    "The checkpoint has no snapshot to restore the files from.",
                ));
            }
            match kiln_git::checkpoint::restore_checkpoint(&cwd, checkpoint.git_ref.as_str()).await
            {
                Ok(true) => {}
                Ok(false) => {
                    return Err(RollbackFailure::invalid(
                        "The checkpoint's snapshot no longer exists, so the files cannot be restored.",
                    ));
                }
                Err(error) => return Err(RollbackFailure::unexpected(error)),
            }
            // The refs of the discarded turns are not a place to go back to any more.
            for stale in projection.checkpoints.iter().filter(|c| {
                &c.scope_id == scope_id
                    && c.status == CheckpointStatus::Ready
                    && c.app_run_ordinal.is_some_and(|o| o > target)
            }) {
                let _ = kiln_git::checkpoint::delete_checkpoint(&cwd, stale.git_ref.as_str()).await;
            }
        }

        // The live session still holds the discarded conversation: the next turn reopens it
        // resuming at the kept message.
        if rolling_back {
            sessions::end_session(&self.orchestrator, &thread.id).await;
        }
        Ok(kiln_domain::RollbackApplied {
            request_id: request_id.clone(),
            scope_id: scope_id.clone(),
            target_ordinal: target,
            provider_thread: rewound,
        })
    }
}

pub(crate) enum BaselineSnapshot {
    Captured(String),
    Missing,
}

pub(crate) fn baseline_ready(
    projection: &kiln_protocol::orchestration::ThreadProjection,
    ordinal: u64,
) -> bool {
    let scope_id = ids::checkpoint_scope(&projection.thread.id, "root");
    projection.checkpoints.iter().any(|checkpoint| {
        checkpoint.scope_id == scope_id
            && checkpoint.ordinal_within_scope == ordinal
            && checkpoint.status == CheckpointStatus::Ready
    })
}

/// Snapshots the workspace before a run, so the turn's changes can be diffed. Best effort,
/// within a short `budget`: a turn starts without one rather than wait. When no checkpoint
/// already stands for the state before the run (the first run's, or the one after a rollback
/// made it stale) a baseline checkpoint records it, as T3 does, so "before this message" is
/// a place to rewind to.
pub(crate) async fn capture_baseline(
    orchestrator: &Orchestrator,
    projection: &kiln_protocol::orchestration::ThreadProjection,
    run: &kiln_protocol::orchestration::Run,
    budget: Duration,
    prepared: Option<BaselineSnapshot>,
) {
    let scope_id = ids::checkpoint_scope(&projection.thread.id, "root");
    let Some(scope) = projection
        .checkpoint_scopes
        .iter()
        .find(|s| s.id == scope_id)
    else {
        return;
    };
    let ordinal = run.ordinal.saturating_sub(1);
    let reference = kiln_git::checkpoint::checkpoint_ref(scope_id.as_str(), ordinal as u32);
    let cwd = PathBuf::from(&scope.cwd);
    // Never over a checkpoint that exists: ref `n-1` is the previous run's own snapshot, and
    // what changed between the turns belongs to the next turn's diff, as in T3.
    if baseline_ready(projection, ordinal) {
        return;
    }
    let was_prepared = prepared.is_some();
    let capture = async {
        match prepared {
            Some(BaselineSnapshot::Captured(commit)) => {
                kiln_git::checkpoint::point_checkpoint_at(&cwd, &reference, &commit).await
            }
            Some(BaselineSnapshot::Missing) => return false,
            None => kiln_git::checkpoint::capture_checkpoint(&cwd, &reference)
                .await
                .map(drop),
        }
        .map_err(|error| tracing::debug!(%error, "no baseline checkpoint"))
        .is_ok()
    };
    // A prepared snapshot already has the workspace state. Publishing its ref can happen
    // after the hook has been released, even when the remaining hook budget is zero.
    let captured = if was_prepared {
        capture.await
    } else {
        match tokio::time::timeout(budget, capture).await {
            Ok(captured) => captured,
            Err(_) => {
                tracing::debug!("baseline checkpoint timed out");
                false
            }
        }
    };
    let Some(node_id) = run.root_node_id.clone() else {
        return;
    };
    let baseline = Checkpoint {
        id: ids::checkpoint(&scope_id, &ordinal.to_string()),
        thread_id: projection.thread.id.clone(),
        scope_id: scope_id.clone(),
        run_id: None,
        node_id,
        parent_checkpoint_id: None,
        ordinal_within_scope: ordinal,
        app_run_ordinal: None,
        git_ref: reference.into(),
        status: if captured {
            CheckpointStatus::Ready
        } else {
            CheckpointStatus::Missing
        },
        files: Vec::new(),
        files_total: None,
        captured_at: orchestrator.now(),
    };
    if let Err(error) = orchestrator
        .ingest(
            &projection.thread.id,
            ProviderInput::BaselineCaptured(baseline),
        )
        .await
    {
        tracing::warn!(%error, "could not record the baseline checkpoint");
    }
}

/// The first words of a message, as a thread title.
pub(crate) fn title_from(message: &str) -> String {
    let words: Vec<&str> = message.split_whitespace().take(8).collect();
    let mut title = words.join(" ");
    if title.chars().count() > 60 {
        title = title.chars().take(57).collect::<String>() + "...";
    } else if message.split_whitespace().count() > 8 {
        title.push_str("...");
    }
    if title.is_empty() {
        "New thread".into()
    } else {
        title
    }
}
