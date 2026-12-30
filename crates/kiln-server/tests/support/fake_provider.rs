//! A scripted provider: implements the real `ProviderInstance`/`ProviderAdapter`/`ProviderSession`
//! traits and plays back [`Step`]s, so server tests drive the whole turn pipeline without a CLI.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, LazyLock, Mutex, Weak};

use async_trait::async_trait;
use kiln_providers::capabilities::ProviderCapabilities;
use kiln_providers::claude::CLAUDE_CAPABILITIES;
use kiln_providers::error::{ProviderError, Result};
use kiln_providers::events::*;
use kiln_providers::models::{ModelCapabilities, OptionChoice, OptionDescriptor, ProviderModel};
use kiln_providers::provider::*;
use tokio::sync::{Notify, mpsc};

/// What a script sees about the turn it plays.
#[derive(Clone, Debug)]
pub struct TurnCtx {
    pub provider_turn_id: String,
    pub native_thread_id: String,
    pub text: String,
    pub attachments: Vec<TurnAttachment>,
    pub cwd: PathBuf,
    /// A turn the provider began on its own (`start_wake_turn`); `text` was not sent to it.
    pub wake: bool,
}

#[derive(Clone, Debug)]
#[allow(clippy::large_enum_variant)]
pub enum Step {
    Emit(ProviderEvent),
    /// Wait until the test calls [`FakeProvider::release`] with this name.
    Gate(String),
    /// Wait for the orchestrator to answer this runtime request.
    AwaitResponse(String),
}

pub type Script = Box<dyn Fn(&TurnCtx) -> Vec<Step> + Send + Sync>;

#[derive(Default)]
struct State {
    scripts: VecDeque<Script>,
    /// What a turn with no queued script plays (a plain reply when unset).
    fallback: Option<Arc<Script>>,
    opened: Vec<OpenSessionInput>,
    /// What the instance that opened each session was made with (by a [`FakeDriver`]).
    opened_with: Vec<Option<InstanceConfig>>,
    turns: Vec<TurnCtx>,
    steers: Vec<(String, String)>,
    interrupts: Vec<String>,
    responses: Vec<RuntimeRequestResponse>,
    released: HashMap<String, bool>,
    fail_open: VecDeque<String>,
    /// Sessions cannot fork another conversation.
    cannot_fork: bool,
    /// Prompts the sessions refuse, with the error each gives.
    fail_start: VecDeque<String>,
    /// What the next probes report about the account's allowance.
    usage: Option<kiln_providers::models::UsageProbe>,
    /// What the next probes report about the sign-in (`ServerProviderAuth`).
    auth: Option<serde_json::Value>,
    /// What an instance's folders offer (`workspace_skills`): the folder, the instance's
    /// `CODEX_HOME` and the skill's name. `None`: skills come with the probe only.
    workspace_skills: Option<Vec<(String, Option<String>, String)>>,
    /// The folders asked about, and whether asking fails.
    skill_scans: Vec<String>,
    fail_skill_scans: bool,
    /// Background tasks the sessions say are running (`await_background_tasks`).
    background: Vec<String>,
    /// Selections open sessions were told to use, with how many turns had started by then.
    applied: Vec<(usize, kiln_providers::models::ModelSelection)>,
    /// Open sessions cannot change their selection.
    fixed_selection: bool,
    /// Open sessions can change their model but not its options.
    fixed_options: bool,
    /// Errors the next selection changes fail with.
    fail_apply: VecDeque<String>,
    /// The open sessions, in step with `opened`. Weak: a dropped session's stream ends.
    sessions: Vec<Weak<Link>>,
    /// Sessions told to close (indices into `opened`), in the order they were.
    closed: Vec<usize>,
    /// The gate the next open waits at, and whether an open has reached it.
    hold_open: Option<String>,
    open_held: bool,
    /// The gate closing sessions wait at.
    hold_closes: Option<String>,
}

/// What a session and its running script report through.
struct Link {
    /// `None` once the stream has ended.
    events: Mutex<Option<mpsc::UnboundedSender<ProviderEvent>>>,
    /// The turn's script, while it plays.
    script: Mutex<Option<tokio::task::AbortHandle>>,
}

impl Link {
    fn emit(&self, event: ProviderEvent) {
        if let Some(events) = self.events.lock().unwrap().as_ref() {
            let _ = events.send(event);
        }
    }

