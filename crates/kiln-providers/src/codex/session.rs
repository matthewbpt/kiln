//! The per-thread Codex session: an actor over one native thread on the shared app-server.

mod cli;
mod relay;

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::io::AsyncReadExt as _;
use tokio::sync::{mpsc, oneshot};
use tokio::task::{JoinHandle, JoinSet};

use super::elicitation;
use super::mcp_sign_in;
use super::policy::{ThreadParams, thread_params, turn_policy, turn_start_params};
use super::reset::{is_sharing_cap_code, message_reset_at, usage_limit_reset_at};
use super::server::{AppServer, Routed};
use super::subagents::{self, Subagents};
use super::turn::{ActiveTurn, Events, RequestAction, RequestPolicy};
use crate::cli::{Reported, Step};
use crate::error::{ProviderError, Result};
use crate::events::{
    ApprovalDecision, FailureClass, ProviderEvent, ProviderFailure, ProviderSessionState,
    RequestKind, SessionStatus, SteerStatus, TurnStatus,
};
use crate::jsonrpc::CallError;
use crate::models::{ModelSelection, ProviderModel};
use crate::provider::{
    NativeThread, OpenSessionInput, ProviderSession, RuntimeMode, RuntimePolicy,
    RuntimeRequestResponse, SteerInput, TurnInput, TurnMessage,
};
pub(super) use cli::{arguments as cli_arguments, attach as attach_cli};

/// Session setup and turn start answer promptly; silence this long means a wedged app-server.
const REQUEST_DEADLINE: Duration = Duration::from_secs(120);
/// `readUsageLimitReset`: the terminal waits this long for the account's allowance.
const USAGE_READ_DEADLINE: Duration = Duration::from_secs(10);
/// Steering and stopping must not hold the session up for long: nothing else is handled
/// while the actor waits for the answer.
const CONTROL_DEADLINE: Duration = Duration::from_secs(20);

/// A reset from a stale snapshot (an exhausted window that already lifted) is no reset.
fn in_future(reset: Option<String>) -> Option<String> {
    reset.filter(|at| {
        at.parse::<chrono::DateTime<chrono::Utc>>()
            .is_ok_and(|at| at > chrono::Utc::now())
    })
}

pub(crate) struct CodexSession {
    server: Arc<AppServer>,
    native_thread_id: String,
    commands: mpsc::Sender<Command>,
    actor: JoinHandle<()>,
}

enum Command {
    StartTurn(TurnInput, oneshot::Sender<Result<()>>),
    Steer(SteerInput, oneshot::Sender<Result<()>>),
    Interrupt(String, oneshot::Sender<Result<()>>),
    Respond(RuntimeRequestResponse, oneshot::Sender<Result<()>>),
    ApplyPolicy(RuntimePolicy, oneshot::Sender<Result<()>>),
    ApplyModel(ModelSelection, oneshot::Sender<Result<()>>),
    /// From a conversation that Codex's CLI holds.
    Cli(cli::CliCommand),
}

/// Who hears what happens in the thread.
enum Sink {
    Chat(mpsc::UnboundedSender<ProviderEvent>),
    Cli(mpsc::UnboundedSender<Reported>),
}

impl Sink {
    fn send(&self, event: ProviderEvent) {
        match self {
            Sink::Chat(events) => {
                let _ = events.send(event);
            }
            Sink::Cli(_) => match event {
                // The recorder keeps the session, and nobody is to be woken: the CLI decides.
                ProviderEvent::SessionUpdated { .. } | ProviderEvent::CodexSubagentWake { .. } => {}
                event => self.report(Reported {
                    step: Step::Event(Box::new(event)),
                    recorded: None,
                }),
            },
        }
    }

    fn report(&self, reported: Reported) {
        if let Sink::Cli(steps) = self {
            let _ = steps.send(reported);
        }
    }
}

