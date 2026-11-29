//! Command semantics through the real server: idempotent ids, rejections, steering, and
//! recovery of runs a previous process left behind.

mod support;

use std::time::Duration;

use serde_json::{Value, json};
use support::fake_provider::*;
use support::rpc::Rpc;
use support::{Harness, init_repo};

async fn project(rpc: &mut Rpc, root: &std::path::Path) {
    rpc.ok(
        "projects.mutate",
        json!({"type": "project.create", "commandId": "p", "projectId": "project-1",
               "title": "Demo", "workspaceRoot": root.display().to_string()}),
    )
    .await;
}

fn create_thread(thread: &str, command: &str) -> Value {
    json!({
        "type": "thread.create", "createdBy": "user", "creationSource": "mobile",
        "commandId": command, "threadId": thread, "projectId": "project-1", "title": "Empty",
        "modelSelection": {"instanceId": "claudeAgent", "model": "fake-model"},
        "runtimeMode": "full-access", "interactionMode": "default",
        "branch": null, "worktreePath": null,
    })
}

fn send(thread: &str, command: &str, text: &str, mode: Value) -> Value {
    json!({
        "type": "message.dispatch", "createdBy": "user", "creationSource": "mobile",
        "commandId": command, "threadId": thread, "messageId": format!("m-{command}"),
        "text": text, "attachments": [], "dispatchMode": mode,
    })
}

async fn wait_for(rpc: &mut Rpc, thread: &str, ready: impl Fn(&Value) -> bool) -> Value {
    for _ in 0..200 {
        let projection = rpc
            .ok(
                "orchestration.getThreadProjection",
                json!({"threadId": thread}),
            )
            .await;
        if ready(&projection) {
            return projection;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("the thread never reached the expected state");
}

#[tokio::test]
async fn a_retried_command_id_replays_and_a_rejected_one_stays_rejected() {
    let fake = FakeProvider::new();
    let harness = Harness::start_fake(&fake).await;
    let repo = init_repo();
    let mut rpc = harness.rpc().await;
    project(&mut rpc, repo.path()).await;

    let first = rpc
        .ok("orchestration.dispatchCommand", create_thread("t-1", "c-1"))
        .await;
    let again = rpc
        .ok("orchestration.dispatchCommand", create_thread("t-1", "c-1"))
        .await;
    assert_eq!(first, again);

    // A new id for an existing thread is refused with the dispatch error shape.
    let error = rpc
        .call("orchestration.dispatchCommand", create_thread("t-1", "c-2"))
        .await
        .unwrap_err();
    let error = &error["cause"][0]["error"];
    assert_eq!(error["_tag"], "OrchestrationV2DispatchCommandError");
    assert_eq!(error["commandId"], "c-2");
    assert_eq!(error["commandType"], "thread.create");
    assert_eq!(error["message"], "Thread t-1 already exists.");
    let retry = rpc
        .call("orchestration.dispatchCommand", create_thread("t-1", "c-2"))
        .await
        .unwrap_err();
    assert!(
        retry["cause"][0]["error"]["message"]
            .as_str()
            .unwrap()
            .contains("previously rejected")
    );

    // Unknown thread, unknown provider.
    let error = rpc
        .call(
            "orchestration.dispatchCommand",
            send("nope", "c-3", "hi", json!({"type": "start_immediately"})),
        )
        .await
        .unwrap_err();
    assert_eq!(
        error["cause"][0]["error"]["message"],
        "Thread nope was not found."
    );
    let mut bad = create_thread("t-2", "c-4");
    bad["modelSelection"]["instanceId"] = json!("nobody");
    let error = rpc
        .call("orchestration.dispatchCommand", bad)
        .await
        .unwrap_err();
    assert!(
        error["cause"][0]["error"]["message"]
            .as_str()
            .unwrap()
            .contains("nobody")
    );
}

#[tokio::test]
async fn a_message_to_a_running_turn_is_steered_into_it() {
    let fake = FakeProvider::new();
    let harness = Harness::start_fake(&fake).await;
    let repo = init_repo();
    let mut rpc = harness.rpc().await;
    project(&mut rpc, repo.path()).await;
    rpc.ok("orchestration.dispatchCommand", create_thread("t-1", "c-1"))
        .await;
    fake.script(|ctx| hold_at(ctx, "go", "done"));
    rpc.ok(
        "orchestration.dispatchCommand",
        send("t-1", "c-2", "start", json!({"type": "start_immediately"})),
    )
    .await;
    let running = wait_for(&mut rpc, "t-1", |p| p["runs"][0]["status"] == "running").await;
    let run = running["runs"][0]["id"].clone();

    rpc.ok(
        "orchestration.dispatchCommand",
        send(
            "t-1",
            "c-3",
            "also this",
            json!({"type": "steer_active", "targetRunId": run}),
        ),
    )
    .await;
    for _ in 0..100 {
        if !fake.steers().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(fake.steers().len(), 1);
    assert_eq!(fake.steers()[0].1, "also this");
    fake.release("go");
    wait_for(&mut rpc, "t-1", |p| p["runs"][0]["status"] == "completed").await;
}

#[tokio::test]
async fn a_failed_session_open_fails_the_run_instead_of_stalling_the_thread() {
    let fake = FakeProvider::new();
    let harness = Harness::start_fake(&fake).await;
    let repo = init_repo();
    let mut rpc = harness.rpc().await;
    project(&mut rpc, repo.path()).await;
    rpc.ok("orchestration.dispatchCommand", create_thread("t-1", "c-1"))
        .await;
    // Every attempt (the effect is tried several times) fails to open.
    for _ in 0..6 {
        fake.fail_open_with("claude: command not found");
    }
    rpc.ok(
        "orchestration.dispatchCommand",
        send("t-1", "c-2", "hi", json!({"type": "start_immediately"})),
    )
    .await;
    let failed = wait_for(&mut rpc, "t-1", |p| p["runs"][0]["status"] == "failed").await;
    let items = failed["turnItems"].as_array().unwrap();
    assert!(items.iter().any(|i| {
        i["type"] == "error"
            && i["failure"]["message"]
                .as_str()
                .unwrap()
                .contains("command not found")
    }));
}

#[tokio::test]
async fn a_restart_interrupts_runs_whose_provider_died_with_the_old_process() {
    let fake = FakeProvider::new();
    let harness = Harness::start_fake(&fake).await;
    let repo = init_repo();
    let mut rpc = harness.rpc().await;
    project(&mut rpc, repo.path()).await;
    fake.script(|ctx| hold_at(ctx, "never", "unreachable"));
    rpc.ok("orchestration.dispatchCommand", create_thread("t-1", "c-1"))
        .await;
    rpc.ok(
        "orchestration.dispatchCommand",
        send("t-1", "c-2", "work", json!({"type": "start_immediately"})),
    )
    .await;
    wait_for(&mut rpc, "t-1", |p| p["runs"][0]["status"] == "running").await;
    drop(rpc);
    let home = harness.stop().await;

    let harness = Harness::start_fake_in(home, &FakeProvider::new()).await;
    let mut rpc = harness.rpc().await;
    let recovered = wait_for(&mut rpc, "t-1", |p| {
        p["runs"][0]["checkpointId"].is_string()
    })
    .await;
    assert_eq!(recovered["runs"][0]["status"], "interrupted");
    // The thread is usable again.
    rpc.ok(
        "orchestration.dispatchCommand",
        send("t-1", "c-3", "again", json!({"type": "start_immediately"})),
    )
    .await;
    wait_for(&mut rpc, "t-1", |p| p["runs"][1]["status"] == "completed").await;
}
