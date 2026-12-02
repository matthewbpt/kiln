//! `request_secret`: a private card in the asking run, and a wait for the user's answer
//! (`OrchestratorMcpService.requestSecret`). The value goes back as a one-use `secretRef` or an
//! owner-only file, never into the thread.

use std::time::Duration;

use kiln_mcp::input::{RequestSecretInput, SecretDelivery};
use kiln_mcp::{CallerContext, FailureCode, McpFailure, ToolResult};
use kiln_protocol::ids::{CommandId, TurnItemId, encode_part};
use kiln_protocol::orchestration::{Command, SecretRequestStatus};
use serde_json::{Value, json};

use crate::orchestrator::Orchestrator;

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const MAX_TIMEOUT: Duration = Duration::from_secs(60 * 60);
const POLL_INTERVAL: Duration = Duration::from_millis(500);

/// What the agent reads when its card ends without a secret (`SECRET_REQUEST_UNSAVED_NOTE`).
fn unsaved_note(status: &str) -> &'static str {
    match status {
        "declined" => {
            "The user declined. Don't ask for it in chat or another way; say what's blocked and go on without it."
        }
        "cancelled" => {
            "The card closed with the run. Ask again with a new clientRequestId only if the secret is still needed."
        }
        _ => {
            "No answer in time. Don't ask in chat; ask again with a new clientRequestId only if it is still needed."
        }
    }
}

fn failure(code: FailureCode, message: impl Into<String>) -> McpFailure {
    McpFailure::new(code, message)
}

/// Closes the card as cancelled when the call ends without an answer: a timeout, a failure or
/// the agent dropping the request. Only the asking call can hand out the value, so the card
/// must not outlive it.
struct CloseOnDrop {
    orchestrator: Orchestrator,
    command: Option<Command>,
}

impl Drop for CloseOnDrop {
    fn drop(&mut self) {
        if let Some(command) = self.command.take() {
            let orchestrator = self.orchestrator.clone();
            tokio::spawn(async move {
                if let Err(error) = orchestrator.dispatch(command).await {
                    tracing::warn!(%error, "could not close a secret request card");
                }
            });
        }
    }
}

