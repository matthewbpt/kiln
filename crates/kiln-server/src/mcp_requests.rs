//! `t3_pending_request`: a thread's pending user questions, listed, read and answered through
//! the same `runtime-request.respond` command the desktop app sends.

use kiln_mcp::input::PendingRequestInput;
use kiln_mcp::{CallerContext, McpFailure, Modes, ToolResult, assert_turn_within_limits};
use kiln_protocol::ids::{RunId, RuntimeRequestId, ThreadId};
use kiln_protocol::orchestration::{
    Command, InteractionMode, ResponseCapability, RuntimeMode, RuntimeRequest, RuntimeRequestKind,
    RuntimeRequestStatus, ThreadProjection, TurnItemBody,
};
use serde_json::{Map, Value, json};

use crate::mcp_api::OrchestratorApi;
use crate::mcp_manage::{target_thread, within_limits};
use crate::orchestrator::DispatchError;

const NOT_FOUND: &str = "The pending user-input request was not found.";
const UNAVAILABLE: &str = "The operation could not be completed.";

impl OrchestratorApi {
    pub(crate) async fn pending_request_impl(
        &self,
        caller: &CallerContext,
        input: PendingRequestInput,
    ) -> ToolResult {
        let (thread_id, responds) = match &input {
            PendingRequestInput::List { thread_id }
            | PendingRequestInput::Read { thread_id, .. } => (thread_id, false),
            PendingRequestInput::Respond { thread_id, .. } => (thread_id, true),
        };
        let thread_id = target_thread(caller, thread_id.as_ref())?;
        let projection = self.live_projection(&thread_id).await?;
        let own = caller.thread.as_ref().map(|t| &t.thread_id) == Some(&thread_id);
        if responds
            && !own
            && let Some(projection) = &projection
        {
            within_limits(caller, projection)?;
        }
        let projection =
            projection.ok_or_else(|| McpFailure::thread_not_found("The thread was not found."))?;
        match input {
            PendingRequestInput::List { .. } => Ok(list(&projection)),
            PendingRequestInput::Read { request_id, .. } => {
                let (_, questions) = read_question(&projection, &request_id)?;
                Ok(json!({"requestId": request_id, "questions": questions}))
            }
            PendingRequestInput::Respond {
                request_id,
                answers,
                ..
            } => {
                let (request, _) = read_question(&projection, &request_id)?;
                if let Some(started) = turn_modes(&projection, &request) {
                    assert_turn_within_limits(caller.limits, &thread_id, started)?;
                }
                self.respond(thread_id, request_id, answers).await
            }
        }
    }

    async fn respond(
        &self,
        thread_id: ThreadId,
        request_id: RuntimeRequestId,
        answers: Map<String, Value>,
    ) -> ToolResult {
        self.dispatch_for_sequence(json!({
            "type": "runtime-request.respond",
            "threadId": thread_id,
            "requestId": request_id,
            "answers": answers,
        }))
        .await
    }

    /// Dispatches `command` under a fresh id and replies `{sequence}`. A refusal carries the
    /// domain's text (`dispatchFailure`), except for malformed answers.
    pub(crate) async fn dispatch_for_sequence(&self, mut command: Value) -> ToolResult {
        command["commandId"] = json!(format!("mcp:{}", uuid::Uuid::new_v4()));
        let command: Command = serde_json::from_value(command)
            .map_err(|_| McpFailure::orchestration_error(UNAVAILABLE))?;
        match self.orchestrator.dispatch(command).await {
            Ok(done) => Ok(json!({"sequence": done.sequence})),
            Err(DispatchError::Rejected(text))
                if text != kiln_domain::Rejection::InvalidAnswers.to_string() =>
            {
                Err(McpFailure::orchestration_error(
                    text.chars().take(1000).collect::<String>(),
                ))
            }
            Err(_) => Err(McpFailure::orchestration_error(UNAVAILABLE)),
        }
    }

