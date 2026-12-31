//! Codex driver: one `codex app-server` per provider instance, serving many threads over
//! JSON-RPC on a private Unix socket, or on standard input and output without one. See
//! providers.md §3.

mod elicitation;
mod mcp_sign_in;
pub mod models;
pub mod policy;
pub mod replay;
mod reset;
mod server;
mod session;
mod skills;
pub mod socket;
mod subagents;
mod turn;
pub mod usage;

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use serde_json::json;
use tokio::sync::{Mutex, mpsc};

use crate::capabilities::*;
use crate::cli::{AttachCli, AttachedCli};
use crate::error::{ProviderError, Result};
use crate::events::{ProviderEvent, ProviderSessionState, SessionStatus};
use crate::models::{ProviderModel, ProviderProbe, ProviderSkill, UsageProbe};
use crate::provider::{
    EventStream, InstanceConfig, NativeThread, OpenSessionInput, ProviderAdapter, ProviderDriver,
    ProviderInstance, ProviderSession, driver_kind,
};
use crate::transport::{LaunchSpec, Launcher, ProcessLauncher};
use server::AppServer;
use socket::SocketLauncher;

/// T3's budget for what a probe asks besides the models (`CODEX_AUTH_PROBE_TIMEOUT_MS`).
const SKILLS_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

#[derive(Debug, Clone)]
pub struct CodexAdapterConfig {
    pub binary_path: PathBuf,
    /// Extra environment for the `codex` process.
    pub env: Vec<(String, String)>,
    /// Extra arguments after `app-server -c thread_unload_delay_secs=0`.
    pub launch_args: Vec<String>,
}

impl Default for CodexAdapterConfig {
    fn default() -> Self {
        Self {
            binary_path: PathBuf::from("codex"),
            env: Vec::new(),
            launch_args: Vec::new(),
        }
    }
}

pub struct CodexAdapter {
    config: CodexAdapterConfig,
    launcher: Arc<dyn Launcher>,
    /// The shared app-server; replaced when its process has exited.
    server: Mutex<Option<Arc<AppServer>>>,
    /// The latest app-server listens on a socket.
    on_socket: AtomicBool,
}

impl CodexAdapter {
    /// `launcher` is [`SocketLauncher`] in production and a replay script in tests.
    pub fn new(config: CodexAdapterConfig, launcher: Arc<dyn Launcher>) -> Self {
        Self {
            config,
            launcher,
            server: Mutex::new(None),
            on_socket: AtomicBool::new(false),
        }
    }

    /// The `codex app-server` arguments (`codexLaunchArgs.ts`).
    pub fn launch_args(config: &CodexAdapterConfig) -> Vec<String> {
        let mut args = vec![
            "app-server".to_string(),
            "-c".to_string(),
            "thread_unload_delay_secs=0".to_string(),
        ];
        args.extend(config.launch_args.iter().cloned());
        args
    }

    fn launch_spec(&self, cwd: &std::path::Path) -> LaunchSpec {
        let mut env = self.config.env.clone();
        env.push((
            "CODEX_INTERNAL_ORIGINATOR_OVERRIDE".into(),
            "T3 Code".into(),
        ));
        LaunchSpec {
            program: self.config.binary_path.clone(),
            args: Self::launch_args(&self.config),
            cwd: cwd.to_path_buf(),
            env,
            env_remove: Vec::new(),
            socket: None,
        }
    }

    /// The running app-server, starting one if there is none (or it exited).
    async fn server(&self, cwd: &std::path::Path) -> Result<Arc<AppServer>> {
        let mut slot = self.server.lock().await;
        if let Some(server) = slot.as_ref().filter(|s| !s.is_closed()) {
            return Ok(server.clone());
        }
        let server = AppServer::start(self.launcher.as_ref(), self.launch_spec(cwd)).await?;
        self.on_socket
            .store(server.socket.is_some(), Ordering::Relaxed);
        *slot = Some(server.clone());
        Ok(server)
    }

