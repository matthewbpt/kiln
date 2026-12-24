//! How Claude Code's own CLI is launched for a Terminal thread.

use std::path::{Path, PathBuf};

use kiln_providers::claude::ClaudeDriver;
use kiln_providers::models::{ModelSelection, OptionValue};
use kiln_providers::provider::{
    InstanceConfig, InteractionMode, McpServerConfig, NativeThread, ProviderDriver, RuntimeMode,
    RuntimePolicy, TerminalLaunch,
};
use kiln_providers::transport::LaunchSpec;

fn input(private_dir: &Path) -> TerminalLaunch {
    TerminalLaunch {
        cwd: "/work/repo".into(),
        model_selection: ModelSelection::new("claude-opus-5-5"),
        runtime_policy: RuntimePolicy {
            runtime_mode: RuntimeMode::FullAccess,
            interaction_mode: InteractionMode::Default,
        },
        native_thread: NativeThread::Start("session-1".into()),
        first_prompt: None,
        mcp: None,
        append_system_prompt: None,
        private_dir: private_dir.into(),
    }
}

async fn launch(input: &TerminalLaunch) -> LaunchSpec {
    ClaudeDriver
        .create(InstanceConfig {
            instance_id: "claudeAgent".into(),
            binary_path: Some("/opt/claude".into()),
            env: vec![("CLAUDE_CODE_ENTRYPOINT".into(), "mine".into())],
            launch_args: vec!["--add-dir".into(), "/shared".into()],
            ..Default::default()
        })
        .await
        .unwrap()
        .terminal_launch(input)
        .unwrap()
}

#[tokio::test]
async fn a_new_session_in_full_access() {
    let dir = tempfile::tempdir().unwrap();
    let mut input = input(dir.path());
    input.first_prompt = Some("doctor".into());
    let spec = launch(&input).await;
    assert_eq!(spec.program, PathBuf::from("/opt/claude"));
    assert_eq!(spec.cwd, PathBuf::from("/work/repo"));
    assert_eq!(
        spec.args,
        [
            "--session-id",
            "session-1",
            "--model",
            "claude-opus-5-5",
            "--permission-mode",
            "bypassPermissions",
            "--add-dir",
            "/shared",
            "--",
            "doctor",
        ]
    );
    // Kiln may itself run inside a Claude Code session; what the instance sets stays.
    assert_eq!(spec.env_remove, ["CLAUDECODE", "CLAUDE_CODE_ENTRYPOINT"]);
    assert_eq!(
        spec.env,
        [("CLAUDE_CODE_ENTRYPOINT".to_owned(), "mine".to_owned())]
    );
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
}

/// The instance may name MCP servers and a system prompt of its own, even one called `t3-code`:
/// Claude keeps the last server of a name.
#[tokio::test]
async fn kilns_mcp_server_follows_the_instances_own_arguments() {
    let dir = tempfile::tempdir().unwrap();
    let mut input = input(dir.path());
    input.first_prompt = Some("hello".into());
    input.append_system_prompt = Some("Collect results yourself.".into());
    input.mcp = Some(McpServerConfig {
        endpoint: "http://127.0.0.1:9/mcp".into(),
        authorization_header: "Bearer secret".into(),
    });
    let spec = launch(&input).await;
    let file = |name: &str| dir.path().join(name).display().to_string();
    assert_eq!(
        spec.args[6..],
        [
            "--append-system-prompt-file",
            &file("system-prompt.txt"),
            "--add-dir",
            "/shared",
            "--allowedTools",
            "mcp__t3-code__*",
            "--mcp-config",
            &file("mcp.json"),
            "--",
            "hello",
        ]
    );
    let read = |name: &str| std::fs::read_to_string(file(name)).unwrap();
    assert_eq!(read("system-prompt.txt"), "Collect results yourself.");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&read("mcp.json")).unwrap(),
        serde_json::json!({"mcpServers": {"t3-code": {
            "type": "http", "url": "http://127.0.0.1:9/mcp",
            "headers": {"Authorization": "Bearer secret"}, "timeout": 3_900_000,
        }}})
    );
}

#[tokio::test]
async fn a_resumed_session_in_plan_mode() {
    let dir = tempfile::tempdir().unwrap();
    let mut input = input(dir.path());
    input.native_thread = NativeThread::Resume("session-1".into());
    input.runtime_policy.interaction_mode = InteractionMode::Plan;
    input.model_selection =
        ModelSelection::new("").with_option("effort", OptionValue::Text("ultracode".into()));
    let spec = launch(&input).await;
    assert_eq!(
        spec.args,
        [
            "--resume",
            "session-1",
            "--effort",
            "xhigh",
            "--permission-mode",
            "plan",
            "--add-dir",
            "/shared",
        ]
    );
}
