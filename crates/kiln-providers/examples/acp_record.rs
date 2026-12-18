//! Records a live ACP session (Antigravity `agy acp`, or vibe-acp) as a replayable
//! transcript.
//!
//! ```text
//! cargo run -p kiln-providers --example acp_record -- <provider> <scenario> <out.ndjson> [binary]
//! ```
//!
//! Providers: `antigravity` (the original one-argument form, `<scenario> <out> [agy]`,
//! still accepted), `vibe` (runs `vibe-acp` with an isolated `VIBE_HOME` so the
//! recording never touches the user's live config or session list). Scenarios: `simple`
//! (one prompt, one reply), `tool_permission` (a shell command that needs approval; the
//! example approves it), `cancel` (Stop after the reply starts streaming), and for vibe
//! only `probe` (open a session, wait for the model catalog's late `config_option_update`s,
//! close; no prompt) and `resume` (an unrecorded first session takes one prompt, then the
//! recorded one reopens it with `session/load` and asks about it). Runs in a
//! fresh scratch directory (never a real project) and records through
//! [`RecordingLauncher`], which redacts the workspace and home paths.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use kiln_providers::acp::record::{Recording, RecordingLauncher};
use kiln_providers::antigravity::{AntigravityConfig, antigravity_adapter};
use kiln_providers::events::{ApprovalDecision, ProviderEvent, RuntimeRequestStatus, TurnStatus};
use kiln_providers::models::ModelSelection;
use kiln_providers::provider::{
    InteractionMode, NativeThread, OpenSessionInput, ProviderAdapter, RuntimeMode, RuntimePolicy,
    RuntimeRequestResponse, TurnInput, TurnMessage,
};
use kiln_providers::transport::ProcessLauncher;
use kiln_providers::vibe::{VibeConfig, vibe_adapter};
use serde_json::json;

