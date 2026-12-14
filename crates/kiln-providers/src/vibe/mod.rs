//! Mistral Vibe (vibe-acp) as an ACP flavour: how to launch its Agent Client Protocol
//! server, how runtime modes map onto Vibe's approval policies, and how models are chosen.
//! This is a skeleton: every point marked SPIKE needs checking against a live vibe-acp
//! before the driver ships (see the PR description and docs/reference/providers.md).
//!
//! # Invocation
//!
//! Vibe ships a separate ACP entry point, vibe-acp (JSON-RPC 2.0 over stdio: the same
//! server Zed and JetBrains drive). Kiln runs it in the thread's directory with the
//! instance's environment; VIBE_HOME selects the config home when settings set one. The
//! Mistral API key comes from the environment (MISTRAL_API_KEY) or the user's vibe
//! sign-in; Kiln never handles one itself.
//!
//! # Approval policies
//!
//! vibe enforces its own approval policies (ask, accept-edits, smart-approve,
//! auto-approve). ['policy'][self::policy] maps Kiln's runtime modes onto them as ACP
//! session modes when the handshake offers them; whatever still asks is answered from the
//! generic ACP table.
//!
//! # What the spike against a live vibe-acp 3.2.3 settled
//!
//! No `authenticate` is needed (the only auth method is `browser-auth`, and an
//! already-signed-in install works without it; a session that cannot reach the model
//! fails the prompt loudly, e.g. `-31202 model_requires_upgrade`). The handshake reports
//! `loadSession: true` and `mcpCapabilities.http: true`: resume replays history through
//! `session/load`, and the thread's T3 MCP server goes over HTTP in `session/new`
//! exactly as the generic adapter sends it (a per-session `VIBE_HOME` config also
//! works, but is not needed). Session modes arrive as `modes` (ids below in
//! [policy][self::policy]) *and* a `mode` select config option, which
//! `session/set_config_option` applies live; models ride only in a `model` select
//! config option (`session/set_model` does not exist), and the server rejects unknown
//! ids with the account's available list. `session/new` answers `_meta.workspace_trust`
//! and nothing else: T3's instructions ride in the first prompt.

pub mod policy;

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value;

use crate::acp::capabilities::ACP_BASE;
use crate::acp::{
    AcpAdapter, AcpAdapterConfig, AcpFlavor, ConfigWrite, ModelRequest, ResumeMethod,
};
use crate::capabilities::*;
use crate::error::Result;
use crate::models::ProviderModel;
use crate::provider::{
    EventStream, InstanceConfig, NativeThread, OpenSessionInput, ProviderAdapter, ProviderDriver,
    ProviderInstance, ProviderSession, RuntimeMode, driver_kind,
};
use crate::transport::{Launcher, ProcessLauncher};

/// The vibe-acp checked against the spike (VIB1); refuse older majors rather than guess
/// at their ACP surface. The recorded fixtures carry 3.2.3.
pub const MIN_VERSION: [u64; 3] = [3, 0, 0];

/// "No explicit choice"; the agent's own default stands.
const DEFAULT_MODEL: &str = "default";

