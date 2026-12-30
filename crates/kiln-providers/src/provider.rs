//! The provider trait set (providers.md §7.2): driver → instance → adapter → session.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Map, Value};
use tokio::sync::mpsc;

use crate::capabilities::ProviderCapabilities;
use crate::cli::{AttachCli, AttachedCli};
use crate::error::{ProviderError, Result};
use crate::events::{ApprovalDecision, ProviderEvent};
use crate::models::{ModelSelection, ProviderModel, ProviderProbe, ProviderSkill};
use crate::transport::LaunchSpec;

/// Driver kind slugs (`ProviderDriverKind`).
pub mod driver_kind {
    pub const CLAUDE_AGENT: &str = "claudeAgent";
    pub const CODEX: &str = "codex";
    pub const ANTIGRAVITY: &str = "antigravity";
    /// Mistral Vibe (vibe-acp). Kiln-only: T3's `ProviderDriverKind` is an open slug, and
    /// the compatibility oracle (VIB1, T3 v0.1.14 web client) shows a `"vibe"` provider
    /// generically (slug name, "VI" monogram, "not available in this build" in its
    /// settings) and still picks its models and runs its threads.
    pub const VIBE: &str = "vibe";
}

/// A session's single-consumer event stream. It ends when the session's actor stops.
pub type EventStream = mpsc::UnboundedReceiver<ProviderEvent>;

/// One kind of provider ("claudeAgent", "codex", …). Creates independent instances.
#[async_trait]
pub trait ProviderDriver: Send + Sync {
    fn kind(&self) -> &'static str;
    async fn create(&self, config: InstanceConfig) -> Result<Arc<dyn ProviderInstance>>;
}

/// Per-instance settings, e.g. "Claude (work account)".
#[derive(Debug, Clone, Default, PartialEq)]
pub struct InstanceConfig {
    pub instance_id: String,
    /// The provider binary; `None` uses the driver's default name on `PATH`.
    pub binary_path: Option<PathBuf>,
    /// Extra environment for every process this instance starts.
    pub env: Vec<(String, String)>,
    /// Extra CLI arguments for each session's process (T3's `launchArgs`, already split).
    pub launch_args: Vec<String>,
    /// What this instance's processes run under.
    pub processes: crate::process::Supervisor,
}

/// One configured provider instance.
#[async_trait]
pub trait ProviderInstance: Send + Sync {
    fn id(&self) -> &str;
    fn adapter(&self) -> Arc<dyn ProviderAdapter>;
    /// Asks the provider which models it offers (a probe; no model call).
    async fn list_models(&self, cwd: PathBuf) -> Result<Vec<ProviderModel>>;
    /// Everything the composer needs to know about the provider in `cwd`: models, slash commands
    /// and skills. Providers that learn more than the models from their handshake override this
    /// to ask once; the default asks for the models only.
    async fn probe(&self, cwd: PathBuf) -> Result<ProviderProbe> {
        Ok(ProviderProbe {
            models: self.list_models(cwd).await?,
            ..ProviderProbe::default()
        })
    }

    /// The skills on offer in `cwd` alone, read afresh. `None`: this provider reports skills only
    /// with [`Self::probe`].
    async fn workspace_skills(&self, _cwd: PathBuf) -> Result<Option<Vec<ProviderSkill>>> {
        Ok(None)
    }

    /// Refreshes account allowance without opening a model probe, when supported.
    async fn usage_limits(&self, cwd: PathBuf) -> Result<Option<crate::models::UsageProbe>> {
        Ok(self.probe(cwd).await?.usage)
    }

    /// Whether the provider's own CLI can run a Terminal thread. For one that attaches to the
    /// provider's server, only once that is known to take it.
    fn terminal_threads(&self) -> bool {
        false
    }

    /// Whether the CLI attaches to the provider's server ([`Self::attach_cli`]), rather than
    /// reporting through hooks ([`Self::terminal_launch`]).
    fn cli_attaches(&self) -> bool {
        false
    }

    /// Opens a Terminal thread's conversation and prepares the CLI that is to attach to it.
    async fn attach_cli(&self, _input: AttachCli) -> Result<AttachedCli> {
        Err(ProviderError::Unsupported {
            driver: self.adapter().driver(),
            operation: "terminal threads",
        })
    }

    /// How to start the provider's own CLI for a Terminal thread, reporting through hooks.
    fn terminal_launch(&self, _input: &TerminalLaunch) -> Result<LaunchSpec> {
        Err(ProviderError::Unsupported {
            driver: self.adapter().driver(),
            operation: "terminal threads",
        })
    }
}

