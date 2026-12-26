//! T3 runtime mode / interaction mode → what Codex is told: per-turn approval policy, reviewer
//! and sandbox, per-thread config overrides (including T3's MCP server), and the request
//! parameter builders for `thread/start`, `thread/resume` and `turn/start`
//! (`CodexAdapterV2.ts`: `codexRuntimeModeTurnDefaults`, `codexThreadRuntimeParams`,
//! `buildCodexTurnStartParams`).

use std::path::PathBuf;

use serde_json::{Map, Value, json};

use crate::models::ModelSelection;
use crate::provider::{InteractionMode, McpServerConfig, RuntimeMode};

/// The env var every agent process learns its app thread from.
const THREAD_ENV: &str = "T3CODE_THREAD_ID";
const T3_MCP_SERVER: &str = "t3-code";
/// A second registration for tools the model must call directly, never from Code Mode.
const T3_DIRECT_MCP_SERVER: &str = "t3-code-direct";
const DIRECT_ONLY_TOOLS: [&str; 2] = ["t3_thread_wait", "delegate_task"];
/// `request_secret` can wait an hour, so Codex's MCP timeout stays above that.
const T3_MCP_TOOL_TIMEOUT_SEC: u64 = 65 * 60;

/// What Codex enforces for a turn.
#[derive(Debug, Clone, PartialEq)]
pub struct TurnPolicy {
    pub approval_policy: Value,
    pub approvals_reviewer: &'static str,
    pub sandbox_policy: Value,
}

/// `codexRuntimeModeTurnDefaults`. Extra directories widen only a `workspaceWrite` sandbox.
pub fn turn_policy(mode: RuntimeMode, extra_roots: &[PathBuf]) -> TurnPolicy {
    match mode {
        RuntimeMode::ApprovalRequired => TurnPolicy {
            approval_policy: json!("untrusted"),
            approvals_reviewer: "user",
            sandbox_policy: json!({"type": "readOnly"}),
        },
        RuntimeMode::AutoAcceptEdits => TurnPolicy {
            approval_policy: json!("on-request"),
            approvals_reviewer: "user",
            sandbox_policy: workspace_write(extra_roots),
        },
        RuntimeMode::Auto => TurnPolicy {
            approval_policy: json!("on-request"),
            approvals_reviewer: "auto_review",
            sandbox_policy: workspace_write(extra_roots),
        },
        RuntimeMode::FullAccess => TurnPolicy {
            // `never` would also reject browser and app access prompts before the client
            // sees them, so full access is granular instead.
            approval_policy: json!({"granular": {
                "mcp_elicitations": true,
                "request_permissions": false,
                "rules": false,
                "sandbox_approval": false,
                "skill_approval": false,
            }}),
            approvals_reviewer: "user",
            sandbox_policy: json!({"type": "dangerFullAccess"}),
        },
    }
}

fn workspace_write(extra_roots: &[PathBuf]) -> Value {
    let mut roots: Vec<String> = Vec::new();
    for root in extra_roots {
        let root = root.to_string_lossy().into_owned();
        if !roots.contains(&root) {
            roots.push(root);
        }
    }
    if roots.is_empty() {
        json!({"type": "workspaceWrite"})
    } else {
        json!({"type": "workspaceWrite", "writableRoots": roots})
    }
}

