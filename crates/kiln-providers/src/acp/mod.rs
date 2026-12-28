//! A generic Agent Client Protocol (ACP) adapter: spawns an ACP agent over stdio, runs the
//! `initialize` → `session/new` handshake and drives `session/prompt` turns, mapping
//! `session/update` notifications and `session/request_permission` requests onto provider
//! events. Antigravity (`crate::antigravity`) is one *flavour* of it, set by [`AcpFlavor`].
//! See providers.md §4.

mod elicitation;
mod files;
pub mod policy;
pub mod record;
pub mod replay;
mod session;
mod turn;

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value;
use tokio::sync::mpsc;

use crate::capabilities::ProviderCapabilities;
use crate::error::Result;
use crate::events::{ProviderEvent, ProviderSessionState, SessionStatus, UserInputQuestion};
use crate::models::ProviderProbe;
use crate::provider::{
    EventStream, NativeThread, OpenSessionInput, ProviderAdapter, ProviderInstance,
    ProviderSession, RuntimeMode,
};
use crate::transport::{LaunchSpec, Launcher};
use policy::{Disposition, PolicyContext};

pub use session::AcpSessionHandle;
pub(crate) use session::config_values;

/// Read models and allowance independently. Account quotas may be available even if ACP
/// session setup fails.
pub(crate) async fn probe_with_usage(
    instance: &dyn ProviderInstance,
    cwd: PathBuf,
) -> Result<ProviderProbe> {
    let (models, usage) = tokio::join!(
        instance.list_models(cwd.clone()),
        instance.usage_limits(cwd)
    );
    Ok(ProviderProbe {
        models: models.unwrap_or_else(|error| {
            tracing::warn!(instance = %instance.id(), %error, "provider model probe failed");
            Vec::new()
        }),
        usage: usage?,
        ..ProviderProbe::default()
    })
}

/// How a flavour reloads a native session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResumeMethod {
    /// `session/resume`: no history replay (Antigravity).
    Resume,
    /// `session/load`: the agent replays history as updates first.
    Load,
}

/// The session modes an agent reported (`modes` in the `session/new` response).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ModeState {
    pub current: String,
    pub available: Vec<String>,
}