    /// The provider goes quiet: its script stops and its event stream ends.
    fn end(&self) {
        if let Some(script) = self.script.lock().unwrap().take() {
            script.abort();
        }
        self.events.lock().unwrap().take();
    }
}

#[derive(Default)]
struct Inner {
    state: Mutex<State>,
    wake: Notify,
}

#[derive(Clone, Default)]
pub struct FakeProvider {
    inner: Arc<Inner>,
}

impl FakeProvider {
    pub fn new() -> Self {
        Self::default()
    }

    /// The next turn plays this script (scripts queue in order).
    pub fn script(&self, script: impl Fn(&TurnCtx) -> Vec<Step> + Send + Sync + 'static) {
        self.inner
            .state
            .lock()
            .unwrap()
            .scripts
            .push_back(Box::new(script));
    }

    /// Every turn with no queued script plays this from now on (`None`: a plain reply again).
    pub fn set_fallback(
        &self,
        script: Option<impl Fn(&TurnCtx) -> Vec<Step> + Send + Sync + 'static>,
    ) {
        self.inner.state.lock().unwrap().fallback =
            script.map(|script| Arc::new(Box::new(script) as Script));
    }

    pub fn release(&self, gate: &str) {
        self.inner
            .state
            .lock()
            .unwrap()
            .released
            .insert(gate.to_owned(), true);
        self.inner.wake.notify_waiters();
    }

    /// The next open waits for [`Self::release`] of `gate` before the session exists.
    pub fn hold_open(&self, gate: &str) {
        self.inner.state.lock().unwrap().hold_open = Some(gate.to_owned());
    }

    /// Whether an open is, or was, waiting at [`Self::hold_open`]'s gate.
    pub fn open_held(&self) -> bool {
        self.inner.state.lock().unwrap().open_held
    }

    /// Sessions told to close from now on finish only once `gate` is released. They are listed
    /// in [`Self::closed_sessions`], and their streams end, at once.
    pub fn hold_closes(&self, gate: &str) {
        self.inner.state.lock().unwrap().hold_closes = Some(gate.to_owned());
    }

    /// Waits until `done`, looking again whenever a gate is released or a request answered.
    async fn wait_until(&self, done: impl Fn(&State) -> bool) {
        loop {
            let notified = self.inner.wake.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if done(&self.inner.state.lock().unwrap()) {
                break;
            }
            notified.await;
        }
    }

    async fn released(&self, gate: &str) {
        self.wait_until(|state| state.released.contains_key(gate))
            .await;
    }

    pub fn set_can_fork(&self, can: bool) {
        self.inner.state.lock().unwrap().cannot_fork = !can;
    }

    pub fn fail_open_with(&self, message: &str) {
        self.inner
            .state
            .lock()
            .unwrap()
            .fail_open
            .push_back(message.to_owned());
    }

    /// The next prompt is refused with this error (and still shows in [`Self::turns`]).
    pub fn fail_start_with(&self, message: &str) {
        self.inner
            .state
            .lock()
            .unwrap()
            .fail_start
            .push_back(message.to_owned());
    }

    /// The native threads whose session was closed, in order.
    pub fn closed(&self) -> Vec<String> {
        let state = self.inner.state.lock().unwrap();
        let native = |n: &usize| state.opened[*n].native_thread.id().to_owned();
        state.closed.iter().map(native).collect()
    }

    /// Background shells the sessions run from now on: `t3_background_wait` can wait on them.
    pub fn set_background(&self, task_ids: &[&str]) {
        self.inner.state.lock().unwrap().background =
            task_ids.iter().map(|id| (*id).to_owned()).collect();
    }

    /// Sessions refuse `apply_model_selection` from now on.
    pub fn fix_selection(&self) {
        self.inner.state.lock().unwrap().fixed_selection = true;
    }

    /// Sessions take a new model from now on, but refuse new options.
    pub fn fix_options(&self) {
        self.inner.state.lock().unwrap().fixed_options = true;
    }

    /// The next `apply_model_selection` fails, other than as unsupported.
    pub fn fail_apply_with(&self, message: &str) {
        let mut state = self.inner.state.lock().unwrap();
        state.fail_apply.push_back(message.to_owned());
    }

