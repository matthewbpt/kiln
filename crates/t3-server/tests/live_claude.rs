//! A real Claude Code turn end to end. Ignored by default: it needs the `claude` CLI, a login and
//! network. Run with `cargo test -p t3-server --test live_claude -- --ignored --nocapture`.

mod support;

use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use support::{Harness, init_repo};
use t3_providers::provider::{InstanceConfig, ProviderDriver};
use t3_server::providers::{ProviderInstanceSpec, ProviderSetup};
use t3_server::{App, ServerOptions};

#[tokio::test]
#[ignore = "needs the claude CLI, a login and network"]
async fn a_real_claude_turn_completes_with_an_assistant_message_and_a_checkpoint() {
    let instance = t3_providers::claude::ClaudeDriver
        .create(InstanceConfig {
            instance_id: "claudeAgent".into(),
            binary_path: None,
            env: Vec::new(),
        })
        .await
        .unwrap();
    let home = tempfile::tempdir().unwrap();
    let mut options: ServerOptions = support::options(home.path());
    options.providers = ProviderSetup::Explicit(vec![ProviderInstanceSpec {
        instance_id: "claudeAgent".into(),
        driver: "claudeAgent".into(),
        display_name: "Claude".into(),
        instance: Arc::clone(&instance),
        models: Vec::new(),
        version: None,
    }]);
    let app = App::open(options).unwrap();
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
        json!({"type": "project.create", "commandId": "p", "projectId": "project-1",
               "title": "Live", "workspaceRoot": repo.path().display().to_string()}),
    )
    .await;
    let launched = rpc
        .ok(
            "orchestration.launchThread",
            json!({"commandId": "l", "projectId": "project-1", "title": "Live", "generateTitle": true,
                   "modelSelection": {"instanceId": "claudeAgent", "model": "haiku"},
                   "runtimeMode": "full-access", "interactionMode": "default",
                   "workspaceStrategy": {"type": "root"},
                   "initialMessage": {"text": "reply with the word ok", "attachments": []}}),
        )
        .await;
    let thread = launched["threadId"].as_str().unwrap().to_owned();

    let mut last = json!(null);
    for _ in 0..240 {
        last = rpc
            .ok(
                "orchestration.getThreadProjection",
                json!({"threadId": thread}),
            )
            .await;
        let run = &last["runs"][0];
        if run["status"] == "completed" && run["checkpointId"].is_string() {
            break;
        }
        assert!(
            !matches!(
                run["status"].as_str(),
                Some("failed" | "interrupted" | "cancelled")
            ),
            "the run ended badly: {last:#}"
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    assert_eq!(last["runs"][0]["status"], "completed", "{last:#}");
    let reply = last["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["role"] == "assistant")
        .expect("an assistant message");
    println!("assistant said: {}", reply["text"]);
    assert!(
        reply["text"]
            .as_str()
            .unwrap()
            .to_lowercase()
            .contains("ok")
    );
    assert_eq!(last["checkpoints"][0]["status"], "ready");
    harness.stop().await;
}
