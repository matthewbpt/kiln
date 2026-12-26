//! How Claude Code's own CLI is launched for a Terminal thread.

use std::path::{Path, PathBuf};
use std::time::Duration;

use kiln_providers::claude::ClaudeDriver;
use kiln_providers::claude::hooks::{HookReader, SESSIONS};
use kiln_providers::cli::{SessionChange, Step};
use kiln_providers::error::ProviderError;
use kiln_providers::models::{ModelSelection, OptionValue};
use kiln_providers::provider::{
    HookEndpoint, InstanceConfig, InteractionMode, McpServerConfig, NativeThread, ProviderDriver,
    RuntimeMode, RuntimePolicy, TerminalLaunch,
};
use kiln_providers::transport::LaunchSpec;
use serde_json::{Value, json};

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
        hooks: HookEndpoint {
            url: "http://127.0.0.1:4000/hooks".into(),
            authorization_header: "Bearer secret".into(),
            answer_hold: std::time::Duration::from_secs(60),
            hold: Duration::from_secs(8),
        },
    }
}

async fn launch(input: &TerminalLaunch) -> LaunchSpec {
    launch_with(input, &["--add-dir", "/shared"]).await.unwrap()
}

async fn launch_with(input: &TerminalLaunch, args: &[&str]) -> Result<LaunchSpec, ProviderError> {
    ClaudeDriver
        .create(InstanceConfig {
            instance_id: "claudeAgent".into(),
            binary_path: Some("/opt/claude".into()),
            env: vec![
                ("CLAUDE_CODE_ENTRYPOINT".into(), "mine".into()),
                ("CLAUDE_CODE_RESUME_INTERRUPTED_TURN".into(), "1".into()),
            ],
            launch_args: args.iter().map(|arg| (*arg).to_owned()).collect(),
            ..Default::default()
        })
        .await
        .unwrap()
        .terminal_launch(input)
}

fn settings_file(private_dir: &Path) -> String {
    private_dir.join("settings.json").display().to_string()
}

/// The settings a launch with these arguments gives Claude, and what is left of the arguments.
async fn settings(cwd: &Path, args: &[&str]) -> Result<(Value, Vec<String>), ProviderError> {
    let dir = tempfile::tempdir().unwrap();
    let mut input = input(dir.path());
    input.cwd = cwd.into();
    let spec = launch_with(&input, args).await?;
    let at = |flag: &str| spec.args.iter().position(|arg| arg == flag).unwrap();
    assert_eq!(
        spec.args
            .iter()
            .filter(|arg| arg.contains("--settings"))
            .count(),
        1
    );
    let file = &spec.args[at("--settings") + 1];
    let settings = serde_json::from_str(&std::fs::read_to_string(file).unwrap()).unwrap();
    Ok((settings, spec.args[at("--settings") + 2..].to_vec()))
}

#[tokio::test]
async fn the_hooks_say_how_long_claude_waits_and_hide_the_token() {
    let (settings, _) = settings(Path::new("/"), &[]).await.unwrap();
    let hook = |event: &str, timeout: u64| {
        assert_eq!(
            settings["hooks"][event],
            json!([{"hooks": [{"type": "http", "url": "http://127.0.0.1:4000/hooks",
                               "headers": {"Authorization": "Bearer secret"},
                               "timeout": timeout}]}]),
            "{event}"
        );
    };
    hook("UserPromptSubmit", 10);
    hook("PostToolUse", 5);
    hook("Stop", 5);
}

