//! The projection reducer, shared by the server and the client.
//!
//! Every event carries the whole entity it changes, so applying one is an upsert by id
//! (`applyToProjection`, `ProjectionStore.ts:1052`). Unknown event types leave the projection
//! untouched.

use std::sync::Arc;

use kiln_protocol::ids::{RunId, ThreadId, TurnItemId};
use kiln_protocol::orchestration::{
    AppThread, DomainEvent, EventBody, ForkItem, InputIntent, ItemStatus, KnownTurnItem,
    ProjectedTurnItem, Run, RunAttemptStatus, RunStatus, ThreadChange, ThreadForkedFrom,
    ThreadHistoryOrigin, ThreadProjection, ThreadRelationship, TurnItem, TurnItemBody,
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

/// The rows a fork shows ahead of its own: what its source showed up to the run forked from,
/// then the marker (`ProjectionStore.ts:1649`). `source` carries its own inherited rows, so a
/// fork of a fork shows both markers.
pub fn fork_timeline(fork: &ThreadProjection, source: &ThreadProjection) -> Vec<ProjectedTurnItem> {
    let Some((source_thread_id, run_id)) = forked_run(&fork.thread) else {
        return vec![];
    };
    let Some(fork_run) = source.runs.iter().find(|run| run.id == *run_id) else {
        return vec![fork_marker(fork, source_thread_id, run_id)];
    };
    let mut rows: Vec<ProjectedTurnItem> = source
        .visible_turn_items
        .iter()
        .filter(|row| row.visibility != TurnItemVisibility::Local)
        .cloned()
        .collect();
    // A run rolled back since the fork was made is still part of its history.
    let member = |run: &Run| {
        run.ordinal <= fork_run.ordinal
            && !(run.status == RunStatus::RolledBack
                && run
                    .completed_at
                    .is_some_and(|at| at < fork.thread.created_at))
    };
    let imported = source.thread.history_origin == Some(ThreadHistoryOrigin::V1Import);
    let mut own: Vec<(&TurnItem, &KnownTurnItem)> = source
        .turn_items
        .iter()
        .filter_map(|item| item.known().map(|known| (item, known)))
        .filter(|(_, known)| match &known.run_id {
            Some(id) => source.runs.iter().any(|run| &run.id == id && member(run)),
            None => imported,
        })
        .filter(|(_, known)| !is_held_message(source, known))
        .filter(|(_, known)| !is_superseded_interrupt(source, known))
        .collect();
    own.sort_by(|(_, a), (_, b)| (a.ordinal, a.id.as_str()).cmp(&(b.ordinal, b.id.as_str())));
    rows.extend(own.into_iter().map(|(item, known)| ProjectedTurnItem {
        position: 0,
        visibility: TurnItemVisibility::Inherited,
        source_thread_id: known.thread_id.clone(),
        source_item_id: known.id.clone(),
        item: item.clone(),
    }));
    rows.push(fork_marker(fork, source_thread_id, run_id));
    for (position, row) in rows.iter_mut().enumerate() {
        row.position = position as u64;
    }
    rows
}

/// The thread and run a fork was made from.
pub fn forked_run(thread: &AppThread) -> Option<(&ThreadId, &RunId)> {
    if thread.lineage.relationship_to_parent != Some(ThreadRelationship::Fork) {
        return None;
    }
    match &thread.forked_from {
        Some(ThreadForkedFrom::Run { thread_id, run_id }) => Some((thread_id, run_id)),
        _ => None,
    }
}

fn fork_marker(
    fork: &ThreadProjection,
    source_thread_id: &ThreadId,
    run_id: &RunId,
) -> ProjectedTurnItem {
    let thread = &fork.thread;
    let id = TurnItemId::new(format!("turn-item:fork:{}", thread.id));
    let item = KnownTurnItem {
        deferred_work: None,
        tool_non_execution_kind: None,
        tool_surface: None,
        tool_icon: None,
        tool_source: None,
        id: id.clone(),
        thread_id: thread.id.clone(),
        run_id: None,
        node_id: None,
        provider_thread_id: None,
        provider_turn_id: None,
        native_item_ref: None,
        parent_item_id: None,
        ordinal: 0,
        status: ItemStatus::Completed,
        title: Some("Forked from conversation".to_owned()),
        started_at: None,
        completed_at: Some(thread.created_at),
        updated_at: thread.created_at,
        body: TurnItemBody::Fork(ForkItem {
            source: ThreadForkedFrom::Run {
                thread_id: source_thread_id.clone(),
                run_id: run_id.clone(),
            },
            target_thread_id: thread.id.clone(),
        }),
    };
    ProjectedTurnItem {
        position: 0,
        visibility: TurnItemVisibility::Synthetic,
        source_thread_id: thread.id.clone(),
        source_item_id: id,
        item: item.into(),
    }
}

/// Rebuilds the local timeline (`visibleTurnItems`): every turn item that is not hidden
/// (rolled-back runs, held queued messages, superseded interrupt results), numbered by position.
/// The rows a fork inherited ([`fork_timeline`]) stay ahead of them.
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
    let mut rows: Vec<ProjectedTurnItem> = projection
        .visible_turn_items
        .iter()
        .filter(|row| row.visibility != TurnItemVisibility::Local)
        .cloned()
        .collect();
    let inherited = rows.len();
    let local = visible
        .into_iter()
        .enumerate()
        .map(|(position, (item, known))| ProjectedTurnItem {
            position: (inherited + position) as u64,
            visibility: TurnItemVisibility::Local,
            source_thread_id: known.thread_id.clone(),
            source_item_id: known.id.clone(),
            item: item.clone(),
        });
    rows.extend(local);
    projection.visible_turn_items = Arc::new(rows);
}

/// A run that never started: queued, or cancelled before it ran (`isHeldRun`).
fn is_held_run(run: &Run) -> bool {
    run.status == RunStatus::Queued
        || (run.status == RunStatus::Cancelled && run.started_at.is_none())
}

/// `isOrchestrationV2TurnItemVisible`.
pub(crate) fn is_visible(projection: &ThreadProjection, item: &KnownTurnItem) -> bool {
    if let Some(run_id) = &item.run_id
        && projection
            .runs
            .iter()
            .any(|run| &run.id == run_id && run.status == RunStatus::RolledBack)
    {
        return false;
    }
    !is_held_message(projection, item) && !is_superseded_interrupt(projection, item)
}

/// A queued steer waits out of the transcript until its run starts.
fn is_held_message(projection: &ThreadProjection, item: &KnownTurnItem) -> bool {
    matches!(&item.body, TurnItemBody::UserMessage(message)
        if message.input_intent == InputIntent::QueuedTurn)
        && projection
            .runs
            .iter()
            .any(|run| item.run_id.as_ref() == Some(&run.id) && is_held_run(run))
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