/// One launch of a provider's own CLI.
#[derive(Debug, Clone)]
pub struct TerminalLaunch {
    pub cwd: PathBuf,
    pub model_selection: ModelSelection,
    pub runtime_policy: RuntimePolicy,
    pub native_thread: NativeThread,
    /// What the user typed before the CLI opened.
    pub first_prompt: Option<String>,
    /// T3's own MCP server for this thread, with this launch's token.
    pub mcp: Option<McpServerConfig>,
    /// Text appended to the provider's system prompt.
    pub append_system_prompt: Option<String>,
    /// An empty folder of this launch alone, which only the user can read. Tokens and settings
    /// for the CLI go in files there; it is removed once the CLI has ended.
    pub private_dir: PathBuf,
    /// Where the CLI reports what it does.
    pub hooks: HookEndpoint,
}

/// Where a CLI's hooks go. It is made for one launch, and stops working when that ends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HookEndpoint {
    pub url: String,
    /// The full header value, `"Bearer <token>"`. It must not show in the process arguments.
    pub authorization_header: String,
    /// The longest the server keeps a hook waiting before a turn may go on.
    pub hold: Duration,
    /// How long a permission request can be answered through its hook. The CLI's own prompt can
    /// be used meanwhile, and after.
    pub answer_hold: Duration,
}

/// Opens sessions for one instance.
#[async_trait]
pub trait ProviderAdapter: Send + Sync {
    fn driver(&self) -> &'static str;
    fn capabilities(&self) -> &'static ProviderCapabilities;
    /// Starts (or resumes) the native thread described by `input`. Returns once the provider
    /// has answered its handshake; progress arrives on the returned stream.
    async fn open_session(
        &self,
        input: OpenSessionInput,
    ) -> Result<(Box<dyn ProviderSession>, EventStream)>;
}

/// A live session bound to one native thread. Optional operations default to `Unsupported`;
/// `ProviderAdapter::capabilities` says which ones the orchestrator may call.
#[async_trait]
pub trait ProviderSession: Send + Sync {
    fn native_thread_id(&self) -> &str;
    /// Models the provider reported during its handshake.
    fn models(&self) -> Vec<ProviderModel>;
    /// Sends a user message and starts a turn. Returns once the message is written.
    async fn start_turn(&self, input: TurnInput) -> Result<()>;
    /// Injects a message into the running turn.
    async fn steer_turn(&self, _input: SteerInput) -> Result<()> {
        Err(ProviderError::Unsupported {
            driver: "unknown",
            operation: "steer_turn",
        })
    }
    /// Starts the turn the provider began on its own (after a
    /// [`ProviderEvent::WakeRequested`](crate::events::ProviderEvent::WakeRequested)): nothing is
    /// sent; the turn shows what the provider does, and ends with a `turn.terminal`.
    async fn start_wake_turn(&self, _input: TurnInput) -> Result<()> {
        Err(ProviderError::Unsupported {
            driver: "unknown",
            operation: "start_wake_turn",
        })
    }
    /// Marks background tasks as waited on (`awaited`) or not (`t3_background_wait`). Returns
    /// the ids the session knows as running.
    async fn await_background_tasks(
        &self,
        _task_ids: Vec<String>,
        _awaited: bool,
    ) -> Result<Vec<String>> {
        Err(ProviderError::Unsupported {
            driver: "unknown",
            operation: "await_background_tasks",
        })
    }
    /// Uses this selection from the next turn on. `Unsupported`: the caller reopens the session.
    async fn apply_model_selection(&self, _selection: ModelSelection) -> Result<()> {
        Err(ProviderError::Unsupported {
            driver: "unknown",
            operation: "apply_model_selection",
        })
    }
    /// Asks the provider to stop the running turn; the turn ends with a `turn.terminal`.
    async fn interrupt_turn(&self, provider_turn_id: &str) -> Result<()>;
    /// Answers a pending approval or question.
    async fn respond_to_runtime_request(&self, response: RuntimeRequestResponse) -> Result<()>;
    /// Applies a changed runtime policy (e.g. entering or leaving plan mode) live.
    async fn apply_runtime_policy(&self, _policy: RuntimePolicy) -> Result<()> {
        Err(ProviderError::Unsupported {
            driver: "unknown",
            operation: "apply_runtime_policy",
        })
    }
    /// Starts an MCP server's sign-in in this live session. Returns the page to approve it on,
    /// or `None` when the server needs no sign-in any more. Failures are
    /// [`ProviderError::McpSignIn`] with text safe to show.
    async fn mcp_sign_in_start(&self, _server: &str) -> Result<Option<String>> {
        Err(ProviderError::Unsupported {
            driver: "unknown",
            operation: "mcp_sign_in_start",
        })
    }
    /// Finishes a sign-in `callback_url` (the address the browser reached after approving) belongs
    /// to, unless the provider already finished it, and connects the server in this session.
    async fn mcp_sign_in_complete(&self, _server: &str, _callback_url: &str) -> Result<()> {
        Err(ProviderError::Unsupported {
            driver: "unknown",
            operation: "mcp_sign_in_complete",
        })
    }
    /// Connects an MCP server again in this live session, so a new sign-in takes effect.
    async fn mcp_sign_in_reconnect(&self, _server: &str) -> Result<()> {
        Err(ProviderError::Unsupported {
            driver: "unknown",
            operation: "mcp_sign_in_reconnect",
        })
    }
    /// Stops the provider process.
    async fn close(self: Box<Self>);
}