    pub fn applied(&self) -> Vec<(usize, kiln_providers::models::ModelSelection)> {
        self.inner.state.lock().unwrap().applied.clone()
    }

    /// Skills each folder offers from now on: `(folder, CODEX_HOME, name)`.
    pub fn set_workspace_skills(&self, skills: &[(&str, Option<&str>, &str)]) {
        let skills = skills.iter().map(|(cwd, home, name)| {
            let home = home.map(str::to_owned);
            ((*cwd).to_owned(), home, (*name).to_owned())
        });
        self.inner.state.lock().unwrap().workspace_skills = Some(skills.collect());
    }

    pub fn fail_skill_scans(&self, fail: bool) {
        self.inner.state.lock().unwrap().fail_skill_scans = fail;
    }

    /// The folders whose skills were asked for, in order.
    pub fn skill_scans(&self) -> Vec<String> {
        self.inner.state.lock().unwrap().skill_scans.clone()
    }

    /// The allowance probes will find from now on.
    pub fn set_auth(&self, auth: serde_json::Value) {
        self.inner.state.lock().unwrap().auth = Some(auth);
    }

    pub fn set_usage(&self, usage: kiln_providers::models::UsageProbe) {
        self.inner.state.lock().unwrap().usage = Some(usage);
    }

    /// Ends the event stream of the `session`th opened session, as a provider that exits by
    /// itself does: nothing closed it, and its turn gets no terminal event.
    pub fn end_session(&self, session: usize) {
        let link = self.inner.state.lock().unwrap().sessions[session].upgrade();
        if let Some(link) = link {
            link.end();
        }
    }

    /// The sessions that were closed (indices into [`Self::opened`]), in closing order.
    pub fn closed_sessions(&self) -> Vec<usize> {
        self.inner.state.lock().unwrap().closed.clone()
    }

    pub fn opened(&self) -> Vec<OpenSessionInput> {
        self.inner.state.lock().unwrap().opened.clone()
    }

    pub fn turns(&self) -> Vec<TurnCtx> {
        self.inner.state.lock().unwrap().turns.clone()
    }

    pub fn steers(&self) -> Vec<(String, String)> {
        self.inner.state.lock().unwrap().steers.clone()
    }

    pub fn interrupts(&self) -> Vec<String> {
        self.inner.state.lock().unwrap().interrupts.clone()
    }

    pub fn responses(&self) -> Vec<RuntimeRequestResponse> {
        self.inner.state.lock().unwrap().responses.clone()
    }

    pub fn models() -> Vec<ProviderModel> {
        vec![ProviderModel {
            slug: "fake-model".into(),
            name: "Fake model".into(),
            short_name: None,
            is_custom: false,
            is_legacy: None,
            is_default: Some(true),
            supports_text_generation: None,
            capabilities: Some(ModelCapabilities {
                option_descriptors: vec![OptionDescriptor::Select {
                    id: "effort".into(),
                    label: "Reasoning".into(),
                    options: vec![OptionChoice {
                        id: "high".into(),
                        label: "High".into(),
                        is_default: None,
                    }],
                    current_value: None,
                }],
            }),
        }]
    }

    pub fn instance(&self, instance_id: &str) -> Arc<dyn ProviderInstance> {
        Arc::new(FakeInstance {
            id: instance_id.to_owned(),
            provider: self.clone(),
            config: None,
        })
    }

    /// A driver of `kind` whose instances are this fake, made with the settings' config.
    pub fn driver_spec(&self, kind: &'static str) -> kiln_server::providers::DriverSpec {
        kiln_server::providers::DriverSpec {
            driver: Arc::new(FakeDriver {
                provider: self.clone(),
                kind,
            }),
            display_name: "Fake".into(),
            default_binary: "fake-cli".into(),
            models: Self::models(),
            locate: false,
        }
    }

    /// The config each opened session's instance was made with (`None`: not by a driver).
    pub fn opened_with(&self) -> Vec<Option<InstanceConfig>> {
        self.inner.state.lock().unwrap().opened_with.clone()
    }
}

/// Makes fake instances from the instance settings, as a real driver would.
pub struct FakeDriver {
    provider: FakeProvider,
    kind: &'static str,
}

