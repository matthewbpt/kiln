//! Following a conversation that Codex's own CLI holds. The CLI attaches to the app-server Kiln
//! runs, through a relay of its own ([`super::relay`]), and Kiln subscribes to the same thread,
//! so an [`Actor`] sees what happens there as it does in a Chat thread. What differs is here:
//! turns begin in the CLI, some requests are the CLI's to answer, and the CLI may go on in
//! another conversation.
//!
//! The relay asks before it passes on what begins a turn ([`Session::begins`]), so the turn's
//! start is recorded, and its baseline taken, before Codex does anything. A turn that begins
//! without the CLI asking (a goal, a queued message) is reported once its first item is there.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};
use tokio::task::{JoinHandle, JoinSet};

use super::super::policy::ThreadParams;
use super::super::policy::{TurnPolicy, settings_params, thread_params, turn_policy};
use super::super::server::AppServer;
use super::super::socket::{private_folder, socket_in};
use super::super::subagents::{Subagents, is_request_item};
use super::super::turn::{ActiveTurn, Events};
use super::{Actor, Command, McpNotices, Sink, call, read_stdio_mcp_servers, relay};
use crate::background::WakeNotice;
use crate::cli::{AttachCli, CliControl, Reported, SessionChange, Step};
use crate::error::{ProviderError, Result};
use crate::events::{
    ChildRequestEvent, FailureClass, ProviderEvent, ProviderFailure, RuntimeRequest,
    RuntimeRequestStatus, ThreadDisposition, TurnStatus, TurnTerminal,
};
use crate::provider::{NativeThread, RuntimeMode, RuntimeRequestResponse};

const NO_SOCKET: &str = "Codex's app-server doesn't listen on a socket here, so its CLI can't \
attach to it. Start a Chat thread instead.";
const WENT_ON: &str = "Codex went on by itself";
/// How long a conversation may take to close after the CLI that held it.
const UNLOADED_WITHIN: Duration = Duration::from_secs(3);

/// Which answer to each of Codex's requests counts. Codex takes the first and does not say whose
/// that was, so Kiln passes on only one: whoever is first here.
#[derive(Default)]
pub(super) struct Answers(Mutex<Given>);

#[derive(Default)]
struct Given {
    /// Codex's id for the latest request with this id of Kiln's, as JSON.
    ids: HashMap<String, String>,
    /// Who answered, by Codex's id for the request.
    by: HashMap<String, By>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum By {
    Cli,
    Elsewhere,
}

impl Answers {
    fn given(&self) -> MutexGuard<'_, Given> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Codex's request `rpc_id` is about to be reported with these events.
    pub(super) fn asked(&self, rpc_id: &Value, events: &Events) {
        let requests = events.iter().filter_map(ProviderEvent::request);
        for request in requests.filter(|r| r.status == RuntimeRequestStatus::Pending) {
            let mut given = self.given();
            given.ids.insert(request.id.clone(), rpc_id.to_string());
        }
    }

    /// The CLI answers Codex's request. Returns whether that counts.
    pub(super) fn cli_answers(&self, rpc_id: &Value) -> bool {
        let mut given = self.given();
        *given.by.entry(rpc_id.to_string()).or_insert(By::Cli) == By::Cli
    }

    fn claim(&self, request_id: &str) -> bool {
        let mut given = self.given();
        let Some(rpc_id) = given.ids.get(request_id).cloned() else {
            return false;
        };
        *given.by.entry(rpc_id).or_insert(By::Elsewhere) == By::Elsewhere
    }