    /// The thread's projection, `None` for a missing or deleted thread.
    pub(crate) async fn live_projection(
        &self,
        thread_id: &ThreadId,
    ) -> Result<Option<ThreadProjection>, McpFailure> {
        Ok(self
            .orchestrator
            .projection(thread_id)
            .await
            .map_err(|_| McpFailure::orchestration_error(UNAVAILABLE))?
            .filter(|p| p.thread.deleted_at.is_none()))
    }
}

/// The ids of the thread's pending user questions, oldest first. Approvals are not listed.
fn list(projection: &ThreadProjection) -> Value {
    let mut pending: Vec<&RuntimeRequest> = projection
        .runtime_requests
        .iter()
        .filter(|r| {
            r.kind == RuntimeRequestKind::UserInput && r.status == RuntimeRequestStatus::Pending
        })
        .collect();
    pending.sort_by(|a, b| {
        a.created_at
            .cmp(&b.created_at)
            .then_with(|| a.id.as_str().cmp(b.id.as_str()))
    });
    json!({"requestIds": pending.iter().map(|r| &r.id).collect::<Vec<_>>()})
}

/// A pending user question and its questions. An approval's id is "not found" here, which is
/// how this tool refuses to answer approvals.
fn read_question(
    projection: &ThreadProjection,
    request_id: &RuntimeRequestId,
) -> Result<(RuntimeRequest, Value), McpFailure> {
    let not_found = || McpFailure::invalid_request(NOT_FOUND);
    let request = projection
        .runtime_requests
        .iter()
        .find(|r| &r.id == request_id && r.kind == RuntimeRequestKind::UserInput)
        .ok_or_else(not_found)?;
    let questions = projection
        .turn_items
        .iter()
        .filter_map(|item| item.known())
        .find_map(|item| match &item.body {
            TurnItemBody::UserInputRequest(body) if &body.request_id == request_id => {
                Some(&body.questions)
            }
            _ => None,
        })
        .ok_or_else(not_found)?;
    match request.status {
        RuntimeRequestStatus::Pending => {}
        RuntimeRequestStatus::Resolved => {
            return Err(McpFailure::invalid_request(
                "The user-input request was already answered.",
            ));
        }
        status @ (RuntimeRequestStatus::Expired | RuntimeRequestStatus::Cancelled) => {
            return Err(McpFailure::invalid_request(format!(
                "The user-input request is no longer pending ({}).",
                if status == RuntimeRequestStatus::Expired {
                    "expired"
                } else {
                    "cancelled"
                }
            )));
        }
    }
    let questions = serde_json::to_value(questions)
        .map_err(|_| McpFailure::orchestration_error(UNAVAILABLE))?;
    Ok((request.clone(), questions))
}

/// The modes of the turn a live request waits in.
fn turn_modes(projection: &ThreadProjection, request: &RuntimeRequest) -> Option<Modes> {
    if !matches!(request.response_capability, ResponseCapability::Live { .. }) {
        return None;
    }
    let run = projection
        .nodes
        .iter()
        .find(|node| node.id == request.node_id)
        .and_then(|node| node.run_id.as_ref());
    Some(started_modes(projection, run))
}

/// The modes a run's turn started with (its active attempt), else unrestricted.
pub(crate) fn started_modes(projection: &ThreadProjection, run_id: Option<&RunId>) -> Modes {
    let started = run_id
        .and_then(|id| projection.runs.iter().find(|run| &run.id == id))
        .and_then(|run| run.active_attempt_id.as_ref())
        .and_then(|id| projection.attempts.iter().find(|a| &a.id == id))
        .and_then(|attempt| attempt.started_modes.as_ref());
    started.map_or(
        Modes {
            runtime_mode: RuntimeMode::FullAccess,
            interaction_mode: InteractionMode::Default,
        },
        |modes| Modes {
            runtime_mode: modes.runtime_mode,
            interaction_mode: modes.interaction_mode,
        },
    )
}
