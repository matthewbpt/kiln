//! Claude Code driver: spawns the `claude` CLI in stream-json mode, one process per thread,
//! and speaks its control protocol directly (no Agent SDK). See providers.md §2.

pub mod args;
mod auth;
mod hook_subagents;
pub mod hooks;
mod mcp;
pub mod models;
pub mod replay;
mod requests;
mod session;
mod subagents;
mod terminal;
pub mod transcript;
mod turn;
mod usage;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::json;
use tokio::sync::mpsc;

use crate::capabilities::*;
use crate::error::{ProviderError, Result};
use crate::events::{ProviderEvent, ProviderSessionState, SessionStatus};
use crate::models::{ProviderModel, ProviderProbe, ProviderSkill, UsageProbe};
use crate::provider::{
    EventStream, InstanceConfig, NativeThread, OpenSessionInput, ProviderAdapter, ProviderDriver,
    ProviderInstance, ProviderSession, TerminalLaunch, driver_kind,
};
use crate::skills;
use crate::transport::{LaunchSpec, Launcher, ProcessLauncher};

/// The text under `key` of a hook's payload or a transcript's row.
fn text(value: &serde_json::Value, key: &str) -> Option<String> {
    value[key].as_str().map(str::to_owned)
}

pub use turn::{AUTH_FAILURE_MESSAGE, PLAN_CAPTURED_MESSAGE};

#[derive(Debug, Clone)]
pub struct ClaudeAdapterConfig {
    pub binary_path: PathBuf,
    /// Extra environment for every `claude` process.
    pub env: Vec<(String, String)>,
    /// The instance's `launchArgs`, appended to each session's command line.
    pub launch_args: Vec<String>,
}

impl Default for ClaudeAdapterConfig {
    fn default() -> Self {
        Self {
            binary_path: PathBuf::from("claude"),
            env: Vec::new(),
            launch_args: Vec::new(),
        }
    }
}

impl ClaudeAdapterConfig {
    /// Where Claude keeps its settings, skills and commands: `CLAUDE_CONFIG_DIR` (instance
    /// environment first), else `~/.claude`.
    fn config_dir(&self) -> Option<PathBuf> {
        let from_instance = self
            .env
            .iter()
            .find(|(key, _)| key == "CLAUDE_CONFIG_DIR")
            .map(|(_, value)| PathBuf::from(value));
        from_instance
            .or_else(|| std::env::var_os("CLAUDE_CONFIG_DIR").map(PathBuf::from))
            .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".claude")))
    }
}

pub struct ClaudeAdapter {
    config: ClaudeAdapterConfig,
    launcher: Arc<dyn Launcher>,
}

impl ClaudeAdapter {
    /// `launcher` is [`ProcessLauncher`] in production and a replay script in tests.
    pub fn new(config: ClaudeAdapterConfig, launcher: Arc<dyn Launcher>) -> Self {
        Self { config, launcher }
    }

    /// The skill folders Claude would read for `cwd`: the user's, then the project's
    /// (`discoverClaudeSkills`).
    fn skills(&self, cwd: &std::path::Path) -> Vec<ProviderSkill> {
        let mut found = self
            .config
            .config_dir()
            .map(|dir| skills::scan_skills(&dir.join("skills"), "user"))
            .unwrap_or_default();
        found.extend(skills::scan_skills(
            &cwd.join(".claude").join("skills"),
            "project",
        ));
        found
    }

    /// Asks the handshake-only process for the account's allowance (`get_usage`). Older CLIs
    /// refuse the request and a slow answer is not waited for: either way there is no reading,
    /// and the last good one stays.
    async fn usage_of(transport: &mut crate::transport::Transport) -> Option<UsageProbe> {
        const USAGE_ID: &str = "kiln_probe_usage";
        transport
            .outbound
            .send(json!({"type": "control_request", "request_id": USAGE_ID,
                         "request": {"subtype": "get_usage"}}))
            .await
            .ok()?;
        let wait = async {
            while let Some(frame) = transport.inbound.recv().await {
                let response = &frame["response"];
                if frame["type"] == "control_response" && response["request_id"] == USAGE_ID {
                    return (response["subtype"] == "success")
                        .then(|| usage::usage_response(&response["response"]));
                }
            }
            None
        };
        tokio::time::timeout(Duration::from_secs(10), wait)
            .await
            .ok()
            .flatten()
    }

    /// Spawns a handshake-only `claude` and returns the models its `initialize` reply lists.
    pub async fn probe_models(&self, cwd: PathBuf) -> Result<Vec<ProviderModel>> {
        Ok(self.probe(cwd).await?.models)
    }

    /// The same handshake, read for everything the composer offers: models, the slash commands
    /// Claude completes (built-ins, custom commands and skills) and the skill folders.
    pub async fn probe(&self, cwd: PathBuf) -> Result<ProviderProbe> {
        let spec = args::probe_launch_spec(&self.config.binary_path, &cwd, &self.config.env);
        let mut transport = self.launcher.launch(spec).await?;
        let request = json!({"type": "control_request", "request_id": "kiln_probe",
            "request": {"subtype": "initialize", "promptSuggestions": false}});
        transport
            .outbound
            .send(request)
            .await
            .map_err(|_| ProviderError::SessionClosed)?;
        let wait = async {
            while let Some(frame) = transport.inbound.recv().await {
                let response = &frame["response"];
                if frame["type"] == "control_response" && response["request_id"] == "kiln_probe" {
                    return match response["subtype"].as_str() {
                        Some("success") => Ok(ProviderProbe {
                            models: models::reported_models(&response["response"]),
                            slash_commands: skills::reported_slash_commands(&response["response"]),
                            skills: self.skills(&cwd),
                            auth: Some(auth::from_initialize(&response["response"]["account"])),
                            usage: Self::usage_of(&mut transport).await,
                        }),
                        _ => Err(ProviderError::Protocol(
                            response["error"]
                                .as_str()
                                .unwrap_or("initialize failed")
                                .into(),
                        )),
                    };
                }
            }
            Err(ProviderError::Spawn(
                transport
                    .diagnostics()
                    .unwrap_or_else(|| "claude exited during the model probe".into()),
            ))
        };
        tokio::time::timeout(Duration::from_secs(60), wait)
            .await
            .map_err(|_| ProviderError::Protocol("Claude did not answer initialize".into()))?
    }
}