    fn release(&self, request_id: &str) {
        let mut given = self.given();
        if let Some(rpc_id) = given.ids.get(request_id).cloned()
            && given.by.get(&rpc_id) == Some(&By::Elsewhere)
        {
            given.by.remove(&rpc_id);
        }
    }
}

/// What an [`Actor`] keeps of a conversation the CLI holds.
pub(super) struct Following {
    /// The mode the thread was started in.
    mode: RuntimeMode,
    /// `threadSettings`, as Codex last reported them.
    settings: Value,
    /// A turn the CLI asked for, which Codex has not begun.
    asked: Option<Asked>,
    /// The running turn has not been reported: what it is about is not known yet.
    unreported: bool,
    /// The turn's own prompt is still to come among its items.
    prompt_due: bool,
    pub(super) answers: Arc<Answers>,
}

struct Asked {
    provider_turn_id: String,
    /// Codex will show the prompt as an item of the turn.
    shows_prompt: bool,
    instructions: Option<String>,
}

/// A turn the CLI is about to begin.
pub(super) struct Begins {
    pub recorded: oneshot::Receiver<()>,
    /// To be given to Codex with the prompt.
    pub instructions: Option<String>,
}

pub(super) enum CliCommand {
    /// The CLI asks for a turn. `None`: it joins the one that runs.
    Begins {
        prompt: String,
        shows_prompt: bool,
        reply: oneshot::Sender<Option<Begins>>,
    },
    /// Codex refused the turn.
    Refused(String),
    /// Whether a turn runs, and the settings.
    State(oneshot::Sender<(bool, Value)>),
}

/// The mode requests are answered in. Kiln answers none by itself once the user has left full
/// access in the CLI.
fn mode_under(chosen: RuntimeMode, settings: &Value) -> RuntimeMode {
    if chosen != RuntimeMode::FullAccess {
        return chosen;
    }
    let full = turn_policy(RuntimeMode::FullAccess, &[]);
    let kept = settings["approvalPolicy"] == full.approval_policy
        && settings["sandboxPolicy"]["type"] == full.sandbox_policy["type"];
    if kept {
        RuntimeMode::FullAccess
    } else {
        RuntimeMode::ApprovalRequired
    }
}

impl Actor {
    pub(super) fn on_cli(&mut self, command: CliCommand) {
        let native_thread_id = self.native_thread_id.clone();
        let Some(following) = self.cli.as_mut() else {
            return;
        };
        match command {
            CliCommand::Begins {
                prompt,
                shows_prompt,
                reply,
            } => {
                if self.turn.is_some() || following.asked.is_some() {
                    let _ = reply.send(None);
                    return;
                }
                let provider_turn_id = format!("codex-cli:{}", uuid::Uuid::new_v4());
                let instructions = if shows_prompt {
                    self.instructions.take()
                } else {
                    None
                };
                following.asked = Some(Asked {
                    provider_turn_id: provider_turn_id.clone(),
                    shows_prompt,
                    instructions: instructions.clone(),
                });
                let (done, recorded) = oneshot::channel();
                self.unreset_limit = None;
                self.events.report(Reported {
                    step: Step::StartTurn {
                        provider_turn_id,
                        native_thread_id,
                        prompt,
                        wake: None,
                    },
                    recorded: Some(done),
                });
                let _ = reply.send(Some(Begins {
                    recorded,
                    instructions,
                }));
            }
            CliCommand::Refused(message) => {
                self.never_began(TurnStatus::Failed, Some(message));
            }
            CliCommand::State(reply) => {
                let busy = self.turn.is_some() || following.asked.is_some();
                let _ = reply.send((busy, following.settings.clone()));
            }
        }
    }

    /// Ends the turn the CLI asked for, if Codex has not begun it: its start has been reported.
    pub(super) fn never_began(&mut self, status: TurnStatus, why: Option<String>) {
        let Some(asked) = self.cli.as_mut().and_then(|cli| cli.asked.take()) else {
            return;
        };
        self.instructions = asked.instructions;
        self.emit(vec![ProviderEvent::TurnTerminal(TurnTerminal {
            provider_turn_id: asked.provider_turn_id,
            native_thread_id: self.native_thread_id.clone(),
            status,
            failure: why.map(|message| ProviderFailure {
                class: FailureClass::ProviderError,
                message,
                code: None,
                retryable: None,
                reset_at: None,
            }),
            thread_disposition: ThreadDisposition::Reusable,
            usage: None,
            native_turn_id: None,
        })]);
    }

    /// Looks at a notification about the conversation itself before the turn does.
    pub(super) fn follow(&mut self, method: &str, params: &Value) {
        if self.cli.is_none() {
            return;
        }
        match method {
            "turn/started" => self.turn_began(params["turn"]["id"].as_str()),
            "thread/settings/updated" => self.settings_are(&params["threadSettings"]),
            _ => {
                let named = params["turnId"]
                    .as_str()
                    .or_else(|| params["turn"]["id"].as_str());
                let about_the_turn = named.is_some()
                    && named == self.turn.as_ref().map(|turn| turn.native_turn_id.as_str());
                if !about_the_turn {
                    return;
                }
                let item = &params["item"];
                if item["type"] != "userMessage" {
                    self.report_turn(None);
                } else if method == "item/completed" {
                    self.user_message(user_text(&item["content"]));
                }
            }
        }
    }

