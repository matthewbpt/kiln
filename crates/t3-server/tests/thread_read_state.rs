//! What the desktop sidebar's *Done* tag and Settled shelf rest on, over the real RPC with a
//! fake provider: a finished run is unseen until `thread.visit` moves the read watermark past
//! it; `thread.settle` / `thread.unsettle` move a thread in and out of Settled; and a new
//! message brings a settled thread back on its own. Shapes match the real server's shell.

mod support;

use serde_json::{Value, json};
use support::fake_provider::*;
use support::rpc::Rpc;
use support::{Harness, init_repo};

async fn dispatch(rpc: &mut Rpc, command: Value) -> Result<Value, Value> {
    rpc.call("orchestration.dispatchCommand", command).await
}

/// The next shell update of `thread` that satisfies `matches`.
async fn shell_thread(
    rpc: &mut Rpc,
    shell: u64,
    thread: &str,
    matches: impl Fn(&Value) -> bool,
) -> Value {
    rpc.next_matching(shell, |item| {
        item["kind"] == "thread.updated"
            && item["thread"]["id"] == thread
            && matches(&item["thread"])
    })
    .await["thread"]
        .clone()
}

fn at(value: &Value) -> chrono::DateTime<chrono::Utc> {
    value.as_str().unwrap().parse().unwrap()
}

#[tokio::test]
async fn a_finished_run_is_unseen_until_visited_and_settling_follows_the_users_commands() {
    let fake = FakeProvider::new();
    let harness = Harness::start_fake(&fake).await;
    let repo = init_repo();
    let mut rpc = harness.rpc().await;
    rpc.ok(
        "projects.mutate",
        json!({"type": "project.create", "commandId": "cmd-project", "projectId": "project-1",
               "title": "Demo", "workspaceRoot": repo.path().display().to_string()}),
    )
    .await;
    let shell = rpc
        .subscribe("orchestration.subscribeShell", json!({}))
        .await;
    assert_eq!(rpc.next(shell).await["kind"], "snapshot");

    fake.script(|ctx| reply(ctx, "done"));
    let launched = rpc
        .ok(
            "orchestration.launchThread",
            json!({
                "commandId": "cmd-launch", "projectId": "project-1", "title": "Work", "generateTitle": false,
                "modelSelection": {"instanceId": "claudeAgent", "model": "fake-model"},
                "runtimeMode": "full-access", "interactionMode": "default",
                "workspaceStrategy": {"type": "root"},
                "initialMessage": {"text": "go", "attachments": []},
            }),
        )
        .await;
    let thread = launched["threadId"].as_str().unwrap().to_owned();

    // The run finished after the read watermark (set when the message was sent): unseen.
    let finished = shell_thread(&mut rpc, shell, &thread, |t| t["status"] == "completed").await;
    let completed = at(&finished["latestRunCompletedAt"]);
    assert!(at(&finished["lastVisitedAt"]) < completed, "{finished}");
    assert_eq!(finished["settledOverride"], Value::Null);

    // Opening the thread moves the watermark past it; a visit that goes backwards does not.
    let visited_at = (completed + chrono::Duration::seconds(5))
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    dispatch(
        &mut rpc,
        json!({"type": "thread.visit", "commandId": "v1", "threadId": thread,
               "visitedAt": visited_at, "opened": true}),
    )
    .await
    .expect("visit");
    let seen = shell_thread(&mut rpc, shell, &thread, |t| {
        t["lastVisitedAt"]
            .as_str()
            .is_some_and(|v| at(&json!(v)) >= completed)
    })
    .await;
    assert!(at(&seen["lastVisitedAt"]) > completed);
    let before = seen["lastVisitedAt"].clone();
    dispatch(
        &mut rpc,
        json!({"type": "thread.visit", "commandId": "v2", "threadId": thread,
               "visitedAt": "2000-01-01T00:00:00.000Z"}),
    )
    .await
    .expect("stale visit");

    // Settle and unsettle, as the sidebar's menu sends them.
    dispatch(
        &mut rpc,
        json!({"type": "thread.settle", "commandId": "s1", "threadId": thread}),
    )
    .await
    .expect("settle");
    let settled = shell_thread(&mut rpc, shell, &thread, |t| {
        t["settledOverride"] == "settled"
    })
    .await;
    assert!(settled["settledAt"].is_string());
    assert_eq!(settled["lastVisitedAt"], before, "settling is not a visit");

    dispatch(
        &mut rpc,
        json!({"type": "thread.unsettle", "commandId": "u1", "threadId": thread, "reason": "user"}),
    )
    .await
    .expect("unsettle");
    let back = shell_thread(&mut rpc, shell, &thread, |t| {
        t["settledOverride"] == "active"
    })
    .await;
    assert_eq!(back["settledAt"], Value::Null);
    assert!(back["unsettledAt"].is_string(), "{back}");

    // Settled again, then a message from the user brings it back by itself.
    dispatch(
        &mut rpc,
        json!({"type": "thread.settle", "commandId": "s2", "threadId": thread}),
    )
    .await
    .expect("settle again");
    shell_thread(&mut rpc, shell, &thread, |t| {
        t["settledOverride"] == "settled"
    })
    .await;
    fake.script(|ctx| reply(ctx, "again"));
    dispatch(
        &mut rpc,
        json!({
            "type": "message.dispatch", "createdBy": "user", "creationSource": "mobile",
            "commandId": "m2", "threadId": thread, "messageId": "message-m2",
            "text": "more", "attachments": [], "dispatchMode": {"type": "start_immediately"},
        }),
    )
    .await
    .expect("message");
    let revived = shell_thread(&mut rpc, shell, &thread, |t| {
        t["settledOverride"] != "settled"
    })
    .await;
    assert_eq!(revived["settledAt"], Value::Null);
}

#[tokio::test]
async fn a_running_thread_cannot_be_settled() {
    let fake = FakeProvider::new();
    let harness = Harness::start_fake(&fake).await;
    let repo = init_repo();
    let mut rpc = harness.rpc().await;
    rpc.ok(
        "projects.mutate",
        json!({"type": "project.create", "commandId": "cmd-project", "projectId": "project-1",
               "title": "Demo", "workspaceRoot": repo.path().display().to_string()}),
    )
    .await;
    fake.script(|ctx| hold_at(ctx, "first", "first done"));
    let launched = rpc
        .ok(
            "orchestration.launchThread",
            json!({
                "commandId": "cmd-launch", "projectId": "project-1", "title": "Work", "generateTitle": false,
                "modelSelection": {"instanceId": "claudeAgent", "model": "fake-model"},
                "runtimeMode": "full-access", "interactionMode": "default",
                "workspaceStrategy": {"type": "root"},
                "initialMessage": {"text": "go", "attachments": []},
            }),
        )
        .await;
    let thread = launched["threadId"].as_str().unwrap();
    let refused = dispatch(
        &mut rpc,
        json!({"type": "thread.settle", "commandId": "s1", "threadId": thread}),
    )
    .await
    .expect_err("a running thread stays where it is");
    assert!(refused.to_string().contains("still running"), "{refused}");
}
