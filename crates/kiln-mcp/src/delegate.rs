//! `delegate_task`: validation, mode resolution and the `wait` flow.
//!
//! `async` returns as soon as the child started; the child's completion wakes the parent.
//! `wait` blocks for the result up to 45 s. A wait that ends without a terminal result
//! upgrades the task to wake the parent anyway, so a later result is not lost
//! (`OrchestratorMcpService.awaitTask`).

use std::time::Duration;

use kiln_protocol::ids::NodeId;
use kiln_protocol::orchestration::{CompletionWake, InteractionMode, RuntimeMode};
use serde_json::Value;

use crate::access;
use crate::api::{T3Api, ToolResult};
use crate::caller::{CallerContext, Modes};
use crate::error::McpFailure;
use crate::forward::PeerForwarder;
use crate::input::{
    DEFAULT_WAIT_TIMEOUT, DelegateMode, DelegateTaskRequest, DelegateTaskWire, Isolation,
    MAX_PROMPT_CHARS, MAX_WAIT_TIMEOUT, TaskStatusInput, TaskTarget,
};

/// `runtimeMode` / `interactionMode` accept `inherit` besides the real modes.
fn choice<T: serde::de::DeserializeOwned>(
    field: &str,
    value: Option<&str>,
) -> Result<Option<T>, String> {
    match value {
        None | Some("inherit") => Ok(None),
        Some(mode) => serde_json::from_value(Value::String(mode.to_owned()))
            .map(Some)
            .map_err(|_| format!("Unknown {field} \"{mode}\"")),
    }
}

/// The modes a started agent runs at: requested or the caller's own, never broader. The outer
/// error is a malformed argument, the inner one a refusal.
pub(crate) fn resolve_modes(
    caller: &CallerContext,
    runtime_mode: Option<&str>,
    interaction_mode: Option<&str>,
) -> Result<Result<Modes, McpFailure>, String> {
    Ok(access::resolve_modes(
        caller.limits,
        choice::<RuntimeMode>("runtimeMode", runtime_mode)?,
        choice::<InteractionMode>("interactionMode", interaction_mode)?,
    ))
}

/// A target in another environment needs peer links, which this server does not serve.
pub(crate) fn refuse_remote_target(
    caller: &CallerContext,
    target: Option<&TaskTarget>,
) -> Result<(), McpFailure> {
    match target.and_then(|target| target.environment_id.as_deref()) {
        Some(environment) if environment != caller.environment_id.as_str() => Err(
            McpFailure::capability_denied(crate::forward::LINKED_ENVIRONMENTS_OFF),
        ),
        _ => Ok(()),
    }
}

/// A task for another environment runs there as a thread of its own, which the server records
/// and follows (`RemoteDelegation`). What the tool checks first is the rules of forwarding:
/// links on, no chaining from fenced work, and no worktree, which needs a commit the other
/// machine may not have.
pub(crate) fn check_remote_target(
    forwarder: Option<&dyn PeerForwarder>,
    caller: &CallerContext,
    target: Option<&TaskTarget>,
    isolation: Isolation,
) -> Result<(), McpFailure> {
    let Some(environment) = target
        .and_then(|target| target.environment_id.as_deref())
        .filter(|environment| *environment != caller.environment_id.as_str())
    else {
        return Ok(());
    };
    if !forwarder.is_some_and(|f| f.enabled()) {
        return Err(McpFailure::capability_denied(
            crate::forward::LINKED_ENVIRONMENTS_OFF,
        ));
    }
    crate::fence::assert_not_linked(caller, "use this environment's links")?;
    if isolation == Isolation::Worktree {
        return Err(McpFailure::invalid_request(format!(
            "A task in a linked environment runs in that project's checkout; isolation \"worktree\" is not supported there. Omit isolation, or use t3_thread_launch with environmentId ({environment}) and a worktree workspaceStrategy."
        )));
    }
    Ok(())
}

pub(crate) async fn delegate_task(
    api: &dyn T3Api,
    forwarder: Option<&dyn PeerForwarder>,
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
    if let Err(refused) = check_remote_target(
        forwarder,
        caller,
        wire.target.as_ref(),
        wire.isolation.unwrap_or(Isolation::Shared),
    ) {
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