    fn turn_began(&mut self, native_turn_id: Option<&str>) {
        let (Some(native_turn_id), Some(following)) = (native_turn_id, self.cli.as_mut()) else {
            return;
        };
        if self.turn.is_some() {
            return;
        }
        let asked = following.asked.take();
        following.unreported = asked.is_none();
        following.prompt_due = asked.as_ref().is_none_or(|asked| asked.shows_prompt);
        let provider_turn_id = asked.map_or_else(
            || format!("codex-cli:{}", uuid::Uuid::new_v4()),
            |asked| asked.provider_turn_id,
        );
        let mut turn = ActiveTurn::new(
            &provider_turn_id,
            native_turn_id,
            &self.native_thread_id,
            self.runtime_policy.runtime_mode,
            Some(self.model_selection.model.clone()).filter(|m| !m.is_empty()),
        );
        turn.ask_in_words();
        self.turn = Some(turn);
        self.turn_usage.start();
        self.server
            .set_active_turn(&self.native_thread_id, Some(native_turn_id));
        self.turn_is_reported();
    }

    /// The first things a turn says, once its start has been reported.
    fn turn_is_reported(&mut self) {
        if self.cli.as_ref().is_none_or(|cli| cli.unreported) {
            return;
        }
        let Some(turn) = &self.turn else { return };
        self.emit(vec![ProviderEvent::TurnUpdated {
            turn: turn.provider_turn(TurnStatus::Running),
        }]);
    }

    /// Reports the turn if it has not been, begun by `prompt` or by Codex itself.
    pub(super) fn report_turn(&mut self, prompt: Option<String>) {
        let (Some(following), Some(turn)) = (self.cli.as_mut(), self.turn.as_ref()) else {
            return;
        };
        if !std::mem::take(&mut following.unreported) {
            return;
        }
        let wake = prompt.is_none().then(|| WakeNotice {
            summary: WENT_ON.into(),
            ..WakeNotice::from_reports(&[])
        });
        self.events.report(Reported {
            step: Step::StartTurn {
                provider_turn_id: turn.turn_id.clone(),
                native_thread_id: self.native_thread_id.clone(),
                prompt: prompt.unwrap_or_else(|| format!("{WENT_ON}.")),
                wake,
            },
            recorded: None,
        });
        self.turn_is_reported();
    }

    fn user_message(&mut self, text: String) {
        let (Some(following), Some(turn)) = (self.cli.as_mut(), self.turn.as_ref()) else {
            return;
        };
        if !std::mem::take(&mut following.prompt_due) {
            let provider_turn_id = turn.turn_id.clone();
            self.report_turn(None);
            self.events.report(Reported {
                step: Step::Steer {
                    provider_turn_id,
                    text,
                },
                recorded: None,
            });
        } else if following.unreported {
            self.report_turn(Some(text));
        }
    }

    fn settings_are(&mut self, settings: &Value) {
        let Some(following) = self.cli.as_mut() else {
            return;
        };
        let policy = |settings: &Value| {
            (
                settings["approvalPolicy"].clone(),
                settings["sandboxPolicy"].clone(),
            )
        };
        if policy(settings) != policy(&following.settings) {
            self.allowance.clear();
        }
        following.settings = settings.clone();
        let mode = mode_under(following.mode, settings);
        self.runtime_policy.runtime_mode = mode;
        if let Some(turn) = self.turn.as_mut() {
            turn.runtime_mode = mode;
        }
        self.subagents.run_in(mode);
        if let Some(model) = settings["model"].as_str() {
            self.model_selection.model = model.into();
        }
    }