#[async_trait]
impl ProviderAdapter for ClaudeAdapter {
    fn driver(&self) -> &'static str {
        driver_kind::CLAUDE_AGENT
    }

    fn capabilities(&self) -> &'static ProviderCapabilities {
        &CLAUDE_CAPABILITIES
    }

    async fn open_session(
        &self,
        input: OpenSessionInput,
    ) -> Result<(Box<dyn ProviderSession>, EventStream)> {
        let (events, stream) = mpsc::unbounded_channel();
        let _ = events.send(ProviderEvent::SessionUpdated {
            session: ProviderSessionState {
                status: SessionStatus::Starting,
                native_thread_id: input.native_thread.id().to_string(),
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
        let mut spec = args::launch_spec(&self.config.binary_path, &input, &self.config.env);
        spec.args.extend(self.config.launch_args.iter().cloned());
        let launched_with_bypass = args::launches_with_bypass(&input);
        let transport = self.launcher.launch(spec).await?;
        let session =
            session::ClaudeSession::open(&input, transport, events, launched_with_bypass).await?;
        Ok((Box::new(session), stream))
    }
}

/// The Claude driver (`"claudeAgent"`).
#[derive(Default)]
pub struct ClaudeDriver;

#[async_trait]
impl ProviderDriver for ClaudeDriver {
    fn kind(&self) -> &'static str {
        driver_kind::CLAUDE_AGENT
    }

    async fn create(&self, config: InstanceConfig) -> Result<Arc<dyn ProviderInstance>> {
        let adapter_config = ClaudeAdapterConfig {
            binary_path: config
                .binary_path
                .clone()
                .unwrap_or_else(|| PathBuf::from("claude")),
            env: config.env.clone(),
            launch_args: config.launch_args.clone(),
        };
        Ok(Arc::new(ClaudeInstance {
            id: config.instance_id,
            adapter: Arc::new(ClaudeAdapter::new(
                adapter_config,
                Arc::new(ProcessLauncher::new(config.processes.clone())),
            )),
        }))
    }
}

pub struct ClaudeInstance {
    id: String,
    adapter: Arc<ClaudeAdapter>,
}

#[async_trait]
impl ProviderInstance for ClaudeInstance {
    fn id(&self) -> &str {
        &self.id
    }

    fn adapter(&self) -> Arc<dyn ProviderAdapter> {
        self.adapter.clone()
    }

    async fn list_models(&self, cwd: PathBuf) -> Result<Vec<ProviderModel>> {
        self.adapter.probe_models(cwd).await
    }

    async fn probe(&self, cwd: PathBuf) -> Result<ProviderProbe> {
        self.adapter.probe(cwd).await
    }

    fn terminal_threads(&self) -> bool {
        true
    }

    fn terminal_launch(&self, input: &TerminalLaunch) -> Result<LaunchSpec> {
        terminal::launch_spec(&self.adapter.config, input)
    }
}

/// `ClaudeProviderCapabilitiesV2` (`ClaudeAdapterV2.ts:656-751`), with the operations this
/// adapter does not implement yet (subagent fork, background wait) switched off. Rollback is done by
/// resuming the session at the kept turn's last message (`--resume-session-at`).
pub static CLAUDE_CAPABILITIES: ProviderCapabilities = ProviderCapabilities {
    sessions: SessionCapabilities {
        supports_multiple_provider_threads_per_session: false,
        supports_model_switch_in_session: true,
        supports_provider_switching_via_handoff: true,
        supports_runtime_mode_switch_in_session: false,
        pending_requests_survive_restart: false,
    },
    threads: ThreadCapabilities {
        can_create_empty_thread: true,
        can_read_thread_snapshot: false,
        can_rollback_thread: true,
        can_fork_thread: true,
        can_fork_from_turn: true,
        can_fork_from_subagent_thread: false,
        exposes_native_thread_id: true,
    },
    turns: TurnCapabilities {
        exposes_native_turn_id: false,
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
        streams_tool_output: false,
        streams_plan_text: false,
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
        approvals_can_originate_from_subagents: false,
    },
    planning: PlanningCapabilities {
        emits_plan_updated: false,
        emits_todo_list: true,
        emits_proposed_plan: true,
        supports_structured_questions: true,
        plan_deltas_have_item_ids: false,
    },
    subagents: SubagentCapabilities {
        supports_subagents: true,
        exposes_subagent_thread_ids: false,
        emits_subagent_lifecycle: true,
        can_wait_for_subagents: false,
        can_close_subagents: false,
        can_fork_subagent_thread: false,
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
        provider_can_rollback_conversation: true,
        provider_rollback_returns_snapshot: true,
        provider_can_read_conversation_snapshot: false,
    },
    identity: IdentityCapabilities {
        native_thread_ids: RefStrength::Strong,
        native_turn_ids: RefStrength::Weak,
        native_item_ids: RefStrength::Strong,
        native_request_ids: RefStrength::Strong,
    },
    runtime_policy: RuntimePolicyCapabilities {
        enforcement: PolicyEnforcement::Native,
    },
};
