//! The projection reducer, shared by the server and the client.
//!
//! Every event carries the whole entity it changes, so applying one is an upsert by id
//! (`applyToProjection`, `ProjectionStore.ts:1052`). Unknown event types leave the projection
//! untouched.

use std::sync::Arc;

use kiln_protocol::orchestration::{
    AppThread, DomainEvent, EventBody, InputIntent, KnownTurnItem, ProjectedTurnItem, Run,
    RunAttemptStatus, RunStatus, ThreadChange, ThreadProjection, TurnItem, TurnItemBody,
    TurnItemVisibility,
};
use kiln_protocol::time::Timestamp;

/// The projection of a thread that was just created (`emptyProjection`).
pub fn empty_projection(thread: AppThread, at: Timestamp) -> ThreadProjection {
    ThreadProjection {
        thread,
        runs: vec![],
        attempts: vec![],
        nodes: vec![],
        subagents: vec![],
        provider_sessions: vec![],
        provider_threads: vec![],
        provider_turns: vec![],
        runtime_requests: vec![],
        messages: Arc::default(),
        plans: vec![],
        turn_items: Arc::default(),
        checkpoint_scopes: vec![],
        checkpoints: vec![],
        context_handoffs: vec![],
        context_transfers: vec![],
        visible_turn_items: Arc::default(),
        updated_at: at,
    }
}

/// Replaces the entity with the same id, or appends it.
pub(crate) fn upsert_by<T>(items: &mut Vec<T>, next: T, same: impl Fn(&T, &T) -> bool) {
    match items.iter().position(|item| same(item, &next)) {
        Some(index) => items[index] = next,
        None => items.push(next),
    }
}

