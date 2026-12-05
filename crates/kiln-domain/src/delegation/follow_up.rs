//! Follow-ups to a delegated child (`recordSubagentFollowup`): a message that starts a run on a
//! child whose task already has its result becomes a new task on the parent, so the run's
//! result wakes the parent like the original did.

use kiln_protocol::ids::{self, ThreadId};
use kiln_protocol::orchestration::{
    CohortDisposition, Command, CompletionDelivery, CompletionDeliveryState, CompletionWake,
    DelegatedCompletionCohort, DomainEvent, EventBody, ExecutionNode, ItemStatus, MessageDispatch,
    NodeKind, NotificationOutcome, Run, RunStatus, Subagent, SubagentItem, SubagentOrigin,
    ThreadForkedFrom, ThreadProjection, ThreadRelationship, TurnItemBody,
};
use kiln_protocol::time::Timestamp;

use super::app_owned_task;
use super::completion::node_status;
use crate::build::run_item;
use crate::ctx::{Ctx, Meta, Origin};
use crate::projection::apply;
use crate::query::{is_active, latest_executed_run, next_turn_item_ordinal};
use crate::{Caps, IdSource, Plan, Rejection};

/// Call after deciding a `message.dispatch` on a thread, with that decision's `plan` and the
/// thread as it was before it. When the message started a run on a delegated child, the run joins
/// a task: the open follow-up a wake continues, or a new follow-up task recorded on `parent`
/// (its node, subagent row and transcript item, waking always). The returned events go into
/// the same commit as `plan`; they are empty when the message starts no follow-up.
pub fn subagent_follow_up(
    command: &Command,
    plan: &Plan,
    child: &ThreadProjection,
    parent: &ThreadProjection,
    caps: &Caps,
    now: Timestamp,
    ids: &mut dyn IdSource,
) -> Result<Plan, Rejection> {
    let Command::MessageDispatch(message) = command else {
        return Ok(Plan::default());
    };
    let lineage = &child.thread.lineage;
    if !may_start_follow_up(message)
        || lineage.relationship_to_parent != Some(ThreadRelationship::Subagent)
        || lineage.parent_thread_id.as_ref() != Some(&parent.thread.id)
        || !from_owner(message, &parent.thread.id)
    {
        return Ok(Plan::default());
    }
    let Some(run) = started_run(message, &plan.events, child) else {
        return Ok(Plan::default());
    };
    // A run the child queued for itself already continues its task.
    if run.delegated_task_id.is_some() {
        return Ok(Plan::default());
    }
    let Some(ThreadForkedFrom::Node { node_id }) = &child.thread.forked_from else {
        return Ok(Plan::default());
    };
    let Some(original) = app_owned_task(&parent.subagents, node_id)
        .filter(|task| task.child_thread_id.as_ref() == Some(&child.thread.id))
    else {
        return Ok(Plan::default());
    };
    // While the original task is open its own progress covers the new run.
    if original.result.is_none() {
        return Ok(Plan::default());
    }
    let mut child_after = child.clone();
    for event in &plan.events {
        apply(&mut child_after, event);
    }
    let origin = Origin::Command(message.command_id.clone());

    // A wake continues the latest follow-up while it is open, as it continues the original task.
    let latest_follow_up = message
        .notification
        .as_ref()
        .and_then(|_| {
            child_after
                .runs
                .iter()
                .filter(|row| row.id != run.id && row.delegated_task_id.is_some())
                .max_by_key(|row| row.ordinal)
        })
        .and_then(|row| row.delegated_task_id.as_ref());
    let open_follow_up = latest_follow_up
        .and_then(|id| app_owned_task(&parent.subagents, id))
        .filter(|task| {
            task.child_thread_id.as_ref() == Some(&child.thread.id)
                && task.cancelled_run_id.is_none()
                && task.result.is_none()
        });
    if let Some(task) = open_follow_up {
        let mut ctx = Ctx::new(child_after, caps, now, origin, ids);
        ctx.update_run(Run {
            delegated_task_id: Some(task.id.clone()),
            ..run
        });
        return Ok(ctx.finish());
    }

    let Some(owner) = follow_up_owner_run(&parent.runs) else {
        return Ok(Plan::default());
    };
    let Some(owner_root) = owner.root_node_id.clone() else {
        return Ok(Plan::default());
    };
    let task_id = ids::delegated_task_node(&message.command_id);
    let status = match run.status {
        RunStatus::Queued if run.queue_held == Some(true) => ItemStatus::Idle,
        RunStatus::Queued => ItemStatus::Pending,
        _ => ItemStatus::Running,
    };
    let task = Subagent {
        created_by: message.created_by,
        driver: caps.driver.clone(),
        id: task_id.clone(),
        run_id: Some(owner.id.clone()),
        parent_node_id: owner_root.clone(),
        provider_instance_id: run.provider_instance_id.clone(),
        provider_thread_id: run.provider_thread_id.clone(),
        model: Some(run.model_selection.model.clone()),
        model_selection: Some(run.model_selection.clone()),
        prompt: message.text.clone(),
        title: Some(child.thread.title.clone()),
        completion_wake: Some(CompletionWake::Always),
        completion_delivery: Some(CompletionDelivery {
            state: CompletionDeliveryState::Pending,
            observed_by_run_id: None,
        }),
        status,
        progress: None,
        cancelled_run_id: None,
        result: None,
        started_at: Some(now),
        completed_at: None,
        updated_at: now,
        ..original.clone()
    };
    let node = ExecutionNode {
        id: task_id.clone(),
        thread_id: parent.thread.id.clone(),
        run_id: Some(owner.id.clone()),
        parent_node_id: Some(owner_root.clone()),
        root_node_id: owner_root,
        kind: NodeKind::Subagent,
        status: node_status(status),
        counts_for_run: false,
        provider_thread_id: run.provider_thread_id.clone(),
        provider_turn_id: None,
        native_item_ref: None,
        runtime_request_id: None,
        checkpoint_scope_id: None,
        started_at: Some(now),
        completed_at: None,
    };
    let mut item = run_item(
        owner,
        ids::delegated_task_turn_item(&message.command_id),
        next_turn_item_ordinal(parent, owner),
        status,
        now,
        TurnItemBody::Subagent(SubagentItem {
            subagent_id: task_id.clone(),
            origin: SubagentOrigin::AppOwned,
            driver: task.driver.clone(),
            provider_instance_id: task.provider_instance_id.clone(),
            child_thread_id: Some(child.thread.id.clone()),
            remote_child: None,
            prompt: message.text.clone(),
            progress: None,
            result: None,
            prompt_omitted: None,
            result_omitted: None,
        }),
    );
    item.node_id = Some(task_id.clone());
    item.provider_turn_id = parent
        .provider_turns
        .iter()
        .find(|turn| {
            turn.run_attempt_id.is_some() && turn.run_attempt_id == owner.active_attempt_id
        })
        .map(|turn| turn.id.clone());
    item.title = Some(child.thread.title.clone());

    let mut events = Vec::new();
    let mut parent_ctx = Ctx::new(parent.clone(), caps, now, origin.clone(), ids);
    // Stop disposed the results owed at the time; a follow-up started after it is owed a wake.
    if let Some(cohort) = owner
        .delegated_completion
        .as_ref()
        .filter(|cohort| cohort.disposition == CohortDisposition::Stopped)
    {
        parent_ctx.update_run(Run {
            delegated_completion: Some(DelegatedCompletionCohort {
                disposition: CohortDisposition::Open,
                reopened_after_stop: Some(true),
                ..cohort.clone()
            }),
            ..owner.clone()
        });
    }
    events.extend(parent_ctx.take_events());
    drop(parent_ctx);

    let mut child_ctx = Ctx::new(child_after, caps, now, origin.clone(), ids);
    child_ctx.update_run(Run {
        delegated_task_id: Some(task_id.clone()),
        ..run
    });
    events.extend(child_ctx.take_events());
    drop(child_ctx);

    let mut parent_ctx = Ctx::new(parent.clone(), caps, now, origin, ids);
    let meta = Meta {
        run_id: Some(owner.id.clone()),
        node_id: Some(task_id),
        driver: None,
        provider_instance_id: Some(task.provider_instance_id.clone()),
    };
    parent_ctx.emit(meta.clone(), EventBody::NodeUpdated(node));
    parent_ctx.emit(meta.clone(), EventBody::SubagentUpdated(Box::new(task)));
    parent_ctx.emit(meta, EventBody::TurnItemUpdated(item.into()));
    events.extend(parent_ctx.take_events());
    Ok(Plan {
        events,
        effects: vec![],
        cancel_unsettled: None,
    })
}