    /// Reports what `serverRequest/resolved` ended. Kiln hears nothing of the answer.
    pub(super) fn settled_elsewhere(&self, out: Events) {
        let interrupted = self.turn.as_ref().is_some_and(|turn| {
            self.subagents
                .interrupted(std::slice::from_ref(&turn.turn_id))
        });
        for event in out {
            let its_item = match &event {
                ProviderEvent::TurnItemUpdated { turn_item } => is_request_item(&turn_item.kind),
                ProviderEvent::SubagentRequest { event, .. } => {
                    matches!(&**event, ChildRequestEvent::Item(_))
                }
                _ => false,
            };
            if its_item {
                continue;
            }
            let cancelled =
                |request: &&RuntimeRequest| request.status == RuntimeRequestStatus::Cancelled;
            match event.request().filter(cancelled) {
                Some(request) => self.events.report(Reported {
                    step: Step::RequestOver {
                        request_id: request.id.clone(),
                        answered: !interrupted,
                    },
                    recorded: None,
                }),
                None => self.events.send(event),
            }
        }
    }
}

/// The text of a message, or a word for what it has instead.
pub(super) fn user_text(content: &Value) -> String {
    let parts = content.as_array().map(Vec::as_slice).unwrap_or_default();
    let text: Vec<_> = parts
        .iter()
        .filter(|part| part["type"] == "text")
        .filter_map(|part| part["text"].as_str())
        .filter(|text| !text.is_empty())
        .collect();
    if text.is_empty() {
        "(image)".into()
    } else {
        text.join("\n")
    }
}

/// One launch of the CLI. It outlives the conversations the CLI goes through.
pub(super) struct Session {
    pub server: Arc<AppServer>,
    pub input: AttachCli,
    pub answers: Arc<Answers>,
    stdio_mcp_servers: Vec<String>,
    /// The actor that follows the conversation has the strong one: without it, or the
    /// app-server, there is nothing more to report.
    steps: mpsc::WeakUnboundedSender<Reported>,
    current: tokio::sync::Mutex<Option<Current>>,
}

struct Current {
    native_thread_id: String,
    commands: mpsc::Sender<Command>,
    actor: JoinHandle<()>,
}

/// The conversation is prepared: the CLI is to be told `native_thread_id` and `socket`.
pub(crate) struct Attached {
    pub native_thread_id: String,
    pub socket: std::path::PathBuf,
    pub steps: mpsc::UnboundedReceiver<Reported>,
    pub control: Arc<dyn CliControl>,
}

/// Opens the thread's conversation, follows it and starts the relay for its CLI.
pub(crate) async fn attach(server: Arc<AppServer>, input: AttachCli) -> Result<Attached> {
    let upstream = server
        .socket
        .clone()
        .ok_or_else(|| ProviderError::Protocol(NO_SOCKET.into()))?;
    let cwd = input.cwd.to_string_lossy().into_owned();
    let stdio_mcp_servers = read_stdio_mcp_servers(&server, &cwd).await;
    let folder = private_folder(&[
        input.private_dir.clone(),
        std::env::temp_dir(),
        "/tmp".into(),
    ])
    .map_err(ProviderError::Protocol)?;
    let socket = socket_in(folder.path());
    let listener = tokio::net::UnixListener::bind(&socket)
        .map_err(|error| ProviderError::Spawn(error.to_string()))?;

    let (strong, steps) = mpsc::unbounded_channel();
    let session = Arc::new(Session {
        server,
        input,
        answers: Arc::default(),
        stdio_mcp_servers,
        steps: strong.downgrade(),
        current: Default::default(),
    });
    let native_thread_id = session.open(strong).await?;
    let relay = tokio::spawn(relay::serve(session.clone(), listener, upstream));
    Ok(Attached {
        native_thread_id,
        socket,
        steps,
        control: Arc::new(Control {
            session,
            relay,
            _folder: folder,
        }),
    })
}

fn no_rollout(error: &ProviderError) -> bool {
    error.to_string().contains("no rollout found")
}

impl Session {
    /// The configuration of a conversation of this thread: Kiln's MCP server among others.
    pub(super) fn thread_params(&self) -> Value {
        thread_params(&ThreadParams {
            thread_id: &self.input.thread_id,
            cwd: &self.input.cwd.to_string_lossy(),
            model: &self.input.model_selection.model,
            mcp: self.input.mcp.as_ref(),
            stdio_mcp_servers: &self.stdio_mcp_servers,
        })
    }

