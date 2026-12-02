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

/// Reverting a real Claude thread: after the rewind the model no longer remembers the turn that
/// was rolled back (`--resume-session-at`), and the files are the kept turn's.
#[tokio::test]
#[ignore = "needs the claude CLI, a login and network"]
async fn a_real_claude_thread_forgets_a_reverted_turn() {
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
            json!({"commandId": "l", "projectId": "project-1", "title": "Live", "generateTitle": false,
                   "modelSelection": {"instanceId": "claudeAgent", "model": "haiku"},
                   "runtimeMode": "full-access", "interactionMode": "default",
                   "workspaceStrategy": {"type": "worktree", "baseRef": "main"},
                   "initialMessage": {"text": "Remember the secret word PINEAPPLE. Reply ok.", "attachments": []}}),
        )
        .await;
    let thread = launched["threadId"].as_str().unwrap().to_owned();
    async fn done(rpc: &mut support::Rpc, thread: &str, ordinal: u64) -> serde_json::Value {
        for _ in 0..240 {
            let p = rpc
                .ok(
                    "orchestration.getThreadProjection",
                    json!({"threadId": thread}),
                )
                .await;
            let finished = p["runs"].as_array().unwrap().iter().any(|r| {
                r["ordinal"] == ordinal
                    && r["status"] == "completed"
                    && r["checkpointId"].is_string()
            });
            if finished {
                return p;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        panic!("run {ordinal} never finished");
    }
    let send = |id: &'static str, text: &'static str| {
        json!({"type": "message.dispatch", "commandId": id, "createdBy": "user",
               "creationSource": "web", "threadId": thread, "messageId": id,
               "text": text, "attachments": [], "dispatchMode": {"type": "start_immediately"}})
    };
    done(&mut rpc, &thread, 1).await;
    rpc.ok(
        "orchestration.dispatchCommand",
        send(
            "m2",
            "Also remember a second secret word, BANANA, and create a file banana.txt. Reply ok.",
        ),
    )
    .await;
    let both = done(&mut rpc, &thread, 2).await;
    let kept = both["checkpoints"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["appRunOrdinal"] == 1)
        .unwrap()
        .clone();
    rpc.ok(
        "orchestration.dispatchCommand",
        json!({"type": "checkpoint.rollback", "commandId": "rb", "threadId": thread,
               "scopeId": kept["scopeId"], "checkpointId": kept["id"], "restoreFiles": true}),
    )
    .await;
    for _ in 0..120 {
        let p = rpc
            .ok(
                "orchestration.getThreadProjection",
                json!({"threadId": thread}),
            )
            .await;
        if p["runs"][1]["status"] == "rolled_back" {
            break;
        }
        assert!(p["thread"]["rollbackFailure"].is_null(), "{p:#}");
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    rpc.ok(
        "orchestration.dispatchCommand",
        send("m3", "List every secret word I told you, nothing else."),
    )
    .await;
    let after = done(&mut rpc, &thread, 3).await;
    let answer = after["messages"]
        .as_array()
        .unwrap()
        .iter()
        .rfind(|m| m["role"] == "assistant")
        .unwrap()["text"]
        .as_str()
        .unwrap()
        .to_uppercase();
    println!("assistant said: {answer}");
    assert!(answer.contains("PINEAPPLE"), "{answer}");
    assert!(
        !answer.contains("BANANA"),
        "the reverted turn is remembered: {answer}"
    );
    let worktree = std::path::PathBuf::from(after["thread"]["worktreePath"].as_str().unwrap());
    assert!(!worktree.join("banana.txt").exists());
    harness.stop().await;
}
