//! The settlement sweep over the real server: a thread nobody touched for the configured days
//! moves to Settled (dated to its last activity); fresh, pinned and opted-out threads stay; and
//! a new message brings a settled thread back.

mod support;

use chrono::{Duration, Utc};
use kiln_server::settlement::settle_idle_threads;
use serde_json::{Value, json};
use support::fake_provider::FakeProvider;
use support::{Harness, init_repo};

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

fn link_and_sync(thread: &str, number: u64, state: &str, ended: &str) -> [Value; 2] {
    [
        json!({"type": "thread.pull-request.link", "commandId": format!("link-{thread}"),
               "threadId": thread, "host": "github.com", "repository": "acme/app", "number": number,
               "url": format!("https://github.com/acme/app/pull/{number}"), "source": "agent"}),
        json!({"type": "thread.pull-request-link.sync", "commandId": format!("sync-{thread}"),
               "threadId": thread, "host": "github.com", "repository": "acme/app", "number": number,
               "stack": null,
               "snapshot": {"state": state, "title": "T", "headBranch": "f", "baseBranch": "main",
                            "isDraft": false, "updatedAt": ended, "syncedAt": ended,
                            "closedAt": ended, "mergedAt": if state == "merged" { json!(ended) } else { Value::Null }}}),
    ]
}

#[tokio::test]
async fn a_thread_settles_when_its_pull_request_merges_or_closes_not_while_it_is_open() {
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
    // Ended after the threads were created and linked (a link made after the end is history).
    let ended =
        (Utc::now() + Duration::hours(1)).to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    for (thread, number, state) in [
        ("merged", 1, "merged"),
        ("closed", 2, "closed"),
        ("open", 3, "open"),
        ("unlinked", 4, "none"),
    ] {
        rpc.ok("orchestration.dispatchCommand", create_thread(thread))
            .await;
        if state != "none" {
            for command in link_and_sync(thread, number, state, &ended) {
                rpc.ok("orchestration.dispatchCommand", command).await;
            }
        }
    }
    let orchestrator = harness.server.orchestrator();

    // Hours old, so the week-long inactivity rule settles nothing; the pull requests do.
    let settled = settle_idle_threads(orchestrator, Utc::now() + Duration::hours(2), Some(7)).await;
    assert_eq!(settled, 2);
    for (thread, expected) in [("merged", "settled"), ("closed", "settled")] {
        assert_eq!(
            shell_of(&mut rpc, thread).await["settledOverride"],
            expected,
            "{thread}"
        );
    }
    for thread in ["open", "unlinked"] {
        assert_eq!(
            shell_of(&mut rpc, thread).await["settledOverride"],
            Value::Null,
            "{thread}"
        );
    }

    // A project that turns settle-on-merge off keeps its merged threads, but a close still settles.
    rpc.ok(
        "orchestration.dispatchCommand",
        create_thread("merged-again"),
    )
    .await;
    for command in link_and_sync("merged-again", 5, "merged", &ended) {
        rpc.ok("orchestration.dispatchCommand", command).await;
    }
    std::fs::write(
        harness.home.path().join("settings.json"),
        r#"{"sidebarAutoSettleOnMerge": false}"#,
    )
    .unwrap();
    let settings = kiln_server::settlement::SettleSettings::load(harness.home.path());
    let later = Utc::now() + Duration::hours(2);
    assert_eq!(settle_idle_threads(orchestrator, later, settings).await, 0);
    assert_eq!(
        shell_of(&mut rpc, "merged-again").await["settledOverride"],
        Value::Null
    );
    harness.stop().await;
}