/// Provider wakes can start follow-up work; monitor updates only report progress
/// (`mayStartSubagentFollowup`).
fn may_start_follow_up(message: &MessageDispatch) -> bool {
    if message.scheduled_task_id.is_some() || message.restart_continuation_of_run_id.is_some() {
        return false;
    }
    let compaction =
        message.text.trim().to_lowercase() == "/compact" && message.attachments.is_empty();
    if compaction {
        return false;
    }
    if let Some(notification) = &message.notification {
        return notification.source["kind"] != "monitor"
            || notification.outcome != NotificationOutcome::Updated;
    }
    message.created_by == kiln_protocol::orchestration::Actor::User
        || message.creation_source == kiln_protocol::orchestration::CreationSource::Mcp
        || message.usage_limit_continuation_of_run_id.is_some()
}

/// The parent, a person, or a wake: not another thread. A send with no sender thread comes from a
/// client acting for the owner, like a user send.
fn from_owner(message: &MessageDispatch, parent_id: &ThreadId) -> bool {
    message.notification.is_some()
        || message.created_by == kiln_protocol::orchestration::Actor::User
        || message.usage_limit_continuation_of_run_id.is_some()
        || message
            .sender_thread_id
            .as_ref()
            .is_none_or(|sender| sender == parent_id)
}

/// The run the message started, when it started a new run or attempt. Steers join a run whose
/// tasks are already bound.
fn started_run(
    message: &MessageDispatch,
    events: &[DomainEvent],
    child: &ThreadProjection,
) -> Option<Run> {
    let run_id = events
        .iter()
        .filter_map(|event| match &event.body {
            EventBody::MessageUpdated(row) if row.id == message.message_id => row.run_id.clone(),
            _ => None,
        })
        .next_back()?;
    let starts_attempt = events.iter().any(|event| match &event.body {
        EventBody::RunCreated(run) => run.id == run_id,
        EventBody::RunAttemptCreated(attempt) => attempt.run_id == run_id,
        _ => false,
    });
    if !starts_attempt {
        return None;
    }
    events
        .iter()
        .filter_map(|event| match &event.body {
            EventBody::RunCreated(run) | EventBody::RunUpdated(run) if run.id == run_id => {
                Some((**run).clone())
            }
            _ => None,
        })
        .next_back()
        .or_else(|| child.runs.iter().find(|run| run.id == run_id).cloned())
}

/// The parent run a follow-up binds to: the latest active one, else the last that ran
/// (`followUpOwnerRun`).
pub fn follow_up_owner_run(runs: &[Run]) -> Option<&Run> {
    runs.iter()
        .filter(|run| is_active(run))
        .max_by_key(|run| run.ordinal)
        .or_else(|| latest_executed_run(runs))
}
