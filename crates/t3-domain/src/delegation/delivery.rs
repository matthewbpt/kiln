//! Bookkeeping commands on a parent: the result was read (`acknowledge`), is no longer wanted
//! (`dispose`), or the task's wake policy changed (`wake_policy`).

use t3_protocol::ids::NodeId;
use t3_protocol::orchestration::{
    Command, CompletionDelivery, CompletionDeliveryState, CompletionWake,
    DelegatedCompletionCohort, DelegatedCompletionDelivery, DelegatedCompletionRef, EventBody,
    RunStatus, Subagent,
};

use super::completion::{emit_delivery, plan_delivery};
use super::{app_owned_task, is_terminal, wake_text};
use crate::Rejection;
use crate::ctx::{Ctx, Meta};
use crate::decide::cancel_queued_run_by_id;
use crate::query::is_active;

fn not_a_task(task_id: &NodeId, ctx: &Ctx) -> Rejection {
    Rejection::Invalid(format!(
        "Delegated task {task_id} is not an app-owned task of thread {}.",
        ctx.projection.thread.id
    ))
}

fn task_meta(task: &Subagent) -> Meta {
    Meta {
        run_id: task.run_id.clone(),
        node_id: Some(task.id.clone()),
        driver: Some(task.driver.clone()),
        provider_instance_id: Some(task.provider_instance_id.clone()),
    }
}

pub(crate) fn acknowledge(ctx: &mut Ctx, command: &Command) -> Result<(), Rejection> {
    let Command::DelegatedTaskCompletionDeliveryAcknowledge {
        task_id,
        observed_by_run_id,
        ..
    } = command
    else {
        unreachable!("called for completion-delivery.acknowledge");
    };
    resolve(
        ctx,
        task_id,
        CompletionDeliveryState::Acknowledged,
        observed_by_run_id.clone(),
    )
}

pub(crate) fn dispose(ctx: &mut Ctx, command: &Command) -> Result<(), Rejection> {
    let Command::DelegatedTaskCompletionDeliveryDispose { task_id, .. } = command else {
        unreachable!("called for completion-delivery.dispose");
    };
    resolve(ctx, task_id, CompletionDeliveryState::Disposed, None)
}

/// The parent read the result (or no longer wants it): the task leaves its queued wake, and the
/// wake is cancelled when nothing else rides on it, so the same result is never woken twice.
fn resolve(
    ctx: &mut Ctx,
    task_id: &NodeId,
    state: CompletionDeliveryState,
    observed_by: Option<t3_protocol::ids::RunId>,
) -> Result<(), Rejection> {
    let task = app_owned_task(&ctx.projection.subagents, task_id)
        .cloned()
        .ok_or_else(|| not_a_task(task_id, ctx))?;
    let current = task.completion_delivery.as_ref().map(|d| d.state);
    // Two observations can race; the second is a successful no-op.
    if current == Some(state)
        || (state == CompletionDeliveryState::Acknowledged
            && current == Some(CompletionDeliveryState::Disposed))
    {
        ctx.emit(task_meta(&task), EventBody::SubagentUpdated(Box::new(task)));
        return Ok(());
    }
    let now = ctx.now;
    let updated = Subagent {
        completion_delivery: Some(CompletionDelivery {
            state,
            observed_by_run_id: observed_by,
        }),
        updated_at: now,
        ..task.clone()
    };
    ctx.emit(
        task_meta(&updated),
        EventBody::SubagentUpdated(Box::new(updated)),
    );

    let Some(parent_run) = task
        .run_id
        .as_ref()
        .and_then(|id| ctx.projection.runs.iter().find(|run| &run.id == id))
        .cloned()
    else {
        return Ok(());
    };
    let Some(cohort) = parent_run.delegated_completion.clone() else {
        return Ok(());
    };
    let Some(delivery) = cohort.delivery.clone() else {
        return Ok(());
    };
    if !delivery.task_ids.contains(&task.id) {
        return Ok(());
    }
    let remaining: Vec<NodeId> = delivery
        .task_ids
        .iter()
        .filter(|id| **id != task.id)
        .cloned()
        .collect();
    let delivery_run = ctx
        .projection
        .runs
        .iter()
        .find(|run| run.user_message_id == delivery.message_id)
        .cloned();
    let clear = remaining.is_empty()
        && delivery_run
            .as_ref()
            .is_none_or(|run| run.status == RunStatus::Queued);
    let mut next_run = parent_run.clone();
    next_run.delegated_completion = Some(DelegatedCompletionCohort {
        delivery: (!clear).then(|| DelegatedCompletionDelivery {
            task_ids: remaining.clone(),
            ..delivery.clone()
        }),
        ..cohort
    });
    ctx.update_run(next_run);

    let Some(delivery_run) = delivery_run.filter(|run| run.status == RunStatus::Queued) else {
        return Ok(());
    };
    if remaining.is_empty() {
        cancel_queued_run_by_id(ctx, &delivery_run.id)?;
        return Ok(());
    }
    if let Some(message) = ctx
        .projection
        .messages
        .iter()
        .find(|message| message.id == delivery.message_id)
        .cloned()
    {
        let mut message = message;
        message.text = wake_text(&remaining, &ctx.projection.subagents);
        message.delegated_completion = Some(DelegatedCompletionRef {
            parent_run_id: parent_run.id.clone(),
            generation: delivery.generation,
            task_ids: remaining,
        });
        message.updated_at = now;
        let meta = Meta {
            run_id: message.run_id.clone(),
            node_id: message.node_id.clone(),
            ..Meta::default()
        };
        ctx.emit(meta, EventBody::MessageUpdated(Box::new(message)));
    }
    Ok(())
}

/// `delegated_task.wake-policy`: changes whether the task wakes the parent while the parent's
/// run is live. A finished task that now wakes always is delivered at once.
pub(crate) fn wake_policy(ctx: &mut Ctx, command: &Command) -> Result<(), Rejection> {
    let Command::DelegatedTaskWakePolicy {
        task_id,
        completion_wake,
        ..
    } = command
    else {
        unreachable!("called for wake-policy");
    };
    let task = app_owned_task(&ctx.projection.subagents, task_id)
        .cloned()
        .ok_or_else(|| not_a_task(task_id, ctx))?;
    if task.completion_wake == Some(*completion_wake) {
        return Err(Rejection::Invalid(format!(
            "Delegated task {task_id} already wakes the parent with completionWake {}.",
            match completion_wake {
                CompletionWake::Always => "always",
                CompletionWake::SettledOnly => "settled_only",
            }
        )));
    }
    let updated = Subagent {
        completion_wake: Some(*completion_wake),
        updated_at: ctx.now,
        ..task
    };
    let parent_run = updated
        .run_id
        .as_ref()
        .and_then(|id| ctx.projection.runs.iter().find(|run| &run.id == id))
        .cloned();
    let replan = *completion_wake == CompletionWake::Always
        && is_terminal(updated.status)
        && parent_run
            .as_ref()
            .is_some_and(|run| is_active(run) || run.status == RunStatus::Queued);
    if !replan {
        ctx.emit(
            task_meta(&updated),
            EventBody::SubagentUpdated(Box::new(updated)),
        );
        return Ok(());
    }
    let parent = ctx.projection.clone();
    let command_id = ctx.command_id().cloned().expect("a command decides this");
    let plan = plan_delivery(
        &parent,
        parent_run.as_ref(),
        &updated,
        updated.clone(),
        ctx.ids_mut(),
    );
    emit_delivery(ctx, plan, &command_id)
}