/// Everything that differs between ACP agents. All fields are plain data or function
/// pointers so a flavour is a `const`.
#[derive(Clone, Copy)]
pub struct AcpFlavor {
    /// Driver kind slug (`antigravity`, …).
    pub driver: &'static str,
    /// Name used in messages ("Antigravity").
    pub harness: &'static str,
    pub capabilities: &'static ProviderCapabilities,
    /// The auth method to `authenticate` with right after `initialize`; `None` skips it.
    pub authenticate_method: Option<&'static str>,
    /// `clientInfo.title`.
    pub client_title: Option<&'static str>,
    /// Advertise and serve `fs/read_text_file`.
    pub client_read_text_file: bool,
    pub resume_method: ResumeMethod,
    /// Rejects an agent whose reported version T3 does not support.
    pub check_version: Option<VersionCheck>,
    /// Inject the T3 MCP server as `type: http` even if the agent did not advertise
    /// `mcpCapabilities.http`.
    pub mcp_http_without_capability: bool,
    /// Send the system prompt append through `session/new._meta.antigravity.systemPrompt`
    /// when the agent advertises it; otherwise (and for other flavours) it goes into the
    /// first prompt as `<t3_code_instructions>`.
    pub system_prompt_via_meta: bool,
    /// Value of the `t3-tool-exposure` header on the injected MCP server (`deferred-proxy`
    /// for Antigravity, which freezes its toolbox per turn).
    pub mcp_tool_exposure: Option<&'static str>,
    /// Who answers a permission request.
    pub permission_disposition: fn(&PolicyContext<'_>, &Value) -> Disposition,
    /// The agent session mode a runtime mode needs, if the flavour sets one.
    pub session_mode: Option<fn(RuntimeMode, &ModeState) -> Option<String>>,
    /// Recognises an agent question delivered as a permission request.
    pub permission_question: Option<fn(&Value) -> Option<UserInputQuestion>>,
    /// Maps a model + thinking selection onto `session/new`'s config options.
    pub resolve_model: fn(&ModelRequest<'_>) -> std::result::Result<Vec<ConfigWrite>, String>,
}

/// Judges the version an agent reported in `initialize` (`None`: it reported none).
pub type VersionCheck = fn(Option<&str>) -> std::result::Result<(), String>;

/// What `resolve_model` sees.
pub struct ModelRequest<'a> {
    pub requested: &'a str,
    /// `configOptions` from the session setup response.
    pub config_options: &'a [Value],
    /// `models.availableModels` ids and `models.currentModelId`.
    pub available_models: &'a [String],
    pub current_model: Option<&'a str>,
}

/// A write to make so the session uses the requested model.
#[derive(Debug, Clone, PartialEq)]
pub enum ConfigWrite {
    /// `session/set_config_option {configId, value}`.
    Option { id: String, value: Value },
    /// `session/set_model {modelId}`.
    Model(String),
}

/// A generic ACP agent with no flavour-specific behaviour.
pub const GENERIC_ACP: AcpFlavor = AcpFlavor {
    driver: "acpRegistry",
    harness: "ACP agent",
    capabilities: &capabilities::ACP_CAPABILITIES,
    authenticate_method: None,
    client_title: None,
    client_read_text_file: false,
    resume_method: ResumeMethod::Load,
    check_version: None,
    mcp_http_without_capability: false,
    system_prompt_via_meta: false,
    mcp_tool_exposure: None,
    permission_disposition: policy::disposition_for_tool_call,
    session_mode: None,
    permission_question: None,
    resolve_model: resolve_model_generic,
};

/// Generic agents list models under `models`; switch with `session/set_model` when the
/// requested model is offered and is not already current.
fn resolve_model_generic(
    request: &ModelRequest<'_>,
) -> std::result::Result<Vec<ConfigWrite>, String> {
    let wanted = request.requested;
    if wanted.is_empty()
        || request.current_model == Some(wanted)
        || !request.available_models.iter().any(|m| m == wanted)
    {
        return Ok(Vec::new());
    }
    Ok(vec![ConfigWrite::Model(wanted.to_string())])
}

pub mod capabilities;

/// Where and how to start the agent.
#[derive(Debug, Clone)]
pub struct AcpAdapterConfig {
    pub binary_path: PathBuf,
    /// Arguments after the binary, e.g. `acp --app-data-dir antigravity-acp`.
    pub args: Vec<String>,
    /// Extra environment for every process.
    pub env: Vec<(String, String)>,
    /// Besides `cwd`, where the agent may read files through `fs/read_text_file`
    /// (T3's attachments directory).
    pub extra_file_roots: Vec<PathBuf>,
}

pub struct AcpAdapter {
    flavor: AcpFlavor,
    config: AcpAdapterConfig,
    launcher: Arc<dyn Launcher>,
}

impl AcpAdapter {
    /// `launcher` is `ProcessLauncher` in production and a replay script in tests.
    pub fn new(flavor: AcpFlavor, config: AcpAdapterConfig, launcher: Arc<dyn Launcher>) -> Self {
        Self {
            flavor,
            config,
            launcher,
        }
    }

    pub fn launch_spec(&self, input: &OpenSessionInput) -> LaunchSpec {
        let mut env = self.config.env.clone();
        env.push(("T3CODE_THREAD_ID".into(), input.thread_id.clone()));
        if let Some(mcp) = &input.mcp {
            env.push(("T3_ACP_MCP_ENDPOINT".into(), mcp.endpoint.clone()));
            env.push((
                "T3_ACP_MCP_AUTHORIZATION".into(),
                mcp.authorization_header.clone(),
            ));
        }
        LaunchSpec {
            program: self.config.binary_path.clone(),
            args: self.config.args.clone(),
            cwd: input.cwd.clone(),
            env,
            env_remove: Vec::new(),
            socket: None,
        }
    }
}

#[async_trait]
impl ProviderAdapter for AcpAdapter {
    fn driver(&self) -> &'static str {
        self.flavor.driver
    }

    fn capabilities(&self) -> &'static ProviderCapabilities {
        self.flavor.capabilities
    }

    async fn open_session(
        &self,
        input: OpenSessionInput,
    ) -> Result<(Box<dyn ProviderSession>, EventStream)> {
        let (events, stream) = mpsc::unbounded_channel();
        let (native_id, phase) = match &input.native_thread {
            // The agent assigns ids to new sessions; the first `ready` event carries it.
            NativeThread::Start(_) | NativeThread::Fork { .. } => (String::new(), "launch"),
            NativeThread::Resume(id) => (id.clone(), "resume"),
        };
        let _ = events.send(ProviderEvent::SessionUpdated {
            session: ProviderSessionState {
                status: SessionStatus::Starting,
                native_thread_id: native_id,
                cwd: input.cwd.to_string_lossy().into_owned(),
                model: Some(input.model_selection.model.clone()).filter(|m| !m.is_empty()),
                startup_phase: Some(phase.into()),
                last_error: None,
            },
        });
        let transport = self.launcher.launch(self.launch_spec(&input)).await?;
        let session = session::open(
            self.flavor,
            &self.config.extra_file_roots,
            input,
            transport,
            events,
        )
        .await?;
        Ok((Box::new(session), stream))
    }
}