#[async_trait]
impl ProviderDriver for FakeDriver {
    fn kind(&self) -> &'static str {
        self.kind
    }
    async fn create(&self, config: InstanceConfig) -> Result<Arc<dyn ProviderInstance>> {
        Ok(Arc::new(FakeInstance {
            id: config.instance_id.clone(),
            provider: self.provider.clone(),
            config: Some(config),
        }))
    }
}

struct FakeInstance {
    id: String,
    provider: FakeProvider,
    config: Option<InstanceConfig>,
}

#[async_trait]
impl ProviderInstance for FakeInstance {
    fn id(&self) -> &str {
        &self.id
    }
    fn adapter(&self) -> Arc<dyn ProviderAdapter> {
        Arc::new(FakeAdapter {
            provider: self.provider.clone(),
            config: self.config.clone(),
        })
    }
    fn terminal_threads(&self) -> bool {
        self.id == "claudeAgent"
    }
    async fn list_models(&self, _cwd: PathBuf) -> Result<Vec<ProviderModel>> {
        Ok(FakeProvider::models())
    }
    async fn workspace_skills(
        &self,
        cwd: PathBuf,
    ) -> Result<Option<Vec<kiln_providers::models::ProviderSkill>>> {
        let mut state = self.provider.inner.state.lock().unwrap();
        let Some(skills) = state.workspace_skills.clone() else {
            return Ok(None);
        };
        let cwd = cwd.display().to_string();
        state.skill_scans.push(cwd.clone());
        if state.fail_skill_scans {
            return Err(ProviderError::Protocol("skills/list failed".into()));
        }
        let mut env = self.config.iter().flat_map(|config| &config.env);
        let home = env.rfind(|(key, _)| key == "CODEX_HOME");
        let home = home.map(|(_, value)| value.clone());
        let here = skills
            .into_iter()
            .filter(|(folder, of, _)| *folder == cwd && *of == home);
        Ok(Some(
            here.map(|(folder, _, name)| kiln_providers::models::ProviderSkill {
                path: format!("{folder}/{name}/SKILL.md"),
                name,
                description: None,
                scope: Some("repo".into()),
                enabled: true,
                display_name: None,
                short_description: None,
                user_invocation_only: None,
                user_invocable: None,
            })
            .collect(),
        ))
    }
    async fn probe(&self, _cwd: PathBuf) -> Result<kiln_providers::models::ProviderProbe> {
        use kiln_providers::models::{ProviderSkill, ProviderSlashCommand, SlashCommandInput};
        let (usage, auth) = {
            let state = self.provider.inner.state.lock().unwrap();
            (state.usage.clone(), state.auth.clone())
        };
        Ok(kiln_providers::models::ProviderProbe {
            models: FakeProvider::models(),
            slash_commands: vec![
                ProviderSlashCommand {
                    name: "compact".into(),
                    description: Some("Summarize the conversation".into()),
                    input: Some(SlashCommandInput {
                        hint: "<instructions>".into(),
                    }),
                },
                ProviderSlashCommand {
                    name: "cost".into(),
                    description: None,
                    input: None,
                },
            ],
            skills: vec![ProviderSkill {
                name: "review".into(),
                description: Some("Review the changes".into()),
                path: "/skills/review/SKILL.md".into(),
                scope: Some("user".into()),
                enabled: true,
                display_name: None,
                short_description: None,
                user_invocation_only: Some(true),
                user_invocable: None,
            }],
            usage,
            auth,
        })
    }
}

struct FakeAdapter {
    provider: FakeProvider,
    config: Option<InstanceConfig>,
}

