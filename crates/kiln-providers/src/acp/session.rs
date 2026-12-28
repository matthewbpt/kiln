//! The per-thread ACP session: one agent process, driven by an actor task that owns the
//! JSON-RPC peer, the handshake and the active turn.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::Instant;

use super::elicitation::ElicitationForm;
use super::policy::{Disposition, PolicyContext};
use super::turn::{ActiveTurn, Events, Permission};
use super::{AcpFlavor, ConfigWrite, ModeState, ModelRequest, ResumeMethod};
use crate::error::{ProviderError, Result};
use crate::events::{ProviderEvent, ProviderSessionState, SessionStatus};
use crate::jsonrpc::{CallError, Inbound, JsonRpcPeer, PendingCall};
use crate::models::{
    ModelCapabilities, ModelSelection, OptionChoice, OptionDescriptor, OptionValue, ProviderModel,
};
use crate::provider::{
    InteractionMode, NativeThread, OpenSessionInput, ProviderSession, RuntimeMode, RuntimePolicy,
    RuntimeRequestResponse, TurnInput, TurnMessage, image_mime_from_bytes,
};
use crate::transport::Transport;
use base64::Engine as _;

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(120);
/// After `session/cancel` the agent should end the prompt; if it never answers, end the turn.
const CANCEL_GRACE: Duration = Duration::from_secs(30);
const METHOD_NOT_FOUND: i64 = -32601;
const AUTH_REQUIRED: i64 = -32000;

const DEFAULT_MODE_INSTRUCTIONS: &str = "## T3 Code interaction mode: Default\n\nPrefer making reasonable assumptions and carrying out the user's request. Ask a concise question only when a missing user decision would materially change the result. Treat this mode as active until T3 Code supplies a different interaction-mode instruction.";
const PLAN_MODE_INSTRUCTIONS: &str = "## T3 Code interaction mode: Plan\n\nInvestigate with read-only actions and do not edit files or otherwise execute the implementation. Resolve discoverable facts before asking questions. When the requirements are decision complete, return a concrete implementation plan and do not start implementing it. Treat this mode as active until T3 Code supplies a different interaction-mode instruction.";

/// What the orchestrator holds for one ACP session.
pub struct AcpSessionHandle {
    native_thread_id: String,
    /// The models the agent offers, kept current by the actor: an agent can report a new
    /// list after setup (`config_option_update`), e.g. once its model catalog has loaded.
    models: Arc<Mutex<Vec<ProviderModel>>>,
    commands: mpsc::Sender<Command>,
    actor: JoinHandle<()>,
}

enum Command {
    StartTurn(TurnInput, oneshot::Sender<Result<()>>),
    Interrupt(String, oneshot::Sender<Result<()>>),
    Respond(RuntimeRequestResponse, oneshot::Sender<Result<()>>),
    ApplyPolicy(RuntimePolicy, oneshot::Sender<Result<()>>),
    ApplyModel(ModelSelection, oneshot::Sender<Result<()>>),
}

struct Ready {
    session_id: String,
}

pub(super) async fn open(
    flavor: AcpFlavor,
    extra_file_roots: &[PathBuf],
    input: OpenSessionInput,
    transport: Transport,
    events: mpsc::UnboundedSender<ProviderEvent>,
) -> Result<AcpSessionHandle> {
    let (peer, inbound) = JsonRpcPeer::start_versioned(transport);
    let (commands, command_rx) = mpsc::channel(16);
    let (ready_tx, ready_rx) = oneshot::channel();
    let models = Arc::new(Mutex::new(Vec::new()));
    let mut file_roots = vec![input.cwd.clone()];
    file_roots.extend(extra_file_roots.iter().cloned());
    let actor = Actor {
        flavor,
        peer,
        inbound,
        backlog: VecDeque::new(),
        events,
        cwd: input.cwd.clone(),
        extra_roots: input.additional_directories.clone(),
        file_roots,
        session_id: String::new(),
        runtime_mode: input.runtime_policy.runtime_mode,
        interaction_mode: input.runtime_policy.interaction_mode,
        modes: None,
        config_options: Vec::new(),
        models: models.clone(),
        model: Some(input.model_selection.model.clone()).filter(|m| !m.is_empty()),
        available_models: Vec::new(),
        current_model: None,
        instructions_carried: false,
        instruction_state: None,
        append_prompt: input.append_system_prompt.clone(),
        has_mcp: input.mcp.is_some(),
        image_prompts: false,
        mode_before_plan: None,
        turn: None,
        prompt_rx: None,
        cancel_deadline: None,
    };
    let actor = tokio::spawn(actor.run(input, command_rx, ready_tx));
    match tokio::time::timeout(HANDSHAKE_TIMEOUT, ready_rx).await {
        Ok(Ok(Ok(ready))) => Ok(AcpSessionHandle {
            native_thread_id: ready.session_id,
            models,
            commands,
            actor,
        }),
        Ok(Ok(Err(error))) => Err(error),
        Ok(Err(_)) => Err(ProviderError::SessionClosed),
        Err(_) => {
            actor.abort();
            Err(ProviderError::Protocol(
                "the ACP agent did not finish its handshake".into(),
            ))
        }
    }
}