pub(crate) async fn request_secret(
    orchestrator: &Orchestrator,
    caller: &CallerContext,
    input: RequestSecretInput,
) -> ToolResult {
    let thread = caller
        .thread
        .as_ref()
        .ok_or_else(|| McpFailure::target_required("Secrets are asked for in a thread."))?;
    let thread_id = thread.thread_id.clone();
    let projection = orchestrator
        .projection(&thread_id)
        .await
        .map_err(|e| failure(FailureCode::OrchestrationError, e.to_string()))?
        .ok_or_else(|| failure(FailureCode::ThreadNotFound, "The thread no longer exists."))?;
    let run = projection
        .runs
        .iter()
        .rev()
        .find(|run| crate::effects::run_is_open(run))
        .filter(|run| run.root_node_id.is_some())
        .cloned()
        .ok_or_else(|| {
            failure(
                FailureCode::ParentNotActive,
                "Asking for a secret requires an active run owned by this MCP provider session.",
            )
        })?;
    if input.fields.is_some()
        && (input.value.is_some() || input.delivery == Some(SecretDelivery::SecretRef))
    {
        return Err(failure(
            FailureCode::InvalidRequest,
            "`fields` values are saved as files. Leave out `value` and `delivery: \"secretRef\"`.",
        ));
    }
    let secrets = &orchestrator.inner.secrets;
    let to_file = input.fields.is_some() || input.delivery == Some(SecretDelivery::File);
    // A secret the user already pasted needs no card: it goes straight to a file.
    if let Some(value) = &input.value {
        if input.delivery == Some(SecretDelivery::SecretRef) {
            return Err(failure(
                FailureCode::InvalidRequest,
                "A pasted `value` is saved as a file. Leave out `delivery: \"secretRef\"`.",
            ));
        }
        let file = secrets.write_file(value).map_err(|_| {
            failure(
                FailureCode::OrchestrationError,
                "Could not store the secret.",
            )
        })?;
        return Ok(json!({"status": "saved", "file": file}));
    }

    let request_key = input
        .client_request_id
        .clone()
        .unwrap_or_else(|| uuid::Uuid::new_v4().simple().to_string());
    let key = format!("{}:{request_key}", run.id);
    let turn_item_id = TurnItemId::from(format!(
        "turn-item:secret-request:{}:{}",
        encode_part(thread_id.as_str()),
        encode_part(&key)
    ));
    let node_id = run.root_node_id.clone().expect("checked above");
    let fields = input.fields.as_ref().map(|fields| {
        fields
            .iter()
            .map(|f| kiln_protocol::orchestration::SecretRequestField {
                name: f.name.clone(),
                label: f.label.clone(),
                placeholder: f.placeholder.clone(),
                secret: f.secret,
            })
            .collect()
    });
    let record = |status: SecretRequestStatus, operation: &str| Command::SecretRequestRecord {
        command_id: CommandId::from(format!(
            "secret-request:{}:{operation}",
            encode_part(turn_item_id.as_str())
        )),
        thread_id: thread_id.clone(),
        run_id: run.id.clone(),
        node_id: node_id.clone(),
        turn_item_id: turn_item_id.clone(),
        label: input.label.clone(),
        reason: input.reason.clone(),
        url: input.url.clone(),
        placeholder: input.placeholder.clone(),
        delivery: to_file.then(|| "file".to_owned()),
        fields: fields.clone(),
        secret_status: status,
    };
    orchestrator
        .dispatch(record(SecretRequestStatus::Pending, "pending"))
        .await
        .map_err(|error| {
            failure(
                FailureCode::OrchestrationError,
                format!("Could not record the secret request: {error}"),
            )
        })?;
    let mut close = CloseOnDrop {
        orchestrator: orchestrator.clone(),
        command: Some(record(SecretRequestStatus::Cancelled, "cancelled")),
    };

    let timeout = input
        .timeout_ms
        .map_or(DEFAULT_TIMEOUT, Duration::from_millis)
        .min(MAX_TIMEOUT);
    let deadline = tokio::time::Instant::now() + timeout;
    let status = loop {
        let projection = orchestrator.projection(&thread_id).await.ok().flatten();
        let Some(projection) = projection else {
            break "cancelled";
        };
        match crate::secrets::card_status(&projection, turn_item_id.as_str()) {
            Some(SecretRequestStatus::Saved) => break "saved",
            Some(SecretRequestStatus::Declined) => break "declined",
            Some(SecretRequestStatus::Cancelled) => break "cancelled",
            _ => {}
        }
        let current = projection.runs.iter().find(|r| r.id == run.id);
        // The run ended, or a steering restart replaced its root: the card can never be
        // answered into it.
        if current.is_none_or(|r| {
            !crate::effects::run_is_open(r) || r.root_node_id.as_ref() != Some(&node_id)
        }) {
            break "cancelled";
        }
        if tokio::time::Instant::now() >= deadline {
            break "timed_out";
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    };
    if matches!(status, "saved" | "declined") {
        close.command = None;
    } else {
        // Closed now rather than on drop, so the card reads cancelled before the agent goes on.
        if let Some(command) = close.command.take() {
            let _ = orchestrator.dispatch(command).await;
        }
        return Ok(json!({"status": status, "note": unsaved_note(status)}));
    }
    if status == "declined" {
        return Ok(json!({"status": status, "note": unsaved_note(status)}));
    }
    let values = secrets
        .take(thread_id.as_str(), turn_item_id.as_str())
        .ok_or_else(|| {
            failure(
                FailureCode::OrchestrationError,
                "The user saved the secret, but it could not be read. Ask again with a new clientRequestId.",
            )
        })?;
    if !to_file {
        let value = values
            .into_iter()
            .next()
            .map(|(_, v)| v)
            .unwrap_or_default();
        return Ok(json!({"status": "saved", "secretRef": secrets.issue_ref(value)}));
    }
    let store = |value: &str| {
        secrets.write_file(value).map_err(|_| {
            failure(
                FailureCode::OrchestrationError,
                "Could not store the secret.",
            )
        })
    };
    if fields.is_none() {
        let value = values
            .into_iter()
            .next()
            .map(|(_, v)| v)
            .unwrap_or_default();
        return Ok(json!({"status": "saved", "file": store(&value)?}));
    }
    let mut files = serde_json::Map::new();
    for (name, value) in values {
        files.insert(name.unwrap_or_default(), json!(store(&value)?));
    }
    Ok(json!({"status": "saved", "files": Value::Object(files)}))
}
