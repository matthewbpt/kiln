//! Delegation: a parent run hands a task to a child thread (`delegate_task`), the child's
//! terminal run becomes a completion record on the parent, and the parent is woken with the
//! result (`Orchestrator.ts` `delegated_task.*`, `planDelegatedCompletionDelivery`).
//!
//! - [`request`]: the `delegated_task.request` command, decided by [`crate::decide`] against the
//!   parent. It creates the child thread, its first run, and the task's subagent row.
//! - [`child_settled`]: the server calls it after committing events on a delegated child. Once
//!   the child's work is over it records the result on the parent and queues the wake message.
//! - [`delivery`]: acknowledge, dispose and wake-policy commands on the parent.
//! - [`work_state`] and [`task_snapshot`]: what `task_status` reports.
//! - [`remote_request`], [`remote_complete`]: tasks that run in a linked environment.
//!
//! - [`subagent_follow_up`]: a message that starts a run on a finished child becomes a new task.
//!
//! Not modelled yet: `context-transfer.created` records, follow-ups to a remote task.

mod completion;
mod delivery;
mod follow_up;
mod notice;
mod progress;
mod remote;
mod request;
mod wake;

pub(crate) use completion::node_status;
pub use completion::{child_settled, final_answer, with_executed_model_note};
pub(crate) use delivery::{acknowledge, dispose, wake_policy};
pub use follow_up::{follow_up_owner_run, subagent_follow_up};
pub use notice::completion_notification;
pub use progress::{TaskSnapshot, TaskStatus, WorkState, task_snapshot, work_state};
pub use remote::{RemoteTaskChild, RemoteTaskRequest, remote_complete, remote_request};
pub(crate) use request::{child_thread, request, thread_title};
pub use wake::wake_settled;

use kiln_protocol::ids::NodeId;
use kiln_protocol::orchestration::{ItemStatus, Subagent, SubagentOrigin};

/// How much of the results a wake message carries (`DELEGATED_RESULT_INLINE_BYTES`).
pub const WAKE_INLINE_BYTES: usize = 16_000;

/// The text of a wake: each task's result inline until [`WAKE_INLINE_BYTES`] run out, then a
/// pointer to `task_status` (`delegatedCompletionWakeDetail`).
pub fn wake_text(task_ids: &[NodeId], tasks: &[Subagent]) -> String {
    let mut remaining = WAKE_INLINE_BYTES;
    task_ids
        .iter()
        .map(|id| {
            let task = tasks.iter().find(|task| &task.id == id);
            let thread = task
                .and_then(|task| task.child_thread_id.as_ref())
                .map_or(String::new(), |thread| format!(" in child thread {thread}"));
            let title = task
                .and_then(|task| task.title.as_deref())
                .map_or(String::new(), |title| format!(" ({title})"));
            let state = task.map_or(" reached a terminal state".to_owned(), |task| {
                format!(" [{}]", status_name(task.status))
            });
            let label = format!("Delegated task {id}{title}{thread}{state}");
            if let Some(result) = task.and_then(|task| task.result.as_deref()) {
                let detail = format!("{label}:\n{result}");
                if detail.len() <= remaining {
                    remaining -= detail.len();
                    return detail;
                }
            }
            format!("{label}. Use task_status with taskId {id} to read the result.")
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

pub(crate) fn status_name(status: ItemStatus) -> String {
    serde_json::to_value(status)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_default()
}

pub(crate) fn is_terminal(status: ItemStatus) -> bool {
    matches!(
        status,
        ItemStatus::Completed
            | ItemStatus::Failed
            | ItemStatus::Cancelled
            | ItemStatus::Interrupted
    )
}

/// The envelope of an event about `task`.
pub(crate) fn task_meta(task: &Subagent) -> crate::ctx::Meta {
    crate::ctx::Meta {
        run_id: task.run_id.clone(),
        node_id: Some(task.id.clone()),
        driver: Some(task.driver.clone()),
        provider_instance_id: Some(task.provider_instance_id.clone()),
    }
}

pub(crate) fn app_owned_task<'a>(
    subagents: &'a [Subagent],
    task_id: &NodeId,
) -> Option<&'a Subagent> {
    subagents
        .iter()
        .find(|task| &task.id == task_id && task.origin == SubagentOrigin::AppOwned)
}