    /// Whether Codex's own CLI can attach. `false` until an app-server has run.
    pub fn takes_cli(&self) -> bool {
        self.on_socket.load(Ordering::Relaxed)
    }

    /// See [`ProviderInstance::attach_cli`].
    pub async fn attach_cli(&self, input: AttachCli) -> Result<AttachedCli> {
        let server = self.server(&input.cwd).await?;
        let (cwd, prompt) = (input.cwd.clone(), input.first_prompt.clone());
        let attached = session::attach_cli(server, input).await?;
        Ok(AttachedCli {
            launch: LaunchSpec {
                program: self.config.binary_path.clone(),
                args: session::cli_arguments(
                    &attached.native_thread_id,
                    &attached.socket,
                    prompt.as_deref(),
                ),
                cwd,
                env: self.config.env.clone(),
                env_remove: Vec::new(),
                socket: None,
            },
            native_thread_id: attached.native_thread_id,
            steps: attached.steps,
            control: attached.control,
        })
    }

    /// The skills Codex offers in `cwd` (`skills/list`): the user's, the project's, and those of
    /// enabled plugins. The app-server keeps what it read before, so it is told to read again.
    pub async fn skills(&self, cwd: &std::path::Path) -> Result<Vec<ProviderSkill>> {
        let server = self.server(cwd).await?;
        let cwd = cwd.to_string_lossy();
        let reply = server
            .peer
            .request_with_timeout(
                "skills/list",
                json!({"cwds": [cwd], "forceReload": true}),
                SKILLS_TIMEOUT,
            )
            .await
            .map_err(|e| ProviderError::Protocol(e.to_string()))?;
        skills::listed_skills(&reply, &cwd)
            .ok_or_else(|| ProviderError::Protocol("unreadable skills/list answer".into()))
    }

    /// See [`ProviderInstance::probe`]. A Codex that cannot list its skills or its allowance
    /// reports none; the models are required.
    pub async fn probe(&self, cwd: &std::path::Path) -> Result<ProviderProbe> {
        // Started once, before the requests that share it.
        self.server(cwd).await?;
        let (usage, models, skills) = tokio::join!(
            self.probe_usage(cwd),
            self.probe_models(cwd.to_path_buf()),
            self.skills(cwd),
        );
        Ok(ProviderProbe {
            models: models?,
            slash_commands: Vec::new(),
            skills: skills.unwrap_or_else(|error| {
                tracing::warn!(%error, "Codex did not list its skills");
                Vec::new()
            }),
            usage,
            auth: None,
        })
    }

    /// The account's allowance (`account/rateLimits/read`). A failure is no answer, not a
    /// verdict: signed-out or older Codex builds simply show no limits.
    pub async fn probe_usage(&self, cwd: &std::path::Path) -> Option<UsageProbe> {
        let server = self.server(cwd).await.ok()?;
        let reply = server
            .peer
            .request_with_timeout(
                "account/rateLimits/read",
                json!({}),
                std::time::Duration::from_secs(15),
            )
            .await
            .ok()?;
        let snapshot = reset::snapshot_of_read(&reply);
        Some(UsageProbe::Windows {
            windows: usage::usage_windows(snapshot),
            zero_spend_cap: false,
        })
    }

    /// Lists the models Codex offers (`model/list`, all pages).
    pub async fn probe_models(&self, cwd: PathBuf) -> Result<Vec<ProviderModel>> {
        let server = self.server(&cwd).await?;
        let mut models = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let params = match &cursor {
                Some(cursor) => json!({"cursor": cursor}),
                None => json!({}),
            };
            let page = server
                .peer
                .request_with_timeout("model/list", params, std::time::Duration::from_secs(60))
                .await
                .map_err(|e| ProviderError::Protocol(e.to_string()))?;
            models.extend(models::listed_models(&page));
            match page["nextCursor"].as_str() {
                Some(next) => cursor = Some(next.to_string()),
                None => break,
            }
        }
        Ok(models)
    }
}

