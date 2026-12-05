//! Tasks that run in a linked environment (`delegated_task.remote.*`, server-only commands).
//!
//! A remote task is recorded on the parent like a local one (node, subagent row, transcript
//! item) but has no child thread: `remoteChild` names the thread already launched there. Its
//! follower, outside the domain, waits on that thread and reports the end through
//! [`remote_complete`], which wakes the parent exactly as a finished child does.

use kiln_protocol::ids::{
    self, CommandId, EnvironmentId, NodeId, ProviderDriverKind, RunId, ThreadId,
};
use kiln_protocol::orchestration::{
    Actor, CompletionDeliveryState, CompletionWake, EventBody, ExecutionNode, ItemStatus,
    ModelSelection, NodeKind, NodeStatus, Subagent, SubagentItem, SubagentOrigin, ThreadProjection,
    TurnItemBody,
};
use kiln_protocol::time::Timestamp;
use serde::{Deserialize, Serialize};

use super::completion::{Finished, record_result};
use super::follow_up::follow_up_owner_run;
use super::{app_owned_task, is_terminal};
use crate::build::run_item;
use crate::ctx::{Ctx, Meta, Origin};
use crate::query::{is_active, next_turn_item_ordinal, stop_reached};
use crate::{Caps, IdSource, Plan, Rejection};

/// `OrchestrationV2RemoteTaskChild`: where a task runs when it runs in a linked environment.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteTaskChild {
    pub environment_id: EnvironmentId,
    pub thread_id: ThreadId,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// The run there that carries the task.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<RunId>,
}

impl RemoteTaskChild {
    /// A task's remote child, if it has one.
    pub fn of(task: &Subagent) -> Option<RemoteTaskChild> {
        task.remote_child
            .clone()
            .and_then(|value| serde_json::from_value(value).ok())
    }
}

/// `delegated_task.remote.request`.
#[derive(Clone, Debug)]
pub struct RemoteTaskRequest {
    pub command_id: CommandId,
    pub parent_run_id: RunId,
    pub parent_node_id: NodeId,
    pub task: String,
    pub title: Option<String>,
    /// The driver the task is labelled with here (`remote`): it runs in another environment.
    pub driver: ProviderDriverKind,
    pub model_selection: ModelSelection,
    pub remote_child: RemoteTaskChild,
    pub completion_wake: Option<CompletionWake>,
}

