//! `t3_thread_configure`: a thread's model and modes read, or its model and options set with the
//! same `thread.model-selection.set` command the desktop app sends.

use kiln_mcp::input::ThreadConfigureInput;
use kiln_mcp::{CallerContext, FailureCode, McpFailure, ToolResult};
use kiln_protocol::ids::ThreadId;
use kiln_protocol::orchestration::{Command, ModelSelection, RuntimeMode, ThreadProjection};
use serde_json::{Value, json};

use crate::mcp_api::OrchestratorApi;
use crate::mcp_manage::{UNAVAILABLE, dispatch_failure, target_thread, within_limits};

/// The option that sets an ACP agent's own session mode (`ACP_SESSION_MODE_OPTION_ID`).
const AGENT_MODE_OPTION: &str = "_t3/session-mode";

impl OrchestratorApi {
    pub(crate) async fn thread_configure_impl(
        &self,
        caller: &CallerContext,
        input: ThreadConfigureInput,
    ) -> ToolResult {
        let thread_id = target_thread(caller, input.thread_id.as_ref())?;
        let projection = self
            .orchestrator
            .projection(&thread_id)
            .await
            .map_err(|_| McpFailure::orchestration_error(UNAVAILABLE))?
            .filter(|p| p.thread.deleted_at.is_none());
        let own = caller.thread.as_ref().map(|t| &t.thread_id) == Some(&thread_id);
        // A read may look above the caller's limits; a set may not reach there.
        if input.model_selection.is_some()
            && !own
            && let Some(projection) = &projection
        {
            within_limits(caller, projection)?;
        }
        let projection =
            projection.ok_or_else(|| McpFailure::thread_not_found("The thread was not found."))?;
        match input.model_selection {
            None => {
                let thread = &projection.thread;
                Ok(json!({
                    "threadId": thread.id,
                    "modelSelection": thread.model_selection,
                    "runtimeMode": thread.runtime_mode,
                    "interactionMode": thread.interaction_mode,
                }))
            }
            Some(selection) => {
                self.set_model_selection(caller, &projection, thread_id, selection)
                    .await
            }
        }
    }

    async fn set_model_selection(
        &self,
        caller: &CallerContext,
        projection: &ThreadProjection,
        thread_id: ThreadId,
        selection: ModelSelection,
    ) -> ToolResult {
        refuse_agent_mode_pick(caller, &projection.thread.model_selection, &selection)?;
        let instance_id = selection.instance_id.as_str();
        self.orchestrator
            .inner
            .providers
            .usable(instance_id)
            .map_err(|_| McpFailure::orchestration_error(UNAVAILABLE))?;
        let current = &projection.thread.provider_instance_id;
        if &selection.instance_id != current {
            return Err(McpFailure::invalid_request(format!(
                "This server can't change a thread's provider yet: this thread runs on `{current}`. Choose one of that provider's models, or start a new thread with `t3_thread_launch`."
            )));
        }
        let command: Command = serde_json::from_value(json!({
            "type": "thread.model-selection.set",
            "commandId": format!("mcp:{}", uuid::Uuid::new_v4()),
            "threadId": thread_id,
            "modelSelection": selection,
        }))
        .map_err(|_| McpFailure::orchestration_error(UNAVAILABLE))?;
        match self.orchestrator.dispatch(command).await {
            Ok(done) => Ok(json!({"sequence": done.sequence})),
            Err(error) => Err(dispatch_failure(error)),
        }
    }
}

/// An agent's own session mode can skip the approvals a runtime mode asks for, so only a
/// full-access caller may pick one, unless the thread already holds it (`refuseAgentModePick`).
fn refuse_agent_mode_pick(
    caller: &CallerContext,
    held: &ModelSelection,
    picked: &ModelSelection,
) -> Result<(), McpFailure> {
    if caller.limits.runtime_mode == RuntimeMode::FullAccess {
        return Ok(());
    }
    let options = |selection: &ModelSelection| {
        selection
            .options
            .as_ref()
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
    };
    let held = if held.instance_id == picked.instance_id {
        options(held)
    } else {
        Vec::new()
    };
    let refused = options(picked)
        .iter()
        .any(|option| option["id"] == AGENT_MODE_OPTION && !held.contains(option));
    if !refused {
        return Ok(());
    }
    let mode = serde_json::to_value(caller.limits.runtime_mode).unwrap_or_default();
    Err(McpFailure::new(
        FailureCode::RuntimeModeEscalationDenied,
        format!(
            "Option {AGENT_MODE_OPTION} sets the agent's own mode, which T3 cannot hold to {}. Only a full-access caller may set it; leave it out.",
            mode.as_str().unwrap_or_default()
        ),
    ))
}