#[derive(Debug, Clone)]
pub struct OpenSessionInput {
    /// The app thread id; exported to the agent as `T3CODE_THREAD_ID`.
    pub thread_id: String,
    pub cwd: PathBuf,
    pub model_selection: ModelSelection,
    pub runtime_policy: RuntimePolicy,
    pub native_thread: NativeThread,
    /// T3's own MCP server for this thread (providers.md §5).
    pub mcp: Option<McpServerConfig>,
    /// Extra directories the agent may access besides `cwd`.
    pub additional_directories: Vec<PathBuf>,
    /// Text appended to the provider's system prompt (T3 runtime/orchestration instructions).
    pub append_system_prompt: Option<String>,
    pub title: Option<String>,
    /// Claude only: resume the native thread as it stood at this message (the rewind point of
    /// a checkpoint rollback), not at its latest message.
    pub resume_session_at: Option<String>,
}

/// Which native thread a session binds to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NativeThread {
    /// A new native thread with this id (the caller picks it, as T3 does for Claude).
    Start(String),
    /// An existing native thread, reloaded from the provider's own history.
    Resume(String),
    /// A new native thread that starts as `source` stood after its turn `through` (inclusive);
    /// `source` is left as it is. `id` is the one we propose for it: a provider that picks its
    /// own reports it as [`ProviderSession::native_thread_id`].
    Fork {
        source: String,
        through: String,
        id: String,
    },
}

impl NativeThread {
    pub fn start_new() -> Self {
        Self::Start(uuid::Uuid::new_v4().to_string())
    }

    pub fn id(&self) -> &str {
        match self {
            Self::Start(id) | Self::Resume(id) | Self::Fork { id, .. } => id,
        }
    }
}

/// `McpProviderSessionConfig`: where the thread's T3 MCP server lives and how to authenticate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpServerConfig {
    pub endpoint: String,
    /// The full header value, `"Bearer <token>"`.
    pub authorization_header: String,
}

/// `ProviderAdapterV2RuntimePolicy`, reduced to what the adapters here act on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RuntimePolicy {
    pub runtime_mode: RuntimeMode,
    pub interaction_mode: InteractionMode,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuntimeMode {
    ApprovalRequired,
    AutoAcceptEdits,
    Auto,
    FullAccess,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InteractionMode {
    Default,
    Plan,
}

/// A file a message carries, already on disk (T3's attachments directory).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnAttachment {
    /// `"image"` or `"file"`.
    pub kind: String,
    pub id: String,
    pub name: String,
    pub mime_type: String,
    pub path: PathBuf,
}

impl TurnAttachment {
    /// An image the provider can be sent as one (`isProviderNativeImageAttachment`).
    pub fn is_native_image(&self) -> bool {
        self.kind == "image"
            && matches!(
                self.mime_type.to_ascii_lowercase().as_str(),
                "image/gif" | "image/jpeg" | "image/png" | "image/webp"
            )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TurnMessage {
    pub message_id: String,
    pub text: String,
    pub attachments: Vec<TurnAttachment>,
}

impl TurnMessage {
    /// The text with a line naming where each attachment is saved, so an agent that cannot take
    /// an image natively can still open it (`providerMessageTextWithAttachmentPaths`).
    pub fn text_with_attachment_paths(&self) -> String {
        let mut text = self.text.clone();
        for attachment in &self.attachments {
            let note = format!(
                "[Attached {} \"{}\" is saved at: {}]",
                attachment.kind,
                attachment.name,
                attachment.path.display()
            );
            text = if text.is_empty() {
                note
            } else {
                format!("{text}\n\n{note}")
            };
        }
        text
    }
}

/// The image type a file's leading bytes declare (`imageMimeTypeFromBytes`).
pub fn image_mime_from_bytes(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        Some("image/jpeg")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnInput {
    /// The orchestrator's id for the provider turn; every event for the turn carries it.
    pub provider_turn_id: String,
    pub message: TurnMessage,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SteerInput {
    pub provider_turn_id: String,
    pub message: TurnMessage,
}

/// `respondToRuntimeRequest` input: a decision for an approval, answers for a question.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct RuntimeRequestResponse {
    pub request_id: String,
    pub decision: Option<ApprovalDecision>,
    pub feedback: Option<String>,
    /// Question id → answer (a string, or an array of strings for multi-select).
    pub answers: Option<Map<String, Value>>,
}