#[async_trait]
impl ProviderAdapter for FakeAdapter {
    fn driver(&self) -> &'static str {
        driver_kind::CLAUDE_AGENT
    }
    fn capabilities(&self) -> &'static ProviderCapabilities {
        static CANNOT_FORK: LazyLock<ProviderCapabilities> = LazyLock::new(|| {
            let mut capabilities = CLAUDE_CAPABILITIES.clone();
            capabilities.threads.can_fork_thread = false;
            capabilities
        });
        if self.provider.inner.state.lock().unwrap().cannot_fork {
            &CANNOT_FORK
        } else {
            &CLAUDE_CAPABILITIES
        }
    }
    async fn open_session(
        &self,
        input: OpenSessionInput,
    ) -> Result<(Box<dyn ProviderSession>, EventStream)> {
        let held = {
            let mut state = self.provider.inner.state.lock().unwrap();
            let held = state.hold_open.take();
            state.open_held |= held.is_some();
            held
        };
        if let Some(gate) = held {
            self.provider.released(&gate).await;
        }
        let (events, stream) = mpsc::unbounded_channel();
        let link = Arc::new(Link {
            events: Mutex::new(Some(events)),
            script: Mutex::new(None),
        });
        let index = {
            let mut state = self.provider.inner.state.lock().unwrap();
            if let Some(message) = state.fail_open.pop_front() {
                return Err(ProviderError::Spawn(message));
            }
            state.opened.push(input.clone());
            state.opened_with.push(self.config.clone());
            state.sessions.push(Arc::downgrade(&link));
            state.opened.len() - 1
        };
        let native = input.native_thread.id().to_owned();
        link.emit(ProviderEvent::SessionUpdated {
            session: ProviderSessionState {
                status: SessionStatus::Ready,
                native_thread_id: native.clone(),
                cwd: input.cwd.to_string_lossy().into_owned(),
                model: Some(input.model_selection.model.clone()),
                startup_phase: None,
                last_error: None,
            },
        });
        Ok((
            Box::new(FakeSession {
                provider: self.provider.clone(),
                native,
                cwd: input.cwd.clone(),
                selection: Mutex::new(input.model_selection),
                index,
                link,
            }),
            stream,
        ))
    }
}

struct FakeSession {
    provider: FakeProvider,
    native: String,
    cwd: PathBuf,
    /// What the session runs with: what it was opened with, or last took.
    selection: Mutex<kiln_providers::models::ModelSelection>,
    /// Which of the opened sessions this is.
    index: usize,
    link: Arc<Link>,
}

impl FakeSession {
    /// Plays the next script for a turn, sent or (`wake`) begun by the provider.
    fn play(&self, input: TurnInput, wake: bool) -> Result<()> {
        if self.link.events.lock().unwrap().is_none() {
            return Err(ProviderError::SessionClosed);
        }
        let ctx = TurnCtx {
            provider_turn_id: input.provider_turn_id.clone(),
            native_thread_id: self.native.clone(),
            text: input.message.text.clone(),
            attachments: input.message.attachments.clone(),
            cwd: self.cwd.clone(),
            wake,
        };
        let script = {
            let mut state = self.provider.inner.state.lock().unwrap();
            state.turns.push(ctx.clone());
            if let Some(message) = state.fail_start.pop_front() {
                return Err(ProviderError::Spawn(message));
            }
            (state.scripts.pop_front(), state.fallback.clone())
        };
        let steps = match script {
            (Some(script), _) => script(&ctx),
            (None, Some(fallback)) => fallback(&ctx),
            (None, None) => reply(&ctx, "ok"),
        };
        let link = self.link.clone();
        let provider = self.provider.clone();
        let task = tokio::spawn(async move {
            for step in steps {
                match step {
                    Step::Emit(event) => link.emit(event),
                    Step::Gate(name) => provider.released(&name).await,
                    Step::AwaitResponse(request_id) => {
                        provider
                            .wait_until(|state| {
                                state.responses.iter().any(|r| r.request_id == request_id)
                            })
                            .await
                    }
                }
            }
        });
        *self.link.script.lock().unwrap() = Some(task.abort_handle());
        Ok(())
    }

    fn terminal(&self, turn_id: &str, status: TurnStatus) -> ProviderEvent {
        ProviderEvent::TurnTerminal(TurnTerminal {
            provider_turn_id: turn_id.to_owned(),
            native_thread_id: self.native.clone(),
            status,
            failure: None,
            thread_disposition: ThreadDisposition::Reusable,
            usage: None,
            // Like Claude's last assistant message uuid: where a rollback resumes.
            native_turn_id: (status == TurnStatus::Completed).then(|| format!("cursor:{turn_id}")),
        })
    }
}

