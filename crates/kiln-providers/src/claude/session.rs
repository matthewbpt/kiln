//! The per-thread Claude session: one CLI process, driven by an actor task that owns the
//! transport, the control protocol (providers.md §2.3) and the active turn.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

use super::args::permission_mode;
use super::mcp::{McpStatus, parse_statuses, pasted_url};
use super::models::reported_models;
use super::subagents::{Route, Subagents};
use super::turn::{ActiveTurn, Events};
use super::usage;
use crate::background::{
    BackgroundKind, BackgroundReport, BackgroundTask, NoticeOutcome, WakeNotice,
};
use crate::error::{ProviderError, Result};
use crate::events::{ItemStatus, ProviderEvent, ProviderSessionState, SessionStatus, TurnStatus};
use crate::models::{ModelOption, ModelSelection, ProviderModel};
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
    /// The model options the CLI was launched with.
    options: Vec<ModelOption>,
    commands: mpsc::Sender<Command>,
    actor: JoinHandle<()>,
}

enum Command {
    StartTurn(TurnInput, oneshot::Sender<Result<()>>),
    StartWake(TurnInput, oneshot::Sender<Result<()>>),
    AwaitBackground(Vec<String>, bool, oneshot::Sender<Result<Vec<String>>>),
    Steer(SteerInput, oneshot::Sender<Result<()>>),
    Interrupt(String, oneshot::Sender<Result<()>>),
    Respond(RuntimeRequestResponse, oneshot::Sender<Result<()>>),
    ApplyPolicy(RuntimePolicy, oneshot::Sender<Result<()>>),
    /// A control request whose reply the caller wants (`mcp_authenticate`, …).
    Control(Value, oneshot::Sender<Result<Value>>),
    /// The CLI took `set_model`: later turns report this model.
    ModelChanged(String),
}