    async fn open(&self, steps: mpsc::UnboundedSender<Reported>) -> Result<String> {
        let mut lost = false;
        let resumed = match &self.input.native_thread {
            NativeThread::Resume(id) => match self.resume(id).await {
                Ok(()) => Some(id.clone()),
                Err(error) if no_rollout(&error) => {
                    lost = true;
                    None
                }
                Err(error) => return Err(error),
            },
            NativeThread::Start(_) => None,
            // A Terminal thread is never made by a fork.
            NativeThread::Fork { .. } => {
                return Err(ProviderError::Unsupported {
                    driver: "codex",
                    operation: "fork_in_terminal",
                });
            }
        };
        let native_thread_id = match resumed {
            Some(id) => id,
            None => self.start().await?,
        };
        // Unlike a Chat thread's, the turns don't name the policy, so without this there is none.
        let policy: TurnPolicy = turn_policy(self.input.runtime_policy.runtime_mode, &[]);
        let settings = settings_params(
            &native_thread_id,
            &self.input.model_selection,
            &policy,
            self.input.runtime_policy.interaction_mode,
        );
        call(&self.server, "thread/settings/update", settings.clone()).await?;
        if lost {
            let _ = steps.send(Reported {
                step: Step::SessionChanged {
                    native_thread_id: native_thread_id.clone(),
                    why: SessionChange::Lost,
                },
                recorded: None,
            });
        }
        let current = self.actor(&native_thread_id, settings, steps);
        *self.current.lock().await = Some(current);
        Ok(native_thread_id)
    }

    async fn start(&self) -> Result<String> {
        let started = call(&self.server, "thread/start", self.thread_params()).await?;
        let id = started["thread"]["id"]
            .as_str()
            .ok_or_else(|| ProviderError::Protocol("thread/start returned no thread id".into()))?;
        self.name(id).await?;
        Ok(id.to_owned())
    }

    /// Codex keeps nothing of an unused thread, which nobody else can open, until it has a name.
    async fn name(&self, id: &str) -> Result<()> {
        let title = self.input.title.trim();
        let title = if title.is_empty() { "Kiln" } else { title };
        let params = json!({"threadId": id, "name": title});
        call(&self.server, "thread/name/set", params)
            .await
            .map(drop)
    }