/// The `turn/start` request.
#[allow(clippy::too_many_arguments)]
pub fn turn_start_params(
    thread_id: &str,
    text: &str,
    cwd: &str,
    selection: &ModelSelection,
    policy: &TurnPolicy,
    interaction: InteractionMode,
    configured_summary: Option<&str>,
    instructions: Option<&str>,
) -> Value {
    let effort = selection.text_option("reasoningEffort");
    let mut params = Map::new();
    params.insert("threadId".into(), json!(thread_id));
    params.insert("input".into(), json!([{"type": "text", "text": text}]));
    params.insert("cwd".into(), json!(cwd));
    params.insert("model".into(), json!(selection.model));
    // `turn/start` overrides the user's config, so pass theirs through or `auto`: some
    // providers (Amazon Bedrock) reject `detailed`.
    params.insert(
        "summary".into(),
        json!(configured_summary.unwrap_or("auto")),
    );
    params.insert("approvalsReviewer".into(), json!(policy.approvals_reviewer));
    params.insert("approvalPolicy".into(), policy.approval_policy.clone());
    params.insert("sandboxPolicy".into(), policy.sandbox_policy.clone());
    if let Some(effort) = effort {
        params.insert("effort".into(), json!(effort));
    }
    // `fastMode` is the older boolean form of the `fast` service tier.
    let tier = selection
        .text_option("serviceTier")
        .or_else(|| (selection.flag_option("fastMode") == Some(true)).then_some("fast"));
    if let Some(tier) = tier {
        params.insert("serviceTier".into(), json!(tier));
    }
    if let Some(instructions) = instructions {
        params.insert(
            "additionalContext".into(),
            json!({"t3_code_instructions": {"kind": "application", "value": instructions}}),
        );
    }
    // Codex keeps no per-thread plan state, so every turn names its mode; that is how
    // leaving plan mode takes effect.
    let mut settings = json!({"model": selection.model});
    if let Some(effort) = effort {
        settings["reasoning_effort"] = json!(effort);
    }
    params.insert(
        "collaborationMode".into(),
        json!({
            "mode": match interaction {
                InteractionMode::Default => "default",
                InteractionMode::Plan => "plan",
            },
            "settings": settings,
        }),
    );
    Value::Object(params)
}

/// The `thread/settings/update` request: what `turn/start` says of the turns, for turns that
/// Kiln does not start.
pub fn settings_params(
    thread_id: &str,
    selection: &ModelSelection,
    policy: &TurnPolicy,
    interaction: InteractionMode,
) -> Value {
    let mut params = turn_start_params(
        thread_id,
        "",
        "",
        selection,
        policy,
        interaction,
        None,
        None,
    );
    if let Some(params) = params.as_object_mut() {
        // The user's own summary setting stands.
        for of_a_turn in ["input", "cwd", "summary"] {
            params.remove(of_a_turn);
        }
    }
    params
}

pub struct ThreadParams<'a> {
    /// The app thread id; exported to shell commands and stdio MCP servers.
    pub thread_id: &'a str,
    pub cwd: &'a str,
    pub model: &'a str,
    pub mcp: Option<&'a McpServerConfig>,
    /// Names of the user's stdio MCP servers (from `config/read`).
    pub stdio_mcp_servers: &'a [String],
}

/// The parameters shared by `thread/start` and `thread/resume` (`codexThreadRuntimeParams`).
pub fn thread_params(input: &ThreadParams<'_>) -> Value {
    let mut config = Map::new();
    config.insert("tools.update_plan.enabled".into(), json!(true));
    // The 1 s default would leave cold npx/uvx MCP servers out of the first model request.
    config.insert("mcp_optional_startup_grace_ms".into(), json!(10_000));
    // Tool calls stop waiting on the detailed reasoning summary.
    config.insert(
        "features.concurrent_reasoning_summaries".into(),
        json!(true),
    );
    // One app-server serves many threads, so the id goes in per-thread config, not its env.
    config.insert(
        format!("shell_environment_policy.set.{THREAD_ENV}"),
        json!(input.thread_id),
    );
    // Codex starts the user's stdio MCP servers per thread, outside the shell policy.
    for name in input.stdio_mcp_servers {
        config.insert(
            format!("mcp_servers.{name}.env.{THREAD_ENV}"),
            json!(input.thread_id),
        );
    }
    if let Some(mcp) = input.mcp {
        let server = json!({
            "url": mcp.endpoint,
            "tool_timeout_sec": T3_MCP_TOOL_TIMEOUT_SEC,
            "http_headers": {"Authorization": mcp.authorization_header},
        });
        // Override only T3's servers so launch-argument MCP servers survive.
        let mut main = server.clone();
        main["disabled_tools"] = json!(DIRECT_ONLY_TOOLS);
        config.insert(format!("mcp_servers.{T3_MCP_SERVER}"), main);
        // Code Mode runs a blocking wait as a nested call and the model keeps polling it;
        // a direct-only registration makes it a plain tool call.
        let mut direct = server;
        direct["enabled_tools"] = json!(DIRECT_ONLY_TOOLS);
        direct["omit_tools_from"] = json!(["code_mode", "deferred"]);
        config.insert(format!("mcp_servers.{T3_DIRECT_MCP_SERVER}"), direct);
    }
    json!({"cwd": input.cwd, "model": input.model, "config": config})
}