#[async_trait]
impl ProviderSession for FakeSession {
    fn native_thread_id(&self) -> &str {
        &self.native
    }
    fn models(&self) -> Vec<ProviderModel> {
        FakeProvider::models()
    }
    async fn start_turn(&self, input: TurnInput) -> Result<()> {
        self.play(input, false)
    }
    async fn start_wake_turn(&self, input: TurnInput) -> Result<()> {
        self.play(input, true)
    }
    async fn apply_model_selection(
        &self,
        selection: kiln_providers::models::ModelSelection,
    ) -> Result<()> {
        let mut state = self.provider.inner.state.lock().unwrap();
        if let Some(message) = state.fail_apply.pop_front() {
            return Err(ProviderError::Spawn(message));
        }
        let mut current = self.selection.lock().unwrap();
        if state.fixed_selection || (state.fixed_options && selection.options != current.options) {
            return Err(ProviderError::Unsupported {
                driver: driver_kind::CLAUDE_AGENT,
                operation: "apply_model_selection",
            });
        }
        let turns = state.turns.len();
        *current = selection.clone();
        state.applied.push((turns, selection));
        Ok(())
    }
    async fn steer_turn(&self, input: SteerInput) -> Result<()> {
        self.provider
            .inner
            .state
            .lock()
            .unwrap()
            .steers
            .push((input.provider_turn_id, input.message.text));
        Ok(())
    }
    async fn await_background_tasks(
        &self,
        task_ids: Vec<String>,
        awaited: bool,
    ) -> Result<Vec<String>> {
        let running = self.provider.inner.state.lock().unwrap().background.clone();
        let matched: Vec<String> = task_ids
            .into_iter()
            .filter(|id| running.contains(id))
            .collect();
        let tasks = running
            .iter()
            .map(|id| kiln_providers::background::BackgroundTask {
                task_id: id.clone(),
                kind: kiln_providers::background::BackgroundKind::Command,
                description: None,
                tool_use_id: None,
                awaited: awaited && matched.contains(id),
            })
            .collect();
        self.link
            .emit(ProviderEvent::BackgroundTasksUpdated { tasks });
        Ok(matched)
    }
    async fn interrupt_turn(&self, provider_turn_id: &str) -> Result<()> {
        self.provider
            .inner
            .state
            .lock()
            .unwrap()
            .interrupts
            .push(provider_turn_id.to_owned());
        if let Some(script) = self.link.script.lock().unwrap().take() {
            script.abort();
        }
        self.link
            .emit(self.terminal(provider_turn_id, TurnStatus::Interrupted));
        Ok(())
    }
    async fn respond_to_runtime_request(&self, response: RuntimeRequestResponse) -> Result<()> {
        self.provider
            .inner
            .state
            .lock()
            .unwrap()
            .responses
            .push(response);
        self.provider.inner.wake.notify_waiters();
        Ok(())
    }
    async fn close(self: Box<Self>) {
        self.provider
            .inner
            .state
            .lock()
            .unwrap()
            .closed
            .push(self.index);
        self.link.end();
        let held = self
            .provider
            .inner
            .state
            .lock()
            .unwrap()
            .hold_closes
            .clone();
        if let Some(gate) = held {
            self.provider.released(&gate).await;
        }
        // As with a real process, closing takes a moment: an event pump still listening sees
        // the stream end.
        tokio::task::yield_now().await;
    }
}

// ---- script building blocks -------------------------------------------------------------

pub fn turn_running(ctx: &TurnCtx) -> Step {
    Step::Emit(ProviderEvent::TurnUpdated {
        turn: ProviderTurn {
            id: ctx.provider_turn_id.clone(),
            native_thread_id: ctx.native_thread_id.clone(),
            native_turn_id: None,
            status: TurnStatus::Running,
            model: None,
            token_usage: None,
        },
    })
}

/// The turn says which model it is running.
pub fn reports_model(ctx: &TurnCtx, model: &str) -> Step {
    Step::Emit(ProviderEvent::TurnUpdated {
        turn: ProviderTurn {
            id: ctx.provider_turn_id.clone(),
            native_thread_id: ctx.native_thread_id.clone(),
            native_turn_id: None,
            status: TurnStatus::Running,
            model: Some(model.to_owned()),
            token_usage: None,
        },
    })
}

/// A reply from a provider that says it ran on `model`.
pub fn reply_on(ctx: &TurnCtx, model: &str, text: &str) -> Vec<Step> {
    let mut steps = reply(ctx, text);
    steps.insert(1, reports_model(ctx, model));
    steps
}