#[async_trait]
impl ProviderAdapter for CodexAdapter {
    fn driver(&self) -> &'static str {
        driver_kind::CODEX
    }

    fn capabilities(&self) -> &'static ProviderCapabilities {
        &CODEX_CAPABILITIES
    }

    /// Opens (or resumes) one Codex thread. Codex picks the thread id, so `NativeThread::Start`
    /// carries no id of use: read it back from [`ProviderSession::native_thread_id`].
    async fn open_session(
        &self,
        input: OpenSessionInput,
    ) -> Result<(Box<dyn ProviderSession>, EventStream)> {
        let (events, stream) = mpsc::unbounded_channel();
        let _ = events.send(ProviderEvent::SessionUpdated {
            session: ProviderSessionState {
                status: SessionStatus::Starting,
                native_thread_id: match &input.native_thread {
                    NativeThread::Start(_) | NativeThread::Fork { .. } => String::new(),
                    NativeThread::Resume(id) => id.clone(),
                },
                cwd: input.cwd.to_string_lossy().into_owned(),
                model: Some(input.model_selection.model.clone()).filter(|m| !m.is_empty()),
                startup_phase: Some(
                    match input.native_thread {
                        NativeThread::Start(_) => "launch",
                        NativeThread::Resume(_) | NativeThread::Fork { .. } => "resume",
                    }
                    .into(),
                ),
                last_error: None,
            },
        });
        let server = self.server(&input.cwd).await?;
        let session = session::CodexSession::open(server, &input, events).await?;
        Ok((Box::new(session), stream))
    }
}

/// The Codex driver (`"codex"`).
#[derive(Default)]
pub struct CodexDriver;

#[async_trait]
impl ProviderDriver for CodexDriver {
    fn kind(&self) -> &'static str {
        driver_kind::CODEX
    }

    async fn create(&self, config: InstanceConfig) -> Result<Arc<dyn ProviderInstance>> {
        let adapter_config = CodexAdapterConfig {
            binary_path: config
                .binary_path
                .clone()
                .unwrap_or_else(|| PathBuf::from("codex")),
            env: config.env.clone(),
            // The instance's own arguments, then the environment's (`codexLaunchArgs.ts`).
            launch_args: config
                .launch_args
                .iter()
                .cloned()
                .chain(launch_args_from_env())
                .collect(),
        };
        Ok(Arc::new(CodexInstance {
            id: config.instance_id,
            adapter: Arc::new(CodexAdapter::new(
                adapter_config,
                Arc::new(SocketLauncher::new(Arc::new(ProcessLauncher::new(
                    config.processes.clone(),
                )))),
            )),
        }))
    }
}

/// `T3CODE_CODEX_LAUNCH_ARGS` appends launch arguments (`codexLaunchArgs.ts`).
fn launch_args_from_env() -> Vec<String> {
    std::env::var("T3CODE_CODEX_LAUNCH_ARGS")
        .map(|raw| raw.split_whitespace().map(String::from).collect())
        .unwrap_or_default()
}

pub struct CodexInstance {
    id: String,
    adapter: Arc<CodexAdapter>,
}

#[async_trait]
impl ProviderInstance for CodexInstance {
    fn id(&self) -> &str {
        &self.id
    }

    fn adapter(&self) -> Arc<dyn ProviderAdapter> {
        self.adapter.clone()
    }

    fn terminal_threads(&self) -> bool {
        self.adapter.takes_cli()
    }

    fn cli_attaches(&self) -> bool {
        true
    }

    async fn attach_cli(&self, input: AttachCli) -> Result<AttachedCli> {
        self.adapter.attach_cli(input).await
    }

    async fn list_models(&self, cwd: PathBuf) -> Result<Vec<ProviderModel>> {
        self.adapter.probe_models(cwd).await
    }

