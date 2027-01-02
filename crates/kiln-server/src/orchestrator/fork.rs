//! `thread.fork`, and what a fork's first message needs of its source
//! (`ThreadForkService.ts`, `Orchestrator.ts`).

use std::time::Duration;

use kiln_domain::NativeFork;
use kiln_protocol::ids::{ProviderInstanceId, ThreadId};
use kiln_protocol::orchestration::{Command, Run, RunStatus, ThreadProjection};
use kiln_store::{AggregateKind, CommandReceipt, EffectStatus};

use super::{CommitPrecondition, DispatchError, Dispatched, Orchestrator, UuidIds};

/// How often a fork looks for the checkpoint it waits on.
const CHECKPOINT_POLL: Duration = Duration::from_millis(50);

/// What a thread that still waits for its fork's context can take from its source.
pub(crate) struct ForkContext {
    /// The source's runs, which the history is told with.
    pub(crate) source_runs: Vec<Run>,
    /// The fork the provider can make itself; without one the history is sent.
    pub(crate) native: Option<NativeFork>,
}

impl Orchestrator {
    /// The source's side of `projection`'s pending fork, as a turn on `instance` would take it.
    /// `None` when it waits for none.
    pub(crate) async fn fork_context(
        &self,
        projection: &ThreadProjection,
        instance: &ProviderInstanceId,
    ) -> Result<Option<ForkContext>, DispatchError> {
        let Some(transfer) = kiln_domain::pending_fork(projection) else {
            return Ok(None);
        };
        let can_fork = self
            .inner
            .providers
            .get(instance.as_str())
            .is_some_and(|spec| {
                let threads = &spec.instance.adapter().capabilities().threads;
                threads.can_fork_thread && threads.can_fork_from_turn
            });
        let source = self.projection(&transfer.source_thread_id).await?;
        Ok(Some(ForkContext {
            native: source
                .as_ref()
                .filter(|_| can_fork)
                .and_then(|source| kiln_domain::native_fork(source, transfer, instance)),
            source_runs: source.map(|source| source.runs).unwrap_or_default(),
        }))
    }

    /// Decides and commits a `thread.fork`, which reads one thread and writes another: the
    /// receipt is the new thread's.
    pub(super) async fn dispatch_fork(
        &self,
        command: &Command,
        precondition: Option<CommitPrecondition>,
    ) -> Result<Dispatched, DispatchError> {
        let Command::ThreadFork {
            command_id,
            source_thread_id,
            target_thread_id,
            source_point,
            ..
        } = command
        else {
            unreachable!("routed by type")
        };
        let receipt = CommandReceipt {
            command_id: command_id.clone(),
            aggregate_kind: AggregateKind::Thread,
            aggregate_id: target_thread_id.to_string(),
            command_type: command.command_type().to_owned(),
        };
        if matches!(
            source_point,
            kiln_protocol::orchestration::ForkSourcePoint::LatestStable
        ) {
            self.await_latest_checkpoint(source_thread_id).await?;
        }
        let _source_guard = self.lock_thread(source_thread_id.as_str()).await;
        // Locking one thread twice would never return; that fork is refused below.
        let _target_guard = if source_thread_id != target_thread_id {
            Some(self.lock_thread(target_thread_id.as_str()).await)
        } else {
            None
        };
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
        if self.projection(target_thread_id).await?.is_some() {
            let message =
                kiln_domain::Rejection::ThreadAlreadyExists(target_thread_id.clone()).to_string();
            return self.reject(&receipt, message, precondition).await;
        }
        let source = self.projection(source_thread_id).await?;
        let (instance_id, root) = match &source {
            Some(source) => (
                source.thread.provider_instance_id.to_string(),
                self.workspace_root_of(source.thread.project_id.as_str())
                    .await?,
            ),
            None => Default::default(),
        };
        let caps = self.caps(target_thread_id, &instance_id, root).await?;
        let plan =
            match kiln_domain::decide(command, source.as_ref(), &caps, self.now(), &mut UuidIds) {
                Ok(plan) => plan,
                Err(rejection) => {
                    return self
                        .reject(&receipt, rejection.to_string(), precondition)
                        .await;
                }
            };
        let commit = Self::plan_commit(plan, target_thread_id, Some(receipt));
        let committed = self.commit_with(commit, true, precondition).await?;
        Ok(Dispatched {
            sequence: committed.sequence,
            replayed: committed.replayed,
        })
    }

    /// Waits for the checkpoint of `thread_id`'s newest finished run, which makes that run the
    /// latest stable one. Gives up once the capture has settled without one.
    pub(super) async fn await_latest_checkpoint(
        &self,
        thread_id: &ThreadId,
    ) -> Result<(), DispatchError> {
        loop {
            let Some(projection) = self.projection(thread_id).await? else {
                return Ok(());
            };
            let Some(run) = projection
                .runs
                .iter()
                .filter(|run| run.status == RunStatus::Completed)
                .max_by_key(|run| run.ordinal)
                .filter(|run| run.checkpoint_id.is_none())
            else {
                return Ok(());
            };
            let effect_id = format!("effect:checkpoint.capture:{}", run.id);
            let capturing = self
                .blocking(move |store| store.effect(&effect_id))
                .await?
                .is_some_and(|effect| {
                    matches!(effect.status, EffectStatus::Pending | EffectStatus::Running)
                });
            if !capturing {
                return Ok(());
            }
            tokio::time::sleep(CHECKPOINT_POLL).await;
        }
    }
}
