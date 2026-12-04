//! Records a live Antigravity (`agy acp`) session as a replayable transcript.
//!
//! ```text
//! cargo run -p kiln-providers --example acp_record -- <scenario> <out.ndjson> [agy-binary]
//! ```
//!
//! Scenarios: `simple` (one prompt, one reply), `tool_permission` (a shell command that
//! needs approval; the example approves it), `cancel` (Stop after the reply starts
//! streaming). Runs in a fresh scratch directory (never a real project) and records
//! through [`RecordingLauncher`], which redacts the workspace and home paths.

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
use serde_json::json;

#[tokio::main]
async fn main() {
    let mut args = std::env::args().skip(1);
    let scenario = args
        .next()
        .expect("scenario: simple | tool_permission | cancel");
    let out: PathBuf = args.next().expect("output file").into();
    let binary: PathBuf = args.next().unwrap_or_else(|| "agy".into()).into();

    let prompt = match scenario.as_str() {
        "simple" => "Reply with exactly: t3r antigravity fixture ok",
        "tool_permission" => {
            "Run the shell command `echo t3r-permission-fixture` and then reply with exactly the command's output."
        }
        "cancel" => {
            "Write a detailed 1500 word essay about the history of the lighthouse. Do not use any tools."
        }
        other => panic!("unknown scenario {other}"),
    };
    let cwd = std::env::temp_dir().join(format!("kiln-agy-record-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&cwd).unwrap();
    let cwd = std::fs::canonicalize(cwd).unwrap();

    let config = AntigravityConfig {
        binary_path: binary,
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
    let launcher = Arc::new(RecordingLauncher::new(
        Arc::new(ProcessLauncher),
        recording.clone(),
    ));
    let adapter = antigravity_adapter(config, launcher);
    let input = OpenSessionInput {
        thread_id: "record-thread".into(),
        cwd: cwd.clone(),
        model_selection: ModelSelection::new("gemini-3.8-flash-low"),
        runtime_policy: RuntimePolicy {
            runtime_mode: RuntimeMode::ApprovalRequired,
            interaction_mode: InteractionMode::Default,
        },
        native_thread: NativeThread::start_new(),
        mcp: None,
        additional_directories: vec![],
        append_system_prompt: Some("You are being driven by a recording harness.".into()),
        title: None,
        resume_session_at: None,
        env: Vec::new(),
    };
    let (session, mut events) = adapter.open_session(input).await.expect("session opens");
    session
        .start_turn(TurnInput {
            provider_turn_id: "turn-1".into(),
            message: TurnMessage {
                message_id: "msg-1".into(),
                text: prompt.into(),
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