/// Claude takes the last `--settings` alone, so the instance's own would drop Kiln's hooks.
#[tokio::test]
async fn settings_in_the_instances_arguments_are_joined_with_kilns() {
    let folder = tempfile::tempdir().unwrap();
    let theirs = json!({"model": "opus", "hooks": {
        "Stop": [{"hooks": [{"type": "command", "command": "say done"}]}],
        "Notification": [{"hooks": [{"type": "command", "command": "beep"}]}],
    }})
    .to_string();
    std::fs::write(folder.path().join("mine.json"), &theirs).unwrap();
    let inline = format!("--settings={theirs}");
    for args in [
        &["--chrome", "--settings", "mine.json", "--verbose"][..],
        &["--chrome", "--settings", "{}", &inline, "--verbose"],
    ] {
        let (joined, rest) = settings(folder.path(), args).await.unwrap();
        assert_eq!(rest, ["--chrome", "--verbose"]);
        assert_eq!(joined["model"], "opus");
        let stop = joined["hooks"]["Stop"].as_array().unwrap();
        assert_eq!(stop[0]["hooks"][0]["command"], "say done");
        assert_eq!(stop[1]["hooks"][0]["type"], "http");
        assert_eq!(
            joined["hooks"]["Notification"][0]["hooks"][0]["command"],
            "beep"
        );
        assert_eq!(joined["hooks"]["PreToolUse"][0]["hooks"][0]["type"], "http");
    }
    for unusable in ["gone.json", "{not json"] {
        let error = settings(folder.path(), &["--settings", unusable]).await;
        let error = error.unwrap_err().to_string();
        assert!(
            error.contains("launch arguments could not be used"),
            "{error}"
        );
    }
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
            "--settings",
            &settings_file(dir.path()),
            "--add-dir",
            "/shared",
            "--",
            "doctor",
        ]
    );
    // Kiln may itself run inside a Claude Code session; what the instance sets stays.
    assert_eq!(
        spec.env_remove,
        [
            "CLAUDECODE",
            "CLAUDE_CODE_ENTRYPOINT",
            "CLAUDE_CODE_RESUME_INTERRUPTED_TURN"
        ]
    );
    assert_eq!(
        spec.env,
        [("CLAUDE_CODE_ENTRYPOINT".to_owned(), "mine".to_owned())]
    );
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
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
        spec.args[8..],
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
            "--settings",
            &settings_file(dir.path()),
            "--add-dir",
            "/shared",
        ]
    );
}

#[tokio::test]
async fn the_cli_notes_each_session_it_goes_to_without_a_word_to_claude() {
    let folder = tempfile::tempdir().unwrap();
    let private = folder.path().join("Kim's folder");
    std::fs::create_dir(&private).unwrap();
    let spec = launch(&input(&private)).await;
    let at = spec
        .args
        .iter()
        .position(|arg| arg == "--settings")
        .unwrap();
    let file = std::fs::read_to_string(&spec.args[at + 1]).unwrap();
    let settings: Value = serde_json::from_str(&file).unwrap();
    let hook = &settings["hooks"]["SessionStart"][0]["hooks"][0];
    let command = hook["command"].as_str().unwrap();
    assert_eq!(hook["type"], "command");
    assert!(!command.contains("secret"), "{command}");

    for session in ["session-1", "session-2"] {
        let mut run = std::process::Command::new("/bin/sh")
            .args(["-c", command])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let payload = json!({"session_id": session}).to_string();
        std::io::Write::write_all(&mut run.stdin.take().unwrap(), payload.as_bytes()).unwrap();
        let output = run.wait_with_output().unwrap();
        assert!(output.status.success());
        assert_eq!(output.stdout, b"");
    }

    let noted = std::fs::read_to_string(private.join(SESSIONS)).unwrap();
    assert_eq!(
        noted,
        "{\"session_id\":\"session-1\"}\n{\"session_id\":\"session-2\"}\n"
    );
}

/// The conversations the steps say the CLI went to.
fn went_to(steps: Vec<Step>) -> Vec<(String, SessionChange)> {
    let changes = steps.into_iter().filter_map(|step| match step {
        Step::SessionChanged {
            native_thread_id,
            why,
        } => Some((native_thread_id, why)),
        _ => None,
    });
    changes.collect()
}

#[test]
fn a_noted_session_that_the_cli_has_left_since_does_not_take_it_back() {
    let mut reader = HookReader::new(chrono::Utc::now(), "a".into());
    let leaves = |session: &str| json!({"hook_event_name": "SessionEnd", "session_id": session, "reason": "resume"});
    let noted = |session: &str| format!("{}\n", json!({"session_id": session, "source": "resume"}));
    // `/clear` to "b", whose line is not read before the CLI is in "c".
    reader.read(&leaves("a"));
    reader.read(&leaves("b"));
    reader.read(
        &json!({"hook_event_name": "UserPromptSubmit", "session_id": "c",
                        "prompt_id": "p", "prompt": "go"}),
    );

    assert_eq!(went_to(reader.sessions(noted("b").as_bytes())), []);
    assert_eq!(reader.session(), Some("c"));

    // It may well go back there.
    reader.read(&leaves("c"));
    assert_eq!(
        went_to(reader.sessions(noted("b").as_bytes())),
        [("b".to_owned(), SessionChange::Resumed)]
    );
}
