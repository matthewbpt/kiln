//! `import.applyThread`: one source thread, written as events (spec: `fa800c2:docs/reference/import.md` §4).
//!
//! Every event carries the whole entity it changes and the reducer upserts by id, so a thread is
//! imported by emitting one event per entity of its projection, as T3's own v1 importer does
//! (`LegacyV1ThreadImporter.ts`). The source's event log is not used: T3 prunes it, so older
//! threads only exist as projections.

use kiln_domain::IdSource;
use kiln_protocol::ids::{CommandId, EventId, NodeId, RunId};
use kiln_protocol::import::{ApplyOutcome, ApplyThreadInput, ApplyThreadResult, ImportNote};
use kiln_protocol::orchestration::{
    AppThread, DomainEvent, EventBody, ThreadChange, ThreadProjection, TurnItem,
};
use kiln_store::{AggregateKind, CommandReceipt, Commit, NewEvent};

use super::prepare::prepare;
use crate::orchestrator::{DispatchError, Orchestrator, UuidIds};

/// The receipt id of a thread's first import from a source: replaying it is a no-op.
pub(crate) fn first_import_command_id(source_id: &str, thread_id: &str) -> String {
    format!("import:{source_id}:{thread_id}")
}

/// One event per entity, thread first. All carry the thread's own `updatedAt`, so the imported
/// thread sorts where it did at the source.
pub(crate) fn events_for(
    projection: &ThreadProjection,
    update: bool,
    ids: &mut dyn IdSource,
) -> Vec<DomainEvent> {
    let at = projection.thread.updated_at;
    let thread_id = projection.thread.id.clone();
    let mut events = Vec::new();
    let mut push = |run_id: Option<RunId>, node_id: Option<NodeId>, body: EventBody| {
        events.push(DomainEvent {
            id: EventId::new(ids.uuid()),
            thread_id: thread_id.clone(),
            run_id,
            node_id,
            driver: None,
            provider_instance_id: None,
            raw_event_id: None,
            occurred_at: at,
            body,
        });
    };
    let thread: AppThread = projection.thread.clone();
    push(
        None,
        None,
        if update {
            EventBody::ThreadChanged(ThreadChange::MetadataUpdated, Box::new(thread))
        } else {
            EventBody::ThreadCreated(Box::new(thread))
        },
    );
    let mut runs = projection.runs.clone();
    runs.sort_by_key(|run| run.ordinal);
    for run in runs {
        push(
            Some(run.id.clone()),
            None,
            EventBody::RunCreated(Box::new(run)),
        );
    }
    for attempt in &projection.attempts {
        push(
            Some(attempt.run_id.clone()),
            None,
            EventBody::RunAttemptCreated(attempt.clone()),
        );
    }
    for node in &projection.nodes {
        push(
            node.run_id.clone(),
            Some(node.id.clone()),
            EventBody::NodeUpdated(node.clone()),
        );
    }
    for subagent in &projection.subagents {
        push(
            None,
            None,
            EventBody::SubagentUpdated(Box::new(subagent.clone())),
        );
    }
    for provider_thread in &projection.provider_threads {
        push(
            None,
            None,
            EventBody::ProviderThreadUpdated(Box::new(provider_thread.clone())),
        );
    }
    for turn in &projection.provider_turns {
        push(
            None,
            Some(turn.node_id.clone()),
            EventBody::ProviderTurnUpdated(Box::new(turn.clone())),
        );
    }
    for request in &projection.runtime_requests {
        push(
            None,
            Some(request.node_id.clone()),
            EventBody::RuntimeRequestUpdated(request.clone()),
        );
    }
    for message in projection.messages.iter() {
        push(
            message.run_id.clone(),
            message.node_id.clone(),
            EventBody::MessageUpdated(Box::new(message.clone())),
        );
    }
    for plan in &projection.plans {
        push(None, None, EventBody::PlanUpdated(plan.clone()));
    }
    let mut items: Vec<&TurnItem> = projection.turn_items.iter().collect();
    items.sort_by_key(|item| item.known().map_or(0, |known| known.ordinal));
    for item in items {
        let (run_id, node_id) = item
            .known()
            .map(|known| (known.run_id.clone(), known.node_id.clone()))
            .unwrap_or_default();
        push(run_id, node_id, EventBody::TurnItemUpdated(item.clone()));
    }
    for scope in &projection.checkpoint_scopes {
        push(
            scope.run_id.clone(),
            Some(scope.node_id.clone()),
            EventBody::CheckpointScopeCreated(scope.clone()),
        );
    }
    for checkpoint in &projection.checkpoints {
        push(
            checkpoint.run_id.clone(),
            Some(checkpoint.node_id.clone()),
            EventBody::CheckpointCaptured(checkpoint.clone()),
        );
    }
    for handoff in &projection.context_handoffs {
        push(
            None,
            None,
            EventBody::ContextHandoffUpdated(Box::new(handoff.clone())),
        );
    }
    for transfer in &projection.context_transfers {
        push(
            None,
            None,
            EventBody::ContextTransferCreated(Box::new(transfer.clone())),
        );
    }
    // Provider-thread events move `activeProviderThreadId`; the source's thread has the last word.
    push(
        None,
        None,
        EventBody::ThreadChanged(
            ThreadChange::MetadataUpdated,
            Box::new(projection.thread.clone()),
        ),
    );
    events
}

