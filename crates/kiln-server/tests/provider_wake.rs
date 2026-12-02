//! Turns a provider starts on its own: a background task Claude ran finishes after the turn
//! that started it, Claude wakes, and the thread gets a run for that wake without anyone
//! sending a message (T3's provider continuation). Driven by T3's recorded
//! `claude_background_task_wake` transcript through the real Claude adapter.

mod support;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use kiln_providers::claude::replay::canned_initialize_response;
use kiln_providers::claude::{ClaudeAdapter, ClaudeAdapterConfig};
use kiln_providers::models::ProviderModel;
use kiln_providers::provider::{ProviderAdapter, ProviderInstance};
use kiln_providers::replay::{ReplayScript, ReplayStep};
use serde_json::{Value, json};
use support::rpc::Rpc;
use support::{Harness, init_repo};

struct ReplayInstance(Arc<ClaudeAdapter>);

#[async_trait::async_trait]
impl ProviderInstance for ReplayInstance {
    fn id(&self) -> &str {
        "claudeAgent"
    }
    fn adapter(&self) -> Arc<dyn ProviderAdapter> {
        self.0.clone()
    }
    async fn list_models(&self, _: PathBuf) -> kiln_providers::error::Result<Vec<ProviderModel>> {
        Ok(Vec::new())
    }
}

/// The recording with any launch and any first prompt accepted; it ends after the wake.
fn script() -> ReplayScript {
    let path = format!(
        "{}/../kiln-providers/tests/fixtures/claude/claude_background_task_wake.ndjson",
        env!("CARGO_MANIFEST_DIR")
    );
    let mut steps = vec![ReplayStep::Launch {
        label: "launch".into(),
        check: Box::new(|_| Ok(())),
    }];
    for line in std::fs::read_to_string(path).unwrap().lines() {
        let entry: Value = serde_json::from_str(line).unwrap();
        match entry["type"].as_str().unwrap() {
            "expect_outbound" if entry["label"] == "prompt.offer:1" => {
                let mut frame = entry["frame"]["message"].clone();
                frame["message"]["content"] = json!("<any>");
                frame["uuid"] = json!("<optional>");
                steps.push(ReplayStep::Expect {
                    label: "prompt".into(),
                    frame,
                    reply: None,
                });
            }
            // The recording's second prompt is not part of this test.
            "expect_outbound" if entry["label"] == "prompt.offer:2" => break,
            "emit_inbound" => steps.push(ReplayStep::Emit {
                label: entry["label"].as_str().unwrap_or("emit").into(),
                frame: entry["frame"].clone(),
                after_ms: 0,
            }),
            _ => {}
        }
    }
    ReplayScript::new(
        steps,
        Box::new(|frame| {
            (frame["type"] == "control_request" && frame["request"]["subtype"] == "initialize")
                .then(|| {
                    json!({"type": "control_response", "response": {
                    "subtype": "success", "request_id": frame["request_id"],
                    "response": canned_initialize_response()}})
                })
        }),
    )
}

async fn wait_for(rpc: &mut Rpc, thread: &str, ready: impl Fn(&Value) -> bool) -> Value {
    let mut last = Value::Null;
    for _ in 0..200 {
        last = rpc
            .ok(
                "orchestration.getThreadProjection",
                json!({"threadId": thread}),
            )
            .await;
        if ready(&last) {
            return last;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("the thread never reached the expected state: {last:#}");
}

#[tokio::test]
async fn a_background_task_finishing_after_its_turn_wakes_the_thread_with_a_run_of_its_own() {
    let script = script();
    let home = tempfile::tempdir().unwrap();
    let mut options = support::options(home.path());
    options.providers = kiln_server::providers::ProviderSetup::Explicit(vec![
        kiln_server::providers::ProviderInstanceSpec {
            instance_id: "claudeAgent".into(),
            driver: "claudeAgent".into(),
            display_name: "Claude (replay)".into(),
            instance: Arc::new(ReplayInstance(Arc::new(ClaudeAdapter::new(
                ClaudeAdapterConfig::default(),
                Arc::new(script.clone()),
            )))),
            models: Vec::new(),
            version: None,
        },
    ]);
    let app = kiln_server::App::open(options).unwrap();
    let registry = app.default_registry();
    let server = app.serve(registry).await.unwrap();
    let harness = Harness {
        home,
        base: format!("http://{}", server.local_addr()),
        server,
        http: reqwest::Client::new(),
    };
    let repo = init_repo();
    let mut rpc = harness.rpc().await;
    rpc.ok(
        "projects.mutate",
        json!({"type": "project.create", "commandId": "cmd-project", "projectId": "project-1",
               "title": "Demo", "workspaceRoot": repo.path().display().to_string()}),
    )
    .await;
    let launched = rpc
        .ok(
            "orchestration.launchThread",
            json!({
                "commandId": "cmd-launch", "projectId": "project-1", "title": "Wake",
                "modelSelection": {"instanceId": "claudeAgent", "model": "claude-sonnet-4-6"},
                "runtimeMode": "full-access", "interactionMode": "default",
                "workspaceStrategy": {"type": "root"},
                "initialMessage": {"text": "start a background sleep", "attachments": []},
            }),
        )
        .await;
    let thread = launched["threadId"].as_str().unwrap().to_owned();

    let projection = wait_for(&mut rpc, &thread, |p| {
        let runs = p["runs"].as_array().unwrap();
        runs.len() == 2 && runs.iter().all(|r| r["status"] == "completed")
    })
    .await;
    script.finished().await.unwrap();

    // The second run answers a message the provider made, not one a person sent.
    let wake = projection["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["id"] == projection["runs"][1]["userMessageId"])
        .unwrap();
    assert_eq!(wake["creationSource"], "provider");
    assert_eq!(wake["createdBy"], "agent");
    assert_eq!(
        wake["text"],
        "Background command \"Background sleep test\" completed (exit code 0)"
    );
    assert_eq!(
        wake["notification"],
        json!({"source": {"kind": "command"}, "outcome": "completed",
               "summary": "Command \"Background sleep test\" finished (exit 0)"})
    );
    // Its transcript row is the notification, then what Claude said in the wake.
    let second_run = projection["runs"][1]["id"].clone();
    let rows: Vec<(&str, &str)> = projection["turnItems"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| item["runId"] == second_run)
        .map(|item| {
            (
                item["type"].as_str().unwrap(),
                item["text"]
                    .as_str()
                    .or(item["summary"].as_str())
                    .unwrap_or_default(),
            )
        })
        .filter(|(kind, _)| matches!(*kind, "notification" | "assistant_message" | "user_message"))
        .collect();
    assert_eq!(
        rows,
        [
            (
                "notification",
                "Command \"Background sleep test\" finished (exit 0)"
            ),
            ("assistant_message", "WAKE_DONE"),
        ]
    );
    // No prompt was written for the wake: the only prompt is the first message.
    let prompts = script
        .outbound_frames()
        .iter()
        .filter(|f| f["type"] == "user")
        .count();
    assert_eq!(prompts, 1);
    harness.stop().await;
}