/// Parses a version like 3.1.3 or v3.1.3.
fn parse_version(version: &str) -> Option<[u64; 3]> {
    let trimmed = version.trim();
    let rest = trimmed.strip_prefix('v').unwrap_or(trimmed);
    let mut parts = rest.splitn(3, '.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch_text = parts.next()?;
    let digits: String = patch_text
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    Some([major, minor, digits.parse().ok()?])
}

/// Refuses versions older than [MIN_VERSION]. An unversioned or unparseable handshake
/// passes (it cannot be judged).
pub fn check_version(version: Option<&str>) -> std::result::Result<(), String> {
    let Some(version) = version else {
        return Ok(());
    };
    let Some(parsed) = parse_version(version) else {
        return Ok(());
    };
    if parsed < MIN_VERSION {
        return Err(format!(
            "Vibe {version} is not supported: Kiln needs vibe-acp >= {}.{}.{}.",
            MIN_VERSION[0], MIN_VERSION[1], MIN_VERSION[2]
        ));
    }
    Ok(())
}

/// Model resolution: the session model is the `model` select config option (vibe-acp has
/// no `session/set_model`), so a requested model the option lists and does not already
/// hold becomes an option write; anything else is unavailable.
fn resolve_model(request: &ModelRequest<'_>) -> std::result::Result<Vec<ConfigWrite>, String> {
    let wanted = request.requested.trim();
    if wanted.is_empty() || wanted == DEFAULT_MODEL {
        return Ok(Vec::new());
    }
    let Some(model_option) = request
        .config_options
        .iter()
        .find(|o| o["id"] == "model" && o["type"] == "select")
    else {
        return Ok(Vec::new());
    };
    let options = crate::acp::config_values(model_option);
    if options.iter().any(|o| o == wanted) {
        return Ok(vec![ConfigWrite::Option {
            id: "model".into(),
            value: Value::String(wanted.to_string()),
        }]);
    }
    Err(format!(
        "Vibe model '{wanted}' is unavailable for this Mistral account. Select an available model."
    ))
}

/// The ACP base with in-session model and runtime-mode switching (vibe-acp reports both
/// as config options that `session/set_config_option` applies live) and MCP tools on:
/// the spike watched it connect to an HTTP MCP server handed to `session/new`.
/// Subagents are unknown over ACP and stay off.
pub static VIBE_CAPABILITIES: ProviderCapabilities = ProviderCapabilities {
    sessions: SessionCapabilities {
        supports_model_switch_in_session: true,
        supports_runtime_mode_switch_in_session: true,
        ..ACP_BASE.sessions
    },
    tools: ToolCapabilities {
        supports_mcp_tools: true,
        ..ACP_BASE.tools
    },
    ..ACP_BASE
};

/// The Vibe flavour of ACP.
pub static VIBE: AcpFlavor = AcpFlavor {
    driver: driver_kind::VIBE,
    harness: "Vibe",
    capabilities: &VIBE_CAPABILITIES,
    // vibe-acp's only auth method is `browser-auth`, which runs a browser sign-in the
    // user does themselves; an install signed in through `vibe` (or the OS keyring's
    // tokens, shared across VIBE_HOMEs) works with no authenticate sent. A session that
    // cannot reach the model fails its prompt loudly (e.g. -31202
    // model_requires_upgrade), which the registry surfaces.
    authenticate_method: None,
    client_title: Some("Kiln"),
    client_read_text_file: true,
    // Settled by the spike: `loadSession: true` in the handshake and `session/load`
    // answers (a bogus id gets a clean "Session not found" error); `session/resume`
    // exists too, but `session/load` replays history, which is what Kiln wants.
    resume_method: ResumeMethod::Load,
    check_version: Some(check_version),
    // vibe-acp advertises `mcpCapabilities.http: true` and the spike confirmed it
    // connects to a `type: http` server from `session/new`, headers included, so the
    // generic adapter's HTTP path needs no flavour override.
    mcp_http_without_capability: false,
    // The spike saw only `_meta.workspace_trust` in session/new's answer: no system
    // prompt channel, so T3's instructions ride in the first prompt's
    // t3-code-instructions block.
    system_prompt_via_meta: false,
    mcp_tool_exposure: None,
    permission_disposition: policy::permission_disposition,
    session_mode: Some(policy::session_mode_for),
    // Vibe's questions arrive as ordinary permission requests; the generic ACP elicitation
    // handles them (the spike saw none of the Antigravity-style interaction_* requests).
    permission_question: None,
    resolve_model,
};

/// Where and how to start the agent.
#[derive(Debug, Clone)]
pub struct VibeConfig {
    /// The vibe-acp executable.
    pub binary_path: PathBuf,
    /// VIBE_HOME; None leaves vibe's default config home (~/.vibe).
    pub config_home: Option<PathBuf>,
    /// Extra environment for every process (the instance's variables, secrets already read).
    pub env: Vec<(String, String)>,
    /// T3's attachments directory; vibe may read files there through fs/read_text_file.
    pub attachments_dir: Option<PathBuf>,
}

impl Default for VibeConfig {
    fn default() -> Self {
        Self {
            binary_path: PathBuf::from("vibe-acp"),
            config_home: None,
            env: Vec::new(),
            attachments_dir: None,
        }
    }
}

impl VibeConfig {
    /// vibe-acp takes no arguments today (the spike ran it bare). The thread's MCP server
    /// rides in `session/new`, so no per-session config home is needed.
    pub fn args(&self) -> Vec<String> {
        Vec::new()
    }

    /// The instance's environment plus VIBE_HOME when a config home is set.
    pub fn full_env(&self) -> Vec<(String, String)> {
        let mut env = self.env.clone();
        if let Some(home) = &self.config_home {
            env.push(("VIBE_HOME".into(), home.to_string_lossy().into_owned()));
        }
        env
    }
}

/// The Vibe adapter: [AcpAdapter] with the [VIBE] flavour. launcher is ProcessLauncher in
/// production and a replay script in tests.
pub fn vibe_adapter(config: VibeConfig, launcher: Arc<dyn Launcher>) -> AcpAdapter {
    AcpAdapter::new(
        VIBE,
        AcpAdapterConfig {
            binary_path: config.binary_path.clone(),
            args: config.args(),
            env: config.full_env(),
            extra_file_roots: config.attachments_dir.clone().into_iter().collect(),
        },
        launcher,
    )
}

/// The Vibe driver ("vibe").
#[derive(Default)]
pub struct VibeDriver;

#[async_trait]
impl ProviderDriver for VibeDriver {
    fn kind(&self) -> &'static str {
        driver_kind::VIBE
    }

    async fn create(&self, config: InstanceConfig) -> Result<Arc<dyn ProviderInstance>> {
        let adapter_config = VibeConfig {
            binary_path: config
                .binary_path
                .clone()
                .unwrap_or_else(|| PathBuf::from("vibe-acp")),
            env: config.env.clone(),
            ..Default::default()
        };
        Ok(Arc::new(VibeInstance {
            id: config.instance_id,
            adapter: Arc::new(vibe_adapter(adapter_config, Arc::new(ProcessLauncher))),
        }))
    }
}

