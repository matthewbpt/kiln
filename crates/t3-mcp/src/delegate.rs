//! `delegate_task`: validation, mode resolution and the `wait` flow.
//!
//! `async` returns as soon as the child started; the child's completion wakes the parent.
//! `wait` blocks for the result up to 45 s. A wait that ends without a terminal result
//! upgrades the task to wake the parent anyway, so a later result is not lost
//! (`OrchestratorMcpService.awaitTask`).

use std::time::Duration;

use serde_json::Value;
use t3_protocol::ids::NodeId;
use t3_protocol::orchestration::{CompletionWake, InteractionMode, RuntimeMode};

use crate::access::{resolve_interaction_mode, resolve_runtime_mode};
use crate::api::{T3Api, ToolResult};
use crate::caller::{CallerContext, Modes};
use crate::error::McpFailure;
use crate::input::{
    DEFAULT_WAIT_TIMEOUT, DelegateMode, DelegateTaskRequest, DelegateTaskWire, Isolation,
    MAX_PROMPT_CHARS, MAX_WAIT_TIMEOUT, TaskStatusInput, TaskTarget,
};

/// `runtimeMode` / `interactionMode` accept `inherit` besides the real modes.
pub(crate) fn runtime_choice(value: Option<&str>) -> Result<Option<RuntimeMode>, String> {
    match value {
        None | Some("inherit") => Ok(None),
        Some(mode) => serde_json::from_value(Value::String(mode.to_owned()))
            .map(Some)
            .map_err(|_| format!("Unknown runtimeMode \"{mode}\"")),
    }
}

pub(crate) fn interaction_choice(value: Option<&str>) -> Result<Option<InteractionMode>, String> {
    match value {
        None | Some("inherit") => Ok(None),
        Some(mode) => serde_json::from_value(Value::String(mode.to_owned()))
            .map(Some)
            .map_err(|_| format!("Unknown interactionMode \"{mode}\"")),
    }
}

/// The modes a started agent runs at: requested or the caller's own, never broader.
pub(crate) fn resolve_modes(
    caller: &CallerContext,
    runtime_mode: Option<&str>,
    interaction_mode: Option<&str>,
) -> Result<Result<Modes, McpFailure>, String> {
    let runtime = runtime_choice(runtime_mode)?;
    let interaction = interaction_choice(interaction_mode)?;
    Ok(
        match (
            resolve_runtime_mode(caller.limits.runtime_mode, runtime),
            resolve_interaction_mode(caller.limits.interaction_mode, interaction),
        ) {
            (Ok(runtime_mode), Ok(interaction_mode)) => Ok(Modes {
                runtime_mode,
                interaction_mode,
            }),
            (Err(denied), _) | (_, Err(denied)) => Err(denied),
        },
    )
}

/// A target in another environment needs peer links, which this server does not serve.
pub(crate) fn refuse_remote_target(
    caller: &CallerContext,
    target: Option<&TaskTarget>,
) -> Result<(), McpFailure> {
    match target.and_then(|target| target.environment_id.as_deref()) {
        Some(environment) if environment != caller.environment_id.as_str() => Err(
            McpFailure::capability_denied(crate::tools::LINKED_ENVIRONMENTS_OFF),
        ),
        _ => Ok(()),
    }
}

pub(crate) async fn delegate_task(
    api: &dyn T3Api,
    caller: &CallerContext,
    wire: DelegateTaskWire,
) -> Result<ToolResult, String> {
    if wire.task.chars().count() > MAX_PROMPT_CHARS {
        return Err(format!(
            "\"task\" must be at most {MAX_PROMPT_CHARS} characters"
        ));
    }
    let modes = match resolve_modes(
        caller,
        wire.runtime_mode.as_deref(),
        wire.interaction_mode.as_deref(),
    )? {
        Ok(modes) => modes,
        Err(denied) => return Ok(Err(denied)),
    };
    if let Err(refused) = refuse_remote_target(caller, wire.target.as_ref()) {
        return Ok(Err(refused));
    }
    let mode = wire.mode.unwrap_or(DelegateMode::Async);
    let timeout = Duration::from_millis(
        wire.timeout_ms
            .unwrap_or(DEFAULT_WAIT_TIMEOUT.as_millis() as f64)
            .clamp(1.0, MAX_WAIT_TIMEOUT.as_millis() as f64) as u64,
    );
    let request = DelegateTaskRequest {
        task: wire.task,
        target: wire.target,
        title: wire.title,
        role: wire.role,
        isolation: wire.isolation.unwrap_or(Isolation::Shared),
        client_request_id: wire.client_request_id,
        modes,
        completion_wake: match mode {
            DelegateMode::Async => CompletionWake::Always,
            DelegateMode::Wait => CompletionWake::SettledOnly,
        },
    };
    let started = match api.delegate_task(caller, request).await {
        Ok(started) => started,
        Err(failure) => return Ok(Err(failure)),
    };
    if mode == DelegateMode::Async {
        return Ok(Ok(started));
    }
    let Some(task_id) = started
        .get("taskId")
        .and_then(Value::as_str)
        .map(NodeId::from)
    else {
        return Ok(Ok(started));
    };
    Ok(await_task(api, caller, &task_id, timeout).await)
}

fn is_terminal(result: &Value) -> bool {
    matches!(
        result.get("status").and_then(Value::as_str),
        Some("completed" | "failed" | "cancelled" | "interrupted")
    )
}

fn with_wait_timed_out(mut result: Value, timed_out: bool) -> Value {
    if let Some(object) = result.as_object_mut() {
        object.insert("waitTimedOut".into(), Value::Bool(timed_out));
    }
    result
}

/// Blocks for `mode: "wait"`. A wait that ends without a terminal result upgrades the wake, so a
/// later result still reaches the parent, and reports the task as it stands.
async fn await_task(
    api: &dyn T3Api,
    caller: &CallerContext,
    task_id: &NodeId,
    timeout: Duration,
) -> ToolResult {
    let waited = match tokio::time::timeout(timeout, api.task_wait(caller, task_id, timeout)).await
    {
        Ok(waited) => waited?,
        Err(_elapsed) => None,
    };
    if let Some(result) = &waited
        && is_terminal(result)
    {
        return Ok(with_wait_timed_out(result.clone(), false));
    }
    if let Err(failure) = api.task_wake_always(caller, task_id).await {
        tracing::warn!(task = %task_id, ?failure, "could not upgrade the task's wake after a wait");
    }
    let current = api
        .task_status(
            caller,
            TaskStatusInput {
                task_id: task_id.clone(),
            },
        )
        .await?;
    Ok(with_wait_timed_out(current, waited.is_none()))
}
