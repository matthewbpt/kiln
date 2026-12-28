//! `claude` argv for given session options (flag order follows the Agent SDK's ProcessTransport).

use std::path::PathBuf;

use kiln_providers::claude::args::launch_spec;
use kiln_providers::models::{ModelSelection, OptionValue};
use kiln_providers::provider::{
    InteractionMode, McpServerConfig, NativeThread, OpenSessionInput, RuntimeMode, RuntimePolicy,
};

fn input(native_thread: NativeThread, runtime_policy: RuntimePolicy) -> OpenSessionInput {
    OpenSessionInput {
        thread_id: "thread-42".into(),
        cwd: PathBuf::from("/work/repo"),
        model_selection: ModelSelection::new("claude-opus-5-5"),
        runtime_policy,
        native_thread,
        mcp: None,
        additional_directories: vec![],
        append_system_prompt: None,
        title: None,
        resume_session_at: None,
    }
}

#[test]
fn new_full_access_thread_with_t3_mcp_and_effort() {
    let mut input = input(
        NativeThread::Start("11111111-2222-4333-8444-555555555555".into()),
        RuntimePolicy {
            runtime_mode: RuntimeMode::FullAccess,
            interaction_mode: InteractionMode::Default,
        },
    );
    input.model_selection = input
        .model_selection
        .with_option("effort", OptionValue::Text("high".into()));
    input.mcp = Some(McpServerConfig {
        endpoint: "http://127.0.0.1:3999/mcp".into(),
        authorization_header: "Bearer tok".into(),
    });
    input.additional_directories = vec![PathBuf::from("/work/attachments")];

    let spec = launch_spec(&PathBuf::from("/usr/local/bin/claude"), &input, &[]);

    assert_eq!(spec.program, PathBuf::from("/usr/local/bin/claude"));
    assert_eq!(spec.cwd, PathBuf::from("/work/repo"));
    assert_eq!(
        spec.args,
        [
            "--output-format",
            "stream-json",
            "--verbose",
            "--input-format",
            "stream-json",
            "--thinking",
            "adaptive",
            "--thinking-display",
            "summarized",
            "--effort",
            "high",
            "--model",
            "claude-opus-5-5",
            "--permission-prompt-tool",
            "stdio",
            "--allowedTools",
            "mcp__t3-code__*",
            "--tools",
            "default",
            "--mcp-config",
            r#"{"mcpServers":{"t3-code":{"type":"http","url":"http://127.0.0.1:3999/mcp","headers":{"Authorization":"Bearer tok"},"timeout":3900000}}}"#,
            "--permission-mode",
            "bypassPermissions",
            "--allow-dangerously-skip-permissions",
            "--include-partial-messages",
            "--add-dir",
            "/work/repo",
            "--add-dir",
            "/work/attachments",
            "--session-id",
            "11111111-2222-4333-8444-555555555555",
            "--settings",
            r#"{"showThinkingSummaries":true}"#,
        ]
    );
    assert!(
        spec.env
            .contains(&("T3CODE_THREAD_ID".into(), "thread-42".into()))
    );
    assert!(
        spec.env
            .contains(&("CLAUDE_CODE_ENTRYPOINT".into(), "sdk-ts".into()))
    );
    assert_eq!(spec.env_remove, ["NODE_OPTIONS", "DEBUG"]);
}

#[test]
fn resumed_plan_mode_thread_without_thinking() {
    let mut input = input(
        NativeThread::Resume("aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee".into()),
        RuntimePolicy {
            runtime_mode: RuntimeMode::FullAccess,
            interaction_mode: InteractionMode::Plan,
        },
    );
    input.model_selection = ModelSelection::new("claude-haiku-5-5")
        .with_option("thinking", OptionValue::Flag(false))
        .with_option("effort", OptionValue::Text("ultrathink".into()));

    let spec = launch_spec(&PathBuf::from("claude"), &input, &[]);

    assert_eq!(
        spec.args,
        [
            "--output-format",
            "stream-json",
            "--verbose",
            "--input-format",
            "stream-json",
            "--model",
            "claude-haiku-5-5",
            "--permission-prompt-tool",
            "stdio",
            "--resume",
            "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee",
            "--tools",
            "default",
            "--permission-mode",
            "plan",
            "--include-partial-messages",
            "--add-dir",
            "/work/repo",
            "--settings",
            r#"{"alwaysThinkingEnabled":false}"#,
        ]
    );
}

#[test]
fn a_rewound_thread_resumes_at_the_kept_message() {
    let mut input = input(
        NativeThread::Resume("aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee".into()),
        RuntimePolicy {
            runtime_mode: RuntimeMode::FullAccess,
            interaction_mode: InteractionMode::Default,
        },
    );
    input.resume_session_at = Some("99999999-8888-4777-8666-555555555555".into());
    let spec = launch_spec(&PathBuf::from("claude"), &input, &[]);
    let position = |flag: &str| spec.args.iter().position(|a| a == flag).unwrap();
    assert_eq!(
        spec.args[position("--resume") + 1],
        "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee"
    );
    assert_eq!(
        spec.args[position("--resume-session-at") + 1],
        "99999999-8888-4777-8666-555555555555"
    );
}

#[test]
fn runtime_modes_map_to_claude_permission_modes() {
    use kiln_providers::claude::args::permission_mode;
    let mode = |runtime_mode| {
        permission_mode(RuntimePolicy {
            runtime_mode,
            interaction_mode: InteractionMode::Default,
        })
    };
    assert_eq!(mode(RuntimeMode::ApprovalRequired), "default");
    assert_eq!(mode(RuntimeMode::AutoAcceptEdits), "acceptEdits");
    assert_eq!(mode(RuntimeMode::Auto), "auto");
    assert_eq!(mode(RuntimeMode::FullAccess), "bypassPermissions");
}

/// The CLI's form of the SDK's `forkSession`: checked against the real CLI by
/// `claude_live.rs`.
#[test]
fn a_fork_resumes_the_source_at_the_boundary_under_a_new_id() {
    let spec = launch_spec(
        &PathBuf::from("claude"),
        &input(
            NativeThread::Fork {
                source: "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee".into(),
                through: "message-uuid".into(),
                id: "11111111-2222-4333-8444-555555555555".into(),
            },
            RuntimePolicy {
                runtime_mode: RuntimeMode::FullAccess,
                interaction_mode: InteractionMode::Default,
            },
        ),
        &[],
    );
    let at = |flag: &str| spec.args.iter().position(|arg| arg == flag).unwrap();
    assert_eq!(
        spec.args[at("--resume")..at("--resume") + 5],
        [
            "--resume",
            "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee",
            "--fork-session",
            "--resume-session-at",
            "message-uuid"
        ]
    );
    assert_eq!(
        spec.args[at("--session-id") + 1],
        "11111111-2222-4333-8444-555555555555"
    );
}