pub struct VibeInstance {
    id: String,
    adapter: Arc<AcpAdapter>,
}

#[async_trait]
impl ProviderInstance for VibeInstance {
    fn id(&self) -> &str {
        &self.id
    }

    fn adapter(&self) -> Arc<dyn ProviderAdapter> {
        self.adapter.clone()
    }

    /// Opens a throwaway session with no MCP servers and reads the models its setup lists;
    /// no model call is made.
    async fn list_models(&self, cwd: PathBuf) -> Result<Vec<ProviderModel>> {
        let input = OpenSessionInput {
            thread_id: "model-probe".into(),
            cwd,
            model_selection: Default::default(),
            runtime_policy: crate::provider::RuntimePolicy {
                runtime_mode: RuntimeMode::ApprovalRequired,
                interaction_mode: crate::provider::InteractionMode::Default,
            },
            native_thread: NativeThread::start_new(),
            mcp: None,
            additional_directories: Vec::new(),
            append_system_prompt: None,
            title: None,
            resume_session_at: None,
        };
        let (session, _events): (Box<dyn ProviderSession>, EventStream) =
            self.adapter.open_session(input).await?;
        let models = session.models();
        session.close().await;
        Ok(models)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn versions_below_three_are_refused() {
        for ok in ["3.0.0", "3.1.3", "v3.2.0", "weird"] {
            assert!(check_version(Some(ok)).is_ok(), "{ok}");
        }
        assert!(check_version(None).is_ok());
        for bad in ["2.9.9", "v1.0.0"] {
            assert!(check_version(Some(bad)).is_err(), "{bad}");
        }
    }

    #[test]
    fn vibe_acp_runs_with_no_arguments_and_honours_the_config_home() {
        let config = VibeConfig::default();
        assert_eq!(config.args(), Vec::<String>::new());
        assert!(config.full_env().is_empty());
        let config = VibeConfig {
            config_home: Some("/p/vibe".into()),
            env: vec![("MISTRAL_API_KEY".into(), "k".into())],
            ..Default::default()
        };
        assert_eq!(
            config.full_env(),
            vec![
                ("MISTRAL_API_KEY".to_owned(), "k".to_owned()),
                ("VIBE_HOME".to_owned(), "/p/vibe".to_owned())
            ]
        );
    }

    #[test]
    fn models_resolve_against_the_model_config_option() {
        let options = [json!({
            "id": "model",
            "type": "select",
            "currentValue": "mistral-large-4-0",
            "options": [
                {"value": "mistral-large-4-0", "name": "Mistral Large 4"},
                {"value": "devstral-2", "name": "Devstral 2"}
            ]
        })];
        let resolve = |model: &str| {
            resolve_model(&ModelRequest {
                requested: model,
                config_options: &options,
                available_models: &[],
                current_model: Some("mistral-large-4-0"),
            })
        };
        assert_eq!(resolve("default"), Ok(vec![]));
        assert_eq!(resolve(""), Ok(vec![]));
        assert_eq!(
            resolve("devstral-2"),
            Ok(vec![ConfigWrite::Option {
                id: "model".into(),
                value: json!("devstral-2"),
            }])
        );
        // A model the option does not list is unavailable; the probe decides what exists.
        assert!(resolve("gpt-9").is_err());
        // No model option reported: nothing to switch.
        let empty: Vec<Value> = Vec::new();
        let no_options = ModelRequest {
            requested: "devstral-2",
            config_options: &empty,
            available_models: &[],
            current_model: None,
        };
        assert_eq!(resolve_model(&no_options), Ok(vec![]));
    }
}
