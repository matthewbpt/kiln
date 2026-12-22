//! `t3_queue`: a thread's queued messages, listed, read and changed through the commands the
//! desktop app sends.

use kiln_mcp::input::{QueueAction, QueueInput};
use kiln_mcp::{CallerContext, McpFailure, ToolResult, assert_turn_within_limits};
use kiln_protocol::ids::RunId;
use kiln_protocol::orchestration::{ConversationMessage, Run, RunStatus, ThreadProjection};
use serde_json::{Value, json};

use crate::mcp_api::OrchestratorApi;
use crate::mcp_manage::{target_thread, within_limits};
use crate::mcp_requests::started_modes;

/// Code points of a message a `list` entry and a `read` carry.
const LIST_CHARS: usize = 1000;
const READ_CHARS: usize = 16_000;
const NOT_FOUND: &str = "The queued message was not found.";

impl OrchestratorApi {
    pub(crate) async fn queue_impl(&self, caller: &CallerContext, input: QueueInput) -> ToolResult {
        let thread_id = target_thread(caller, input.thread_id.as_ref())?;
        let projection = self.live_projection(&thread_id).await?;
        let writes = !matches!(input.action, QueueAction::List | QueueAction::Read);
        let own = caller.thread.as_ref().map(|t| &t.thread_id) == Some(&thread_id);
        if writes
            && !own
            && let Some(projection) = &projection
        {
            within_limits(caller, projection)?;
        }
        let projection =
            projection.ok_or_else(|| McpFailure::thread_not_found("The thread was not found."))?;
        let mut command = match input.action {
            QueueAction::List => return Ok(list(&projection, input.cursor, input.limit)),
            QueueAction::Read => return read(&projection, input.queued_run_id.as_ref()),
            QueueAction::Edit => {
                let text = input.text.unwrap_or_default();
                if signs_out(&projection, input.queued_run_id.as_ref(), &text) {
                    return Err(McpFailure::invalid_request(
                        "A queued message cannot be edited into a provider sign-out.",
                    ));
                }
                json!({"type": "queued-run.edit", "runId": input.queued_run_id, "text": text})
            }
            QueueAction::Cancel => {
                json!({"type": "queued-run.cancel", "runId": input.queued_run_id})
            }
            QueueAction::Reorder => json!({
                "type": "queued-run.reorder",
                "runId": input.queued_run_id,
                "beforeRunId": input.before_run_id.flatten(),
            }),
            QueueAction::PromoteToSteer => {
                // The decider knows no caller, so a steer into a turn above the caller's
                // limits is refused here, last as upstream does.
                if let (Some(queued), Some(target)) = (&input.queued_run_id, &input.target_run_id)
                    && kiln_domain::promote_steers(&projection, queued, target)
                {
                    let started = started_modes(&projection, Some(target));
                    assert_turn_within_limits(caller.limits, &thread_id, started)?;
                }
                json!({
                    "type": "queued-message.promote-to-steer",
                    "queuedRunId": input.queued_run_id,
                    "targetRunId": input.target_run_id,
                })
            }
        };
        command["threadId"] = json!(thread_id);
        self.dispatch_for_sequence(command).await
    }
}

fn message_of<'a>(projection: &'a ThreadProjection, run: &Run) -> Option<&'a ConversationMessage> {
    projection
        .messages
        .iter()
        .find(|message| message.id == run.user_message_id)
}

fn entry(run: &Run, message: &ConversationMessage, max_chars: usize) -> Value {
    let cut = message.text.char_indices().nth(max_chars).map(|(at, _)| at);
    json!({
        "queuedRunId": run.id,
        "text": &message.text[..cut.unwrap_or(message.text.len())],
        "truncated": cut.is_some(),
    })
}

fn list(projection: &ThreadProjection, cursor: u64, limit: u64) -> Value {
    let runs = kiln_domain::queued_in_delivery_order(projection);
    let end = cursor.saturating_add(limit);
    let items: Vec<Value> = runs
        .iter()
        .skip(usize::try_from(cursor).unwrap_or(usize::MAX))
        .take(usize::try_from(limit).unwrap_or(usize::MAX))
        .filter_map(|run| Some(entry(run, message_of(projection, run)?, LIST_CHARS)))
        .collect();
    let next = (end < runs.len() as u64).then_some(end);
    json!({"items": items, "nextCursor": next})
}

fn queued<'a>(projection: &'a ThreadProjection, run_id: &RunId) -> Option<&'a Run> {
    projection
        .runs
        .iter()
        .find(|run| &run.id == run_id && run.status == RunStatus::Queued)
}

fn read(projection: &ThreadProjection, run_id: Option<&RunId>) -> ToolResult {
    let run_id = run_id.ok_or_else(|| McpFailure::needs("queuedRunId"))?;
    queued(projection, run_id)
        .and_then(|run| Some(entry(run, message_of(projection, run)?, READ_CHARS)))
        .ok_or_else(|| McpFailure::invalid_request(NOT_FOUND))
}

/// An edit that would turn a queued prompt into `/logout`. With attachments the text stays an
/// ordinary prompt, and a run that is not queued has none.
fn signs_out(projection: &ThreadProjection, run_id: Option<&RunId>, text: &str) -> bool {
    text.trim().eq_ignore_ascii_case("/logout")
        && run_id
            .and_then(|id| queued(projection, id))
            .and_then(|run| message_of(projection, run))
            .is_none_or(|message| message.attachments.is_empty())
}