impl Orchestrator {
    /// Writes one source thread. Idempotent: the receipt of a first import makes replaying it a
    /// no-op, and a thread this server already has is skipped unless the caller asked to update.
    pub async fn import_thread(
        &self,
        input: ApplyThreadInput,
    ) -> Result<ApplyThreadResult, DispatchError> {
        let thread_id = input.projection.thread.id.clone();
        let _guard = self.lock_thread(thread_id.as_str()).await;
        let project = input.target_project_id.clone();
        if self
            .blocking(move |store| store.project(&project))
            .await?
            .is_none()
        {
            return Err(DispatchError::Rejected(format!(
                "Project {} was not found.",
                input.target_project_id
            )));
        }
        let held = self.projection(&thread_id).await?;
        let existing = held.is_some();
        // A thread the user deleted stays deleted: an import never brings it back (IMP2).
        let deleted = held.as_ref().is_some_and(|p| p.thread.deleted_at.is_some());
        let skipped = |notes| ApplyThreadResult {
            thread_id: thread_id.clone(),
            outcome: ApplyOutcome::Skipped,
            notes,
        };
        if existing && (deleted || input.on_existing == kiln_protocol::import::OnExisting::Skip) {
            return Ok(skipped(Vec::new()));
        }
        let update = existing;
        let prepared = prepare(input.projection.clone(), &input, |path| {
            std::path::Path::new(path).is_dir()
        });
        let mut ids = UuidIds;
        let events = events_for(&prepared.projection, update, &mut ids);
        let command_id = if update {
            format!(
                "{}:update:{}",
                first_import_command_id(&input.source_id, thread_id.as_str()),
                ids.uuid()
            )
        } else {
            first_import_command_id(&input.source_id, thread_id.as_str())
        };
        let commit = Commit {
            command_receipt: Some(CommandReceipt {
                command_id: CommandId::new(command_id),
                aggregate_kind: AggregateKind::Thread,
                aggregate_id: thread_id.to_string(),
                command_type: "thread.import".into(),
            }),
            events: events.into_iter().map(NewEvent::Thread).collect(),
            effects: Vec::new(),
            cancel_effects: Vec::new(),
        };
        let committed = self.commit_quiet(commit).await?;
        let notes: Vec<ImportNote> = prepared.notes;
        if committed.replayed {
            return Ok(skipped(Vec::new()));
        }
        Ok(ApplyThreadResult {
            thread_id,
            outcome: if update {
                ApplyOutcome::Updated
            } else {
                ApplyOutcome::Imported
            },
            notes,
        })
    }
}
