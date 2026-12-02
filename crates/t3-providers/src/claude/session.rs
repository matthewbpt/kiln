//! The per-thread Claude session: one CLI process, driven by an actor task that owns the
//! transport, the control protocol (providers.md §2.3) and the active turn.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

use super::args::permission_mode;
use super::models::reported_models;
use super::turn::{ActiveTurn, Events};
use super::usage;
use crate::error::{ProviderError, Result};
use crate::events::{ProviderEvent, ProviderSessionState, SessionStatus};
use crate::models::ProviderModel;
use base64::Engine as _;

use crate::provider::{
    OpenSessionInput, ProviderSession, RuntimePolicy, RuntimeRequestResponse, SteerInput,
    TurnInput, TurnMessage, image_mime_from_bytes,
};
use crate::transport::Transport;

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(60);
const DRIVER: &str = crate::provider::driver_kind::CLAUDE_AGENT;

pub(crate) struct ClaudeSession {
    native_thread_id: String,
    models: Arc<Mutex<Vec<ProviderModel>>>,
    commands: mpsc::Sender<Command>,
    actor: JoinHandle<()>,
}

enum Command {
    StartTurn(TurnInput, oneshot::Sender<Result<()>>),
    Steer(SteerInput, oneshot::Sender<Result<()>>),
    Interrupt(String, oneshot::Sender<Result<()>>),
    Respond(RuntimeRequestResponse, oneshot::Sender<Result<()>>),
    ApplyPolicy(RuntimePolicy, oneshot::Sender<Result<()>>),
}

impl ClaudeSession {
    /// Starts the actor over a launched transport and waits for the `initialize` reply.
    pub async fn open(
        input: &OpenSessionInput,
        transport: Transport,
        events: mpsc::UnboundedSender<ProviderEvent>,
        launched_with_bypass: bool,
    ) -> Result<Self> {
        let native_thread_id = input.native_thread.id().to_string();
        let models = Arc::new(Mutex::new(Vec::new()));
        let (commands, command_rx) = mpsc::channel(16);
        let (ready_tx, ready_rx) = oneshot::channel();
        let actor = Actor {
            native_thread_id: native_thread_id.clone(),
            cwd: input.cwd.to_string_lossy().into_owned(),
            model: Some(input.model_selection.model.clone()).filter(|m| !m.is_empty()),
            permission_mode: permission_mode(input.runtime_policy),
            launched_with_bypass,
            transport,
            events,
            models: models.clone(),
            next_request: 0,
            turn: None,
            context_window: None,
            ready: Some(ready_tx),
            failed: false,
        };
        let initialize = initialize_request(input);
        let actor = tokio::spawn(actor.run(command_rx, initialize));
        match tokio::time::timeout(HANDSHAKE_TIMEOUT, ready_rx).await {
            Ok(Ok(Ok(()))) => Ok(Self {
                native_thread_id,
                models,
                commands,
                actor,
            }),
            Ok(Ok(Err(error))) => Err(error),
            Ok(Err(_)) => Err(ProviderError::SessionClosed),
            Err(_) => {
                actor.abort();
                Err(ProviderError::Protocol(
                    "Claude did not answer initialize".into(),
                ))
            }
        }
    }

    async fn call(&self, make: impl FnOnce(oneshot::Sender<Result<()>>) -> Command) -> Result<()> {
        let (tx, rx) = oneshot::channel();
        self.commands
            .send(make(tx))
            .await
            .map_err(|_| ProviderError::SessionClosed)?;
        rx.await.map_err(|_| ProviderError::SessionClosed)?
    }
}

/// `initialize` carries what the SDK sends there rather than in argv: the system prompt
/// append, title and prompt-suggestion opt-out (providers.md §2.2).
fn initialize_request(input: &OpenSessionInput) -> Value {
    let mut request = json!({"subtype": "initialize"});
    if let Some(append) = &input.append_system_prompt {
        request["appendSystemPrompt"] = json!(append);
    }
    request["promptSuggestions"] = json!(false);
    if let Some(title) = &input.title {
        request["title"] = json!(title);
    }
    request
}

#[async_trait]
impl ProviderSession for ClaudeSession {
    fn native_thread_id(&self) -> &str {
        &self.native_thread_id
    }

    fn models(&self) -> Vec<ProviderModel> {
        self.models.lock().expect("models").clone()
    }

