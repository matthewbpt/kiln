//! T3 runtime mode / interaction mode → Codex approval, sandbox and per-thread config
//! (`codexRuntimeModeTurnDefaults`, `codexThreadRuntimeParams`, `buildCodexTurnStartParams`).

use std::path::PathBuf;

use kiln_providers::codex::policy::{ThreadParams, thread_params, turn_policy, turn_start_params};
use kiln_providers::models::{ModelSelection, OptionValue};
use kiln_providers::provider::{InteractionMode, McpServerConfig, RuntimeMode};
use serde_json::json;

#[test]
fn approval_required_asks_for_everything_in_a_read_only_sandbox() {
    let policy = turn_policy(RuntimeMode::ApprovalRequired, &[]);
    assert_eq!(policy.approval_policy, json!("untrusted"));
    assert_eq!(policy.approvals_reviewer, "user");
    assert_eq!(policy.sandbox_policy, json!({"type": "readOnly"}));
}

#[test]
fn auto_accept_edits_writes_in_the_workspace_and_asks_on_request() {
    let policy = turn_policy(RuntimeMode::AutoAcceptEdits, &[]);
    assert_eq!(policy.approval_policy, json!("on-request"));
    assert_eq!(policy.approvals_reviewer, "user");
    assert_eq!(policy.sandbox_policy, json!({"type": "workspaceWrite"}));
}

#[test]
fn auto_mode_hands_approvals_to_the_auto_reviewer() {
    let policy = turn_policy(RuntimeMode::Auto, &[]);
    assert_eq!(policy.approval_policy, json!("on-request"));
    assert_eq!(policy.approvals_reviewer, "auto_review");
    assert_eq!(policy.sandbox_policy, json!({"type": "workspaceWrite"}));
}

#[test]
fn full_access_is_granular_with_no_sandbox() {
    let policy = turn_policy(RuntimeMode::FullAccess, &[]);
    assert_eq!(
        policy.approval_policy,
        json!({"granular": {
            "mcp_elicitations": true,
            "request_permissions": false,
            "rules": false,
            "sandbox_approval": false,
            "skill_approval": false
        }})
    );
    assert_eq!(policy.approvals_reviewer, "user");
    assert_eq!(policy.sandbox_policy, json!({"type": "dangerFullAccess"}));
}

#[test]
fn extra_directories_become_writable_roots_only_in_workspace_write() {
    let roots = [
        PathBuf::from("/a"),
        PathBuf::from("/b"),
        PathBuf::from("/a"),
    ];
    assert_eq!(
        turn_policy(RuntimeMode::AutoAcceptEdits, &roots).sandbox_policy,
        json!({"type": "workspaceWrite", "writableRoots": ["/a", "/b"]})
    );
    assert_eq!(
        turn_policy(RuntimeMode::ApprovalRequired, &roots).sandbox_policy,
        json!({"type": "readOnly"})
    );
    assert_eq!(
        turn_policy(RuntimeMode::FullAccess, &roots).sandbox_policy,
        json!({"type": "dangerFullAccess"})
    );
}

#[test]
fn turn_start_carries_policy_cwd_model_effort_and_collaboration_mode() {
    let selection = ModelSelection::new("gpt-6-sol")
        .with_option("reasoningEffort", OptionValue::Text("high".into()))
        .with_option("serviceTier", OptionValue::Text("fast".into()));
    let params = turn_start_params(
        "thr-1",
        "hello",
        "/work",
        &selection,
        &turn_policy(RuntimeMode::ApprovalRequired, &[]),
        InteractionMode::Default,
        None,
        None,
    );
    assert_eq!(
        params,
        json!({
            "threadId": "thr-1",
            "input": [{"type": "text", "text": "hello"}],
            "cwd": "/work",
            "model": "gpt-6-sol",
            "summary": "auto",
            "effort": "high",
            "serviceTier": "fast",
            "approvalPolicy": "untrusted",
            "approvalsReviewer": "user",
            "sandboxPolicy": {"type": "readOnly"},
            "collaborationMode": {"mode": "default",
                "settings": {"model": "gpt-6-sol", "reasoning_effort": "high"}},
        })
    );
}

#[test]
fn plan_mode_is_sent_on_every_turn_and_summary_follows_the_users_config() {
    let params = turn_start_params(
        "thr-1",
        "plan it",
        "/work",
        &ModelSelection::new("gpt-6-luna"),
        &turn_policy(RuntimeMode::FullAccess, &[]),
        InteractionMode::Plan,
        Some("concise"),
        Some("Follow the T3 rules."),
    );
    assert_eq!(
        params["collaborationMode"],
        json!({"mode": "plan", "settings": {"model": "gpt-6-luna"}})
    );
    assert_eq!(params["summary"], "concise");
    assert!(params.get("effort").is_none());
    assert!(params.get("serviceTier").is_none());
    assert_eq!(
        params["additionalContext"],
        json!({"t3_code_instructions": {"kind": "application", "value": "Follow the T3 rules."}})
    );
}

#[test]
fn new_thread_params_set_the_thread_env_and_default_config() {
    let params = thread_params(&ThreadParams {
        thread_id: "app-thread-1",
        cwd: "/work",
        model: "gpt-6-luna",
        mcp: None,
        stdio_mcp_servers: &["playwright".to_string()],
        env: &[],
    });
    assert_eq!(
        params,
        json!({
            "cwd": "/work",
            "model": "gpt-6-luna",
            "config": {
                "tools.update_plan.enabled": true,
                "mcp_optional_startup_grace_ms": 10000,
                "features.concurrent_reasoning_summaries": true,
                "shell_environment_policy.set.T3CODE_THREAD_ID": "app-thread-1",
                "mcp_servers.playwright.env.T3CODE_THREAD_ID": "app-thread-1",
            }
        })
    );
}

#[test]
fn injects_the_t3_mcp_server_twice_one_of_them_direct_only() {
    let mcp = McpServerConfig {
        endpoint: "http://127.0.0.1:4000/mcp".into(),
        authorization_header: "Bearer tok".into(),
    };
    let params = thread_params(&ThreadParams {
        thread_id: "t",
        cwd: "/w",
        model: "m",
        mcp: Some(&mcp),
        stdio_mcp_servers: &[],
        env: &[],
    });
    let config = &params["config"];
    assert_eq!(
        config["mcp_servers.t3-code"],
        json!({
            "url": "http://127.0.0.1:4000/mcp",
            "tool_timeout_sec": 3900,
            "http_headers": {"Authorization": "Bearer tok"},
            "disabled_tools": ["t3_thread_wait", "delegate_task"],
        })
    );
    assert_eq!(
        config["mcp_servers.t3-code-direct"],
        json!({
            "url": "http://127.0.0.1:4000/mcp",
            "tool_timeout_sec": 3900,
            "http_headers": {"Authorization": "Bearer tok"},
            "enabled_tools": ["t3_thread_wait", "delegate_task"],
            "omit_tools_from": ["code_mode", "deferred"],
        })
    );
}

#[test]
fn the_session_env_goes_in_the_threads_shell_policy() {
    let env = vec![("CARGO_TARGET_DIR".to_string(), "/shared".to_string())];
    let params = thread_params(&ThreadParams {
        thread_id: "thread-1",
        cwd: "/work",
        model: "gpt",
        mcp: None,
        stdio_mcp_servers: &[],
        env: &env,
    });
    assert_eq!(
        params["config"]["shell_environment_policy.set.CARGO_TARGET_DIR"],
        "/shared"
    );
}
