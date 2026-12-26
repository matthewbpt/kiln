//! A wake message's run ending: its results are delivered, or must be offered again
//! (`acceptDelegatedCompletionDelivery`, the terminal-run listener).

use kiln_protocol::ids::{CommandId, encode_part};
use kiln_protocol::orchestration::{
    CompletionDelivery, CompletionDeliveryState, DelegatedCompletionCohort, EventBody, ItemStatus,
    RunStatus, Subagent, ThreadProjection,
};
use kiln_protocol::time::Timestamp;

use super::completion::{emit_delivery, plan_delivery};
use super::{is_terminal, task_meta};
use crate::ctx::{Ctx, Origin};
use crate::{Caps, IdSource, Plan, Rejection};

/// Call after committing events that ended a run of the parent thread.
///
/// When that run was a delegated-completion wake that completed or failed, the tasks it carried
/// become `delivered`: the provider was given the message, and a failed wake (a usage limit) is
/// not offered again, or it would start a run that fails the same way, again and again (T3's
/// `finalizeDelegatedCompletionDelivery`). When it was interrupted or cancelled, they go back to
/// `pending`. Either way the delivery is cleared, and results that arrived while the wake ran
/// (still `pending`) are offered in a new wake. Any other run, and a wake already settled, yield
/// an empty plan.
pub fn wake_settled(
    parent: &ThreadProjection,
    run_id: &kiln_protocol::ids::RunId,
    caps: &Caps,
    now: Timestamp,
    ids: &mut dyn IdSource,
) -> Result<Plan, Rejection> {
    let Some(run) = parent.runs.iter().find(|run| &run.id == run_id) else {
        return Ok(Plan::default());
    };
    let delivered = match run.status {
        RunStatus::Completed | RunStatus::Failed => true,
        RunStatus::Cancelled | RunStatus::Interrupted => false,
        _ => return Ok(Plan::default()),
    };
    let Some(reference) = parent
        .messages
        .iter()
        .find(|message| message.id == run.user_message_id)
        .and_then(|message| message.delegated_completion.as_ref())
    else {
        return Ok(Plan::default());
    };
    let Some(cohort_run) = parent
        .runs
        .iter()
        .find(|candidate| candidate.id == reference.parent_run_id)
    else {
        return Ok(Plan::default());
    };
    let Some(cohort) = cohort_run.delegated_completion.as_ref() else {
        return Ok(Plan::default());
    };
    if cohort
        .delivery
        .as_ref()
        .is_none_or(|delivery| delivery.message_id != run.user_message_id)
    {
        return Ok(Plan::default());
    }

    let command_id = CommandId::new(format!(
        "command:system:delegated-wake-settled:{}",
        encode_part(run.id.as_str())
    ));
    let mut ctx = Ctx::new(parent.clone(), caps, now, Origin::Command(command_id), ids);
    for task_id in &reference.task_ids {
        let Some(task) = ctx
            .projection
            .subagents
            .iter()
            .find(|task| &task.id == task_id)
            .cloned()
        else {
            continue;
        };
        if task.completion_delivery.as_ref().map(|d| d.state)
            != Some(CompletionDeliveryState::Claimed)
        {
            continue;
        }
        let (state, observed_by_run_id) = if delivered {
            (CompletionDeliveryState::Delivered, Some(run.id.clone()))
        } else {
            (CompletionDeliveryState::Pending, None)
        };
        let task = Subagent {
            completion_delivery: Some(CompletionDelivery {
                state,
                observed_by_run_id,
            }),
            updated_at: now,
            ..task
        };
        ctx.emit(task_meta(&task), EventBody::SubagentUpdated(Box::new(task)));
    }
    let mut cohort_run = cohort_run.clone();
    cohort_run.delegated_completion = Some(DelegatedCompletionCohort {
        delivery: None,
        ..cohort.clone()
    });
    let cohort_run_id = cohort_run.id.clone();
    ctx.update_run(cohort_run);

    // Results that arrived while the wake ran, and a wake that did not land, are offered again.
    let waiting: Vec<Subagent> = ctx
        .projection
        .subagents
        .iter()
        .filter(|task| {
            task.run_id.as_ref() == Some(&cohort_run_id)
                && is_terminal(task.status)
                && task.status != ItemStatus::Idle
                && task.completion_delivery.as_ref().map(|d| d.state)
                    == Some(CompletionDeliveryState::Pending)
        })
        .cloned()
        .collect();
    for task in waiting {
        let snapshot = ctx.projection.clone();
        let current_run = snapshot.runs.iter().find(|run| run.id == cohort_run_id);
        let plan = plan_delivery(
            &snapshot,
            current_run,
            &task,
            task.clone(),
            caps,
            ctx.ids_mut(),
        );
        emit_delivery(&mut ctx, plan)?;
    }
    Ok(ctx.finish())
}