/// Records a task that runs in a linked environment on the parent's active run. The ids derive
/// from the command id, so a retry records nothing new.
pub fn remote_request(
    parent: &ThreadProjection,
    request: &RemoteTaskRequest,
    caps: &Caps,
    now: Timestamp,
    ids: &mut dyn IdSource,
) -> Result<Plan, Rejection> {
    let task_node_id = ids::delegated_task_node(&request.command_id);
    if parent.subagents.iter().any(|task| task.id == task_node_id) {
        return Ok(Plan::default());
    }
    if parent.thread.deleted_at.is_some() {
        return Err(Rejection::ThreadDeleted(parent.thread.id.clone()));
    }
    // A follow-up to a finished task there binds as one to a child here does: to the parent's
    // latest run, even one that ended (`followUpOwnerRun`).
    let follows_up = parent.subagents.iter().any(|task| {
        task.result.is_some()
            && RemoteTaskChild::of(task).is_some_and(|child| {
                child.environment_id == request.remote_child.environment_id
                    && child.thread_id == request.remote_child.thread_id
            })
    });
    let run = parent
        .runs
        .iter()
        .find(|run| run.id == request.parent_run_id)
        .filter(|run| {
            if follows_up {
                follow_up_owner_run(&parent.runs).is_some_and(|owner| owner.id == run.id)
            } else {
                is_active(run)
            }
        })
        .ok_or_else(|| Rejection::ParentNotActive(request.parent_run_id.clone()))?;
    let root = run
        .root_node_id
        .clone()
        .ok_or_else(|| Rejection::ParentNotActive(run.id.clone()))?;
    if stop_reached(parent, run) {
        return Err(Rejection::Invalid(format!(
            "Parent run {} is stopping.",
            run.id
        )));
    }
    let run = run.clone();
    let selection = &request.model_selection;
    let remote_value = serde_json::to_value(&request.remote_child)
        .map_err(|error| Rejection::Invalid(error.to_string()))?;
    let task_title = request.title.clone().unwrap_or_else(|| {
        super::request::thread_title(
            &parent.thread.title,
            None,
            &request.task,
            parent.subagents.len() + 1,
        )
    });

    let row = Subagent {
        id: task_node_id.clone(),
        thread_id: parent.thread.id.clone(),
        run_id: Some(run.id.clone()),
        parent_node_id: request.parent_node_id.clone(),
        origin: SubagentOrigin::AppOwned,
        created_by: Actor::Agent,
        driver: request.driver.clone(),
        provider_instance_id: selection.instance_id.clone(),
        provider_thread_id: None,
        child_thread_id: None,
        remote_child: Some(remote_value.clone()),
        native_task_ref: None,
        prompt: request.task.clone(),
        title: request.title.clone(),
        model: Some(selection.model.clone()),
        model_selection: Some(selection.clone()),
        executed_model: None,
        completion_wake: request.completion_wake,
        completion_delivery: None,
        cancelled_run_id: None,
        status: ItemStatus::Running,
        progress: None,
        workflow: None,
        result: None,
        started_at: Some(now),
        completed_at: None,
        updated_at: now,
        prompt_omitted: None,
        result_omitted: None,
    };
    let node = ExecutionNode {
        id: task_node_id.clone(),
        thread_id: parent.thread.id.clone(),
        run_id: Some(run.id.clone()),
        parent_node_id: Some(request.parent_node_id.clone()),
        root_node_id: root,
        kind: NodeKind::Subagent,
        status: NodeStatus::Running,
        counts_for_run: false,
        provider_thread_id: None,
        provider_turn_id: None,
        native_item_ref: None,
        runtime_request_id: None,
        checkpoint_scope_id: None,
        started_at: Some(now),
        completed_at: None,
    };
    let mut ctx = Ctx::new(
        parent.clone(),
        caps,
        now,
        Origin::Command(request.command_id.clone()),
        ids,
    );
    let meta = Meta {
        provider_instance_id: Some(selection.instance_id.clone()),
        ..Meta::run(&run)
            .node(task_node_id.clone())
            .driver(request.driver.clone())
    };
    let provider_turn = parent
        .provider_turns
        .iter()
        .find(|turn| turn.run_attempt_id.is_some() && turn.run_attempt_id == run.active_attempt_id)
        .map(|turn| turn.id.clone());
    let ordinal = next_turn_item_ordinal(&ctx.projection, &run);
    let mut item = run_item(
        &run,
        ids::delegated_task_turn_item(&request.command_id),
        ordinal,
        ItemStatus::Running,
        now,
        TurnItemBody::Subagent(SubagentItem {
            subagent_id: task_node_id.clone(),
            origin: SubagentOrigin::AppOwned,
            driver: request.driver.clone(),
            provider_instance_id: selection.instance_id.clone(),
            child_thread_id: None,
            remote_child: Some(remote_value),
            prompt: request.task.clone(),
            progress: None,
            result: None,
            prompt_omitted: None,
            result_omitted: None,
        }),
    );
    item.node_id = Some(task_node_id);
    item.provider_turn_id = provider_turn;
    item.title = Some(task_title);
    ctx.emit(meta.clone(), EventBody::NodeUpdated(node));
    ctx.emit(meta.clone(), EventBody::SubagentUpdated(Box::new(row)));
    ctx.emit(meta, EventBody::TurnItemUpdated(item.into()));
    Ok(ctx.finish())
}

/// `delegated_task.remote.complete`: what the thread there ended as. The first result stands;
/// a repeated report records nothing. A task whose delivery was disposed (it was cancelled)
/// does not wake the parent, and a run that completed after the stop reads as interrupted.
#[allow(clippy::too_many_arguments)]
pub fn remote_complete(
    parent: &ThreadProjection,
    task_id: &NodeId,
    status: ItemStatus,
    result: String,
    executed_model: Option<String>,
    command_id: CommandId,
    caps: &Caps,
    now: Timestamp,
    ids: &mut dyn IdSource,
) -> Result<Plan, Rejection> {
    let task = app_owned_task(&parent.subagents, task_id)
        .filter(|task| task.remote_child.is_some())
        .ok_or_else(|| {
            Rejection::Invalid(format!(
                "Delegated task {task_id} is not a remote task of thread {}.",
                parent.thread.id
            ))
        })?;
    if task.result.is_some() {
        return Ok(Plan::default());
    }
    if !is_terminal(status) {
        return Err(Rejection::Invalid(format!(
            "Remote task {task_id} cannot end as {}.",
            super::status_name(status)
        )));
    }
    let stopped = task
        .completion_delivery
        .as_ref()
        .is_some_and(|delivery| delivery.state == CompletionDeliveryState::Disposed);
    let status = if stopped && status == ItemStatus::Completed {
        ItemStatus::Interrupted
    } else {
        status
    };
    record_result(
        parent,
        task,
        Finished {
            status,
            text: result,
            provider_thread_id: None,
            executed_model,
        },
        command_id,
        caps,
        now,
        ids,
    )
}