impl AcpSessionHandle {
    async fn call(&self, make: impl FnOnce(oneshot::Sender<Result<()>>) -> Command) -> Result<()> {
        let (tx, rx) = oneshot::channel();
        self.commands
            .send(make(tx))
            .await
            .map_err(|_| ProviderError::SessionClosed)?;
        rx.await.map_err(|_| ProviderError::SessionClosed)?
    }
}

#[async_trait]
impl ProviderSession for AcpSessionHandle {
    fn native_thread_id(&self) -> &str {
        &self.native_thread_id
    }

    fn models(&self) -> Vec<ProviderModel> {
        self.models.lock().expect("models").clone()
    }

    async fn start_turn(&self, input: TurnInput) -> Result<()> {
        self.call(|tx| Command::StartTurn(input, tx)).await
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

    async fn apply_model_selection(&self, selection: ModelSelection) -> Result<()> {
        self.call(|tx| Command::ApplyModel(selection, tx)).await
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
    flavor: AcpFlavor,
    peer: JsonRpcPeer,
    inbound: mpsc::Receiver<Inbound>,
    /// Inbound messages that arrived while a handshake call was waiting.
    backlog: VecDeque<Inbound>,
    events: mpsc::UnboundedSender<ProviderEvent>,
    cwd: PathBuf,
    extra_roots: Vec<PathBuf>,
    file_roots: Vec<PathBuf>,
    session_id: String,
    runtime_mode: RuntimeMode,
    interaction_mode: InteractionMode,
    modes: Option<ModeState>,
    config_options: Vec<Value>,
    /// Shared with the handle; see [AcpSessionHandle::models].
    models: Arc<Mutex<Vec<ProviderModel>>>,
    model: Option<String>,
    /// `models.availableModels` ids and the current one, for `session/set_model` agents.
    available_models: Vec<String>,
    current_model: Option<String>,
    /// The system prompt append travelled in `session/new._meta`, not in prompts.
    instructions_carried: bool,
    instruction_state: Option<(InteractionMode, bool)>,
    append_prompt: Option<String>,
    has_mcp: bool,
    /// The agent accepted `promptCapabilities.image` in its handshake.
    image_prompts: bool,
    /// The agent mode to return to when plan mode ends.
    mode_before_plan: Option<String>,
    turn: Option<ActiveTurn>,
    prompt_rx: Option<PendingCall>,
    cancel_deadline: Option<Instant>,
}

fn map_call_error(error: CallError, diagnostics: Option<String>) -> ProviderError {
    match error {
        CallError::Rpc(rpc) => {
            let lower = rpc.message.to_lowercase();
            if rpc.code == AUTH_REQUIRED
                || lower.contains("authentication required")
                || lower.contains("sign in")
                || lower.contains("log in")
            {
                ProviderError::SignInRequired(rpc.message)
            } else {
                ProviderError::Protocol(rpc.message)
            }
        }
        CallError::Closed => ProviderError::Spawn(
            diagnostics.unwrap_or_else(|| "the ACP agent exited during startup".into()),
        ),
        // ACP calls carry no deadline of their own; only a caller that sets one can see this.
        CallError::Timeout => ProviderError::Protocol("the call timed out".into()),
    }
}

impl Actor {
    async fn run(
        mut self,
        input: OpenSessionInput,
        mut commands: mpsc::Receiver<Command>,
        ready: oneshot::Sender<Result<Ready>>,
    ) {
        match self.handshake(&input).await {
            Ok(()) => {
                self.session_status(SessionStatus::Ready, None);
                let _ = ready.send(Ok(Ready {
                    session_id: self.session_id.clone(),
                }));
            }
            Err(error) => {
                self.session_status(SessionStatus::Error, Some(error.to_string()));
                let _ = ready.send(Err(error));
                return;
            }
        }
        while let Some(message) = self.backlog.pop_front() {
            self.on_inbound(message).await;
        }
        loop {
            tokio::select! {
                command = commands.recv() => match command {
                    Some(command) => self.on_command(command).await,
                    // The handle closed: dropping the peer stops the process.
                    None => {
                        self.session_status(SessionStatus::Stopped, None);
                        return;
                    }
                },
                message = self.inbound.recv() => match message {
                    Some(message) => self.on_inbound(message).await,
                    None => {
                        // The prompt response may have raced the end of the stream.
                        if let Some(result) = self.prompt_rx.as_mut().and_then(PendingCall::try_response) {
                            self.prompt_rx = None;
                            self.on_prompt_done(result).await;
                        }
                        self.on_exit();
                        return;
                    }
                },
                result = wait_prompt(&mut self.prompt_rx), if self.prompt_rx.is_some() => {
                    self.prompt_rx = None;
                    self.on_prompt_done(result).await;
                }
                _ = wait_deadline(self.cancel_deadline), if self.cancel_deadline.is_some() => {
                    self.cancel_deadline = None;
                    tracing::warn!("the agent did not end its prompt after session/cancel");
                    self.prompt_rx = None;
                    self.on_prompt_done(Ok(json!({"stopReason": "cancelled"}))).await;
                }
            }
        }
    }

    fn emit(&self, events: Events) {
        for event in events {
            let _ = self.events.send(event);
        }
    }

    fn session_status(&self, status: SessionStatus, last_error: Option<String>) {
        let _ = self.events.send(ProviderEvent::SessionUpdated {
            session: ProviderSessionState {
                status,
                native_thread_id: self.session_id.clone(),
                cwd: self.cwd.to_string_lossy().into_owned(),
                model: self.model.clone(),
                startup_phase: None,
                last_error,
            },
        });
    }

    /// A request that keeps draining the agent's own messages while it waits, so a chatty
    /// agent cannot stall response routing.
    async fn call(&mut self, method: &str, params: Value) -> std::result::Result<Value, CallError> {
        let mut response = self.peer.request_deferred(method, params).await?;
        loop {
            tokio::select! {
                result = &mut response => return result,
                message = self.inbound.recv() => match message {
                    Some(message) => self.backlog.push_back(message),
                    // The answer may have raced the end of the stream. The reader hands it
                    // over before the stream ends, so it is here by now if it ever came.
                    None => return response.try_response().unwrap_or(Err(CallError::Closed)),
                },
            }
        }
    }

    async fn call_mapped(&mut self, method: &str, params: Value) -> Result<Value> {
        match self.call(method, params).await {
            Ok(value) => Ok(value),
            Err(error) => Err(map_call_error(error, self.peer.diagnostics())),
        }
    }

    // ---- handshake ----------------------------------------------------------------------

    async fn handshake(&mut self, input: &OpenSessionInput) -> Result<()> {
        let flavor = self.flavor;
        let read_files = flavor.client_read_text_file;
        let mut client_info = json!({"name": "t3-code", "version": env!("CARGO_PKG_VERSION")});
        if let Some(title) = flavor.client_title {
            client_info["title"] = json!(title);
        }
        // The same negotiating request the TS client sends: v2 fields next to the v1 ones.
        // Agents answer in either shape (Antigravity reports 2 but answers in v1 shape).
        let initialize = self
            .call_mapped(
                "initialize",
                json!({
                    "protocolVersion": 2,
                    "info": client_info,
                    "capabilities": {"elicitation": {"form": {}}},
                    "clientCapabilities": {
                        "fs": {"readTextFile": read_files, "writeTextFile": false},
                        "terminal": false,
                        "session": {"notices": {}, "compaction": {}},
                        "elicitation": {"form": {}},
                    },
                    "clientInfo": client_info,
                }),
            )
            .await?;
        if initialize.get("info").is_some() && initialize.get("agentInfo").is_none() {
            return Err(ProviderError::Protocol(
                "the agent answered with the ACP v2 response shape, which is not supported yet"
                    .into(),
            ));
        }
        if let Some(check) = flavor.check_version {
            let version = initialize["agentInfo"]["version"].as_str();
            check(version).map_err(ProviderError::Protocol)?;
        }
        let capabilities = &initialize["agentCapabilities"];
        self.image_prompts = capabilities["promptCapabilities"]["image"] == true;
        if let Some(method) = flavor.authenticate_method {
            self.call_mapped("authenticate", json!({"methodId": method}))
                .await?;
        }

        let mcp_servers = self.mcp_servers(input, capabilities);
        let mut meta = None;
        if flavor.system_prompt_via_meta
            && capabilities["_meta"]["antigravity"]["systemPrompt"]["append"] == true
            && let Some(append) = &self.append_prompt
        {
            meta = Some(json!({"antigravity": {"systemPrompt": {"append": append}}}));
            self.instructions_carried = true;
        }
        let mut params = json!({
            "cwd": self.cwd.to_string_lossy(),
            "mcpServers": mcp_servers,
        });
        if !input.additional_directories.is_empty()
            && !capabilities["sessionCapabilities"]["additionalDirectories"].is_null()
        {
            params["additionalDirectories"] = json!(
                input
                    .additional_directories
                    .iter()
                    .map(|d| d.to_string_lossy())
                    .collect::<Vec<_>>()
            );
        }
        if let Some(meta) = meta {
            params["_meta"] = meta;
        }

        let setup = match &input.native_thread {
            // Never asked for: no ACP adapter says it can fork.
            NativeThread::Fork { .. } => {
                return Err(ProviderError::Unsupported {
                    driver: flavor.driver,
                    operation: "fork_session",
                });
            }
            NativeThread::Start(_) => self.call_mapped("session/new", params).await?,
            NativeThread::Resume(id) => {
                let can_resume = !capabilities["sessionCapabilities"]["resume"].is_null();
                let can_load = capabilities["loadSession"] == true
                    || !capabilities["sessionCapabilities"]["load"].is_null();
                let order = match flavor.resume_method {
                    ResumeMethod::Resume => {
                        [("session/resume", can_resume), ("session/load", can_load)]
                    }
                    ResumeMethod::Load => {
                        [("session/load", can_load), ("session/resume", can_resume)]
                    }
                };
                let Some((method, _)) = order.into_iter().find(|(_, supported)| *supported) else {
                    return Err(ProviderError::Unsupported {
                        driver: flavor.driver,
                        operation: "resume_session",
                    });
                };
                params["sessionId"] = json!(id);
                let response = self.call_mapped(method, params).await?;
                self.session_id = id.clone();
                response
            }
        };
        if let Some(id) = setup["sessionId"].as_str() {
            self.session_id = id.to_string();
        }
        if self.session_id.is_empty() {
            return Err(ProviderError::Protocol(
                "session/new returned no sessionId".into(),
            ));
        }
        self.modes = parse_modes(&setup);
        self.config_options = setup["configOptions"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        self.available_models = setup["models"]["availableModels"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|m| m["modelId"].as_str().map(String::from))
            .collect();
        self.current_model = setup["models"]["currentModelId"].as_str().map(String::from);
        *self.models.lock().expect("models") = provider_models(&setup);
        self.apply_model_selection(&input.model_selection).await?;
        self.apply_runtime_mode(input.runtime_policy.runtime_mode)
            .await?;
        self.apply_interaction_mode(input.runtime_policy.interaction_mode)
            .await?;
        Ok(())
    }

    fn mcp_servers(&self, input: &OpenSessionInput, capabilities: &Value) -> Value {
        let Some(mcp) = &input.mcp else {
            return json!([]);
        };
        let http = capabilities["mcpCapabilities"]["http"] == true
            || self.flavor.mcp_http_without_capability;
        if !http {
            // A stdio bridge (`acp-mcp-bridge`) is not implemented yet.
            tracing::warn!(
                "the agent does not advertise HTTP MCP servers; T3 tools are not injected"
            );
            return json!([]);
        }
        let mut headers = vec![json!({"name": "Authorization", "value": mcp.authorization_header})];
        if let Some(exposure) = self.flavor.mcp_tool_exposure {
            headers.push(json!({"name": "t3-tool-exposure", "value": exposure}));
        }
        json!([{"type": "http", "name": "t3-code", "url": mcp.endpoint, "headers": headers}])
    }

    async fn apply_model_selection(&mut self, selection: &ModelSelection) -> Result<()> {
        let writes = (self.flavor.resolve_model)(&ModelRequest {
            requested: &selection.model,
            config_options: &self.config_options,
            available_models: &self.available_models,
            current_model: self.current_model.as_deref(),
        })
        .map_err(ProviderError::Protocol)?;
        for write in writes {
            match write {
                ConfigWrite::Option { id, value } => self.set_config_option(&id, value).await?,
                ConfigWrite::Model(model) => {
                    self.call_mapped(
                        "session/set_model",
                        json!({"sessionId": self.session_id, "modelId": model}),
                    )
                    .await?;
                    self.current_model = Some(model);
                }
            }
        }
        // Other advertised options the selection names (e.g. `thought_level`).
        for option in &selection.options {
            let Some(config) = self
                .config_options
                .iter()
                .find(|c| {
                    c["id"] == option.id
                        && !matches!(option.id.as_str(), "model" | "mode")
                        && c["category"] != "mode"
                })
                .cloned()
            else {
                continue;
            };
            let value = match &option.value {
                OptionValue::Text(text) => {
                    if !config_values(&config).iter().any(|v| v == text) {
                        continue;
                    }
                    json!(text)
                }
                OptionValue::Flag(flag) => json!(flag),
            };
            if config["currentValue"] == value {
                continue;
            }
            self.set_config_option(&option.id, value).await?;
        }
        Ok(())
    }

    /// Takes a new full list of config options from the agent; when it carries a `model`
    /// option, the session's models follow it.
    fn replace_config_options(&mut self, options: Vec<Value>) {
        if options
            .iter()
            .any(|o| o["id"] == "model" && o["type"] == "select")
        {
            *self.models.lock().expect("models") =
                provider_models(&json!({"configOptions": options}));
        }
        self.config_options = options;
    }

    async fn set_config_option(&mut self, id: &str, value: Value) -> Result<()> {
        if let Some(config) = self.config_options.iter().find(|c| c["id"] == id)
            && config["currentValue"] == value
        {
            return Ok(());
        }
        let response = self
            .call_mapped(
                "session/set_config_option",
                json!({"sessionId": self.session_id, "configId": id, "value": value}),
            )
            .await?;
        match response["configOptions"].as_array() {
            Some(options) => self.replace_config_options(options.clone()),
            None => {
                let mut options = std::mem::take(&mut self.config_options);
                if let Some(config) = options.iter_mut().find(|c| c["id"] == id) {
                    config["currentValue"] = value;
                }
                self.replace_config_options(options);
            }
        }
        Ok(())
    }

    /// `AcpSessionRuntime.setMode`: through the agent's `mode` config option when it has
    /// one, else `session/set_mode`.
    async fn set_mode(&mut self, mode_id: &str) -> Result<()> {
        let Some(state) = &self.modes else {
            return Ok(());
        };
        if state.current == mode_id {
            return Ok(());
        }
        let mode_option = self
            .config_options
            .iter()
            .find(|c| c["category"] == "mode" && c["type"] == "select")
            .and_then(|c| c["id"].as_str().map(String::from));
        match mode_option {
            Some(id) => self.set_config_option(&id, json!(mode_id)).await?,
            None => {
                self.call_mapped(
                    "session/set_mode",
                    json!({"sessionId": self.session_id, "modeId": mode_id}),
                )
                .await?;
            }
        }
        if let Some(state) = &mut self.modes {
            state.current = mode_id.to_string();
        }
        Ok(())
    }

    async fn apply_runtime_mode(&mut self, runtime_mode: RuntimeMode) -> Result<()> {
        self.runtime_mode = runtime_mode;
        let (Some(session_mode), Some(modes)) = (self.flavor.session_mode, self.modes.clone())
        else {
            return Ok(());
        };
        // While planning, the agent stays in its plan mode.
        if self.interaction_mode == InteractionMode::Plan {
            return Ok(());
        }
        if let Some(mode) = session_mode(runtime_mode, &modes) {
            self.set_mode(&mode).await?;
        }
        Ok(())
    }

    async fn apply_interaction_mode(&mut self, interaction: InteractionMode) -> Result<()> {
        self.interaction_mode = interaction;
        let Some(modes) = self.modes.clone() else {
            return Ok(());
        };
        if interaction == InteractionMode::Plan {
            let plan = modes.available.iter().find(|id| is_plan_mode(id)).cloned();
            if let Some(plan) = plan
                && modes.current != plan
            {
                self.mode_before_plan = Some(modes.current.clone());
                self.set_mode(&plan).await?;
            }
        } else if let Some(previous) = self.mode_before_plan.take() {
            if let Some(session_mode) = self.flavor.session_mode
                && let Some(mode) = session_mode(self.runtime_mode, &modes)
            {
                self.set_mode(&mode).await?;
            } else if modes.available.contains(&previous) {
                self.set_mode(&previous).await?;
            }
        }
        Ok(())
    }

    // ---- commands -----------------------------------------------------------------------

    async fn on_command(&mut self, command: Command) {
        match command {
            Command::StartTurn(input, reply) => {
                let _ = reply.send(self.start_turn(input).await);
            }
            Command::Interrupt(turn_id, reply) => {
                let _ = reply.send(self.interrupt(&turn_id).await);
            }
            Command::Respond(response, reply) => {
                let _ = reply.send(self.respond(response).await);
            }
            Command::ApplyModel(selection, reply) => {
                let applied = self.apply_model_selection(&selection).await;
                if applied.is_ok() {
                    self.model = Some(selection.model).filter(|m| !m.is_empty());
                }
                let _ = reply.send(applied);
            }
            Command::ApplyPolicy(policy, reply) => {
                let result = async {
                    self.apply_interaction_mode(policy.interaction_mode).await?;
                    self.apply_runtime_mode(policy.runtime_mode).await
                }
                .await;
                let _ = reply.send(result);
            }
        }
    }

    /// First prompt, and any prompt after the interaction mode or MCP presence changed,
    /// carries T3's instructions (`t3AcpPromptWithInstructions`).
    /// Native images as ACP image blocks, when the agent takes image prompts. Otherwise the saved
    /// path in the message text is how the agent reaches them.
    async fn image_blocks(&self, message: &TurnMessage) -> Result<Vec<Value>> {
        let mut blocks = Vec::new();
        if !self.image_prompts {
            return Ok(blocks);
        }
        for attachment in message.attachments.iter().filter(|a| a.is_native_image()) {
            let bytes = tokio::fs::read(&attachment.path).await.map_err(|error| {
                ProviderError::Protocol(format!(
                    "Failed to read attachment '{}': {error}",
                    attachment.id
                ))
            })?;
            blocks.push(json!({
                "type": "image",
                "data": base64::engine::general_purpose::STANDARD.encode(&bytes),
                "mimeType": image_mime_from_bytes(&bytes)
                    .map_or_else(|| attachment.mime_type.to_ascii_lowercase(), str::to_owned),
            }));
        }
        Ok(blocks)
    }

    fn prompt_text(&mut self, text: &str) -> String {
        // Native slash commands must stay at the start of the prompt.
        if text.trim_start().starts_with('/') {
            return text.to_string();
        }
        let state = (self.interaction_mode, self.has_mcp);
        if self.instruction_state == Some(state) {
            return text.to_string();
        }
        self.instruction_state = Some(state);
        let mut parts = vec![match self.interaction_mode {
            InteractionMode::Plan => PLAN_MODE_INSTRUCTIONS.to_string(),
            InteractionMode::Default => DEFAULT_MODE_INSTRUCTIONS.to_string(),
        }];
        if !self.instructions_carried
            && let Some(append) = &self.append_prompt
        {
            parts.push(append.clone());
        }
        format!(
            "<t3_code_instructions>\n{}\n</t3_code_instructions>\n\n<user_request>\n{text}\n</user_request>",
            parts.join("\n\n")
        )
    }

    async fn start_turn(&mut self, input: TurnInput) -> Result<()> {
        if self.turn.is_some() {
            return Err(ProviderError::TurnInProgress);
        }
        let images = self.image_blocks(&input.message).await?;
        let mut out = Vec::new();
        self.turn = Some(ActiveTurn::start(
            &input.provider_turn_id,
            &self.session_id,
            self.model.clone(),
            &input.message,
            &mut out,
        ));
        self.emit(out);
        let text = self.prompt_text(&input.message.text_with_attachment_paths());
        let mut prompt = vec![json!({"type": "text", "text": text})];
        prompt.extend(images);
        let params = json!({
            "sessionId": self.session_id,
            "prompt": prompt,
        });
        match self.peer.request_deferred("session/prompt", params).await {
            Ok(rx) => {
                self.prompt_rx = Some(rx);
                Ok(())
            }
            Err(_) => {
                // The agent is gone before the prompt left: end the turn we just announced.
                if let Some(mut turn) = self.turn.take() {
                    let mut out = Vec::new();
                    let (terminal, _) =
                        turn.on_exit(self.peer.diagnostics(), self.flavor.harness, &mut out);
                    out.push(ProviderEvent::TurnTerminal(terminal));
                    self.emit(out);
                }
                Err(ProviderError::SessionClosed)
            }
        }
    }

    async fn interrupt(&mut self, turn_id: &str) -> Result<()> {
        let Some(turn) = self.turn.as_mut().filter(|t| t.turn_id == turn_id) else {
            return Err(ProviderError::NoActiveTurn(turn_id.to_string()));
        };
        turn.interrupted = true;
        let mut out = Vec::new();
        let replies = turn.cancel_pending(&mut out);
        self.emit(out);
        // Answer open agent requests first: ACP wants them "cancelled" before the cancel.
        for (id, result) in replies {
            let _ = self.peer.respond(id, result).await;
        }
        self.peer
            .notify("session/cancel", json!({"sessionId": self.session_id}))
            .await
            .map_err(|_| ProviderError::SessionClosed)?;
        self.cancel_deadline = Some(Instant::now() + CANCEL_GRACE);
        Ok(())
    }

    async fn respond(&mut self, response: RuntimeRequestResponse) -> Result<()> {
        let turn = self
            .turn
            .as_mut()
            .ok_or_else(|| ProviderError::UnknownRuntimeRequest(response.request_id.clone()))?;
        let mut out = Vec::new();
        let (rpc_id, result) = turn.respond(&response, &mut out)?;
        self.emit(out);
        self.peer
            .respond(rpc_id, result)
            .await
            .map_err(|_| ProviderError::SessionClosed)
    }

    // ---- agent messages -----------------------------------------------------------------

    async fn on_inbound(&mut self, message: Inbound) {
        match message {
            Inbound::Notification { method, params } => {
                if method == "session/update" {
                    self.on_session_update(&params);
                }
            }
            Inbound::Request { id, method, params } => self.on_request(id, &method, &params).await,
        }
    }

    fn on_session_update(&mut self, params: &Value) {
        if params["sessionId"].as_str() != Some(self.session_id.as_str()) {
            return;
        }
        let update = &params["update"];
        match update["sessionUpdate"].as_str().unwrap_or_default() {
            "current_mode_update" => {
                if let (Some(id), Some(modes)) = (
                    update["currentModeId"]
                        .as_str()
                        .or(update["modeId"].as_str()),
                    &mut self.modes,
                ) && modes.available.iter().any(|m| m == id)
                {
                    modes.current = id.to_string();
                }
            }
            "config_option_update" => {
                if let Some(options) = update["configOptions"].as_array() {
                    self.replace_config_options(options.clone());
                    if let Some(modes) = parse_modes(&json!({"configOptions": options})) {
                        self.modes = Some(modes);
                    }
                }
            }
            _ => {}
        }
        if let Some(turn) = &mut self.turn {
            let mut out = Vec::new();
            turn.on_update(update, &mut out);
            self.emit(out);
        }
    }

    async fn on_request(&mut self, id: Value, method: &str, params: &Value) {
        match method {
            "session/request_permission" => self.on_permission(id, params).await,
            "elicitation/create" => self.on_elicitation(id, params).await,
            "fs/read_text_file" if self.flavor.client_read_text_file => {
                let reply = match super::files::read_text_file(params, &self.cwd, &self.file_roots)
                {
                    Ok(result) => self.peer.respond(id, result).await,
                    Err(error) => {
                        self.peer
                            .respond_error(id, error.code, &error.message)
                            .await
                    }
                };
                let _ = reply;
            }
            other => {
                let _ = self
                    .peer
                    .respond_error(id, METHOD_NOT_FOUND, &format!("Method not found: {other}"))
                    .await;
            }
        }
    }

    async fn on_permission(&mut self, id: Value, params: &Value) {
        let cancelled = json!({"outcome": {"outcome": "cancelled"}});
        let Some(turn) = self.turn.as_mut() else {
            let _ = self.peer.respond(id, cancelled).await;
            return;
        };
        let mut out = Vec::new();
        if let Some(question) = self.flavor.permission_question.and_then(|f| f(params)) {
            turn.on_permission_question(id, params, question, &mut out);
            self.emit(out);
            return;
        }
        let ctx = PolicyContext {
            runtime_mode: self.runtime_mode,
            cwd: &self.cwd,
            extra_roots: &self.extra_roots,
        };
        let tool_call = turn.tracked_tool_call(&params["toolCall"]);
        let disposition: Disposition = (self.flavor.permission_disposition)(&ctx, &tool_call);
        match turn.on_permission_request(id.clone(), params, disposition, &mut out) {
            Permission::Immediate(result) => {
                self.emit(out);
                let _ = self.peer.respond(id, result).await;
            }
            Permission::Waiting => self.emit(out),
        }
    }

    async fn on_elicitation(&mut self, id: Value, params: &Value) {
        let decline = json!({"action": "decline"});
        let form = if params["mode"] == "form" && self.turn.is_some() {
            let allow_other = params["_meta"]["cognition.ai/allowOther"] == true;
            ElicitationForm::parse(
                &params["requestedSchema"],
                params["message"].as_str().unwrap_or_default(),
                allow_other,
            )
        } else {
            None
        };
        match (form, self.turn.as_mut()) {
            (Some(form), Some(turn)) => {
                let mut out = Vec::new();
                turn.on_elicitation(id, form, &mut out);
                self.emit(out);
            }
            _ => {
                let _ = self.peer.respond(id, decline).await;
            }
        }
    }

    async fn on_prompt_done(&mut self, result: std::result::Result<Value, CallError>) {
        self.cancel_deadline = None;
        // The reader routes a response the moment it reads it, but everything the agent sent
        // before it is already queued: handle that first so no update is lost.
        while let Ok(message) = self.inbound.try_recv() {
            self.on_inbound(message).await;
        }
        let Some(mut turn) = self.turn.take() else {
            return;
        };
        let mut out = Vec::new();
        let (terminal, replies) = match &result {
            Ok(value) => turn.finish(Ok(value), &mut out),
            Err(CallError::Rpc(error)) => turn.finish(Err(error), &mut out),
            Err(CallError::Closed | CallError::Timeout) => {
                turn.on_exit(self.peer.diagnostics(), self.flavor.harness, &mut out)
            }
        };
        out.push(ProviderEvent::TurnTerminal(terminal));
        self.emit(out);
        for (id, reply) in replies {
            let _ = self.peer.respond(id, reply).await;
        }
    }

    /// The agent process went away.
    fn on_exit(&mut self) {
        let diagnostics = self.peer.diagnostics();
        if let Some(mut turn) = self.turn.take() {
            let mut out = Vec::new();
            let (terminal, _) = turn.on_exit(diagnostics.clone(), self.flavor.harness, &mut out);
            out.push(ProviderEvent::TurnTerminal(terminal));
            self.emit(out);
        }
        self.session_status(SessionStatus::Stopped, diagnostics);
    }
}

async fn wait_prompt(rx: &mut Option<PendingCall>) -> std::result::Result<Value, CallError> {
    match rx {
        Some(rx) => rx.await,
        None => std::future::pending().await,
    }
}

async fn wait_deadline(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

fn is_plan_mode(id: &str) -> bool {
    // Copilot advertises URL ids such as `https://agentclientprotocol.com/protocol/session-modes#plan`.
    let name = id.rsplit('#').next().unwrap_or(id);
    name == "plan" || name == "architect"
}

/// `modes` from a session setup response, or from a `mode` select config option.
fn parse_modes(setup: &Value) -> Option<ModeState> {
    if let Some(modes) = setup["modes"].as_object() {
        let current = modes.get("currentModeId")?.as_str()?.to_string();
        let available = modes
            .get("availableModes")?
            .as_array()?
            .iter()
            .filter_map(|m| m["id"].as_str().map(String::from))
            .collect();
        return Some(ModeState { current, available });
    }
    let option = setup["configOptions"]
        .as_array()?
        .iter()
        .find(|c| c["category"] == "mode" && c["type"] == "select")?;
    Some(ModeState {
        current: option["currentValue"].as_str()?.to_string(),
        available: config_values(option),
    })
}

/// The values of a select config option, flattening option groups.
pub(crate) fn config_values(option: &Value) -> Vec<String> {
    config_choices(option).into_iter().map(|(v, _)| v).collect()
}

pub(crate) fn config_choices(option: &Value) -> Vec<(String, String)> {
    option["options"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|entry| match entry["options"].as_array() {
            Some(group) if entry.get("value").is_none() => group.clone(),
            _ => vec![entry.clone()],
        })
        .filter_map(|c| {
            let value = c["value"].as_str()?.to_string();
            let name = c["name"].as_str().unwrap_or(&value).to_string();
            Some((value, name))
        })
        .collect()
}

/// Models the agent offers: the `model` config option when present (Antigravity), else
/// `models.availableModels`.
fn provider_models(setup: &Value) -> Vec<ProviderModel> {
    let options = setup["configOptions"].as_array();
    let thought = options.and_then(|o| {
        o.iter()
            .find(|c| c["category"] == "thought_level" && c["type"] == "select")
    });
    let descriptor = thought.map(|t| {
        let id = t["id"].as_str().unwrap_or("thought_level").to_string();
        OptionDescriptor::Select {
            id,
            label: t["name"].as_str().unwrap_or("Thinking Level").to_string(),
            options: config_choices(t)
                .into_iter()
                .map(|(value, name)| OptionChoice {
                    is_default: (t["currentValue"] == value.as_str()).then_some(true),
                    id: value,
                    label: name,
                })
                .collect(),
            current_value: t["currentValue"].as_str().map(String::from),
        }
    });
    let capabilities = descriptor.map(|d| ModelCapabilities {
        option_descriptors: vec![d],
    });
    let model_option = options.and_then(|o| {
        o.iter()
            .find(|c| c["id"] == "model" && c["type"] == "select")
    });
    let current = model_option
        .and_then(|m| m["currentValue"].as_str())
        .or(setup["models"]["currentModelId"].as_str());
    let entries: Vec<(String, String)> = match model_option {
        Some(option) => config_choices(option),
        None => setup["models"]["availableModels"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|m| {
                let id = m["modelId"].as_str()?.to_string();
                let name = m["name"].as_str().unwrap_or(&id).to_string();
                Some((id, name))
            })
            .collect(),
    };
    entries
        .into_iter()
        .map(|(slug, name)| ProviderModel {
            is_default: (current == Some(slug.as_str())).then_some(true),
            slug,
            name,
            short_name: None,
            is_custom: false,
            is_legacy: None,
            supports_text_generation: None,
            capabilities: capabilities.clone(),
        })
        .collect()
}