    async fn resume(&self, id: &str) -> Result<()> {
        // A thread that is still loaded would keep the configuration it has, with the MCP token
        // of the launch before.
        let deadline = tokio::time::Instant::now() + UNLOADED_WITHIN;
        while tokio::time::Instant::now() < deadline {
            let loaded = call(&self.server, "thread/loaded/list", json!({})).await?;
            let mut loaded = loaded["data"].as_array().into_iter().flatten();
            if !loaded.any(|loaded| loaded == id) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        self.server.prepare(id);
        let mut params = self.thread_params();
        params["threadId"] = json!(id);
        params["excludeTurns"] = json!(true);
        call(&self.server, "thread/resume", params).await.map(drop)
    }

    fn actor(
        &self,
        native_thread_id: &str,
        settings: Value,
        steps: mpsc::UnboundedSender<Reported>,
    ) -> Current {
        let routed = self.server.register(native_thread_id);
        let chosen = self.input.runtime_policy;
        let mut actor = Actor {
            server: self.server.clone(),
            native_thread_id: native_thread_id.to_owned(),
            cwd: self.input.cwd.to_string_lossy().into_owned(),
            model_selection: self.input.model_selection.clone(),
            runtime_policy: chosen,
            additional_directories: Vec::new(),
            instructions: self.input.instructions.clone(),
            title: None,
            events: Sink::Cli(steps),
            cli: Some(Following {
                mode: chosen.runtime_mode,
                settings: Value::Null,
                asked: None,
                unreported: false,
                prompt_due: false,
                answers: self.answers.clone(),
            }),
            turn: None,
            turn_usage: Default::default(),
            subagents: Subagents::default(),
            model_reads: JoinSet::new(),
            late_interrupts: JoinSet::new(),
            unreset_limit: None,
            allowance: Vec::new(),
            mcp_notices: McpNotices::default(),
        };
        actor.settings_are(&settings);
        let (commands, receiver) = mpsc::channel(16);
        Current {
            native_thread_id: native_thread_id.to_owned(),
            commands,
            actor: tokio::spawn(actor.run(receiver, routed)),
        }
    }

    pub(super) async fn native_thread_id(&self) -> Option<String> {
        let current = self.current.lock().await;
        current.as_ref().map(|c| c.native_thread_id.clone())
    }

    async fn commands(&self) -> Result<mpsc::Sender<Command>> {
        let current = self.current.lock().await;
        let commands = current.as_ref().map(|c| c.commands.clone());
        commands.ok_or(ProviderError::SessionClosed)
    }

    async fn tell(&self, command: CliCommand) {
        if let Ok(commands) = self.commands().await {
            let _ = commands.send(Command::Cli(command)).await;
        }
    }

    /// The CLI is about to begin a turn. `None`: it does not, or can't be recorded.
    pub(super) async fn begins(&self, prompt: String, shows_prompt: bool) -> Option<Begins> {
        let (reply, answer) = oneshot::channel();
        self.tell(CliCommand::Begins {
            prompt,
            shows_prompt,
            reply,
        })
        .await;
        answer.await.ok().flatten()
    }

    pub(super) async fn refused(&self, message: String) {
        self.tell(CliCommand::Refused(message)).await;
    }

    /// Whether a turn runs, and the conversation's settings.
    pub(super) async fn state(&self) -> (bool, Value) {
        let (reply, answer) = oneshot::channel();
        self.tell(CliCommand::State(reply)).await;
        answer.await.unwrap_or_default()
    }

    /// The CLI has opened another conversation: goes there with it.
    pub(super) async fn go_to(&self, opened: &Value, why: SessionChange) -> Result<()> {
        let Some(id) = opened["thread"]["id"].as_str() else {
            return Err(ProviderError::Protocol("Codex opened no thread".into()));
        };
        let mut current = self.current.lock().await;
        if current.as_ref().is_some_and(|c| c.native_thread_id == id) {
            return Ok(());
        }
        let steps = self.steps.upgrade().ok_or(ProviderError::SessionClosed)?;
        self.server.prepare(id);
        let subscribe = || {
            let params = json!({"threadId": id, "excludeTurns": true});
            call(&self.server, "thread/resume", params)
        };
        match subscribe().await {
            Err(error) if no_rollout(&error) => {
                self.name(id).await?;
                subscribe().await?;
            }
            other => drop(other?),
        }
        if let Some(last) = current.take() {
            drop(last.commands);
            let _ = last.actor.await;
        }
        let _ = steps.send(Reported {
            step: Step::SessionChanged {
                native_thread_id: id.to_owned(),
                why,
            },
            recorded: None,
        });
        let settings = json!({
            "model": opened["model"],
            "effort": opened["reasoningEffort"],
            "approvalPolicy": opened["approvalPolicy"],
            "approvalsReviewer": opened["approvalsReviewer"],
            "sandboxPolicy": opened["sandbox"],
        });
        *current = Some(self.actor(id, settings, steps));
        Ok(())
    }
}

struct Control {
    session: Arc<Session>,
    relay: JoinHandle<()>,
    _folder: tempfile::TempDir,
}

impl Drop for Control {
    fn drop(&mut self) {
        self.relay.abort();
    }
}

impl Control {
    async fn call(&self, make: impl FnOnce(oneshot::Sender<Result<()>>) -> Command) -> Result<()> {
        let (reply, answer) = oneshot::channel();
        let commands = self.session.commands().await?;
        let closed = |_| ProviderError::SessionClosed;
        commands
            .send(make(reply))
            .await
            .map_err(|_| ProviderError::SessionClosed)?;
        answer.await.map_err(closed)?
    }
}

#[async_trait]
impl CliControl for Control {
    async fn interrupt_turn(&self, provider_turn_id: &str) -> Result<()> {
        let id = provider_turn_id.to_owned();
        self.call(|reply| Command::Interrupt(id, reply)).await
    }

    fn claim_answer(&self, request_id: &str) -> bool {
        self.session.answers.claim(request_id)
    }

    fn release_answer(&self, request_id: &str) {
        self.session.answers.release(request_id);
    }

    async fn respond(&self, response: RuntimeRequestResponse) -> Result<()> {
        self.call(|reply| Command::Respond(response, reply)).await
    }

    async fn close(&self) {
        // First, so that the CLI's own connection no longer holds the conversation.
        self.relay.abort();
        let current = self.session.current.lock().await.take();
        if let Some(current) = current {
            drop(current.commands);
            let _ = current.actor.await;
        }
    }
}

/// What `codex` is started with to attach to the conversation `id` at `socket`.
pub(crate) fn arguments(id: &str, socket: &Path, prompt: Option<&str>) -> Vec<String> {
    let mut args: Vec<String> = vec![
        "resume".into(),
        id.into(),
        "--remote".into(),
        format!("unix://{}", socket.display()),
        // Its menu would wait for an answer before the thread opens.
        "-c".into(),
        "check_for_update_on_startup=false".into(),
    ];
    if let Some(prompt) = prompt {
        args.extend(["--".into(), prompt.into()]);
    }
    args
}