    async fn start_turn(&self, input: TurnInput) -> Result<()> {
        self.call(|tx| Command::StartTurn(input, tx)).await
    }

    async fn steer_turn(&self, input: SteerInput) -> Result<()> {
        self.call(|tx| Command::Steer(input, tx)).await
    }

    async fn interrupt_turn(&self, provider_turn_id: &str) -> Result<()> {
        let id = provider_turn_id.to_string();
        self.call(|tx| Command::Interrupt(id, tx)).await
    }

    async fn respond_to_runtime_request(&self, response: RuntimeRequestResponse) -> Result<()> {
        self.call(|tx| Command::Respond(response, tx)).await
    }

    async fn apply_runtime_policy(&self, policy: RuntimePolicy) -> Result<()> {
        self.call(|tx| Command::ApplyPolicy(policy, tx)).await
    }

    async fn close(self: Box<Self>) {
        let Self {
            commands, actor, ..
        } = *self;
        drop(commands);
        let _ = actor.await;
    }
}

struct Actor {
    native_thread_id: String,
    cwd: String,
    model: Option<String>,
    permission_mode: &'static str,
    launched_with_bypass: bool,
    transport: Transport,
    events: mpsc::UnboundedSender<ProviderEvent>,
    models: Arc<Mutex<Vec<ProviderModel>>>,
    next_request: u64,
    turn: Option<ActiveTurn>,
    /// The context window Claude last reported for this session's model.
    context_window: Option<u64>,
    ready: Option<oneshot::Sender<Result<()>>>,
    /// The handshake failed; the actor stops without reporting a second status.
    failed: bool,
}

const INITIALIZE_ID: &str = "t3r_initialize";

impl Actor {
    async fn run(mut self, mut commands: mpsc::Receiver<Command>, initialize: Value) {
        let frame =
            json!({"type": "control_request", "request_id": INITIALIZE_ID, "request": initialize});
        if self.transport.outbound.send(frame).await.is_err() {
            self.fail_handshake();
            return;
        }
        loop {
            tokio::select! {
                command = commands.recv() => match command {
                    Some(command) => self.on_command(command).await,
                    // The session handle was closed: dropping the transport stops the process.
                    None => {
                        self.session_status(SessionStatus::Stopped, None);
                        return;
                    }
                },
                frame = self.transport.inbound.recv() => match frame {
                    Some(frame) => {
                        self.on_frame(frame).await;
                        if self.failed {
                            return;
                        }
                    }
                    None => {
                        self.on_exit();
                        return;
                    }
                },
            }
        }
    }

    fn emit(&self, events: Events) {
        for event in events {
            let _ = self.events.send(event);
        }
    }

    fn session_status(&self, status: SessionStatus, last_error: Option<String>) {
        self.emit(vec![ProviderEvent::SessionUpdated {
            session: ProviderSessionState {
                status,
                native_thread_id: self.native_thread_id.clone(),
                cwd: self.cwd.clone(),
                model: self.model.clone(),
                startup_phase: None,
                last_error,
            },
        }]);
    }

    async fn write(&mut self, frame: Value) -> Result<()> {
        self.transport
            .outbound
            .send(frame)
            .await
            .map_err(|_| ProviderError::SessionClosed)
    }

    async fn control_request(&mut self, request: Value) -> Result<()> {
        self.next_request += 1;
        let request_id = format!("t3r_{}", self.next_request);
        self.write(json!({"type": "control_request", "request_id": request_id, "request": request}))
            .await
    }

    async fn on_command(&mut self, command: Command) {
        match command {
            Command::StartTurn(input, reply) => {
                let _ = reply.send(self.start_turn(input).await);
            }
            Command::Steer(input, reply) => {
                let _ = reply.send(self.steer(input).await);
            }
            Command::Interrupt(turn_id, reply) => {
                let _ = reply.send(self.interrupt(&turn_id).await);
            }
            Command::Respond(response, reply) => {
                let _ = reply.send(self.respond(response).await);
            }
            Command::ApplyPolicy(policy, reply) => {
                let _ = reply.send(self.apply_policy(policy).await);
            }
        }
    }