impl CodexSession {
    /// `thread/start`s or `thread/resume`s the native thread and starts its actor.
    pub async fn open(
        server: Arc<AppServer>,
        input: &OpenSessionInput,
        events: mpsc::UnboundedSender<ProviderEvent>,
    ) -> Result<Self> {
        let cwd = input.cwd.to_string_lossy().into_owned();
        let stdio_mcp_servers = read_stdio_mcp_servers(&server, &cwd).await;
        let mut params = thread_params(&ThreadParams {
            thread_id: &input.thread_id,
            cwd: &cwd,
            model: &input.model_selection.model,
            mcp: input.mcp.as_ref(),
            stdio_mcp_servers: &stdio_mcp_servers,
        });
        let (method, response_key) = match &input.native_thread {
            NativeThread::Start(_) => ("thread/start", "thread"),
            NativeThread::Resume(id) => {
                server.prepare(id);
                params["threadId"] = json!(id);
                // The history is already on the provider's side; the client rebuilds from events.
                params["excludeTurns"] = json!(true);
                ("thread/resume", "thread")
            }
            NativeThread::Fork {
                source, through, ..
            } => {
                params["threadId"] = json!(source);
                params["excludeTurns"] = json!(true);
                // Inclusive, and its turn must be over.
                params["lastTurnId"] = json!(through);
                ("thread/fork", "thread")
            }
        };
        let response = match call(&server, method, params.clone()).await {
            // An archived conversation can be branched once it is out of the archive.
            Err(error) if method == "thread/fork" && error.to_string().contains("archived") => {
                let unarchive = json!({"threadId": params["threadId"]});
                call(&server, "thread/unarchive", unarchive).await?;
                call(&server, method, params).await?
            }
            response => response?,
        };
        let native_thread_id = response[response_key]["id"]
            .as_str()
            .ok_or_else(|| ProviderError::Protocol(format!("{method} returned no thread id")))?
            .to_string();
        let routed = server.register(&native_thread_id);

        let actor = Actor {
            server: server.clone(),
            native_thread_id: native_thread_id.clone(),
            cwd,
            model_selection: input.model_selection.clone(),
            runtime_policy: input.runtime_policy,
            additional_directories: input.additional_directories.clone(),
            instructions: input.append_system_prompt.clone(),
            title: input.title.clone(),
            events: Sink::Chat(events),
            cli: None,
            turn: None,
            turn_usage: Default::default(),
            subagents: Subagents::default(),
            model_reads: JoinSet::new(),
            late_interrupts: JoinSet::new(),
            unreset_limit: None,
            allowance: Vec::new(),
            mcp_notices: McpNotices::default(),
        };
        actor.session_status(SessionStatus::Ready, None);
        let (commands, command_rx) = mpsc::channel(16);
        let actor = tokio::spawn(actor.run(command_rx, routed));
        Ok(Self {
            server,
            native_thread_id,
            commands,
            actor,
        })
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

#[async_trait]
impl ProviderSession for CodexSession {
    fn native_thread_id(&self) -> &str {
        &self.native_thread_id
    }

    fn models(&self) -> Vec<ProviderModel> {
        // Codex only lists models on request (`CodexInstance::list_models`).
        Vec::new()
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

    async fn apply_model_selection(&self, selection: ModelSelection) -> Result<()> {
        // `turn/start` names the model and its options each time.
        self.call(|tx| Command::ApplyModel(selection, tx)).await
    }

    async fn mcp_sign_in_start(&self, server: &str) -> Result<Option<String>> {
        mcp_sign_in::start(&self.server, &self.native_thread_id, server).await
    }

    async fn mcp_sign_in_complete(&self, server: &str, callback_url: &str) -> Result<()> {
        mcp_sign_in::complete(&self.server, &self.native_thread_id, server, callback_url).await
    }

    async fn mcp_sign_in_reconnect(&self, server: &str) -> Result<()> {
        mcp_sign_in::reconnect(&self.server, server).await
    }

    async fn close(self: Box<Self>) {
        let Self {
            commands, actor, ..
        } = *self;
        drop(commands);
        let _ = actor.await;
    }
}

/// A request that must answer within [`REQUEST_DEADLINE`], with failures as provider errors.
async fn call(server: &AppServer, method: &str, params: Value) -> Result<Value> {
    server
        .peer
        .request_with_timeout(method, params, REQUEST_DEADLINE)
        .await
        .map_err(|error| call_error(method, error, server))
}

fn call_error(method: &str, error: CallError, server: &AppServer) -> ProviderError {
    match error {
        CallError::Rpc(error) => ProviderError::Protocol(error.message),
        CallError::Timeout => {
            ProviderError::Protocol(format!("Codex app-server did not answer {method}"))
        }
        CallError::Closed => ProviderError::Spawn(
            server
                .peer
                .diagnostics()
                .unwrap_or_else(|| "codex app-server exited".into()),
        ),
    }
}

/// Names of the user's stdio MCP servers; Codex starts them per thread, so each needs the
/// thread id in its own env. A failed read just means none.
async fn read_stdio_mcp_servers(server: &AppServer, cwd: &str) -> Vec<String> {
    let config = read_config(server, cwd).await;
    config["config"]["mcp_servers"]
        .as_object()
        .map(|servers| {
            servers
                .iter()
                // Codex splits config override keys on every dot.
                .filter(|(name, server)| !name.contains('.') && server["command"].is_string())
                .map(|(name, _)| name.clone())
                .collect()
        })
        .unwrap_or_default()
}

async fn read_config(server: &AppServer, cwd: &str) -> Value {
    match call(
        server,
        "config/read",
        json!({"cwd": cwd, "includeLayers": false}),
    )
    .await
    {
        Ok(config) => config,
        Err(error) => {
            tracing::debug!(%error, "Codex config read failed");
            Value::Null
        }
    }
}

struct Actor {
    server: Arc<AppServer>,
    /// The provider turn that last failed on a usage limit whose reset is still unknown.
    unreset_limit: Option<String>,
    native_thread_id: String,
    cwd: String,
    model_selection: ModelSelection,
    runtime_policy: RuntimePolicy,
    additional_directories: Vec<std::path::PathBuf>,
    /// T3's runtime instructions, sent with the first turn.
    instructions: Option<String>,
    /// The thread name, applied once before the first turn.
    title: Option<String>,
    events: Sink,
    /// The conversation is one that Codex's CLI holds.
    cli: Option<cli::Following>,
    turn: Option<ActiveTurn>,
    turn_usage: super::usage::TurnUsage,
    subagents: Subagents,
    model_reads: JoinSet<(String, Option<ChildModel>)>,
    late_interrupts: JoinSet<()>,
    /// Request kinds the user approved "for the session".
    allowance: Vec<RequestKind>,
    mcp_notices: McpNotices,
}

/// MCP servers that failed to start for want of a sign-in, and which the thread was told about.
#[derive(Default)]
struct McpNotices {
    /// Failures waiting for a turn to show them in, by server name.
    pending: std::collections::BTreeMap<String, String>,
    /// What each server's last notice said, so the same failure is not told twice.
    shown: std::collections::HashMap<String, String>,
}

impl McpNotices {
    /// `mcpServer/startupStatus/updated`. Codex reports a server's startup on thread start,
    /// usually before any turn exists.
    fn observe(&mut self, params: &Value) {
        let Some(name) = params["name"].as_str() else {
            return;
        };
        let status = params["status"].as_str().unwrap_or_default();
        if status == "failed" && mcp_sign_in::startup_needs_sign_in(params) {
            let message = params["error"]
                .as_str()
                .map(str::trim)
                .filter(|error| !error.is_empty())
                .map_or_else(
                    || format!("MCP server {name} failed to start."),
                    str::to_owned,
                );
            self.pending.insert(name.to_owned(), message);
            return;
        }
        self.pending.remove(name);
        if status == "ready" {
            self.shown.remove(name);
        }
    }

    /// The notices not yet shown, as `(server, message)`.
    fn take_unshown(&mut self) -> Vec<(String, String)> {
        let pending = std::mem::take(&mut self.pending);
        let mut unshown = Vec::new();
        for (name, message) in pending {
            if self.shown.get(&name) != Some(&message) {
                self.shown.insert(name.clone(), message.clone());
                unshown.push((name, message));
            }
        }
        unshown
    }
}

impl Actor {
    async fn run(
        mut self,
        mut commands: mpsc::Receiver<Command>,
        mut routed: mpsc::UnboundedReceiver<Routed>,
    ) {
        loop {
            tokio::select! {
                result = self.model_reads.join_next(), if !self.model_reads.is_empty() => {
                    let mut out = Vec::new();
                    if let Some(Ok((id, Some(reply)))) = result
                        && let Some(child) = self.subagents.children.get_mut(&id)
                        && child.report.model.is_none()
                    {
                        child.model(
                            Some(&reply.model),
                            reply.effort.as_deref().map(Some),
                            &mut out,
                        );
                    }
                    self.emit(out);
                },
                _ = self.late_interrupts.join_next(), if !self.late_interrupts.is_empty() => {},
                command = commands.recv() => match command {
                    Some(command) => self.on_command(command).await,
                    // The session handle was closed.
                    None => {
                        routed.close();
                        self.server.unregister(&self.native_thread_id);
                        while let Some(message) = routed.recv().await {
                            if let Routed::Request { id, method, .. } = message
                                && method == elicitation::METHOD
                            {
                                tracing::warn!("cancelled an MCP elicitation while closing a Codex session");
                                let _ = self.server.peer.respond(id, elicitation::cancel()).await;
                            }
                        }
                        self.on_closed().await;
                        if self.cli.is_some() {
                            // It closes with that, so that the next launch can configure it.
                            let params = json!({"threadId": self.native_thread_id});
                            if let Err(error) =
                                self.control_call("thread/unsubscribe", params).await
                            {
                                tracing::debug!(%error, "could not let go of a Codex thread");
                            }
                        }
                        return;
                    }
                },
                message = routed.recv() => match message {
                    Some(Routed::Closed) | None => {
                        self.on_exit();
                        return;
                    }
                    Some(message) => self.on_routed(message).await,
                },
            }
        }
    }

    /// The session handle was closed: stop a turn still running, so Codex does not keep
    /// working (and the orchestrator still gets its terminal).
    async fn on_closed(&mut self) {
        let root = self.turn.as_ref().map(|turn| turn.native_turn_id.clone());
        if let Err(error) = self.interrupt_lineage(root.as_deref(), None).await {
            tracing::debug!(%error, "could not interrupt the turn of a closing session");
        }
        self.finish_children(None, crate::events::ItemStatus::Interrupted);
        if let Some(mut turn) = self.turn.take() {
            let mut out = Vec::new();
            let terminal = turn.on_close(&mut out);
            out.push(ProviderEvent::TurnTerminal(terminal));
            self.emit(out);
        }
        self.never_began(TurnStatus::Interrupted, None);
        self.session_status(SessionStatus::Stopped, None);
    }

    fn emit(&self, events: Events) {
        for event in events {
            self.events.send(event);
        }
    }

    fn session_status(&self, status: SessionStatus, last_error: Option<String>) {
        self.emit(vec![ProviderEvent::SessionUpdated {
            session: ProviderSessionState {
                status,
                native_thread_id: self.native_thread_id.clone(),
                cwd: self.cwd.clone(),
                model: Some(self.model_selection.model.clone()).filter(|m| !m.is_empty()),
                startup_phase: None,
                last_error,
            },
        }]);
    }

    async fn call(&self, method: &str, params: Value) -> Result<Value> {
        call(&self.server, method, params).await
    }

    async fn control_call(&self, method: &str, params: Value) -> Result<Value> {
        self.server
            .peer
            .request_with_timeout(method, params, CONTROL_DEADLINE)
            .await
            .map_err(|error| call_error(method, error, &self.server))
    }

    async fn on_command(&mut self, command: Command) {
        match command {
            Command::StartTurn(input, reply) => {
                self.unreset_limit = None;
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
            Command::ApplyModel(selection, reply) => {
                self.model_selection = selection;
                let _ = reply.send(Ok(()));
            }
            Command::ApplyPolicy(policy, reply) => {
                self.runtime_policy = policy;
                let _ = reply.send(Ok(()));
            }
            Command::Cli(command) => self.on_cli(command),
        }
    }

    async fn start_turn(&mut self, input: TurnInput) -> Result<()> {
        if self.turn.is_some() {
            return Err(ProviderError::TurnInProgress);
        }
        if let Some(title) = self.title.take() {
            let params = json!({"threadId": self.native_thread_id, "name": title});
            if let Err(error) = self.call("thread/name/set", params).await {
                tracing::debug!(%error, "could not name the Codex thread");
            }
        }
        let config = read_config(&self.server, &self.cwd).await;
        let summary = config["config"]["model_reasoning_summary"].as_str();
        let policy = turn_policy(
            self.runtime_policy.runtime_mode,
            &self.additional_directories,
        );
        let input_items = codex_input(&input.message).await?;
        let mut params = turn_start_params(
            &self.native_thread_id,
            &input.message.text,
            &self.cwd,
            &self.model_selection,
            &policy,
            self.runtime_policy.interaction_mode,
            summary,
            self.instructions.as_deref(),
        );
        params["input"] = input_items;
        let response = self.call("turn/start", params).await?;
        let native_turn_id = response["turn"]["id"]
            .as_str()
            .ok_or_else(|| ProviderError::Protocol("turn/start returned no turn id".into()))?;
        // Sent with the first turn only; Codex keeps it for the thread.
        self.instructions = None;
        self.turn_usage.start();
        self.server
            .set_active_turn(&self.native_thread_id, Some(native_turn_id));
        let mut out = Vec::new();
        self.turn = Some(ActiveTurn::start(
            &input.provider_turn_id,
            native_turn_id,
            &self.native_thread_id,
            self.runtime_policy.runtime_mode,
            &input.message,
            &mut out,
        ));
        self.announce_mcp_sign_ins(&mut out);
        self.emit(out);
        Ok(())
    }

    /// Shows the turn the sign-ins its MCP servers wait for.
    fn announce_mcp_sign_ins(&mut self, out: &mut Vec<ProviderEvent>) {
        if self.cli.is_some() {
            // The CLI says so itself, and Kiln signs in for sessions of its own.
            return;
        }
        let Some(turn) = self.turn.as_mut() else {
            return;
        };
        for (server, message) in self.mcp_notices.take_unshown() {
            turn.announce_mcp_sign_in(&server, &message, out);
        }
    }

    fn active_turn(&mut self, turn_id: &str) -> Result<&mut ActiveTurn> {
        self.turn
            .as_mut()
            .filter(|t| t.turn_id == turn_id)
            .ok_or_else(|| ProviderError::NoActiveTurn(turn_id.to_string()))
    }

    async fn steer(&mut self, input: SteerInput) -> Result<()> {
        let input_items = codex_input(&input.message).await?;
        let native_turn_id = self
            .active_turn(&input.provider_turn_id)?
            .native_turn_id
            .clone();
        let mut out = Vec::new();
        self.active_turn(&input.provider_turn_id)?
            .steer_sent(&input.message, &mut out);
        self.emit(out);
        let params = json!({
            "threadId": self.native_thread_id,
            "expectedTurnId": native_turn_id,
            "input": input_items,
        });
        let outcome = self.control_call("turn/steer", params).await;
        // The turn may have ended while the call was in flight; the steer still settles.
        let status = if outcome.is_ok() {
            SteerStatus::Completed
        } else {
            SteerStatus::Cancelled
        };
        self.emit(vec![ProviderEvent::SteerUpdated {
            provider_turn_id: input.provider_turn_id.clone(),
            message_id: input.message.message_id.clone(),
            status,
        }]);
        outcome.map(|_| ())
    }

    async fn interrupt(&mut self, turn_id: &str) -> Result<()> {
        let native_turn_id = self.active_turn(turn_id)?.native_turn_id.clone();
        self.subagents
            .non_completed_turns
            .insert(turn_id.into(), TurnStatus::Interrupted);
        self.interrupt_lineage(Some(&native_turn_id), Some(turn_id))
            .await?;
        let processes = match self.turn.as_mut() {
            Some(turn) => {
                turn.mark_interrupted();
                turn.running_processes()
            }
            None => Vec::new(),
        };
        // Stopping the turn leaves its commands running; end them too.
        for process in processes {
            let params = json!({"threadId": self.native_thread_id, "processId": process});
            if let Err(error) = self
                .call("thread/backgroundTerminals/terminate", params)
                .await
            {
                tracing::debug!(%error, process, "could not end a background terminal");
            }
        }
        Ok(())
    }

    /// Queue the whole lineage before waiting for acknowledgements under one deadline.
    async fn interrupt_lineage(
        &mut self,
        root_native: Option<&str>,
        root_turn_id: Option<&str>,
    ) -> Result<()> {
        let peer = &self.server.peer;
        let deadline = tokio::time::Instant::now() + CONTROL_DEADLINE;
        let mut targets = Vec::new();
        if let Some(native) = root_native {
            targets.push((true, self.native_thread_id.clone(), native.to_owned()));
        }
        for (thread, child) in &mut self.subagents.children {
            if root_turn_id.is_none_or(|id| child.ancestors.iter().any(|ancestor| ancestor == id))
                && let Some(turn) = child.active.as_mut()
            {
                turn.mark_interrupted();
                targets.push((false, thread.clone(), turn.native_turn_id.clone()));
            }
        }
        let mut calls = Vec::with_capacity(targets.len());
        for (root, thread, turn) in targets {
            let params = json!({"threadId": thread, "turnId": turn});
            let call =
                tokio::time::timeout_at(deadline, peer.request_deferred("turn/interrupt", params))
                    .await
                    .unwrap_or(Err(CallError::Timeout));
            calls.push((root, thread, turn, call));
        }
        let mut root_result = Ok(());
        for (root, thread, turn, call) in calls {
            let result = match call {
                Ok(pending) => tokio::time::timeout_at(deadline, pending)
                    .await
                    .unwrap_or(Err(CallError::Timeout)),
                Err(error) => Err(error),
            };
            if let Err(error) = result {
                if root {
                    root_result = Err(call_error("turn/interrupt", error, &self.server));
                } else {
                    tracing::debug!(%error, thread, turn, "could not interrupt a Codex child");
                }
            }
        }
        root_result
    }

    fn finish_children(&mut self, root_turn_id: Option<&str>, fallback: crate::events::ItemStatus) {
        use crate::events::ItemStatus;
        let mut out = Vec::new();
        let children: Vec<_> = self.subagents.children.keys().cloned().collect();
        for id in children {
            let Some(child) = self.subagents.children.get(&id) else {
                continue;
            };
            if root_turn_id.is_some_and(|id| !child.ancestors.iter().any(|ancestor| ancestor == id))
            {
                continue;
            }
            let status = if self.subagents.interrupted(&child.ancestors) {
                ItemStatus::Interrupted
            } else {
                fallback
            };
            let owner = self.subagents.request_owner(&id);
            let mut child_events = Vec::new();
            self.subagents
                .children
                .get_mut(&id)
                .expect("known child")
                .finish(status, &mut child_events);
            wrap_child_requests(owner.as_ref(), &mut child_events);
            out.extend(child_events);
        }
        if !self.subagents.children.is_empty() {
            out.push(self.subagents.background());
        }
        self.emit(out);
    }

    async fn respond(&mut self, response: RuntimeRequestResponse) -> Result<()> {
        let mut out = Vec::new();
        let request_id = &response.request_id;
        let (rpc_id, result, kind) = if let Some(turn) = self
            .turn
            .as_mut()
            .filter(|turn| turn.has_request(request_id))
        {
            turn.respond(&response, &mut out)?
        } else {
            let child_id = self
                .subagents
                .children
                .iter()
                .find(|(_, child)| {
                    child
                        .active
                        .as_ref()
                        .is_some_and(|turn| turn.has_request(request_id))
                })
                .map(|(id, _)| id.clone())
                .ok_or_else(|| ProviderError::UnknownRuntimeRequest(request_id.clone()))?;
            let owner = self.subagents.request_owner(&child_id);
            let child = self
                .subagents
                .children
                .get_mut(&child_id)
                .expect("matched a child");
            let result = child
                .active
                .as_mut()
                .expect("matched an active request")
                .respond(&response, &mut out)?;
            wrap_child_requests(owner.as_ref(), &mut out);
            result
        };
        self.emit(out);
        // "For the session" approvals stand for later requests of the same kind.
        if matches!(
            response.decision,
            Some(ApprovalDecision::AcceptForSession | ApprovalDecision::AcceptAlways)
        ) && kind != RequestKind::McpElicitation
            && !self.allowance.contains(&kind)
        {
            self.allowance.push(kind);
        }
        self.server
            .peer
            .respond(rpc_id, result)
            .await
            .map_err(|_| ProviderError::SessionClosed)
    }

    async fn on_routed(&mut self, message: Routed) {
        match message {
            Routed::Notification { method, params } => {
                let mut out = Vec::new();
                if method == "mcpServer/startupStatus/updated" {
                    self.mcp_notices.observe(&params);
                    self.announce_mcp_sign_ins(&mut out);
                    self.emit(out);
                    return;
                }
                let of_child = params["threadId"]
                    .as_str()
                    .is_some_and(|id| id != self.native_thread_id);
                if !of_child {
                    self.follow(&method, &params);
                }
                let settled = self.cli.is_some() && method == "serverRequest/resolved";
                self.on_subagent_notification(&method, &params, &mut out);
                if of_child {
                    if settled {
                        self.settled_elsewhere(out);
                    } else {
                        self.emit(out);
                    }
                    return;
                }
                self.turn_usage.notify(
                    &method,
                    &params,
                    self.turn.as_ref().map(|turn| turn.native_turn_id.as_str()),
                );
                let terminal = self
                    .turn
                    .as_mut()
                    .and_then(|turn| turn.on_notification(&method, &params, &mut out));
                if settled {
                    self.settled_elsewhere(out);
                    return;
                }
                if let Some(mut terminal) = terminal {
                    if let Some(failure) = terminal.failure.as_mut()
                        && failure.class == FailureClass::UsageLimit
                        && failure.reset_at.is_none()
                    {
                        failure.reset_at = self.usage_limit_reset(failure).await;
                    }
                    self.unreset_limit = terminal
                        .failure
                        .as_ref()
                        .filter(|f| f.class == FailureClass::UsageLimit && f.reset_at.is_none())
                        .filter(|f| !is_sharing_cap_code(f.code.as_deref()))
                        .map(|_| terminal.provider_turn_id.clone());
                    if terminal.status != TurnStatus::Completed {
                        self.subagents
                            .non_completed_turns
                            .insert(terminal.provider_turn_id.clone(), terminal.status);
                    }
                    if terminal.status == TurnStatus::Interrupted {
                        self.finish_children(
                            Some(&terminal.provider_turn_id),
                            crate::events::ItemStatus::Interrupted,
                        );
                    }
                    let mut model = None;
                    if let Some(mut turn) = self.turn.take() {
                        model = self.turn_usage.reported_model(&turn.native_turn_id, None);
                        if model.is_some() {
                            turn.ran_on(model.clone());
                            out.push(ProviderEvent::TurnUpdated {
                                turn: turn.provider_turn(terminal.status),
                            });
                        }
                    }
                    self.server.set_active_turn(&self.native_thread_id, None);
                    out.push(ProviderEvent::TurnTokenUsageUpdated {
                        provider_turn_id: terminal.provider_turn_id.clone(),
                        usage: self.turn_usage.complete(terminal.status, model.as_deref()),
                    });
                    out.push(ProviderEvent::TurnTerminal(terminal));
                }
                self.emit(out);
            }
            Routed::Request { id, method, params } => self.on_request(id, &method, &params).await,
            Routed::Usage(windows) => {
                if !windows.is_empty() {
                    self.events
                        .send(ProviderEvent::UsageLimitsUpdated { windows });
                }
                // A run's first request can 429 before Codex pushes its allowance; the reset
                // arrives in a later update (`limitedTurnItems` backfill).
                if let Some(reset_at) = self.unreset_limit.as_ref().and_then(|_| {
                    in_future(usage_limit_reset_at(self.server.rate_limits().as_ref()))
                }) && let Some(provider_turn_id) = self.unreset_limit.take()
                {
                    self.events.send(ProviderEvent::UsageLimitResetKnown {
                        provider_turn_id,
                        reset_at,
                    });
                }
            }
            Routed::Closed => {}
        }
    }

    fn on_subagent_notification(&mut self, method: &str, params: &Value, out: &mut Events) {
        let Some(thread) = params["threadId"].as_str() else {
            return;
        };
        let before = out.len();
        let registered = self.subagents.observe_spawn(
            method,
            params,
            &self.native_thread_id,
            self.turn.as_ref(),
            out,
        );
        if !registered.is_empty() {
            if let Some(parent) = self.subagents.children.get_mut(thread) {
                parent.usage.has_subagents = true;
            } else {
                self.turn_usage.has_subagents = true;
            }
        }
        for id in registered {
            if self.subagents.children[&id].report.model.is_none() {
                let peer = self.server.peer.clone();
                self.model_reads.spawn(async move {
                    let model = read_child_model(&peer, &id).await;
                    (id, model)
                });
            }
        }
        self.subagents.observe_status(method, params, out);
        let parent_native = self
            .subagents
            .children
            .get(thread)
            .and_then(|child| child.report.parent_native_thread_id.clone());
        let active_ancestors = self
            .subagents
            .active_ancestors(parent_native.as_deref(), self.turn.as_ref());
        let request_owner = self.subagents.request_owner(thread);
        if let Some(child) = self.subagents.children.get_mut(thread) {
            child.usage.notify(
                method,
                params,
                child
                    .active
                    .as_ref()
                    .map(|turn| turn.native_turn_id.as_str()),
            );
            let start = out.len();
            match method {
                "turn/started" => {
                    if let Some(native) = params["turn"]["id"].as_str()
                        && child.see_turn(native)
                    {
                        let ancestors = active_ancestors
                            .filter(|_| child.report.turn_ordinal > 0)
                            .unwrap_or_else(|| child.ancestors.clone());
                        if ancestors
                            .iter()
                            .any(|id| self.subagents.non_completed_turns.contains_key(id))
                        {
                            let peer = self.server.peer.clone();
                            let params = json!({"threadId": thread, "turnId": native});
                            self.late_interrupts.spawn(async move {
                                if let Err(error) = peer.request_with_timeout(
                                    "turn/interrupt", params, std::time::Duration::from_secs(10),
                                ).await {
                                    tracing::warn!(%error, "could not interrupt a late Codex child turn");
                                }
                            });
                            let mut settled = Vec::new();
                            child.finish(crate::events::ItemStatus::Interrupted, &mut settled);
                            wrap_child_requests(request_owner.as_ref(), &mut settled);
                            out.extend(settled);
                        } else {
                            child.start(native, ancestors, out);
                        }
                    }
                }
                "thread/settings/updated" => child.model(
                    params["threadSettings"]["model"].as_str(),
                    params["threadSettings"].get("effort").map(Value::as_str),
                    out,
                ),
                _ => {
                    if method == "model/rerouted" {
                        child.model(params["toModel"].as_str(), None, out);
                    }
                    let ended = child.notify(method, params, out);
                    let mut events = out.split_off(start);
                    wrap_child_requests(request_owner.as_ref(), &mut events);
                    out.extend(events);
                    if method == "turn/completed" && child.active.is_none() {
                        self.server.set_active_turn(thread, None);
                    }
                    if let Some((native_turn, status)) = ended {
                        if status != TurnStatus::Completed {
                            self.subagents
                                .non_completed_turns
                                .insert(native_turn, status);
                        }
                        if parent_native.is_none()
                            && self.turn.is_none()
                            && !self
                                .subagents
                                .non_completed_turns
                                .contains_key(&child.report.parent_provider_turn_id)
                            && matches!(
                                child.report.status,
                                crate::events::ItemStatus::Completed
                                    | crate::events::ItemStatus::Failed
                            )
                        {
                            out.push(ProviderEvent::CodexSubagentWake {
                                subagent: Box::new(child.report.clone()),
                            });
                        }
                    }
                }
            }
        }
        if out[before..]
            .iter()
            .any(|event| matches!(event, ProviderEvent::CodexSubagentUpdated { .. }))
        {
            out.push(self.subagents.background());
        }
    }

    /// When the limit behind a usage-limit failure lifts (`failureResetAt` + `readUsageLimitReset`):
    /// the pushed snapshot, else a fresh read (a run's first request can 429 before Codex pushes
    /// one), else the reset time in the failure text.
    async fn usage_limit_reset(&self, failure: &ProviderFailure) -> Option<String> {
        if is_sharing_cap_code(failure.code.as_deref()) {
            return None;
        }
        let failed_at = chrono::Utc::now();
        let snapshot_reset = || in_future(usage_limit_reset_at(self.server.rate_limits().as_ref()));
        if let Some(reset) = snapshot_reset() {
            return Some(reset);
        }
        if let Err(error) = self.server.read_rate_limits(USAGE_READ_DEADLINE).await {
            tracing::warn!(%error, "could not read the usage limit's reset");
        }
        snapshot_reset().or_else(|| {
            in_future(message_reset_at(
                &failure.message,
                failed_at,
                &self.server.zone,
            ))
        })
    }

    async fn on_request(&mut self, id: Value, method: &str, params: &Value) {
        let mut out = Vec::new();
        if params["threadId"].as_str() == Some(&self.native_thread_id) {
            self.report_turn(None);
        }
        if method == elicitation::METHOD {
            let result = self.on_elicitation(&id, params, &mut out);
            self.emit_request(&id, out);
            // One Kiln can't show is still the CLI's to answer.
            let result = result.filter(|r| self.cli.is_none() || *r != elicitation::cancel());
            if let Some(result) = result {
                let _ = self.server.peer.respond(id, result).await;
            }
            return;
        }

        let full_access = self.runtime_policy.runtime_mode == RuntimeMode::FullAccess;
        let thread = params["threadId"].as_str().unwrap_or_default();
        let owner = self.subagents.request_owner(thread);
        let child_stopped = self
            .subagents
            .children
            .get(thread)
            .is_some_and(|child| self.subagents.interrupted(&child.ancestors));
        let child = self.subagents.children.get_mut(thread);
        let root = self.turn.as_mut();
        let action = if let Some(child) = child {
            match child.active.as_mut() {
                Some(turn)
                    if !child_stopped
                        && params["turnId"].as_str() == Some(&turn.native_turn_id) =>
                {
                    let mut policy = RequestPolicy {
                        full_access: full_access && turn.runtime_mode == RuntimeMode::FullAccess,
                        allowance: &mut self.allowance,
                    };
                    let action = turn.on_request(&id, method, params, &mut policy, &mut out);
                    wrap_child_requests(owner.as_ref(), &mut out);
                    action
                }
                _ => RequestAction::Unsupported,
            }
        } else {
            match root {
                Some(turn) if params["turnId"].as_str() == Some(&turn.native_turn_id) => {
                    let mut policy = RequestPolicy {
                        full_access,
                        allowance: &mut self.allowance,
                    };
                    turn.on_request(&id, method, params, &mut policy, &mut out)
                }
                _ => RequestAction::Unsupported,
            }
        };
        self.emit_request(&id, out);
        let peer = &self.server.peer;
        let _ = match action {
            RequestAction::Reply(result) => peer.respond(id, result).await,
            RequestAction::Wait => Ok(()),
            RequestAction::Unsupported if self.cli.is_some() => Ok(()),
            RequestAction::Unsupported => {
                tracing::debug!(method, "refusing an unsupported Codex request");
                peer.respond_error(id, -32601, "T3 Code does not handle this request.")
                    .await
            }
        };
    }

    /// Emits what Codex's request `rpc_id` gave rise to.
    fn emit_request(&self, rpc_id: &Value, events: Events) {
        if let Some(cli) = &self.cli {
            cli.answers.asked(rpc_id, &events);
        }
        self.emit(events);
    }

    /// An elicitation either returns an MCP result or opens a request for the person.
    fn on_elicitation(&mut self, id: &Value, params: &Value, out: &mut Events) -> Option<Value> {
        let server_name = &params["serverName"];
        let acceptance = elicitation::Elicitation::parse(params).and_then(|elicitation| {
            let result = elicitation.response(ApprovalDecision::Accept);
            (result["action"] == "accept").then_some((elicitation, result))
        });
        let Some((elicitation, result)) = acceptance else {
            tracing::warn!(%server_name, mode = %params["mode"], "cancelled an unsupported MCP elicitation");
            return Some(elicitation::cancel());
        };
        let named = params["turnId"].as_str();
        let thread = params["threadId"].as_str();
        let child_id = self.subagents.children.iter().find_map(|(id, child)| {
            child
                .active
                .as_ref()
                .filter(|turn| {
                    named.map_or(thread == Some(&turn.native_thread_id), |id| {
                        id == turn.native_turn_id
                    })
                })
                .map(|_| id.clone())
        });
        let owner = child_id
            .as_deref()
            .and_then(|id| self.subagents.request_owner(id));
        let turn = match child_id {
            Some(id) => {
                let stopped = self
                    .subagents
                    .children
                    .get(&id)
                    .is_some_and(|child| self.subagents.interrupted(&child.ancestors));
                self.subagents
                    .children
                    .get_mut(&id)
                    .filter(|_| !stopped)
                    .and_then(|child| child.active.as_mut())
            }
            None => self.turn.as_mut().filter(|turn| {
                named.map_or(thread == Some(&self.native_thread_id), |id| {
                    id == turn.native_turn_id
                })
            }),
        };
        let Some(turn) = turn else {
            tracing::warn!(%server_name, "cancelled an MCP elicitation without an active Codex turn");
            return Some(elicitation::cancel());
        };
        if turn.runtime_mode == RuntimeMode::FullAccess {
            return Some(result);
        }
        turn.open_elicitation(id, params, elicitation, out);
        wrap_child_requests(owner.as_ref(), out);
        None
    }

    fn on_exit(&mut self) {
        self.finish_children(None, crate::events::ItemStatus::Cancelled);
        let diagnostics = self.server.peer.diagnostics();
        let why = diagnostics.clone();
        let why = why.unwrap_or_else(|| "Codex's app-server exited before the turn began.".into());
        self.never_began(TurnStatus::Failed, Some(why));
        let Some(mut turn) = self.turn.take() else {
            self.session_status(SessionStatus::Stopped, None);
            return;
        };
        let mut out = Vec::new();
        let terminal = turn.on_exit(diagnostics, &mut out);
        let failure = terminal.failure.clone();
        out.push(ProviderEvent::TurnTerminal(terminal));
        self.emit(out);
        match failure {
            Some(failure) => self.session_status(SessionStatus::Error, Some(failure.message)),
            None => self.session_status(SessionStatus::Stopped, None),
        }
    }
}

struct ChildModel {
    model: String,
    effort: Option<String>,
}

impl ChildModel {
    fn decode(reply: &Value, id: &str) -> Option<Self> {
        let thread = &reply["thread"];
        if thread["id"].as_str() != Some(id) {
            return None;
        }
        let model = thread["model"]
            .as_str()
            .or_else(|| reply["model"].as_str())?
            .trim();
        if model.is_empty() {
            return None;
        }
        let effort = thread
            .get("reasoningEffort")
            .or_else(|| reply.get("reasoningEffort"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        Some(Self {
            model: model.to_owned(),
            effort,
        })
    }
}

async fn read_child_model(peer: &crate::jsonrpc::JsonRpcPeer, thread: &str) -> Option<ChildModel> {
    let timeout = std::time::Duration::from_secs(5);
    tokio::time::timeout(timeout, async {
        let read = peer
            .request_with_timeout(
                "thread/read",
                json!({
                    "threadId": thread, "includeTurns": false,
                }),
                timeout,
            )
            .await
            .ok();
        if let Some(model) = read
            .as_ref()
            .and_then(|reply| ChildModel::decode(reply, thread))
        {
            return Some(model);
        }
        let reply = peer
            .request_with_timeout(
                "thread/resume",
                json!({
                    "threadId": thread, "excludeTurns": true,
                }),
                timeout,
            )
            .await
            .ok()?;
        ChildModel::decode(&reply, thread)
    })
    .await
    .ok()
    .flatten()
}

fn wrap_child_requests(owner: Option<&(String, String)>, out: &mut Events) {
    let Some((owner, turn_id)) = owner else {
        return;
    };
    use crate::events::ChildRequestEvent;
    for event in out {
        let request = match event {
            ProviderEvent::RuntimeRequestUpdated { runtime_request } => {
                ChildRequestEvent::Request(runtime_request.clone())
            }
            ProviderEvent::TurnItemUpdated { turn_item }
                if subagents::is_request_item(&turn_item.kind) =>
            {
                ChildRequestEvent::Item(turn_item.clone())
            }
            _ => continue,
        };
        *event = ProviderEvent::SubagentRequest {
            parent_item_id: owner.clone(),
            provider_turn_id: turn_id.clone(),
            event: Box::new(request),
        };
    }
}

/// `turn/start` and `turn/steer` input: the text (with the saved paths), then the path of each
/// native image, which Codex reads itself. T3 sends their bytes (`toCodexInput`), but a message to
/// Codex holds less than the composer allows.
async fn codex_input(message: &TurnMessage) -> Result<Value> {
    let mut items = Vec::new();
    let text = message.text_with_attachment_paths();
    if !text.is_empty() {
        items.push(json!({"type": "text", "text": text}));
    }
    for attachment in message.attachments.iter().filter(|a| a.is_native_image()) {
        let path = readable_path(&attachment.path).await.map_err(|error| {
            ProviderError::Protocol(format!(
                "Failed to read attachment '{}': {error}",
                attachment.id
            ))
        })?;
        items.push(json!({"type": "localImage", "path": path}));
    }
    if items.is_empty() {
        return Err(ProviderError::Protocol(
            "Turn requires non-empty text or attachments.".into(),
        ));
    }
    Ok(Value::Array(items))
}

/// `path` as Codex, which runs in another folder, can open it. Codex only tells the model about a
/// file it can't read, so that is found out here.
async fn readable_path(path: &Path) -> std::io::Result<String> {
    let file = tokio::fs::File::open(path).await?;
    // A folder opens, but can't be read.
    file.take(1).read_to_end(&mut Vec::new()).await?;
    std::path::absolute(path)?
        .into_os_string()
        .into_string()
        .map_err(|_| std::io::Error::other("its path isn't UTF-8"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failure_is_told_once_and_again_after_the_server_recovers() {
        let sign_in = |error: &str| json!({"name": "linear", "status": "failed", "error": error});
        let mut notices = McpNotices::default();
        notices.observe(&sign_in("run `codex mcp login linear`"));
        assert_eq!(notices.take_unshown().len(), 1);
        // The same failure again (a retry) is not told twice.
        notices.observe(&sign_in("run `codex mcp login linear`"));
        assert!(notices.take_unshown().is_empty());
        // Ready clears it, so a lapse is told again.
        notices.observe(&json!({"name": "linear", "status": "ready"}));
        notices.observe(&sign_in("run `codex mcp login linear`"));
        assert_eq!(notices.take_unshown().len(), 1);
    }

    #[test]
    fn a_server_that_recovers_before_a_turn_gets_no_notice() {
        let mut notices = McpNotices::default();
        notices.observe(
            &json!({"name": "a", "status": "failed", "failureReason": "reauthenticationRequired"}),
        );
        notices.observe(&json!({"name": "a", "status": "starting"}));
        assert!(notices.take_unshown().is_empty());
    }
    use crate::codex::{CodexAdapter, replay::CodexReplay};

    #[tokio::test]
    async fn an_elicitation_without_an_active_turn_gets_a_result_envelope() {
        let fixture =
            include_str!("../../tests/fixtures/codex/tool_call_restricted_granular.ndjson");
        let mut lines: Vec<_> = fixture.lines().take(4).collect();
        lines.push(
            r#"{"type":"expect_outbound","frame":{"id":"mcp-1","result":{"action":"cancel"}}}"#,
        );
        let cwd = std::env::temp_dir();
        let replay = CodexReplay::parse(&lines.join("\n"), cwd.to_str().unwrap()).unwrap();
        let adapter = CodexAdapter::new(Default::default(), Arc::new(replay.script.clone()));
        let server = adapter.server(&cwd).await.unwrap();
        let mut actor = Actor {
            server,
            native_thread_id: "native-thread".into(),
            cwd: cwd.display().to_string(),
            model_selection: ModelSelection::new(replay.model()),
            runtime_policy: RuntimePolicy {
                runtime_mode: RuntimeMode::FullAccess,
                interaction_mode: crate::provider::InteractionMode::Default,
            },
            additional_directories: Vec::new(),
            instructions: None,
            title: None,
            events: Sink::Chat(mpsc::unbounded_channel().0),
            cli: None,
            turn: None,
            turn_usage: Default::default(),
            subagents: Subagents::default(),
            model_reads: JoinSet::new(),
            late_interrupts: JoinSet::new(),
            unreset_limit: None,
            allowance: Vec::new(),
            mcp_notices: McpNotices::default(),
        };
        actor
            .on_request(
                json!("mcp-1"),
                "mcpServer/elicitation/request",
                &json!({
                    "threadId": "native-thread", "turnId": null, "serverName": "t3-code",
                    "mode": "form", "message": "Approve the read?",
                    "requestedSchema": {"type": "object", "properties": {}}
                }),
            )
            .await;
        replay.script.finished().await.unwrap();
        assert_eq!(
            replay.script.outbound_frames().last().unwrap(),
            &json!({"id": "mcp-1", "result": {"action": "cancel"}}),
        );
    }
}
