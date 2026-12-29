//! What a delegated task is doing: derived from the child thread's runs and its own work
//! (`delegatedTaskProgress`, `OrchestratorMcpService` task views).

use kiln_protocol::ids::{NodeId, RunId, RuntimeRequestId};
use kiln_protocol::orchestration::{
    ItemStatus, ResponseCapability, Run, RunStatus, RuntimeRequestKind, RuntimeRequestStatus,
    Subagent, ThreadForkedFrom, ThreadProjection,
};
use serde::Serialize;

use super::app_owned_task;
use crate::query::executed_model;

/// `workState` of a task result.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkState {
    /// The child's latest run is not over.
    Working,
    /// The child's turn finished but its own delegated or background work is still live: a
    /// finished turn with live child work is not done.
    WaitingForChildren,
    /// Over, with nothing pending.
    ResultAvailable,
}

fn terminal_run(run: &Run) -> bool {
    matches!(
        run.status,
        RunStatus::Completed
            | RunStatus::Failed
            | RunStatus::Cancelled
            | RunStatus::Interrupted
            | RunStatus::RolledBack
    )
}

fn held(run: &Run) -> bool {
    run.status == RunStatus::Queued && run.queue_held == Some(true)
}

/// A task holds its parent's completion while it works, or while its own result still has to be
/// delivered (`subagentHoldsCompletion`).
fn holds_completion(task: &Subagent) -> bool {
    use kiln_protocol::orchestration::CompletionDeliveryState::{Claimed, Pending};
    matches!(
        task.status,
        ItemStatus::Pending | ItemStatus::Running | ItemStatus::Waiting
    ) || (task.status != ItemStatus::Idle
        && task
            .completion_delivery
            .as_ref()
            .is_some_and(|delivery| matches!(delivery.state, Pending | Claimed)))
}

/// The child as one of its tasks sees it. A follow-up owns the runs that carry its id and the
/// wakes their own delegated work started (`delegatedTaskRuns`); the original task, whose runs
/// carry no id, sees the whole child.
pub(crate) fn task_view<'a>(
    child: &'a ThreadProjection,
    task_id: &NodeId,
) -> std::borrow::Cow<'a, ThreadProjection> {
    use std::collections::BTreeSet;
    let mut owned: BTreeSet<&RunId> = child
        .runs
        .iter()
        .filter(|run| run.delegated_task_id.as_ref() == Some(task_id))
        .map(|run| &run.id)
        .collect();
    let original = matches!(
        &child.thread.forked_from,
        Some(ThreadForkedFrom::Node { node_id }) if node_id == task_id
    );
    if original && owned.is_empty() {
        return std::borrow::Cow::Borrowed(child);
    }
    let untagged: BTreeSet<&RunId> = child
        .runs
        .iter()
        .filter(|run| run.delegated_task_id.is_none())
        .map(|run| &run.id)
        .collect();
    loop {
        let wakes: Vec<&RunId> = child
            .messages
            .iter()
            .filter_map(|message| {
                let run_id = message.run_id.as_ref()?;
                let wake = message.delegated_completion.as_ref()?;
                (untagged.contains(run_id)
                    && !owned.contains(run_id)
                    && owned.contains(&wake.parent_run_id))
                .then_some(run_id)
            })
            .collect();
        if wakes.is_empty() {
            break;
        }
        owned.extend(wakes);
    }
    let runs = child
        .runs
        .iter()
        .filter(|run| owned.contains(&run.id))
        .cloned()
        .collect();
    std::borrow::Cow::Owned(ThreadProjection {
        runs,
        ..child.clone()
    })
}

/// The run that settles a child: the latest one that ran (`resultRun`). A run that ended before
/// it started counts only when it is the first: T3's `ordinal === 1` on the whole child. In a
/// follow-up task's view ([`task_view`]) the first is the follow-up's own run, which T3 settles
/// by (`delegatedTaskResultRun` keeps a run that failed before it started), so a follow-up whose
/// provider never started still gets its result.
pub(crate) fn result_run(child: &ThreadProjection) -> Option<&Run> {
    let first = child.runs.iter().map(|run| run.ordinal).min();
    child
        .runs
        .iter()
        .filter(|run| terminal_run(run) && run.status != RunStatus::RolledBack)
        .filter(|run| run.started_at.is_some() || Some(run.ordinal) == first)
        .max_by_key(|run| {
            (
                run.completed_at
                    .map_or(i64::MAX, |at| at.as_datetime().timestamp_millis()),
                run.ordinal,
            )
        })
}

/// `delegatedTaskProgress`: the child is working while any non-held run is unfinished, waits
/// for children while its own tasks or background work are live, else has a result.
pub fn work_state(child: &ThreadProjection) -> WorkState {
    let runs: Vec<&Run> = child
        .runs
        .iter()
        .filter(|run| run.status != RunStatus::RolledBack)
        .collect();
    let active = runs.iter().any(|run| !terminal_run(run) && !held(run));
    if active || result_run(child).is_none() {
        return WorkState::Working;
    }
    let children = child.subagents.iter().any(holds_completion)
        || child.provider_threads.iter().any(|thread| {
            thread
                .pending_background_tasks
                .as_ref()
                .is_some_and(|tasks| !tasks.is_empty())
        });
    if children {
        WorkState::WaitingForChildren
    } else {
        WorkState::ResultAvailable
    }
}