    async fn probe(&self, cwd: PathBuf) -> Result<ProviderProbe> {
        self.adapter.probe(&cwd).await
    }

    async fn workspace_skills(&self, cwd: PathBuf) -> Result<Option<Vec<ProviderSkill>>> {
        self.adapter.skills(&cwd).await.map(Some)
    }
}

/// `CodexProviderCapabilitiesV2` (`CodexAdapterV2.ts:355-452`), with the operations this
/// adapter does not implement yet (rollback, fork, snapshot reads) switched off.
pub static CODEX_CAPABILITIES: ProviderCapabilities = ProviderCapabilities {
    sessions: SessionCapabilities {
        supports_multiple_provider_threads_per_session: true,
        supports_model_switch_in_session: true,
        supports_provider_switching_via_handoff: true,
        supports_runtime_mode_switch_in_session: true,
        pending_requests_survive_restart: false,
    },
    threads: ThreadCapabilities {
        can_create_empty_thread: true,
        can_read_thread_snapshot: false,
        can_rollback_thread: false,
        can_fork_thread: true,
        can_fork_from_turn: true,
        can_fork_from_subagent_thread: true,
        exposes_native_thread_id: true,
    },
    turns: TurnCapabilities {
        exposes_native_turn_id: true,
        emits_turn_started: true,
        emits_turn_completed: true,
        supports_interrupt: true,
        supports_native_resume: true,
        supports_active_steering: true,
        supports_steering_by_interrupt_restart: false,
        supports_queued_messages: true,
        terminal_status_quality: RefStrength::Strong,
    },
    streaming: StreamingCapabilities {
        streams_assistant_text: true,
        streams_reasoning: true,
        streams_tool_output: true,
        streams_plan_text: true,
        emits_message_completed: true,
    },
    tools: ToolCapabilities {
        exposes_tool_item_ids: true,
        emits_tool_started: true,
        emits_tool_completed: true,
        emits_tool_output: true,
        supports_mcp_tools: true,
        supports_dynamic_tool_callbacks: false,
    },
    approvals: ApprovalCapabilities {
        supports_command_approval: true,
        supports_file_read_approval: true,
        supports_file_change_approval: true,
        supports_apply_patch_approval: false,
        approvals_have_native_request_ids: true,
        approval_callbacks_are_live_only: true,
        approvals_can_originate_from_subagents: true,
    },
    planning: PlanningCapabilities {
        emits_plan_updated: true,
        emits_todo_list: true,
        emits_proposed_plan: true,
        supports_structured_questions: true,
        plan_deltas_have_item_ids: true,
    },
    subagents: SubagentCapabilities {
        supports_subagents: true,
        exposes_subagent_thread_ids: true,
        emits_subagent_lifecycle: true,
        can_wait_for_subagents: true,
        can_close_subagents: true,
        can_fork_subagent_thread: true,
    },
    context: ContextCapabilities {
        accepts_system_context: true,
        accepts_developer_context: true,
        accepts_synthetic_user_context: true,
        can_generate_summaries: true,
        can_consume_handoff_summaries: true,
        supports_delta_handoff: true,
        supports_full_thread_handoff: true,
        max_recommended_handoff_chars: None,
    },
    checkpointing: CheckpointCapabilities {
        app_can_checkpoint_filesystem: true,
        supports_nested_checkpoint_scopes: true,
        provider_can_rollback_conversation: false,
        provider_rollback_returns_snapshot: false,
        provider_can_read_conversation_snapshot: false,
    },
    identity: IdentityCapabilities {
        native_thread_ids: RefStrength::Strong,
        native_turn_ids: RefStrength::Strong,
        native_item_ids: RefStrength::Strong,
        native_request_ids: RefStrength::Strong,
    },
    runtime_policy: RuntimePolicyCapabilities {
        enforcement: PolicyEnforcement::Native,
    },
};
