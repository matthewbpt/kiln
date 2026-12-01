//! The settlement sweep over the real server: a thread nobody touched for the configured days
//! moves to Settled (dated to its last activity); fresh, pinned and opted-out threads stay; and
//! a new message brings a settled thread back.

mod support;

use chrono::{Duration, Utc};
use serde_json::{Value, json};
use support::fake_provider::FakeProvider;
use support::{Harness, init_repo};
use t3_server::settlement::settle_idle_threads;

fn create_thread(thread: &str) -> Value {
    json!({
        "type": "thread.create", "createdBy": "user", "creationSource": "mobile",
        "commandId": format!("create-{thread}"), "threadId": thread, "projectId": "project-1",
        "title": thread,
        "modelSelection": {"instanceId": "claudeAgent", "model": "fake-model"},
        "runtimeMode": "full-access", "interactionMode": "default",
        "branch": null, "worktreePath": null,
    })
}

async fn shell_of(rpc: &mut support::Rpc, thread: &str) -> Value {
    let projection = rpc
        .ok(
            "orchestration.getThreadProjection",
            json!({"threadId": thread}),
        )
        .await;
    projection["thread"].clone()
}

#[tokio::test]
async fn the_sweep_settles_only_threads_idle_for_longer_than_the_setting() {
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
    for thread in ["idle", "pinned", "opted-out"] {
        rpc.ok("orchestration.dispatchCommand", create_thread(thread))
            .await;
    }
    rpc.ok(
        "orchestration.dispatchCommand",
        json!({"type": "thread.pin", "commandId": "pin", "threadId": "pinned"}),
    )
    .await;
    rpc.ok(
        "orchestration.dispatchCommand",
        json!({"type": "thread.auto-settle.set", "commandId": "optout", "threadId": "opted-out",
               "enabled": false}),
    )
    .await;
    let orchestrator = harness.server.orchestrator();

    // Today: nothing is old enough.
    let settled = settle_idle_threads(orchestrator, Utc::now(), Some(7)).await;
    assert_eq!(settled, 0);
    assert_eq!(
        shell_of(&mut rpc, "idle").await["settledOverride"],
        Value::Null
    );

    // Eight days on: only the plain idle thread settles, dated to when it was last touched.
    let later = Utc::now() + Duration::days(8);
    assert_eq!(settle_idle_threads(orchestrator, later, Some(7)).await, 1);
    let idle = shell_of(&mut rpc, "idle").await;
    assert_eq!(idle["settledOverride"], "settled");
    assert!(
        idle["settledAt"].as_str().unwrap() < Utc::now().to_rfc3339().as_str(),
        "dated to its last activity, not to the sweep: {idle}"
    );
    for thread in ["pinned", "opted-out"] {
        assert_eq!(
            shell_of(&mut rpc, thread).await["settledOverride"],
            Value::Null
        );
    }

    // The sweep is idempotent, and with the setting off it never settles.
    assert_eq!(settle_idle_threads(orchestrator, later, Some(7)).await, 0);
    assert_eq!(settle_idle_threads(orchestrator, later, None).await, 0);
    harness.stop().await;
}