/// A task's `status`, in the MCP tool's vocabulary.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    Queued,
    /// Until the provider actually starts the turn.
    Starting,
    Running,
    Waiting,
    Completed,
    Failed,
    Cancelled,
    Interrupted,
}

fn task_status(run: &Run) -> TaskStatus {
    match run.status {
        RunStatus::Queued => TaskStatus::Queued,
        RunStatus::Preparing | RunStatus::Starting => TaskStatus::Starting,
        RunStatus::Running => TaskStatus::Running,
        RunStatus::Waiting => TaskStatus::Waiting,
        RunStatus::Completed => TaskStatus::Completed,
        RunStatus::Failed => TaskStatus::Failed,
        RunStatus::Cancelled | RunStatus::RolledBack => TaskStatus::Cancelled,
        RunStatus::Interrupted => TaskStatus::Interrupted,
    }
}

/// A question or approval the child is waiting on.
#[derive(Clone, Debug, PartialEq)]
pub struct PendingApproval {
    pub request_id: RuntimeRequestId,
    pub kind: RuntimeRequestKind,
    pub run_id: RunId,
}

/// What `delegate_task` and `task_status` report about one task.
#[derive(Clone, Debug, PartialEq)]
pub struct TaskSnapshot {
    pub task_id: NodeId,
    pub status: TaskStatus,
    pub work_state: WorkState,
    /// The child still has queued or running runs of its own beyond the task's.
    pub has_pending_child_runs: bool,
    /// The task's first run in the child thread.
    pub child_run_id: Option<RunId>,
    pub latest_terminal_run_id: Option<RunId>,
    pub latest_terminal_status: Option<TaskStatus>,
    /// The task's result, once it has one.
    pub summary: Option<String>,
    /// What the provider reported running for the run that answers, or will.
    pub executed_model: Option<String>,
    pub has_pending_question: bool,
    pub pending_approval: Option<PendingApproval>,
}

/// The task as the parent reads it, or `None` when `task_id` is no app-owned task of the parent.
pub fn task_snapshot(
    parent: &ThreadProjection,
    child: &ThreadProjection,
    task_id: &NodeId,
) -> Option<TaskSnapshot> {
    let task = app_owned_task(&parent.subagents, task_id)?;
    let child = task_view(child, task_id);
    let child = child.as_ref();
    let state = work_state(child);
    let first = child.runs.iter().min_by_key(|run| run.ordinal);
    let latest = child
        .runs
        .iter()
        .filter(|run| run.status != RunStatus::Queued || run.queue_held != Some(true))
        .max_by_key(|run| run.ordinal);
    let terminal = result_run(child);
    let status = match state {
        WorkState::Working => latest.map_or(TaskStatus::Starting, task_status),
        // A task whose child is over reports how that ended, even while its own work lives on.
        _ => terminal.map_or(TaskStatus::Starting, task_status),
    };
    let pending: Vec<_> = child
        .runtime_requests
        .iter()
        .filter(|request| request.status == RuntimeRequestStatus::Pending)
        .collect();
    let run_of = |node_id: &NodeId| {
        child
            .nodes
            .iter()
            .find(|node| &node.id == node_id)
            .and_then(|node| node.run_id.clone())
    };
    let pending_approval = pending
        .iter()
        .filter(|request| request.kind != RuntimeRequestKind::UserInput)
        .find_map(|request| {
            Some(PendingApproval {
                request_id: request.id.clone(),
                kind: request.kind,
                run_id: run_of(&request.node_id)?,
            })
        });
    Some(TaskSnapshot {
        task_id: task.id.clone(),
        status,
        work_state: state,
        has_pending_child_runs: child
            .runs
            .iter()
            .any(|run| !terminal_run(run) && Some(&run.id) != first.map(|first| &first.id)),
        child_run_id: first.map(|run| run.id.clone()),
        latest_terminal_run_id: terminal.map(|run| run.id.clone()),
        latest_terminal_status: terminal.map(task_status),
        summary: task.result.clone(),
        // A recorded result keeps the model recorded with it, as its note says.
        executed_model: if task.result.is_some() {
            task.executed_model.clone()
        } else {
            terminal
                .or(first)
                .and_then(|run| executed_model(child, run))
                .map(str::to_owned)
        },
        // Only a question the child waits on; one asked by message leaves it working.
        has_pending_question: pending.iter().any(|request| {
            request.kind == RuntimeRequestKind::UserInput
                && matches!(request.response_capability, ResponseCapability::Live { .. })
        }),
        pending_approval,
    })
}