pub fn apply(projection: &mut ThreadProjection, event: &DomainEvent) {
    let at = event.occurred_at;
    // Most events are activity: they move the thread's and the projection's `updatedAt`.
    let touch = |projection: &mut ThreadProjection| {
        projection.thread.updated_at = at;
        projection.updated_at = at;
    };
    match &event.body {
        EventBody::ThreadCreated(thread) => {
            touch(projection);
            projection.thread = (**thread).clone();
        }
        EventBody::ThreadChanged(change, thread) => match change {
            // Reordering, tags and syncs keep the activity timestamp the payload carries.
            ThreadChange::ActiveReordered
            | ThreadChange::TagsUpdated
            | ThreadChange::PullRequestSynced
            | ThreadChange::IssueSynced => {
                projection.thread = (**thread).clone();
                projection.updated_at = thread.updated_at;
            }
            // Read state is not activity.
            ThreadChange::Visited | ThreadChange::MarkedUnread => {
                projection.thread = (**thread).clone();
            }
            _ => {
                touch(projection);
                projection.thread = (**thread).clone();
            }
        },
        EventBody::ThreadVisitRecorded(visit) => {
            projection.thread.last_visited_at = visit.last_visited_at;
            if let Some(opens) = &visit.opens {
                projection.thread.opens = Some(opens.clone());
            }
        }
        EventBody::RunCreated(run) | EventBody::RunUpdated(run) => {
            touch(projection);
            let mut next = (**run).clone();
            if let Some(known) = projection.runs.iter().find(|known| known.id == next.id) {
                preserve_run_recorded_fields(known, &mut next);
            }
            upsert_by(&mut projection.runs, next, |a, b| a.id == b.id);
            refresh_visible_turn_items(projection);
        }
        EventBody::RunBackgroundWorkCancelled(cancelled) => {
            touch(projection);
            if let Some(run) = projection
                .runs
                .iter_mut()
                .find(|run| run.id == cancelled.run_id)
            {
                run.restart_cancelled_background_work =
                    Some(cancelled.restart_cancelled_background_work.clone());
            }
        }
        EventBody::RunOutputSubmitted(submitted) => {
            touch(projection);
            if let Some(run) = projection
                .runs
                .iter_mut()
                .find(|run| run.id == submitted.run_id)
            {
                run.output = Some(submitted.output.clone());
            }
        }
        EventBody::RunAttemptCreated(attempt) | EventBody::RunAttemptUpdated(attempt) => {
            touch(projection);
            upsert_by(&mut projection.attempts, attempt.clone(), |a, b| {
                a.id == b.id
            });
            refresh_visible_turn_items(projection);
        }
        EventBody::NodeUpdated(node) => {
            touch(projection);
            upsert_by(&mut projection.nodes, node.clone(), |a, b| a.id == b.id);
        }
        EventBody::SubagentUpdated(subagent) => {
            touch(projection);
            let mut next = (**subagent).clone();
            if next.completion_delivery.is_none()
                && let Some(known) = projection.subagents.iter().find(|s| s.id == next.id)
            {
                next.completion_delivery = known.completion_delivery.clone();
            }
            upsert_by(&mut projection.subagents, next, |a, b| a.id == b.id);
        }
        EventBody::ProviderSessionAttached(session)
        | EventBody::ProviderSessionUpdated(session) => {
            touch(projection);
            upsert_by(
                &mut projection.provider_sessions,
                (**session).clone(),
                |a, b| a.id == b.id,
            );
        }
        EventBody::ProviderSessionDetached(detached) => {
            touch(projection);
            projection
                .provider_sessions
                .retain(|session| session.id != detached.provider_session_id);
        }
        EventBody::ProviderThreadUpdated(provider_thread) => {
            touch(projection);
            // A queued placeholder reserves a seat for the next run; it does not own the thread.
            let placeholder = provider_thread.status
                == kiln_protocol::orchestration::ProviderThreadStatus::NotLoaded
                && provider_thread.first_run_ordinal.is_none()
                && provider_thread.native_thread_ref.is_none()
                && provider_thread.provider_session_id.is_none();
            if provider_thread.app_thread_id.as_ref() == Some(&projection.thread.id) && !placeholder
            {
                projection.thread.active_provider_thread_id = Some(provider_thread.id.clone());
            }
            upsert_by(
                &mut projection.provider_threads,
                (**provider_thread).clone(),
                |a, b| a.id == b.id,
            );
        }
        EventBody::ProviderTurnUpdated(turn) => {
            touch(projection);
            let mut next = (**turn).clone();
            if next.token_usage.is_none()
                && let Some(known) = projection.provider_turns.iter().find(|t| t.id == next.id)
            {
                next.token_usage = known.token_usage.clone();
            }
            upsert_by(&mut projection.provider_turns, next, |a, b| a.id == b.id);
        }
        EventBody::RuntimeRequestUpdated(request) => {
            touch(projection);
            upsert_by(&mut projection.runtime_requests, request.clone(), |a, b| {
                a.id == b.id
            });
        }
        EventBody::MessageUpdated(message) => {
            touch(projection);
            upsert_by(
                Arc::make_mut(&mut projection.messages),
                (**message).clone(),
                |a, b| a.id == b.id,
            );
        }
        EventBody::TurnItemUpdated(item) => {
            touch(projection);
            upsert_by(
                Arc::make_mut(&mut projection.turn_items),
                item.clone(),
                |a, b| turn_item_id(a) == turn_item_id(b),
            );
            refresh_visible_turn_items(projection);
        }
        EventBody::PlanUpdated(plan) => {
            touch(projection);
            upsert_by(&mut projection.plans, plan.clone(), |a, b| a.id == b.id);
        }
        EventBody::CheckpointScopeCreated(scope) => {
            touch(projection);
            upsert_by(&mut projection.checkpoint_scopes, scope.clone(), |a, b| {
                a.id == b.id
            });
        }
        EventBody::CheckpointCaptured(checkpoint) => {
            touch(projection);
            upsert_by(&mut projection.checkpoints, checkpoint.clone(), |a, b| {
                a.id == b.id
            });
        }
        EventBody::CheckpointRollbackRequested(_) => touch(projection),
        EventBody::ContextHandoffUpdated(handoff) => {
            touch(projection);
            upsert_by(
                &mut projection.context_handoffs,
                (**handoff).clone(),
                |a, b| a.id == b.id,
            );
        }
        EventBody::ContextTransferCreated(transfer)
        | EventBody::ContextTransferUpdated(transfer) => {
            touch(projection);
            upsert_by(
                &mut projection.context_transfers,
                (**transfer).clone(),
                |a, b| a.id == b.id,
            );
        }
        // A poll's new snapshot is not activity: `updatedAt` stays.
        EventBody::ThreadPullRequestLinkUpdated(link) => {
            projection.thread.apply_pull_request_link_update(link);
        }
        EventBody::Unknown { .. } => {}
    }
}