    async fn start_turn(&mut self, input: TurnInput) -> Result<()> {
        if self.turn.is_some() {
            return Err(ProviderError::TurnInProgress);
        }
        // Unreadable attachments fail before the turn exists, so nothing is left half started.
        let content = message_content(&input.message).await?;
        let mut out = Vec::new();
        let turn = ActiveTurn::start(
            &input.provider_turn_id,
            &self.native_thread_id,
            self.model.clone(),
            self.context_window,
            &input.message,
            &mut out,
        );
        self.turn = Some(turn);
        self.emit(out);
        let uuid = uuid::Uuid::new_v4().to_string();
        self.write(user_message(content, &uuid, false)).await
    }

    fn active_turn(&mut self, turn_id: &str) -> Result<&mut ActiveTurn> {
        self.turn
            .as_mut()
            .filter(|t| t.turn_id == turn_id)
            .ok_or_else(|| ProviderError::NoActiveTurn(turn_id.to_string()))
    }

    async fn steer(&mut self, input: SteerInput) -> Result<()> {
        let content = message_content(&input.message).await?;
        let uuid = uuid::Uuid::new_v4().to_string();
        let mut out = Vec::new();
        self.active_turn(&input.provider_turn_id)?
            .steer(&input.message, &uuid, &mut out);
        self.emit(out);
        // "now" would cancel tools in flight; T3 steers with "next" (`ClaudeAdapterV2.ts:15308`).
        self.write(user_message(content, &uuid, true)).await
    }

    async fn interrupt(&mut self, turn_id: &str) -> Result<()> {
        self.active_turn(turn_id)?;
        self.control_request(json!({"subtype": "interrupt"}))
            .await?;
        self.active_turn(turn_id)?.mark_interrupted();
        Ok(())
    }

    async fn respond(&mut self, response: RuntimeRequestResponse) -> Result<()> {
        let mut out = Vec::new();
        let turn = self
            .turn
            .as_mut()
            .ok_or_else(|| ProviderError::UnknownRuntimeRequest(response.request_id.clone()))?;
        let (cli_request_id, result) = turn.respond(&response, &mut out)?;
        self.emit(out);
        self.write(control_success(&cli_request_id, result)).await
    }

    async fn apply_policy(&mut self, policy: RuntimePolicy) -> Result<()> {
        let mode = permission_mode(policy);
        if mode == self.permission_mode {
            return Ok(());
        }
        if mode == "bypassPermissions" && !self.launched_with_bypass {
            return Err(ProviderError::Unsupported {
                driver: DRIVER,
                operation: "switching to full access in a running session",
            });
        }
        self.permission_mode = mode;
        self.control_request(json!({"subtype": "set_permission_mode", "mode": mode}))
            .await
    }

    async fn on_frame(&mut self, frame: Value) {
        match frame["type"].as_str().unwrap_or_default() {
            "keep_alive" => {}
            "rate_limit_event" => {
                let windows = usage::rate_limit_windows(&frame["rate_limit_info"]);
                if !windows.is_empty() {
                    self.emit(vec![ProviderEvent::UsageLimitsUpdated { windows }]);
                }
            }
            "control_response" => self.on_control_response(&frame["response"]),
            "control_request" => self.on_control_request(&frame).await,
            "control_cancel_request" => {
                let mut out = Vec::new();
                if let (Some(turn), Some(id)) = (self.turn.as_mut(), frame["request_id"].as_str()) {
                    turn.on_cancel_request(id, &mut out);
                }
                self.emit(out);
            }
            _ => {
                let mut out = Vec::new();
                let terminal = self
                    .turn
                    .as_mut()
                    .and_then(|t| t.on_message(&frame, &mut out));
                if let Some(terminal) = terminal {
                    if let Some(turn) = self.turn.take() {
                        self.context_window = turn.context_window().or(self.context_window);
                    }
                    out.push(ProviderEvent::TurnTerminal(terminal));
                }
                self.emit(out);
            }
        }
    }

    fn on_control_response(&mut self, response: &Value) {
        if response["request_id"] != INITIALIZE_ID {
            if response["subtype"] == "error" {
                tracing::warn!(error = %response["error"], "Claude rejected a control request");
            }
            return;
        }
        let Some(ready) = self.ready.take() else {
            return;
        };
        if response["subtype"] == "success" {
            *self.models.lock().expect("models") = reported_models(&response["response"]);
            self.session_status(SessionStatus::Ready, None);
            let _ = ready.send(Ok(()));
        } else {
            let message = response["error"]
                .as_str()
                .unwrap_or("initialize failed")
                .to_string();
            self.session_status(SessionStatus::Error, Some(message.clone()));
            self.failed = true;
            let _ = ready.send(Err(ProviderError::Protocol(message)));
        }
    }

