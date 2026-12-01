//! The provider trait set (providers.md §7.2): driver → instance → adapter → session.

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{Map, Value};
use tokio::sync::mpsc;

use crate::capabilities::ProviderCapabilities;
use crate::error::{ProviderError, Result};
use crate::events::{ApprovalDecision, ProviderEvent};
use crate::models::{ModelSelection, ProviderModel};

/// Driver kind slugs (`ProviderDriverKind`).
pub mod driver_kind {
    pub const CLAUDE_AGENT: &str = "claudeAgent";
    pub const CODEX: &str = "codex";
    pub const ANTIGRAVITY: &str = "antigravity";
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
#[derive(Debug, Clone, Default)]
pub struct InstanceConfig {
    pub instance_id: String,
    /// The provider binary; `None` uses the driver's default name on `PATH`.
    pub binary_path: Option<PathBuf>,
    /// Extra environment for every process this instance starts.
    pub env: Vec<(String, String)>,
}

/// One configured provider instance.
#[async_trait]
pub trait ProviderInstance: Send + Sync {
    fn id(&self) -> &str;
    fn adapter(&self) -> Arc<dyn ProviderAdapter>;
    /// Asks the provider which models it offers (a probe; no model call).
    async fn list_models(&self, cwd: PathBuf) -> Result<Vec<ProviderModel>>;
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
}

impl NativeThread {
    pub fn start_new() -> Self {
        Self::Start(uuid::Uuid::new_v4().to_string())
    }

    pub fn id(&self) -> &str {
        match self {
            Self::Start(id) | Self::Resume(id) => id,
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnMessage {
    pub message_id: String,
    pub text: String,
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