#[tokio::main]
async fn main() {
    let mut args = std::env::args().skip(1);
    let mut scenario = args
        .next()
        .expect("scenario: simple | tool_permission | cancel");
    // The original form was `<scenario> <out> [binary]`; `<provider> <scenario> <out>
    // [binary]` prepends a provider name that is not a scenario.
    let (provider, binary_default) = match scenario.as_str() {
        "antigravity" => {
            scenario = args.next().expect("scenario");
            ("antigravity", "agy")
        }
        "vibe" => {
            scenario = args.next().expect("scenario");
            ("vibe", "vibe-acp")
        }
        _ => ("antigravity", "agy"),
    };
    let out: PathBuf = args.next().expect("output file").into();
    let binary: PathBuf = args.next().unwrap_or_else(|| binary_default.into()).into();

    let prompt = match scenario.as_str() {
        "simple" => format!("Reply with exactly: t3r {provider} fixture ok"),
        "tool_permission" => {
            if provider == "vibe" {
                // `echo` alone is allowlisted even in ask mode; a file write is not.
                "Run the shell command `touch kiln-fixture.txt && cat kiln-fixture.txt`, then reply with exactly its output."
            } else {
                "Run the shell command `echo t3r-permission-fixture` and then reply with exactly the command's output."
            }
            .to_owned()
        }
        "cancel" => {
            "Write a detailed 1500 word essay about the history of the lighthouse. Do not use any tools."
                .to_owned()
        }
        "probe" if provider == "vibe" => String::new(),
        "resume" if provider == "vibe" => {
            "What word did I ask you to remember? Reply with just the word.".to_owned()
        }
        other => panic!("unknown scenario {other}"),
    };
    const RESUME_SEED: &str = "Remember the word kilnresume. Reply with exactly: noted";
    let cwd = std::env::temp_dir().join(format!("kiln-{provider}-record-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&cwd).unwrap();
    let cwd = std::fs::canonicalize(cwd).unwrap();

    let mut seed_session: Option<String> = None;
    let (recording, launcher) = if provider == "vibe" {
        let config = VibeConfig {
            binary_path: binary.clone(),
            // Isolated so the recording never lands in the user's live ~/.vibe.
            config_home: Some(
                std::env::temp_dir().join(format!("kiln-vibe-home-{}", uuid::Uuid::new_v4())),
            ),
            ..Default::default()
        };
        let home = config.config_home.clone().unwrap();
        std::fs::create_dir_all(&home).unwrap();
        if scenario == "resume" {
            seed_session = Some(seed_vibe_session(config.clone(), &cwd, RESUME_SEED).await);
        }
        let version = std::process::Command::new(&config.binary_path)
            .arg("--version")
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .unwrap_or_default();
        let recording = Recording::new(
            &format!("vibe_{scenario}"),
            "vibe",
            &cwd.to_string_lossy(),
            json!({"generatedBy": "kiln-providers acp_record example", "vibeVersion": version,
                   "vibeHomeIsolated": true, "args": config.args(),
                   "prompts": if prompt.is_empty() { json!([]) } else { json!([prompt]) },
                   "nativeSessionId": seed_session, "seedPrompt": seed_session.as_ref().map(|_| RESUME_SEED)}),
        );
        let launcher: Arc<dyn kiln_providers::transport::Launcher> = Arc::new(
            RecordingLauncher::new(Arc::new(ProcessLauncher::default()), recording.clone()),
        );
        let adapter = vibe_adapter(config, launcher.clone());
        (recording, adapter)
    } else {
        let config = AntigravityConfig {
            binary_path: binary.clone(),
            ..Default::default()
        };
        let version = std::process::Command::new(&config.binary_path)
            .arg("--version")
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .unwrap_or_default();
        let recording = Recording::new(
            &format!("antigravity_{scenario}"),
            "antigravity",
            &cwd.to_string_lossy(),
            json!({"generatedBy": "kiln-providers acp_record example", "agyVersion": version,
                   "args": config.args(), "prompts": [prompt]}),
        );
        let launcher: Arc<dyn kiln_providers::transport::Launcher> = Arc::new(
            RecordingLauncher::new(Arc::new(ProcessLauncher::default()), recording.clone()),
        );
        let adapter = antigravity_adapter(config, launcher.clone());
        (recording, adapter)
    };
    let model = if provider == "vibe" {
        "default"
    } else {
        "gemini-3.8-flash-low"
    };
    let input = OpenSessionInput {
        thread_id: "record-thread".into(),
        cwd: cwd.clone(),
        model_selection: ModelSelection::new(model),
        runtime_policy: RuntimePolicy {
            runtime_mode: RuntimeMode::ApprovalRequired,
            interaction_mode: InteractionMode::Default,
        },
        native_thread: match &seed_session {
            Some(id) => NativeThread::Resume(id.clone()),
            None => NativeThread::start_new(),
        },
        mcp: None,
        additional_directories: vec![],
        append_system_prompt: Some("You are being driven by a recording harness.".into()),
        title: None,
        resume_session_at: None,
    };
    let (session, mut events) = launcher.open_session(input).await.expect("session opens");
    if scenario == "probe" {
        // A cold VIBE_HOME answers session/new with a placeholder model list and sends
        // the account's catalog a few hundred milliseconds later.
        tokio::time::sleep(Duration::from_secs(3)).await;
        session.close().await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        std::fs::write(&out, recording.finish("success")).unwrap();
        let _ = std::fs::remove_dir_all(&cwd);
        return;
    }
    session
        .start_turn(TurnInput {
            provider_turn_id: "turn-1".into(),
            message: TurnMessage {
                message_id: "msg-1".into(),
                text: prompt,
                ..Default::default()
            },
        })
        .await
        .unwrap();

    let mut interrupted = false;
    let status = loop {
        let event = tokio::time::timeout(Duration::from_secs(180), events.recv())
            .await
            .expect("agent went quiet")
            .expect("event stream ended");
        match &event {
            ProviderEvent::RuntimeRequestUpdated { runtime_request }
                if runtime_request.status == RuntimeRequestStatus::Pending =>
            {
                println!("approving {}", runtime_request.id);
                session
                    .respond_to_runtime_request(RuntimeRequestResponse {
                        request_id: runtime_request.id.clone(),
                        decision: Some(ApprovalDecision::Accept),
                        ..Default::default()
                    })
                    .await
                    .unwrap();
            }
            ProviderEvent::TurnItemUpdated { turn_item }
                if scenario == "cancel"
                    && !interrupted
                    && matches!(&turn_item.kind, kiln_providers::events::TurnItemKind::AssistantMessage { text, .. } if text.len() > 200) =>
            {
                interrupted = true;
                session.interrupt_turn("turn-1").await.unwrap();
            }
            ProviderEvent::TurnTerminal(terminal) => break terminal.status,
            _ => {}
        }
    };
    println!("turn ended: {status:?}");
    session.close().await;
    // Let the recorder drain the last frames.
    tokio::time::sleep(Duration::from_millis(300)).await;
    std::fs::write(&out, recording.finish("success")).unwrap();
    let _ = std::fs::remove_dir_all(&cwd);
    assert!(
        status == TurnStatus::Completed
            || (scenario == "cancel" && status == TurnStatus::Interrupted),
        "unexpected status {status:?}"
    );
}

/// Runs one unrecorded vibe session in `cwd` that takes `prompt`, and returns its id, so a
/// recorded session can resume it.
async fn seed_vibe_session(config: VibeConfig, cwd: &std::path::Path, prompt: &str) -> String {
    let adapter = vibe_adapter(config, Arc::new(ProcessLauncher::default()));
    let input = OpenSessionInput {
        thread_id: "seed-thread".into(),
        cwd: cwd.to_path_buf(),
        model_selection: ModelSelection::new("default"),
        runtime_policy: RuntimePolicy {
            runtime_mode: RuntimeMode::ApprovalRequired,
            interaction_mode: InteractionMode::Default,
        },
        native_thread: NativeThread::start_new(),
        mcp: None,
        additional_directories: vec![],
        append_system_prompt: None,
        title: None,
        resume_session_at: None,
    };
    let (session, mut events) = adapter.open_session(input).await.expect("seed opens");
    session
        .start_turn(TurnInput {
            provider_turn_id: "seed-turn".into(),
            message: TurnMessage {
                message_id: "seed-msg".into(),
                text: prompt.into(),
                ..Default::default()
            },
        })
        .await
        .unwrap();
    loop {
        let event = tokio::time::timeout(Duration::from_secs(180), events.recv())
            .await
            .expect("seed went quiet")
            .expect("seed stream ended");
        if let ProviderEvent::TurnTerminal(terminal) = event {
            assert_eq!(terminal.status, TurnStatus::Completed, "seed turn");
            break;
        }
    }
    let id = session.native_thread_id().to_string();
    session.close().await;
    id
}