    async fn on_control_request(&mut self, frame: &Value) {
        let request_id = frame["request_id"].as_str().unwrap_or_default().to_string();
        let request = &frame["request"];
        if request["subtype"] != "can_use_tool" {
            // Hooks, SDK MCP servers and elicitations are not registered by this adapter.
            let reply = control_error(&request_id, "unsupported control request");
            let _ = self.write(reply).await;
            return;
        }
        let mut out = Vec::new();
        let immediate = match self.turn.as_mut() {
            Some(turn) => turn.on_permission_request(&request_id, request, &mut out),
            None => Some(json!({
                "behavior": "deny",
                "message": "T3 Code has no active turn for this tool request.",
                "toolUseID": request["tool_use_id"],
            })),
        };
        self.emit(out);
        if let Some(result) = immediate {
            let _ = self.write(control_success(&request_id, result)).await;
        }
    }

    fn fail_handshake(&mut self) {
        let diagnostics = self.transport.diagnostics();
        let message = match &diagnostics {
            Some(tail) => format!("Claude Code exited during startup.\n{tail}"),
            None => "Claude Code exited during startup.".to_string(),
        };
        self.session_status(SessionStatus::Error, Some(message.clone()));
        if let Some(ready) = self.ready.take() {
            let _ = ready.send(Err(ProviderError::Spawn(message)));
        }
    }

    fn on_exit(&mut self) {
        if self.ready.is_some() {
            self.fail_handshake();
            return;
        }
        let Some(mut turn) = self.turn.take() else {
            self.session_status(SessionStatus::Stopped, None);
            return;
        };
        let mut out = Vec::new();
        let terminal = turn.on_exit(self.transport.diagnostics(), &mut out);
        let failed = terminal.failure.clone();
        out.push(ProviderEvent::TurnTerminal(terminal));
        self.emit(out);
        match failed {
            Some(failure) => self.session_status(SessionStatus::Error, Some(failure.message)),
            None => self.session_status(SessionStatus::Stopped, None),
        }
    }
}

/// The message's content: its text, or, with attachments, content blocks: each native image as a
/// base64 image block, then the text with the saved paths (`makeClaudeUserMessageWithAttachments`).
async fn message_content(message: &TurnMessage) -> Result<Value> {
    if message.attachments.is_empty() {
        return Ok(Value::String(message.text.clone()));
    }
    let mut blocks = Vec::new();
    for attachment in message.attachments.iter().filter(|a| a.kind == "image") {
        if !attachment.is_native_image() {
            return Err(ProviderError::Protocol(format!(
                "Unsupported Claude image attachment type '{}'",
                attachment.mime_type
            )));
        }
        let bytes = tokio::fs::read(&attachment.path).await.map_err(|error| {
            ProviderError::Protocol(format!(
                "Failed to read attachment '{}': {error}",
                attachment.id
            ))
        })?;
        let media_type = image_mime_from_bytes(&bytes)
            .map_or_else(|| attachment.mime_type.to_ascii_lowercase(), str::to_owned);
        blocks.push(json!({
            "type": "image",
            "source": {"type": "base64", "media_type": media_type,
                "data": base64::engine::general_purpose::STANDARD.encode(&bytes)},
        }));
    }
    let text = message.text_with_attachment_paths();
    if !text.is_empty() {
        blocks.push(json!({"type": "text", "text": text}));
    }
    Ok(Value::Array(blocks))
}

/// An `SDKUserMessage` line. The uuid lets results echo which prompts Claude read.
fn user_message(content: Value, uuid: &str, steer: bool) -> Value {
    let mut message = json!({
        "type": "user",
        "message": {"role": "user", "content": content},
        "parent_tool_use_id": null,
    });
    if steer {
        message["priority"] = json!("next");
    }
    message["uuid"] = json!(uuid);
    message
}

fn control_success(request_id: &str, response: Value) -> Value {
    json!({
        "type": "control_response",
        "response": {"subtype": "success", "request_id": request_id, "response": response}
    })
}

fn control_error(request_id: &str, error: &str) -> Value {
    json!({
        "type": "control_response",
        "response": {"subtype": "error", "request_id": request_id, "error": error}
    })
}