/// The turn reports how full its context window is.
pub fn context_usage(ctx: &TurnCtx, used: u64, max: u64) -> Step {
    Step::Emit(ProviderEvent::TurnUpdated {
        turn: ProviderTurn {
            id: ctx.provider_turn_id.clone(),
            native_thread_id: ctx.native_thread_id.clone(),
            native_turn_id: None,
            status: TurnStatus::Running,
            model: None,
            token_usage: Some(kiln_providers::events::TokenUsage {
                used_tokens: used,
                max_tokens: Some(max),
                input_tokens: used - 10,
                cached_input_tokens: used / 2,
                output_tokens: 10,
                reasoning_output_tokens: 0,
                prompt_cache_ttl_ms: None,
            }),
        },
    })
}

pub fn assistant(ctx: &TurnCtx, id: &str, text: &str, streaming: bool) -> Step {
    Step::Emit(ProviderEvent::TurnItemUpdated {
        turn_item: TurnItem {
            id: id.to_owned(),
            provider_turn_id: ctx.provider_turn_id.clone(),
            native_item_ref: Some(id.to_owned()),
            parent_item_id: None,
            status: if streaming {
                ItemStatus::Running
            } else {
                ItemStatus::Completed
            },
            title: None,
            kind: TurnItemKind::AssistantMessage {
                text: text.to_owned(),
                streaming,
                delivery: None,
            },
        },
    })
}

pub fn terminal(ctx: &TurnCtx, status: TurnStatus) -> Step {
    Step::Emit(ProviderEvent::TurnTerminal(TurnTerminal {
        provider_turn_id: ctx.provider_turn_id.clone(),
        native_thread_id: ctx.native_thread_id.clone(),
        status,
        failure: None,
        thread_disposition: ThreadDisposition::Reusable,
        usage: None,
        native_turn_id: (status == TurnStatus::Completed)
            .then(|| format!("cursor:{}", ctx.provider_turn_id)),
    }))
}

/// A turn Claude ends on the account's usage limit: the CLI's notice, then a failed terminal
/// carrying the limit and when it lifts (as the Claude adapter reports it).
pub fn usage_limited(ctx: &TurnCtx, reset_at: &str) -> Vec<Step> {
    vec![
        turn_running(ctx),
        assistant(
            ctx,
            &format!("{}:limit", ctx.provider_turn_id),
            "You've hit your 5-hour limit · resets 5:40pm (Europe/Berlin)",
            false,
        ),
        Step::Emit(ProviderEvent::TurnTerminal(TurnTerminal {
            provider_turn_id: ctx.provider_turn_id.clone(),
            native_thread_id: ctx.native_thread_id.clone(),
            status: TurnStatus::Failed,
            failure: Some(ProviderFailure {
                class: FailureClass::UsageLimit,
                message: "Claude API rate limit reached. Try again later.".into(),
                code: Some("api_error_429".into()),
                retryable: Some(true),
                reset_at: Some(reset_at.to_owned()),
            }),
            thread_disposition: ThreadDisposition::Reusable,
            usage: None,
            native_turn_id: None,
        })),
    ]
}

/// A turn that streams `text` and completes.
pub fn reply(ctx: &TurnCtx, text: &str) -> Vec<Step> {
    vec![
        turn_running(ctx),
        assistant(ctx, &format!("{}:a1", ctx.provider_turn_id), text, true),
        assistant(ctx, &format!("{}:a1", ctx.provider_turn_id), text, false),
        terminal(ctx, TurnStatus::Completed),
    ]
}

/// A turn that asks to run a command and, once answered, replies.
pub fn approval_then_reply(ctx: &TurnCtx, request_id: &str, text: &str) -> Vec<Step> {
    vec![
        turn_running(ctx),
        Step::Emit(ProviderEvent::RuntimeRequestUpdated {
            runtime_request: RuntimeRequest {
                id: request_id.to_owned(),
                provider_turn_id: ctx.provider_turn_id.clone(),
                native_request_ref: Some("cli-1".into()),
                kind: RequestKind::Command,
                status: RuntimeRequestStatus::Pending,
                decision: None,
                answers: None,
                private: Some(PrivateDetails::ClaudeTool {
                    tool: "Bash".into(),
                    input: serde_json::json!({"command": "rm -rf build"}),
                }),
            },
        }),
        Step::Emit(ProviderEvent::TurnItemUpdated {
            turn_item: TurnItem {
                id: format!("approval:{request_id}"),
                provider_turn_id: ctx.provider_turn_id.clone(),
                native_item_ref: None,
                parent_item_id: None,
                status: ItemStatus::Waiting,
                title: None,
                kind: TurnItemKind::ApprovalRequest {
                    request_id: request_id.to_owned(),
                    request_kind: RequestKind::Command,
                    prompt: Some("rm -rf build".into()),
                    reason: None,
                    app_name: None,
                    options: None,
                },
            },
        }),
        Step::AwaitResponse(request_id.to_owned()),
        assistant(ctx, &format!("{}:a1", ctx.provider_turn_id), text, false),
        terminal(ctx, TurnStatus::Completed),
    ]
}

