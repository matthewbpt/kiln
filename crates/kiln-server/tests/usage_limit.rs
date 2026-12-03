//! ORC5: a provider usage limit must not start a retry loop. A delegated child fails on the
//! limit, the parent's wake for that result fails on it too, and nothing starts again on its
//! own: the wake was delivered (the provider was given it), the thread shows the limit and when
//! it lifts, and the user's next message carries on without the result arriving a second time.

mod support;

use std::time::Duration;

use serde_json::{Value, json};
use support::fake_provider::*;
use support::mcp::Mcp;
use support::{Harness, init_repo};

const RESET_AT: &str = "2026-12-03T16:40:00.000Z";

async fn until(mut ready: impl AsyncFnMut() -> bool) {
    for _ in 0..200 {
        if ready().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("timed out");
}

async fn projection(rpc: &mut support::Rpc, thread: &str) -> Value {
    rpc.ok(
        "orchestration.getThreadProjection",
        json!({"threadId": thread}),
    )
    .await
}

fn wakes(projection: &Value) -> usize {
    projection["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|message| !message["delegatedCompletion"].is_null())
        .count()
}

fn statuses(projection: &Value) -> Vec<String> {
    projection["runs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|run| run["status"].as_str().unwrap_or_default().to_owned())
        .collect()
}

#[tokio::test]
async fn a_wake_that_hits_the_usage_limit_is_not_retried_and_the_result_arrives_once() {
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
    fake.script(|ctx| hold_at(ctx, "parent", "parent done"));
    let launched = rpc
        .ok(
            "orchestration.launchThread",
            json!({"commandId": "l", "projectId": "project-1", "title": "Parent",
                   "modelSelection": {"instanceId": "claudeAgent", "model": "fake-model"},
                   "runtimeMode": "full-access", "interactionMode": "default",
                   "workspaceStrategy": {"type": "root"},
                   "initialMessage": {"text": "parent task", "attachments": []}}),
        )
        .await;
    let parent = launched["threadId"].as_str().unwrap().to_owned();
    until(async || !fake.opened().is_empty() && !fake.turns().is_empty()).await;
    let config = fake.opened()[0].mcp.clone().unwrap();
    let mut mcp = Mcp::connect(&config.endpoint, &config.authorization_header).await;
    until(async || projection(&mut rpc, &parent).await["runs"][0]["status"] == "running").await;

    // From here on the account is out of allowance: every turn fails on the limit.
    fake.set_fallback(Some(|ctx: &TurnCtx| usage_limited(ctx, RESET_AT)));
    let task = mcp
        .tool(
            "delegate_task",
            json!({"task": "do the child work", "mode": "async"}),
        )
        .await
        .expect("delegate");
    let child = task["childThreadId"].as_str().unwrap().to_owned();
    until(async || projection(&mut rpc, &child).await["runs"][0]["status"] == "failed").await;

    // The parent's turn ends; the wake for the child's (failed) result starts and fails too.
    fake.release("parent");
    until(async || statuses(&projection(&mut rpc, &parent).await) == ["completed", "failed"]).await;
    let turns = fake.turns().len();
    assert_eq!(turns, 3, "parent, child, wake");

    // A generous window: the old loop started a new wake run within milliseconds here.
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(fake.turns().len(), turns, "no turn started on its own");
    let parent_now = projection(&mut rpc, &parent).await;
    assert_eq!(statuses(&parent_now), ["completed", "failed"]);
    assert_eq!(wakes(&parent_now), 1);
    // The wake was not lost: its message stays in the parent, and the provider was given it.
    assert_eq!(
        parent_now["subagents"][0]["completionDelivery"]["state"],
        "delivered"
    );
    assert!(fake.turns()[2].text.contains("Delegated task"));

    // The thread shows the limit and when it lifts.
    let shell = rpc
        .subscribe("orchestration.subscribeShell", json!({}))
        .await;
    let snapshot = rpc.next(shell).await;
    let row = snapshot["snapshot"]["threads"]
        .as_array()
        .unwrap()
        .iter()
        .find(|thread| thread["id"] == parent.as_str())
        .cloned()
        .expect("parent row");
    assert_eq!(row["status"], "failed");
    assert_eq!(row["lastErrorClass"], "usage_limit");
    assert_eq!(row["usageLimitResetAt"], RESET_AT);

    // The limit lifts and the user carries on: their message runs, and nothing re-delivers
    // the result the failed wake already handed over.
    fake.set_fallback(None::<fn(&TurnCtx) -> Vec<Step>>);
    rpc.ok(
        "orchestration.dispatchCommand",
        json!({"type": "message.dispatch", "createdBy": "user", "creationSource": "web",
               "commandId": "carry-on", "threadId": parent, "messageId": "message-carry-on",
               "text": "carry on", "attachments": [],
               "dispatchMode": {"type": "start_immediately"}}),
    )
    .await;
    until(async || {
        statuses(&projection(&mut rpc, &parent).await) == ["completed", "failed", "completed"]
    })
    .await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    let parent_now = projection(&mut rpc, &parent).await;
    assert_eq!(statuses(&parent_now).len(), 3);
    assert_eq!(wakes(&parent_now), 1);
    let turns = fake.turns();
    assert_eq!(turns.len(), 4);
    assert_eq!(turns[3].text, "carry on");
    assert_eq!(
        turns
            .iter()
            .filter(|turn| turn.text.contains("Delegated task"))
            .count(),
        1
    );
}