/// How long the CLI gets to answer a control request a caller waits on.
const CONTROL_TIMEOUT: Duration = Duration::from_secs(30);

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
            wake: None,
            tool_names: HashMap::new(),
            background: Vec::new(),
            ended: HashMap::new(),
            reports: Vec::new(),
            controls: HashMap::new(),
            mcp: McpSignIns::default(),
            subagents: Subagents::default(),
        };
        let initialize = initialize_request(input);
        let actor = tokio::spawn(actor.run(command_rx, initialize));
        match tokio::time::timeout(HANDSHAKE_TIMEOUT, ready_rx).await {
            Ok(Ok(Ok(()))) => Ok(Self {
                native_thread_id,
                models,
                options: input.model_selection.options.clone(),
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

    /// Sends a control request and waits for the CLI's reply. A CLI that answers with an error
    /// yields `ProviderError::Protocol`; callers turn that into text safe to show.
    async fn control(&self, request: Value) -> Result<Value> {
        let (tx, rx) = oneshot::channel();
        self.commands
            .send(Command::Control(request, tx))
            .await
            .map_err(|_| ProviderError::SessionClosed)?;
        match tokio::time::timeout(CONTROL_TIMEOUT, rx).await {
            Ok(reply) => reply.map_err(|_| ProviderError::SessionClosed)?,
            Err(_) => Err(ProviderError::Protocol(
                "Claude did not answer a control request".into(),
            )),
        }
    }

    /// The statuses `mcp_status` reports.
    async fn mcp_statuses(&self) -> Result<Vec<McpStatus>> {
        let reply = self.control(json!({"subtype": "mcp_status"})).await?;
        Ok(parse_statuses(&reply["mcpServers"]))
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

/// A failed sign-in step as the user may see it: the CLI's own words can echo URLs, codes or
/// tokens, so only `detail` is kept. A session that ended stays an ended session.
fn sign_in_error(error: ProviderError, detail: impl FnOnce() -> String) -> ProviderError {
    match error {
        ProviderError::SessionClosed => ProviderError::SessionClosed,
        other => {
            tracing::warn!(%other, "MCP sign-in step failed");
            ProviderError::McpSignIn(detail())
        }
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

    async fn apply_model_selection(&self, selection: ModelSelection) -> Result<()> {
        let unsupported = || ProviderError::Unsupported {
            driver: DRIVER,
            operation: "apply_model_selection",
        };
        // Options are launch arguments (`claude/args.rs`); only the model changes in place.
        let same_options = selection.options.len() == self.options.len()
            && selection.options.iter().all(|o| self.options.contains(o));
        if !same_options || selection.model.is_empty() {
            return Err(unsupported());
        }
        self.control(json!({"subtype": "set_model", "model": selection.model}))
            .await
            .map_err(|error| {
                tracing::warn!(%error, "Claude did not take the new model");
                unsupported()
            })?;
        self.commands
            .send(Command::ModelChanged(selection.model))
            .await
            .map_err(|_| ProviderError::SessionClosed)
    }

    async fn start_wake_turn(&self, input: TurnInput) -> Result<()> {
        self.call(|tx| Command::StartWake(input, tx)).await
    }

    async fn await_background_tasks(
        &self,
        task_ids: Vec<String>,
        awaited: bool,
    ) -> Result<Vec<String>> {
        let (tx, rx) = oneshot::channel();
        self.commands
            .send(Command::AwaitBackground(task_ids, awaited, tx))
            .await
            .map_err(|_| ProviderError::SessionClosed)?;
        rx.await.map_err(|_| ProviderError::SessionClosed)?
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

    async fn mcp_sign_in_start(&self, server: &str) -> Result<Option<String>> {
        let reply = self
            .control(json!({"subtype": "mcp_authenticate", "serverName": server}))
            .await
            .map_err(|e| {
                sign_in_error(e, || {
                    format!("Claude couldn't start the sign-in to {server}.")
                })
            })?;
        match (
            reply["requiresUserAction"] == true,
            reply["authUrl"].as_str(),
        ) {
            (true, Some(url)) => Ok(Some(url.to_owned())),
            (false, _) => Ok(None),
            // It wants a sign-in but gave no page: not the same as needing none.
            (true, None) => Err(ProviderError::McpSignIn(format!(
                "Claude couldn't start the sign-in to {server}."
            ))),
        }
    }

    async fn mcp_sign_in_complete(&self, server: &str, callback_url: &str) -> Result<()> {
        let unfinished = || format!("Claude couldn't finish the sign-in to {server}.");
        let statuses = self
            .mcp_statuses()
            .await
            .map_err(|e| sign_in_error(e, unfinished))?;
        // A browser on this machine may already have finished it on Claude's own page.
        if statuses
            .iter()
            .any(|status| status.name == server && status.status == "connected")
        {
            return Ok(());
        }
        let pasted = pasted_url(callback_url).ok_or_else(|| {
            ProviderError::McpSignIn(
                "That isn't an address. Paste the whole address from your browser.".into(),
            )
        })?;
        self.control(json!({
            "subtype": "mcp_oauth_callback_url", "serverName": server, "callbackUrl": pasted,
        }))
        .await
        .map_err(|e| {
            sign_in_error(e, || {
                "Claude didn't accept that address. Paste the address your browser went to after you approved, or start again.".into()
            })
        })?;
        // The CLI reconnects after its own callback page, but not after a pasted address.
        self.mcp_sign_in_reconnect(server).await
    }

    async fn mcp_sign_in_reconnect(&self, server: &str) -> Result<()> {
        self.control(json!({"subtype": "mcp_reconnect", "serverName": server}))
            .await
            .map_err(|e| {
                sign_in_error(e, || {
                    format!("Signed in, but {server} didn't reconnect. Restart the agent session to use it.")
                })
            })?;
        Ok(())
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
    /// What Claude said between turns, held for the turn that will show it.
    wake: Option<WakeBuffer>,
    /// Tool names by tool-use id, to tell a Monitor from a background shell.
    tool_names: HashMap<String, String>,
    /// Background work still running, in the order it started.
    background: Vec<BackgroundTask>,
    /// Work that left the roster before its notification arrived (Claude sends the roster
    /// change first), so the notification can still name it.
    ended: HashMap<String, BackgroundTask>,
    /// What background work reported while no turn ran: what the next wake is about.
    reports: Vec<BackgroundReport>,
    /// Callers waiting on a control request's reply, by request id.
    controls: HashMap<String, oneshot::Sender<Result<Value>>>,
    mcp: McpSignIns,
    /// Claude's own subagents and their child threads' conversations.
    subagents: Subagents,
}

/// Which MCP servers need a sign-in, and which of those the thread was told about.
#[derive(Default)]
struct McpSignIns {
    /// Servers told about, until they connect (so a lapse is told again).
    announced: HashSet<String>,
    /// Servers that need a sign-in and wait for a turn to show it in.
    unannounced: Vec<String>,
    /// A server was `pending` at last look: its status may still settle.
    watching: bool,
    /// The id of the `mcp_status` request asked for the actor's own sake.
    status_request: Option<String>,
}

impl McpSignIns {
    /// Takes in the statuses Claude reported.
    fn observe(&mut self, statuses: &[McpStatus]) {
        for status in statuses {
            if status.status == "connected" {
                self.announced.remove(&status.name);
                self.unannounced.retain(|name| name != &status.name);
            } else if status.needs_sign_in()
                && !self.announced.contains(&status.name)
                && !self.unannounced.contains(&status.name)
            {
                self.unannounced.push(status.name.clone());
            }
        }
        self.watching = statuses.iter().any(McpStatus::may_still_settle);
    }
}

/// Frames Claude sent while no turn ran (`wakeBuffers` in T3's adapter).
#[derive(Default)]
struct WakeBuffer {
    frames: Vec<Value>,
    /// Claude began a turn of its own and a turn for it was asked for.
    requested: bool,
}

const INITIALIZE_ID: &str = "kiln_initialize";
/// How many frames that start no wake are held between turns.
const MAX_IDLE_FRAMES: usize = 10_000;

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
                        let mut out = Vec::new();
                        self.subagents.end_all(ItemStatus::Cancelled, &mut out);
                        self.emit(out);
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
        self.control_request_id(request).await.map(|_| ())
    }

    /// Writes a control request; returns its id, which the CLI's reply carries.
    async fn control_request_id(&mut self, request: Value) -> Result<String> {
        self.next_request += 1;
        let request_id = format!("kiln_{}", self.next_request);
        self.write(
            json!({"type": "control_request", "request_id": request_id, "request": request}),
        )
        .await?;
        Ok(request_id)
    }

    /// Asks Claude where its MCP servers stand, once at a time.
    async fn request_mcp_status(&mut self) {
        if self.mcp.status_request.is_some() {
            return;
        }
        if let Ok(id) = self
            .control_request_id(json!({"subtype": "mcp_status"}))
            .await
        {
            self.mcp.status_request = Some(id);
        }
    }

    /// Shows the running turn the MCP servers that need a sign-in, each once.
    fn announce_mcp_sign_ins(&mut self) {
        let Some(turn) = self.turn.as_mut() else {
            return;
        };
        let mut out = Vec::new();
        for server in std::mem::take(&mut self.mcp.unannounced) {
            turn.announce_mcp_sign_in(&server, &mut out);
            self.mcp.announced.insert(server);
        }
        self.emit(out);
    }

    async fn on_command(&mut self, command: Command) {
        match command {
            Command::StartTurn(input, reply) => {
                let _ = reply.send(self.start_turn(input).await);
            }
            Command::StartWake(input, reply) => {
                let _ = reply.send(self.start_wake(input));
            }
            Command::AwaitBackground(task_ids, awaited, reply) => {
                let _ = reply.send(Ok(self.await_background(&task_ids, awaited)));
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
            Command::ModelChanged(model) => {
                self.model = Some(model);
                // The window a result reported was the old model's.
                self.context_window = None;
            }
            Command::Control(request, reply) => {
                // Callers that gave up (a timeout) leave their entry behind.
                self.controls.retain(|_, waiting| !waiting.is_closed());
                match self.control_request_id(request).await {
                    Ok(id) => {
                        self.controls.insert(id, reply);
                    }
                    Err(error) => {
                        let _ = reply.send(Err(error));
                    }
                }
            }
        }
    }

    async fn start_turn(&mut self, input: TurnInput) -> Result<()> {
        if self.turn.is_some() {
            return Err(ProviderError::TurnInProgress);
        }
        // Unreadable attachments fail before the turn exists, so nothing is left half started.
        let content = message_content(&input.message).await?;
        // A wake Claude began before this message reached it replays into this turn; held
        // frames of no wake are dropped.
        let absorbed = self
            .wake
            .take()
            .filter(|wake| wake.requested)
            .map(|wake| wake.frames);
        self.reports.clear();
        let mut out = Vec::new();
        let turn = ActiveTurn::start(
            &input.provider_turn_id,
            &self.native_thread_id,
            self.model.clone(),
            self.context_window,
            Some(&input.message),
            &mut out,
        );
        self.turn = Some(turn);
        self.emit(out);
        for frame in absorbed.unwrap_or_default() {
            self.feed_turn(&frame);
        }
        self.announce_mcp_sign_ins();
        if self.mcp.watching {
            // A reply that never came must not stop the asking for good.
            self.mcp.status_request = None;
            self.request_mcp_status().await;
        }
        let uuid = uuid::Uuid::new_v4().to_string();
        self.write(user_message(content, &uuid, false)).await
    }

    /// The turn of a wake: replays what Claude already said in it; the rest arrives live.
    fn start_wake(&mut self, input: TurnInput) -> Result<()> {
        if self.turn.is_some() {
            return Err(ProviderError::TurnInProgress);
        }
        let mut out = Vec::new();
        let turn = ActiveTurn::start(
            &input.provider_turn_id,
            &self.native_thread_id,
            self.model.clone(),
            self.context_window,
            None,
            &mut out,
        );
        self.turn = Some(turn);
        self.emit(out);
        let frames = self.wake.take().map(|wake| wake.frames).unwrap_or_default();
        if frames.is_empty() {
            // The wake already went into a user turn: this one has nothing left to show.
            self.feed_turn(
                &json!({"type": "result", "subtype": "success", "num_turns": 0,
                "result": "", "origin": {"kind": "task-notification"}}),
            );
        }
        for frame in frames {
            self.feed_turn(&frame);
        }
        Ok(())
    }

    /// `t3_background_wait`: marks the running tasks among `task_ids`; returns them.
    fn await_background(&mut self, task_ids: &[String], awaited: bool) -> Vec<String> {
        let mut matched = Vec::new();
        for id in task_ids {
            if let Some(task) = self.background.iter_mut().find(|t| &t.task_id == id) {
                task.awaited = awaited;
                if !matched.contains(id) {
                    matched.push(id.clone());
                }
            }
        }
        if !matched.is_empty() {
            self.emit_background();
        }
        matched
    }

    fn emit_background(&self) {
        self.emit(vec![ProviderEvent::BackgroundTasksUpdated {
            tasks: self.background.clone(),
        }]);
    }

    /// Keeps the background roster (and tool names) up to date from any frame.
    fn observe(&mut self, frame: &Value) {
        let subtype = frame["subtype"].as_str().unwrap_or_default();
        match (frame["type"].as_str().unwrap_or_default(), subtype) {
            ("assistant", _) => {
                for block in frame["message"]["content"].as_array().into_iter().flatten() {
                    if let (Some("tool_use"), Some(id), Some(name)) = (
                        block["type"].as_str(),
                        block["id"].as_str(),
                        block["name"].as_str(),
                    ) {
                        self.tool_names.insert(id.to_owned(), name.to_owned());
                    }
                }
            }
            ("system", "init") => {
                // Recorded frames from older CLIs can omit the list.
                self.mcp.observe(&parse_statuses(&frame["mcp_servers"]));
            }
            ("system", "task_started") if frame["is_backgrounded"] == true => {
                let Some(task_id) = frame["task_id"].as_str() else {
                    return;
                };
                if self.background.iter().any(|t| t.task_id == task_id) {
                    return;
                }
                let tool_use_id = frame["tool_use_id"].as_str().map(String::from);
                self.background.push(BackgroundTask {
                    task_id: task_id.to_owned(),
                    kind: self.task_kind(frame["task_type"].as_str(), tool_use_id.as_deref()),
                    description: frame["description"].as_str().map(String::from),
                    tool_use_id,
                    awaited: false,
                });
                self.emit_background();
            }
            ("system", "task_notification") => {
                let task_id = frame["task_id"].as_str().unwrap_or_default();
                let running = self
                    .background
                    .iter()
                    .position(|t| t.task_id == task_id)
                    .map(|i| self.background.remove(i));
                let changed = running.is_some();
                let running = running.or_else(|| self.ended.remove(task_id));
                let known = running.is_some();
                let tool_use_id = frame["tool_use_id"].as_str();
                let report = BackgroundReport {
                    kind: running.as_ref().map_or_else(
                        || self.task_kind(frame["task_type"].as_str(), tool_use_id),
                        |t| t.kind,
                    ),
                    label: running.as_ref().and_then(|t| t.description.clone()),
                    outcome: match frame["status"].as_str() {
                        Some("completed") => NoticeOutcome::Completed,
                        Some("failed") => NoticeOutcome::Failed,
                        Some("stopped" | "killed") => NoticeOutcome::Cancelled,
                        _ => NoticeOutcome::Unknown,
                    },
                    exit_code: frame["summary"].as_str().and_then(exit_code),
                };
                // Only background work reports back; a subagent's own reports to it, not the
                // root (`CA:11593-11603`).
                if self.turn.is_none() && known && !self.subagents.is_nested(task_id) {
                    self.reports.push(report);
                }
                if changed {
                    self.emit_background();
                }
            }
            ("system", "background_tasks_changed") => {
                let listed: Vec<&str> = frame["tasks"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|t| t["task_id"].as_str())
                    .collect();
                let (kept, left): (Vec<_>, Vec<_>) = std::mem::take(&mut self.background)
                    .into_iter()
                    .partition(|t| listed.contains(&t.task_id.as_str()));
                self.background = kept;
                if !left.is_empty() {
                    for task in left {
                        self.ended.insert(task.task_id.clone(), task);
                    }
                    self.emit_background();
                }
            }
            _ => {}
        }
    }

    fn task_kind(&self, task_type: Option<&str>, tool_use_id: Option<&str>) -> BackgroundKind {
        let tool = tool_use_id.and_then(|id| self.tool_names.get(id));
        match task_type {
            _ if tool.is_some_and(|t| t == "Monitor") => BackgroundKind::Monitor,
            Some("local_bash") => BackgroundKind::Command,
            Some("local_agent" | "remote_agent") => BackgroundKind::Subagent,
            _ => BackgroundKind::BackgroundTask,
        }
    }

    /// A frame while no turn runs: Claude may be starting a turn of its own (a background
    /// task or monitor reported back). Its frames are held for the turn that will show them,
    /// which is asked for once a root frame proves the wake began (T3's `offerWakeContinuation`).
    fn on_idle_frame(&mut self, frame: Value) {
        let kind = frame["type"].as_str().unwrap_or_default();
        if !matches!(
            kind,
            "system" | "stream_event" | "assistant" | "user" | "result"
        ) {
            return;
        }
        let root = frame["parent_tool_use_id"].is_null();
        let requested = self.wake.as_ref().is_some_and(|wake| wake.requested);
        // Claude settles some notifications without a reply: nothing to show.
        if kind == "result" && root && !requested && empty_notification_result(&frame) {
            self.wake = None;
            self.reports.clear();
            return;
        }
        let starts = root
            && (matches!(kind, "stream_event" | "assistant" | "user" | "result")
                || frame["subtype"] == "init");
        let wake = self.wake.get_or_insert_with(WakeBuffer::default);
        // A background subagent can stream for a long time with no wake: keep only its latest
        // frames until one begins.
        if !wake.requested && wake.frames.len() >= MAX_IDLE_FRAMES {
            wake.frames.drain(..MAX_IDLE_FRAMES / 2);
        }
        wake.frames.push(frame);
        if !starts || wake.requested {
            return;
        }
        wake.requested = true;
        let detail = wake
            .frames
            .iter()
            .rev()
            .filter(|f| f["subtype"] == "task_notification")
            .filter_map(|f| f["summary"].as_str())
            .find(|s| !s.is_empty())
            .map(String::from);
        let notice = WakeNotice::from_reports(&std::mem::take(&mut self.reports));
        self.emit(vec![ProviderEvent::WakeRequested { notice, detail }]);
    }

    /// Shows a frame to the subagents; whether the conversation itself still sees it.
    fn feed_subagents(&mut self, frame: &Value, out: &mut Events) -> Route {
        let turn = self.turn.as_ref().map(|t| t.turn_id.as_str());
        self.subagents
            .on_frame(frame, turn, self.model.as_deref(), out)
    }

    /// Feeds a frame to the running turn, ending it on its terminal.
    fn feed_turn(&mut self, frame: &Value) {
        let mut out = Vec::new();
        if self.feed_subagents(frame, &mut out) == Route::Consumed {
            self.emit(out);
            return;
        }
        let terminal = self
            .turn
            .as_mut()
            .and_then(|t| t.on_message(frame, &mut out));
        if let Some(terminal) = terminal {
            if let Some(turn) = self.turn.take() {
                self.context_window = turn.context_window().or(self.context_window);
            }
            // A stopped turn stops the subagents it launched (`ORC:13248-13310`).
            if terminal.status == TurnStatus::Interrupted {
                self.subagents.end_turn(
                    &terminal.provider_turn_id,
                    ItemStatus::Interrupted,
                    &mut out,
                );
            }
            out.push(ProviderEvent::TurnTerminal(terminal));
        }
        self.emit(out);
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
        // A stop ends the subagents the turn launched at once (`ORC:13248-13310`), whatever
        // Claude does next.
        let mut out = Vec::new();
        self.subagents
            .end_turn(turn_id, ItemStatus::Interrupted, &mut out);
        self.emit(out);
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
                if let Some(turn) = self.turn.as_mut() {
                    turn.on_rate_limit(&frame["rate_limit_info"]);
                }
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
                self.observe(&frame);
                self.announce_mcp_sign_ins();
                // A server still `pending` when Claude starts settles later: ask once more then,
                // and again at the next turn (not on every frame).
                if self.mcp.watching && frame["subtype"] == "init" {
                    self.request_mcp_status().await;
                }
                if self.turn.is_none() {
                    // A background subagent keeps working between turns: its child thread
                    // fills in as it goes.
                    let mut out = Vec::new();
                    let route = self.feed_subagents(&frame, &mut out);
                    self.emit(out);
                    if route == Route::Parent {
                        self.on_idle_frame(frame);
                    }
                } else {
                    self.feed_turn(&frame);
                }
            }
        }
    }

    fn on_control_response(&mut self, response: &Value) {
        let request_id = response["request_id"].as_str().unwrap_or_default();
        if let Some(reply) = self.controls.remove(request_id) {
            let _ = reply.send(if response["subtype"] == "success" {
                Ok(response["response"].clone())
            } else {
                Err(ProviderError::Protocol(
                    response["error"]
                        .as_str()
                        .unwrap_or("control request failed")
                        .to_owned(),
                ))
            });
            return;
        }
        if self.mcp.status_request.as_deref() == Some(request_id) {
            self.mcp.status_request = None;
            if response["subtype"] == "success" {
                // One that is still pending is looked at again at the next turn.
                self.mcp
                    .observe(&parse_statuses(&response["response"]["mcpServers"]));
                self.announce_mcp_sign_ins();
            } else {
                self.mcp.watching = false;
            }
            return;
        }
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
        let mut out = Vec::new();
        // Subagents still running died with Claude: cancelled if their turn was stopped.
        let stopped = self.turn.as_ref().is_some_and(ActiveTurn::is_interrupted);
        let status = if stopped {
            ItemStatus::Cancelled
        } else {
            ItemStatus::Failed
        };
        self.subagents.end_all(status, &mut out);
        let Some(mut turn) = self.turn.take() else {
            self.emit(out);
            self.session_status(SessionStatus::Stopped, None);
            return;
        };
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

/// The empty result Claude settles a notification with when it has nothing to say
/// (`isClaudeEmptyTaskNotificationSuccess`).
fn empty_notification_result(result: &Value) -> bool {
    result["origin"]["kind"] == "task-notification"
        && result["subtype"] == "success"
        && result["is_error"] != true
        && result["num_turns"] == 0
        && result["result"].as_str().is_none_or(str::is_empty)
}

/// `… (exit code 2)` in a background command's notification summary.
pub(super) fn exit_code(summary: &str) -> Option<i64> {
    let rest = &summary[summary.rfind("(exit code ")? + "(exit code ".len()..];
    rest[..rest.find(')')?].trim().parse().ok()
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
