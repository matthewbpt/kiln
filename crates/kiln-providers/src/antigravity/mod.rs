//! Antigravity (`agy`) as an ACP flavour: how to launch `agy acp`, which session mode and
//! permission answers T3 uses, and how models are chosen. See providers.md §4 and
//! `AntigravityAdapterV2.ts` / `AntigravityAcpSupport.ts`.
//!
//! # Invocation
//!
//! T3 runs its own downloaded build as
//! `antigravity acp --gemini-dir <profile geminiHome> --app-data-dir antigravity-acp`
//! (`cwd` = the thread's directory, `extendEnv: false`). This adapter runs whatever
//! binary is configured (the installed `agy` works: it has the same `acp` subcommand) with
//! the same arguments; `--gemini-dir` is left to agy's default (`~/.gemini`, where its
//! sign-in lives) unless [`AntigravityConfig::gemini_dir`] is set. The environment is
//! inherited, not curated.
//!
//! # Permission answers (T3 answers, not agy)
//!
//! agy rejects the `yolo` and `auto_edit` session modes, so T3 keeps the agent in `default`
//! (or `auto` when offered) and answers every `session/request_permission` itself, from
//! the live runtime mode. The literal table is [`permission_disposition`]'s tests.

pub mod policy;
pub mod skills;

mod usage;

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value;

use crate::acp::capabilities::ACP_BASE;
use crate::acp::{
    AcpAdapter, AcpAdapterConfig, AcpFlavor, ConfigWrite, ModeState, ModelRequest, ResumeMethod,
};
use crate::capabilities::*;
use crate::error::{ProviderError, Result};
use crate::events::{UserInputOption, UserInputQuestion};
use crate::models::{ProviderModel, ProviderProbe, ProviderSkill, UsageProbe};
use crate::process::Supervisor;
use crate::provider::{
    EventStream, InstanceConfig, NativeThread, OpenSessionInput, ProviderAdapter, ProviderDriver,
    ProviderInstance, ProviderSession, RuntimeMode, driver_kind,
};
use crate::transport::{Launcher, ProcessLauncher};

pub use policy::{
    permission_disposition, permission_mode, runtime_mode_for_session_mode, session_mode,
};

/// T3 needs `agy acp` 1.5.0 or newer, below 2 (`model-manifest.json` compatibility).
pub const MIN_VERSION: [u64; 3] = [1, 5, 0];

/// `ANTIGRAVITY_DEFAULT_MODEL`: "no explicit choice".
const DEFAULT_MODEL: &str = "default";

#[derive(Debug, Clone)]
pub struct AntigravityConfig {
    /// The `agy` / `antigravity` executable.
    pub binary_path: PathBuf,
    /// `--gemini-dir`; `None` leaves agy's default profile directory.
    pub gemini_dir: Option<PathBuf>,
    pub env: Vec<(String, String)>,
    /// T3's attachments directory; agy may read files there through `fs/read_text_file`.
    pub attachments_dir: Option<PathBuf>,
}

impl Default for AntigravityConfig {
    fn default() -> Self {
        Self {
            binary_path: PathBuf::from("agy"),
            gemini_dir: None,
            env: Vec::new(),
            attachments_dir: None,
        }
    }
}

impl AntigravityConfig {
    /// `acp [--gemini-dir <dir>] --app-data-dir antigravity-acp`.
    pub fn args(&self) -> Vec<String> {
        let mut args = vec!["acp".to_string()];
        if let Some(dir) = &self.gemini_dir {
            args.push("--gemini-dir".into());
            args.push(dir.to_string_lossy().into_owned());
        }
        args.push("--app-data-dir".into());
        args.push("antigravity-acp".into());
        args
    }
}

