//! `claude` CLI argv construction, matching what the Agent SDK's `ProcessTransport` builds from
//! T3's `makeClaudeQueryOptions` (providers.md §2.1–2.2). Flag order follows the SDK.

use std::path::Path;

use serde_json::{Value, json};

use crate::models::ModelSelection;
use crate::provider::{
    InteractionMode, McpServerConfig, NativeThread, OpenSessionInput, RuntimeMode, RuntimePolicy,
};
use crate::transport::LaunchSpec;

/// The name T3's MCP server is registered under, so its tools are `mcp__t3-code__*`.
pub const T3_MCP_SERVER: &str = "t3-code";
pub const T3_MCP_TOOL_WILDCARD: &str = "mcp__t3-code__*";
/// `request_secret` can wait an hour; exceed Claude's default 60 s tool timeout.
pub const T3_MCP_TOOL_TIMEOUT_MS: u64 = 65 * 60 * 1000;

const ENTRYPOINT_VARIABLE: &str = "CLAUDE_CODE_ENTRYPOINT";
/// The SDK sets this unless the caller did; Claude Code tailors its behaviour to it.
const ENTRYPOINT: &str = "sdk-ts";

/// What the sessions of an instance sign their transcript rows with (`entrypoint`).
pub fn entrypoint(instance_env: &[(String, String)]) -> &str {
    instance_env
        .iter()
        .rev()
        .find(|(key, _)| key == ENTRYPOINT_VARIABLE)
        .map_or(ENTRYPOINT, |(_, value)| value)
}

/// Claude `permissionMode` for a runtime policy (`permissionModeForClaudeRuntimePolicy`).
pub fn permission_mode(policy: RuntimePolicy) -> &'static str {
    if policy.interaction_mode == InteractionMode::Plan {
        return "plan";
    }
    match policy.runtime_mode {
        RuntimeMode::ApprovalRequired => "default",
        RuntimeMode::AutoAcceptEdits => "acceptEdits",
        RuntimeMode::Auto => "auto",
        RuntimeMode::FullAccess => "bypassPermissions",
    }
}

/// Whether a session starts with bypass available (`--allow-dangerously-skip-permissions`);
/// Claude only allows switching to bypass later when it did.
pub fn launches_with_bypass(input: &OpenSessionInput) -> bool {
    permission_mode(input.runtime_policy) == "bypassPermissions"
}

/// The `--effort` value for a selection: the manifest's pseudo-efforts map to real ones
/// (`ultracode` → `xhigh`; `ultrathink` and `default` send none).
pub fn effort(selection: &ModelSelection) -> Option<&str> {
    match selection.text_option("effort")? {
        "default" | "ultrathink" => None,
        "ultracode" => Some("xhigh"),
        other => Some(other),
    }
}

pub(super) fn thinking_enabled(selection: &ModelSelection) -> bool {
    selection.flag_option("thinking") != Some(false)
}

/// The full argv (without the program) for a session.
pub fn cli_args(input: &OpenSessionInput) -> Vec<String> {
    let mut args: Vec<String> = [
        "--output-format",
        "stream-json",
        "--verbose",
        "--input-format",
        "stream-json",
    ]
    .map(String::from)
    .to_vec();
    let mut push = |items: &[&str]| args.extend(items.iter().map(|s| s.to_string()));

    let thinking = thinking_enabled(&input.model_selection);
    if thinking {
        push(&["--thinking", "adaptive", "--thinking-display", "summarized"]);
    }
    if let Some(effort) = effort(&input.model_selection) {
        push(&["--effort", effort]);
    }
    if !input.model_selection.model.is_empty() {
        push(&["--model", &input.model_selection.model]);
    }
    // T3 installs a permission callback in every mode: it must see AskUserQuestion,
    // ExitPlanMode and the user's ask rules even under bypass.
    push(&["--permission-prompt-tool", "stdio"]);
    match &input.native_thread {
        NativeThread::Resume(id) => {
            push(&["--resume", id]);
            if let Some(message) = &input.resume_session_at {
                push(&["--resume-session-at", message]);
            }
        }
        NativeThread::Fork {
            source, through, ..
        } => push(&[
            "--resume",
            source,
            "--fork-session",
            "--resume-session-at",
            through,
        ]),
        NativeThread::Start(_) => {}
    }
    if input.mcp.is_some() {
        push(&["--allowedTools", T3_MCP_TOOL_WILDCARD]);
    }
    push(&["--tools", "default"]);
    if let Some(mcp) = &input.mcp {
        push(&["--mcp-config", &mcp_config(mcp).to_string()]);
    }
    let mode = permission_mode(input.runtime_policy);
    push(&["--permission-mode", mode]);
    if launches_with_bypass(input) {
        push(&["--allow-dangerously-skip-permissions"]);
    }
    push(&["--include-partial-messages"]);
    let cwd = input.cwd.to_string_lossy();
    push(&["--add-dir", &cwd]);
    for dir in &input.additional_directories {
        push(&["--add-dir", &dir.to_string_lossy()]);
    }
    if let NativeThread::Start(id) | NativeThread::Fork { id, .. } = &input.native_thread {
        push(&["--session-id", id]);
    }
    push(&["--settings", &settings(thinking).to_string()]);
    args
}

/// What `--mcp-config` takes, inline or in a file: T3's own server, with the thread's token.
pub(super) fn mcp_config(mcp: &McpServerConfig) -> Value {
    json!({
        "mcpServers": {
            T3_MCP_SERVER: {
                "type": "http",
                "url": mcp.endpoint,
                "headers": { "Authorization": mcp.authorization_header },
                "timeout": T3_MCP_TOOL_TIMEOUT_MS,
            }
        }
    })
}

/// Flag settings (`options.settings`): thinking summaries on, or thinking off.
fn settings(thinking: bool) -> Value {
    if thinking {
        json!({ "showThinkingSummaries": true })
    } else {
        json!({ "alwaysThinkingEnabled": false })
    }
}

/// The process to start for a session.
pub fn launch_spec(
    binary: &Path,
    input: &OpenSessionInput,
    instance_env: &[(String, String)],
) -> LaunchSpec {
    let mut env = vec![
        (ENTRYPOINT_VARIABLE.to_string(), ENTRYPOINT.to_string()),
        ("T3CODE_THREAD_ID".to_string(), input.thread_id.clone()),
    ];
    env.extend(instance_env.iter().cloned());
    LaunchSpec {
        program: binary.to_path_buf(),
        args: cli_args(input),
        cwd: input.cwd.clone(),
        env,
        env_remove: vec!["NODE_OPTIONS".into(), "DEBUG".into()],
        socket: None,
    }
}

/// A handshake-only process for reading the model list; it never persists a session.
pub fn probe_launch_spec(
    binary: &Path,
    cwd: &Path,
    instance_env: &[(String, String)],
) -> LaunchSpec {
    let mut env = vec![(ENTRYPOINT_VARIABLE.to_string(), ENTRYPOINT.to_string())];
    env.extend(instance_env.iter().cloned());
    LaunchSpec {
        program: binary.to_path_buf(),
        args: [
            "--output-format",
            "stream-json",
            "--verbose",
            "--input-format",
            "stream-json",
            "--permission-prompt-tool",
            "stdio",
            "--no-session-persistence",
        ]
        .map(String::from)
        .to_vec(),
        cwd: cwd.to_path_buf(),
        env,
        env_remove: vec!["NODE_OPTIONS".into(), "DEBUG".into()],
        socket: None,
    }
}