fn preserve_run_recorded_fields(known: &Run, next: &mut Run) {
    if next.delegated_completion.is_none() {
        next.delegated_completion = known.delegated_completion.clone();
    }
    if next.restart_cancelled_background_work.is_none() {
        next.restart_cancelled_background_work = known.restart_cancelled_background_work.clone();
    }
    if next.explicit_queue.is_none() {
        next.explicit_queue = known.explicit_queue;
    }
    // Only a submission sets the output; a lifecycle write carries it as it was when read.
    if known.output.is_some() {
        next.output = known.output.clone();
    }
}

pub(crate) fn turn_item_id(item: &TurnItem) -> Option<&str> {
    match item {
        TurnItem::Known(known) => Some(known.id.as_str()),
        TurnItem::Unknown(raw) => raw.get("id").and_then(|id| id.as_str()),
    }
}

/// Rebuilds the local timeline (`visibleTurnItems`): every turn item that is not hidden
/// (rolled-back runs, held queued messages, superseded interrupt results), numbered by position.
/// Rows a fork inherited are not modelled yet, so they are dropped like the server's
/// `withLocalVisibleTurnItems` does.
pub fn refresh_visible_turn_items(projection: &mut ThreadProjection) {
    // Ordered by ordinal, then id, as the client reducer orders them: a queued run's user row
    // gets its ordinal when the run starts, so insertion order alone can disagree.
    let mut visible: Vec<(&TurnItem, &KnownTurnItem)> = projection
        .turn_items
        .iter()
        .filter_map(|item| item.known().map(|known| (item, known)))
        .filter(|(_, known)| is_visible(projection, known))
        .collect();
    visible.sort_by(|(_, a), (_, b)| (a.ordinal, a.id.as_str()).cmp(&(b.ordinal, b.id.as_str())));
    let rows: Vec<ProjectedTurnItem> = visible
        .into_iter()
        .enumerate()
        .map(|(position, (item, known))| ProjectedTurnItem {
            position: position as u64,
            visibility: TurnItemVisibility::Local,
            source_thread_id: known.thread_id.clone(),
            source_item_id: known.id.clone(),
            item: item.clone(),
        })
        .collect();
    projection.visible_turn_items = Arc::new(rows);
}

/// A run that never started: queued, or cancelled before it ran (`isHeldRun`).
fn is_held_run(run: &Run) -> bool {
    run.status == RunStatus::Queued
        || (run.status == RunStatus::Cancelled && run.started_at.is_none())
}

/// `isOrchestrationV2TurnItemVisible`.
fn is_visible(projection: &ThreadProjection, item: &KnownTurnItem) -> bool {
    if let Some(run_id) = &item.run_id {
        if projection
            .runs
            .iter()
            .any(|run| &run.id == run_id && run.status == RunStatus::RolledBack)
        {
            return false;
        }
        // A queued steer waits out of the transcript until its run starts.
        if let TurnItemBody::UserMessage(message) = &item.body
            && message.input_intent == InputIntent::QueuedTurn
            && projection
                .runs
                .iter()
                .any(|run| &run.id == run_id && is_held_run(run))
        {
            return false;
        }
    }
    !is_superseded_interrupt(projection, item)
}

/// A stop-then-steer result is shown; a legacy plain-steer result without its request is not.
fn is_superseded_interrupt(projection: &ThreadProjection, item: &KnownTurnItem) -> bool {
    let (TurnItemBody::RunInterruptResult(_), Some(run_id), Some(node_id)) =
        (&item.body, &item.run_id, &item.node_id)
    else {
        return false;
    };
    let superseded = projection.attempts.iter().any(|attempt| {
        &attempt.run_id == run_id
            && &attempt.root_node_id == node_id
            && attempt.status == RunAttemptStatus::Superseded
    });
    if !superseded {
        return false;
    }
    let has_request = projection.turn_items.iter().any(|candidate| {
        candidate.known().is_some_and(|known| {
            matches!(known.body, TurnItemBody::RunInterruptRequest(_))
                && known.run_id.as_ref() == Some(run_id)
        })
    });
    !has_request
}
