//! Regressions found by reviewing the orchestration server: retries and replays must not lose
//! work or change the answer.

mod support;

use std::time::Duration;

use serde_json::{Value, json};
use support::fake_provider::*;
use support::{Harness, init_repo};

fn launch(project: &str, command_id: &str, text: Option<&str>) -> Value {
    json!({
        "commandId": command_id, "projectId": project, "title": "Work", "generateTitle": false,
        "modelSelection": {"instanceId": "claudeAgent", "model": "fake-model"},
        "runtimeMode": "full-access", "interactionMode": "default",
        "workspaceStrategy": {"type": "root"},
        "initialMessage": text.map(|t| json!({"text": t, "attachments": []})),
    })
}

#[tokio::test]
async fn retrying_a_launch_sends_the_first_message_the_earlier_attempt_never_dispatched() {
    let fake = FakeProvider::new();
    let harness = Harness::start_fake(&fake).await;
    let repo = init_repo();
    let mut rpc = harness.rpc().await;
    rpc.ok(
        "projects.mutate",
        json!({"type": "project.create", "commandId": "p", "projectId": "project-1",
               "title": "Demo", "workspaceRoot": repo.path().display().to_string()}),
    )
    .await;
    fake.script(|ctx| reply(ctx, "ok"));

    // An attempt that created the thread and died before dispatching the message.
    let first = rpc
        .ok(
            "orchestration.launchThread",
            launch("project-1", "cmd-launch", None),
        )
        .await;
    let thread = first["threadId"].as_str().unwrap().to_owned();
    assert_eq!(first["projection"]["messages"], json!([]));

    let mut retry = launch("project-1", "cmd-launch", Some("hello"));
    retry["threadId"] = json!(thread);
    let second = rpc.ok("orchestration.launchThread", retry).await;
    assert_eq!(second["resumed"], true);
    assert_eq!(second["projection"]["messages"][0]["text"], "hello");

    // And a further retry replays instead of sending it twice.
    let mut again = launch("project-1", "cmd-launch", Some("hello"));
    again["threadId"] = json!(thread);
    let third = rpc.ok("orchestration.launchThread", again).await;
    assert_eq!(third["projection"]["messages"].as_array().unwrap().len(), 1);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(fake.turns().len(), 1);
}

#[tokio::test]
async fn replaying_a_project_delete_returns_the_deleted_project() {
    let harness = Harness::start().await;
    let repo = init_repo();
    let mut rpc = harness.rpc().await;
    rpc.ok(
        "projects.mutate",
        json!({"type": "project.create", "commandId": "p", "projectId": "project-1",
               "title": "Demo", "workspaceRoot": repo.path().display().to_string()}),
    )
    .await;
    let delete = json!({"type": "project.delete", "commandId": "d", "projectId": "project-1"});
    let first = rpc.ok("projects.mutate", delete.clone()).await;
    assert_eq!(first["id"], "project-1");
    assert!(first["deletedAt"].is_string());
    let replay = rpc.ok("projects.mutate", delete).await;
    assert_eq!(replay["id"], "project-1");
    assert_eq!(replay["deletedAt"], first["deletedAt"]);
}

#[tokio::test]
async fn one_live_project_per_workspace_root() {
    let harness = Harness::start().await;
    let repo = init_repo();
    let root = repo.path().display().to_string();
    let mut rpc = harness.rpc().await;
    let create = |id: &str, project: &str| {
        json!({"type": "project.create", "commandId": id, "projectId": project,
               "title": "Demo", "workspaceRoot": root})
    };
    rpc.ok("projects.mutate", create("a", "project-1")).await;
    let refused = rpc
        .call("projects.mutate", create("b", "project-2"))
        .await
        .unwrap_err();
    assert!(
        refused
            .to_string()
            .contains("already exists for workspace root"),
        "{refused}"
    );
    // Once the first is gone the root is free again.
    rpc.ok(
        "projects.mutate",
        json!({"type": "project.delete", "commandId": "d", "projectId": "project-1"}),
    )
    .await;
    rpc.ok("projects.mutate", create("c", "project-2")).await;
}

#[tokio::test]
async fn pinning_twice_keeps_the_first_pin_time() {
    let harness = Harness::start().await;
    let repo = init_repo();
    let mut rpc = harness.rpc().await;
    rpc.ok(
        "projects.mutate",
        json!({"type": "project.create", "commandId": "p", "projectId": "project-1",
               "title": "Demo", "workspaceRoot": repo.path().display().to_string()}),
    )
    .await;
    let pin = |id: &str| json!({"type": "project.update", "commandId": id, "projectId": "project-1", "pinned": true});
    let first = rpc.ok("projects.mutate", pin("a")).await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    let second = rpc.ok("projects.mutate", pin("b")).await;
    assert!(first["pinnedAt"].is_string());
    assert_eq!(first["pinnedAt"], second["pinnedAt"]);
}

#[tokio::test]
async fn deleting_a_project_deletes_its_threads() {
    let fake = FakeProvider::new();
    let harness = Harness::start_fake(&fake).await;
    let repo = init_repo();
    let mut rpc = harness.rpc().await;
    rpc.ok(
        "projects.mutate",
        json!({"type": "project.create", "commandId": "p", "projectId": "project-1",
               "title": "Demo", "workspaceRoot": repo.path().display().to_string()}),
    )
    .await;
    let launched = rpc
        .ok(
            "orchestration.launchThread",
            launch("project-1", "cmd-launch", None),
        )
        .await;
    let thread = launched["threadId"].as_str().unwrap().to_owned();
    rpc.ok(
        "projects.mutate",
        json!({"type": "project.delete", "commandId": "d", "projectId": "project-1"}),
    )
    .await;
    let projection = rpc
        .ok(
            "orchestration.getThreadProjection",
            json!({"threadId": thread}),
        )
        .await;
    assert!(projection["thread"]["deletedAt"].is_string());
}