/// The steps that open a pending user question (the `core.test.ts` fixture) and wait for its
/// answer.
pub fn ask_question(ctx: &TurnCtx, request_id: &str) -> Vec<Step> {
    let questions = vec![UserInputQuestion {
        id: "post".into(),
        header: "Review".into(),
        question: "Post it?".into(),
        options: vec![UserInputOption {
            label: "Post".into(),
            description: "Publish the draft".into(),
            value: None,
            preview: Some("Full proposed text".into()),
        }],
        multi_select: false,
        allow_custom_answer: None,
        required: None,
    }];
    vec![
        Step::Emit(ProviderEvent::RuntimeRequestUpdated {
            runtime_request: RuntimeRequest {
                id: request_id.to_owned(),
                provider_turn_id: ctx.provider_turn_id.clone(),
                native_request_ref: Some(format!("native-{request_id}")),
                kind: RequestKind::UserInput,
                status: RuntimeRequestStatus::Pending,
                decision: None,
                answers: None,
                private: None,
            },
        }),
        Step::Emit(ProviderEvent::TurnItemUpdated {
            turn_item: TurnItem {
                id: format!("question:{request_id}"),
                provider_turn_id: ctx.provider_turn_id.clone(),
                native_item_ref: None,
                parent_item_id: None,
                status: ItemStatus::Waiting,
                title: None,
                kind: TurnItemKind::UserInputRequest {
                    request_id: request_id.to_owned(),
                    questions,
                    response_mode: None,
                },
            },
        }),
        Step::AwaitResponse(request_id.to_owned()),
    ]
}

/// A turn that asks a question by message (Codex's `delivery: "async"`) and ends without
/// waiting for the answer.
pub fn ask_by_message(ctx: &TurnCtx, request_id: &str) -> Vec<Step> {
    let mut steps = ask_question(ctx, request_id);
    let Some(Step::Emit(ProviderEvent::TurnItemUpdated { turn_item })) = steps
        .iter_mut()
        .find(|step| matches!(step, Step::Emit(ProviderEvent::TurnItemUpdated { .. })))
    else {
        unreachable!("a question has an item");
    };
    let TurnItemKind::UserInputRequest { response_mode, .. } = &mut turn_item.kind else {
        unreachable!("a question item");
    };
    *response_mode = Some("message".into());
    steps.retain(|step| !matches!(step, Step::AwaitResponse(_)));
    steps.push(terminal(ctx, TurnStatus::Completed));
    steps
}

/// A turn that asks one question and, once answered, replies.
pub fn question_then_reply(ctx: &TurnCtx, request_id: &str, text: &str) -> Vec<Step> {
    let mut steps = vec![turn_running(ctx)];
    steps.extend(ask_question(ctx, request_id));
    steps.push(assistant(
        ctx,
        &format!("{}:a1", ctx.provider_turn_id),
        text,
        false,
    ));
    steps.push(terminal(ctx, TurnStatus::Completed));
    steps
}

/// A turn that starts, then waits at `gate` (so tests can act while it runs).
pub fn hold_at(ctx: &TurnCtx, gate: &str, text: &str) -> Vec<Step> {
    vec![
        turn_running(ctx),
        assistant(
            ctx,
            &format!("{}:a1", ctx.provider_turn_id),
            "working",
            true,
        ),
        Step::Gate(gate.to_owned()),
        assistant(ctx, &format!("{}:a1", ctx.provider_turn_id), text, false),
        terminal(ctx, TurnStatus::Completed),
    ]
}