/// `parseAntigravityVersion`: `1.5.20`, `v1.5.20` or `agy_acp_server_1.1.1`.
fn parse_version(version: &str) -> Option<[u64; 3]> {
    let trimmed = version.trim();
    let rest = trimmed
        .strip_prefix("agy_acp_server_")
        .or_else(|| trimmed.strip_prefix('v'))
        .unwrap_or(trimmed);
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

/// Refuses runtimes outside `>=1.5.0 <2`. An unversioned or unparseable handshake passes
/// (it cannot be judged).
pub fn check_version(version: Option<&str>) -> std::result::Result<(), String> {
    let Some(version) = version else {
        return Ok(());
    };
    let Some(parsed) = parse_version(version) else {
        return Ok(());
    };
    if parsed < MIN_VERSION || parsed[0] >= 2 {
        return Err(format!(
            "Antigravity {version} is not supported: T3 Code needs `agy acp` >= 1.5.0 and < 2."
        ));
    }
    Ok(())
}

/// An agy question arrives as a permission request whose tool call id starts with
/// `interaction_`; its options are the choices (`extractAntigravityUserInputQuestion`).
fn permission_question(params: &Value) -> Option<UserInputQuestion> {
    let tool_call = &params["toolCall"];
    let id = tool_call["toolCallId"].as_str()?;
    if !id.starts_with("interaction_") {
        return None;
    }
    let options = params["options"].as_array().filter(|o| !o.is_empty())?;
    let mut seen = std::collections::HashSet::new();
    let mut choices = Vec::new();
    for option in options {
        let option_id = option["optionId"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())?;
        if !seen.insert(option_id.to_string()) {
            return None;
        }
        let name = option["name"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let label = bound(name.unwrap_or(option_id), 512);
        choices.push(UserInputOption {
            description: label.clone(),
            label,
            value: Some(option["optionId"].as_str()?.to_string()),
            preview: None,
        });
    }
    let question = tool_call["title"]
        .as_str()
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .unwrap_or("Choose an option.");
    Some(UserInputQuestion {
        id: id.to_string(),
        header: "Question".into(),
        question: bound(question, 8_000),
        options: choices,
        multi_select: false,
        allow_custom_answer: Some(false),
        required: None,
    })
}

fn bound(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_string();
    }
    let prefix: String = text.chars().take(limit - 3).collect();
    format!("{prefix}...")
}

/// `applyAntigravityAcpModelSelection`: the `model` select option takes the model id; an old
/// id with the thinking level baked in (`gemini-3.8-flash-high`) is passed through when it
/// extends a listed family; anything else is unavailable.
fn resolve_model(request: &ModelRequest<'_>) -> std::result::Result<Vec<ConfigWrite>, String> {
    let requested = request.requested.trim();
    if requested.is_empty() || requested == DEFAULT_MODEL {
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
    let write = || {
        Ok(vec![ConfigWrite::Option {
            id: "model".into(),
            value: Value::String(requested.to_string()),
        }])
    };
    if options.iter().any(|o| o == requested) {
        return write();
    }
    let legacy = options
        .iter()
        .filter(|family| requested.starts_with(&format!("{family}-")))
        .max_by_key(|family| family.len());
    if legacy.is_some() {
        return write();
    }
    Err(format!(
        "Antigravity model '{requested}' is unavailable for this Google account. Select an available model."
    ))
}

/// `AntigravityProviderCapabilitiesV2`: the ACP base with model and runtime-mode switching,
/// MCP tools and subagents on.
pub static ANTIGRAVITY_CAPABILITIES: ProviderCapabilities = ProviderCapabilities {
    sessions: SessionCapabilities {
        supports_model_switch_in_session: true,
        supports_runtime_mode_switch_in_session: true,
        ..ACP_BASE.sessions
    },
    tools: ToolCapabilities {
        supports_mcp_tools: true,
        ..ACP_BASE.tools
    },
    subagents: SubagentCapabilities {
        supports_subagents: true,
        ..ACP_BASE.subagents
    },
    ..ACP_BASE
};

/// The Antigravity flavour of ACP.
pub static ANTIGRAVITY: AcpFlavor = AcpFlavor {
    driver: driver_kind::ANTIGRAVITY,
    harness: "Antigravity",
    capabilities: &ANTIGRAVITY_CAPABILITIES,
    authenticate_method: Some("oauth-personal"),
    client_title: Some("T3 Code"),
    client_read_text_file: true,
    resume_method: ResumeMethod::Resume,
    check_version: Some(check_version),
    // agy 1.5.20 advertises no `mcpCapabilities` but accepts HTTP servers in `session/new`.
    mcp_http_without_capability: true,
    system_prompt_via_meta: true,
    mcp_tool_exposure: Some("deferred-proxy"),
    permission_disposition,
    session_mode: Some(session_mode_for),
    permission_question: Some(permission_question),
    resolve_model,
};

fn session_mode_for(runtime_mode: RuntimeMode, modes: &ModeState) -> Option<String> {
    Some(session_mode(permission_mode(runtime_mode), modes))
}

/// The Antigravity adapter: [`AcpAdapter`] with the [`ANTIGRAVITY`] flavour. `launcher` is
/// `ProcessLauncher` in production and a replay script in tests.
pub fn antigravity_adapter(config: AntigravityConfig, launcher: Arc<dyn Launcher>) -> AcpAdapter {
    AcpAdapter::new(
        ANTIGRAVITY,
        AcpAdapterConfig {
            binary_path: config.binary_path.clone(),
            args: config.args(),
            env: config.env.clone(),
            extra_file_roots: config.attachments_dir.clone().into_iter().collect(),
        },
        launcher,
    )
}

/// The Antigravity driver (`"antigravity"`).
#[derive(Default)]
pub struct AntigravityDriver;

#[async_trait]
impl ProviderDriver for AntigravityDriver {
    fn kind(&self) -> &'static str {
        driver_kind::ANTIGRAVITY
    }

    async fn create(&self, config: InstanceConfig) -> Result<Arc<dyn ProviderInstance>> {
        let adapter_config = AntigravityConfig {
            binary_path: config
                .binary_path
                .clone()
                .unwrap_or_else(|| PathBuf::from("agy")),
            gemini_dir: config
                .env
                .iter()
                .rev()
                .find(|(key, _)| key == "GEMINI_HOME")
                .map(|(_, value)| PathBuf::from(value)),
            env: config.env.clone(),
            ..Default::default()
        };
        Ok(Arc::new(AntigravityInstance {
            id: config.instance_id,
            homes: SkillHomes::of(&adapter_config),
            quota: (
                adapter_config.binary_path.clone(),
                adapter_config.env.clone(),
                config.processes.clone(),
            ),
            adapter: Arc::new(antigravity_adapter(
                adapter_config,
                Arc::new(ProcessLauncher::new(config.processes.clone())),
            )),
        }))
    }
}

/// Where an instance's skills are read from.
#[derive(Clone)]
struct SkillHomes {
    user: PathBuf,
    /// `GEMINI_HOME`.
    profile: PathBuf,
}

impl SkillHomes {
    /// As agy finds them: the instance's environment, else the server's.
    fn of(config: &AntigravityConfig) -> Self {
        let set = |name: &str| {
            let own = config.env.iter().rev().find(|(key, _)| key == name);
            own.map(|(_, value)| value.clone())
                .or_else(|| std::env::var(name).ok())
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
        };
        let user = set("HOME").or_else(std::env::home_dir).unwrap_or_default();
        let profile = config
            .gemini_dir
            .clone()
            .or_else(|| set("GEMINI_HOME"))
            .unwrap_or_else(|| user.join(".gemini"));
        Self { user, profile }
    }
}

pub struct AntigravityInstance {
    homes: SkillHomes,
    quota: (PathBuf, Vec<(String, String)>, Supervisor),
    id: String,
    adapter: Arc<AcpAdapter>,
}

#[async_trait]
impl ProviderInstance for AntigravityInstance {
    async fn usage_limits(&self, cwd: PathBuf) -> Result<Option<UsageProbe>> {
        Ok(Some(
            usage::probe(&self.quota.0, &self.quota.1, &self.quota.2, &cwd).await,
        ))
    }

    /// ACP reports no skills. What every workspace has is read here; a folder's own only with
    /// [`ProviderInstance::workspace_skills`], so that no folder is offered another's.
    async fn probe(&self, cwd: PathBuf) -> Result<ProviderProbe> {
        let (probe, skills) =
            tokio::join!(crate::acp::probe_with_usage(self, cwd), self.skills(None));
        Ok(ProviderProbe {
            skills: skills.unwrap_or_else(|error| {
                tracing::warn!(instance = %self.id, %error, "reading skills failed");
                Vec::new()
            }),
            ..probe?
        })
    }

    async fn workspace_skills(&self, cwd: PathBuf) -> Result<Option<Vec<ProviderSkill>>> {
        self.skills(Some(cwd)).await.map(Some)
    }

    fn id(&self) -> &str {
        &self.id
    }

    fn adapter(&self) -> Arc<dyn ProviderAdapter> {
        self.adapter.clone()
    }

    /// Opens a throwaway session with no MCP servers and reads the models its setup lists
    /// (`AntigravityDriver.ts` probes the same way); no model call is made.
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

impl AntigravityInstance {
    async fn skills(&self, cwd: Option<PathBuf>) -> Result<Vec<ProviderSkill>> {
        let homes = self.homes.clone();
        let scan = tokio::task::spawn_blocking(move || {
            skills::discover(&skills::Folders {
                cwd: cwd.as_deref(),
                user_home: &homes.user,
                profile: &homes.profile,
            })
        });
        scan.await
            .map_err(|error| ProviderError::Protocol(error.to_string()))?
            .map_err(|error| ProviderError::Protocol(error.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn versions_outside_one_five_to_two_are_refused() {
        for ok in ["1.5.0", "1.5.20", "v1.9.3", "agy_acp_server_1.5.1", "weird"] {
            assert!(check_version(Some(ok)).is_ok(), "{ok}");
        }
        assert!(check_version(None).is_ok());
        for bad in ["1.4.0", "agy_acp_server_1.1.1", "2.0.0"] {
            assert!(check_version(Some(bad)).is_err(), "{bad}");
        }
    }

    #[test]
    fn launch_args_follow_t3() {
        let config = AntigravityConfig::default();
        assert_eq!(config.args(), ["acp", "--app-data-dir", "antigravity-acp"]);
        let config = AntigravityConfig {
            gemini_dir: Some("/p/gemini".into()),
            ..Default::default()
        };
        assert_eq!(
            config.args(),
            [
                "acp",
                "--gemini-dir",
                "/p/gemini",
                "--app-data-dir",
                "antigravity-acp"
            ]
        );
    }

    #[test]
    fn interaction_permission_requests_are_questions() {
        let params = json!({"toolCall": {"toolCallId": "interaction_1", "title": "Which one?"},
            "options": [{"optionId": "a", "name": "Alpha", "kind": "allow_once"},
                        {"optionId": "b", "name": "Beta", "kind": "allow_once"}]});
        let question = permission_question(&params).unwrap();
        assert_eq!(question.id, "interaction_1");
        assert_eq!(question.question, "Which one?");
        assert_eq!(question.options[1].value.as_deref(), Some("b"));
        let ordinary = json!({"toolCall": {"toolCallId": "tool_1"}, "options": [{"optionId": "a", "name": "A"}]});
        assert!(permission_question(&ordinary).is_none());
        let dup = json!({"toolCall": {"toolCallId": "interaction_2"}, "options": [{"optionId": "a"}, {"optionId": "a"}]});
        assert!(permission_question(&dup).is_none());
    }

    #[test]
    fn models_resolve_against_the_model_option() {
        let options = vec![
            json!({"id": "model", "type": "select", "currentValue": "gemini-4-hydrogen",
            "options": [{"value": "gemini-4-hydrogen", "name": "G4"}, {"value": "gemini-3.8-flash", "name": "F"}]}),
        ];
        let resolve = |model: &str| {
            resolve_model(&ModelRequest {
                requested: model,
                config_options: &options,
                available_models: &[],
                current_model: None,
            })
        };
        assert_eq!(resolve("default"), Ok(vec![]));
        assert_eq!(
            resolve("gemini-3.8-flash"),
            Ok(vec![ConfigWrite::Option {
                id: "model".into(),
                value: json!("gemini-3.8-flash")
            }])
        );
        // The pre-1.4 id with the thinking level baked in still works.
        assert_eq!(
            resolve("gemini-3.8-flash-high"),
            Ok(vec![ConfigWrite::Option {
                id: "model".into(),
                value: json!("gemini-3.8-flash-high")
            }])
        );
        assert!(resolve("gpt-9").unwrap_err().contains("unavailable"));
    }
}
