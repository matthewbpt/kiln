//! The orchestration pipeline over the real WebSocket RPC with a scripted fake provider:
//! project → thread → turn → shell and thread streams, queueing, interrupts and approvals.

mod support;

use std::time::Duration;

use kiln_providers::events::TurnStatus;
use serde_json::{Value, json};
use support::fake_provider::*;
use support::rpc::Rpc;
use support::{Harness, init_repo};

fn event_type(item: &Value) -> Option<&str> {
    (item["kind"] == "event")
        .then(|| item["event"]["type"].as_str())
        .flatten()
}

async fn create_project(rpc: &mut Rpc, root: &std::path::Path) -> String {
    let project = rpc
        .ok(
            "projects.mutate",
            json!({"type": "project.create", "commandId": "cmd-project", "projectId": "project-1",
                   "title": "Demo", "workspaceRoot": root.display().to_string()}),
        )
        .await;
    assert_eq!(project["id"], "project-1");
    "project-1".into()
}

fn launch(project: &str, command_id: &str, text: Option<&str>) -> Value {
    json!({
        "commandId": command_id, "projectId": project, "title": "New thread", "generateTitle": true,
        "modelSelection": {"instanceId": "claudeAgent", "model": "fake-model"},
        "runtimeMode": "full-access", "interactionMode": "default",
        "workspaceStrategy": {"type": "root"},
        "initialMessage": text.map(|t| json!({"text": t, "attachments": []})),
    })
}

fn dispatch_message(thread: &str, command_id: &str, text: &str) -> Value {
    json!({
        "type": "message.dispatch", "createdBy": "user", "creationSource": "mobile",
        "commandId": command_id, "threadId": thread, "messageId": format!("message-{command_id}"),
        "text": text, "attachments": [], "dispatchMode": {"type": "start_immediately"},
    })
}

/// Waits until the shell stream reports `thread` with `status`.
async fn shell_status(rpc: &mut Rpc, shell: u64, thread: &str, status: &str) -> Value {
    rpc.next_matching(shell, |item| {
        item["kind"] == "thread.updated"
            && item["thread"]["id"] == thread
            && item["thread"]["status"] == status
    })
    .await
}

#[tokio::test]
async fn a_launched_thread_runs_a_turn_and_streams_it() {
    let fake = FakeProvider::new();
    let harness = Harness::start_fake(&fake).await;
    let repo = init_repo();
    let mut rpc = harness.rpc().await;

    let shell = rpc
        .subscribe(
            "orchestration.subscribeShell",
            json!({"requestCompletionMarker": true}),
        )
        .await;
    let snapshot = rpc.next(shell).await;
    assert_eq!(snapshot["kind"], "snapshot");
    assert_eq!(snapshot["snapshot"]["projects"], json!([]));
    assert_eq!(rpc.next(shell).await["kind"], "synchronized");

    let project = create_project(&mut rpc, repo.path()).await;
    let item = rpc
        .next_matching(shell, |i| i["kind"] == "project.updated")
        .await;
    assert_eq!(item["project"]["title"], "Demo");

    fake.script(|ctx| {
        vec![
            turn_running(ctx),
            assistant(ctx, "a1", "Hello", true),
            assistant(ctx, "a1", "Hello there", false),
            terminal(ctx, TurnStatus::Completed),
        ]
    });
    let launched = rpc
        .ok(
            "orchestration.launchThread",
            launch(&project, "cmd-launch", Some("say hello")),
        )
        .await;
    let thread = launched["threadId"].as_str().unwrap().to_owned();
    assert_eq!(launched["resumed"], false);
    assert_eq!(launched["projection"]["runs"][0]["status"], "starting");

    let done = shell_status(&mut rpc, shell, &thread, "completed").await;
    assert_eq!(done["thread"]["title"], "say hello");

    // A thread stream opened now sees the whole turn in its snapshot.
    let stream = rpc
        .subscribe(
            "orchestration.subscribeThread",
            json!({"threadId": thread, "requestCompletionMarker": true}),
        )
        .await;
    let first = rpc.next(stream).await;
    assert_eq!(first["kind"], "snapshot");
    let projection = &first["projection"];
    assert_eq!(projection["runs"][0]["status"], "completed");
    let texts: Vec<&str> = projection["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["text"].as_str().unwrap())
        .collect();
    assert_eq!(texts, ["say hello", "Hello there"]);
    // The checkpoint landed even though the fake never touched a file. It may land before or
    // after this stream opens, so look in the snapshot first and only then wait for the event.
    let landed = projection["checkpoints"]
        .as_array()
        .is_some_and(|c| c.iter().any(|c| c["status"] == "ready"));
    assert_eq!(rpc.next(stream).await["kind"], "synchronized");
    if !landed {
        rpc.next_matching(stream, |i| event_type(i) == Some("checkpoint.captured"))
            .await;
    }
    assert_eq!(fake.turns().len(), 1);
    assert_eq!(fake.turns()[0].text, "say hello");
}

#[tokio::test]
async fn a_turn_that_reports_its_context_window_shows_on_the_thread() {
    let fake = FakeProvider::new();
    let harness = Harness::start_fake(&fake).await;
    let repo = init_repo();
    let mut rpc = harness.rpc().await;
    let project = create_project(&mut rpc, repo.path()).await;
    fake.script(|ctx| {
        vec![
            turn_running(ctx),
            context_usage(ctx, 12_000, 200_000),
            assistant(ctx, "a1", "Hi", false),
            context_usage(ctx, 12_400, 200_000),
            terminal(ctx, TurnStatus::Completed),
        ]
    });
    let launched = rpc
        .ok(
            "orchestration.launchThread",
            launch(&project, "cmd-launch", Some("hi")),
        )
        .await;
    let thread = launched["threadId"].as_str().unwrap().to_owned();
    // The turn's record carries the newest measurement, stamped by the server, and keeps it
    // when the turn completes.
    let mut projection = Value::Null;
    for _ in 0..100 {
        projection = rpc
            .ok(
                "orchestration.getThreadProjection",
                json!({"threadId": thread}),
            )
            .await;
        if projection["providerTurns"][0]["status"] == "completed" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let usage = &projection["providerTurns"][0]["tokenUsage"];
    assert_eq!(usage["usedTokens"], 12_400);
    assert_eq!(usage["maxTokens"], 200_000);
    assert_eq!(usage["inputTokens"], 12_390);
    assert!(usage["updatedAt"].as_str().unwrap().ends_with('Z'));
}

#[tokio::test]
async fn a_second_message_queues_behind_the_first_and_runs_after_it() {
    let fake = FakeProvider::new();
    let harness = Harness::start_fake(&fake).await;
    let repo = init_repo();
    let mut rpc = harness.rpc().await;
    let project = create_project(&mut rpc, repo.path()).await;

    fake.script(|ctx| hold_at(ctx, "first", "first done"));
    fake.script(|ctx| reply(ctx, "second done"));
    let launched = rpc
        .ok(
            "orchestration.launchThread",
            launch(&project, "cmd-launch", Some("one")),
        )
        .await;
    let thread = launched["threadId"].as_str().unwrap().to_owned();
    let stream = rpc
        .subscribe("orchestration.subscribeThread", json!({"threadId": thread}))
        .await;
    rpc.next(stream).await;
    rpc.next_matching(stream, |i| {
        event_type(i) == Some("run.updated") && i["event"]["payload"]["status"] == "running"
    })
    .await;

    let sent = rpc
        .call("orchestration.dispatchCommand", {
            let mut message = dispatch_message(&thread, "cmd-2", "two");
            message["dispatchMode"] = json!({"type": "queue_after_active"});
            message
        })
        .await
        .expect("dispatch");
    assert!(sent["sequence"].as_u64().unwrap() > 0);
    let queued = rpc
        .next_matching(stream, |i| {
            event_type(i) == Some("run.created") && i["event"]["payload"]["status"] == "queued"
        })
        .await;
    assert_eq!(queued["event"]["payload"]["ordinal"], 2);

    fake.release("first");
    // The queue starts the second run only after the first run's checkpoint landed.
    rpc.next_matching(stream, |i| {
        event_type(i) == Some("run.updated")
            && i["event"]["payload"]["ordinal"] == 2
            && i["event"]["payload"]["status"] == "completed"
    })
    .await;
    let order: Vec<String> = fake.turns().iter().map(|t| t.text.clone()).collect();
    assert_eq!(order, ["one", "two"]);
}

#[tokio::test]
async fn interrupting_a_running_turn_ends_it_interrupted() {
    let fake = FakeProvider::new();
    let harness = Harness::start_fake(&fake).await;
    let repo = init_repo();
    let mut rpc = harness.rpc().await;
    let project = create_project(&mut rpc, repo.path()).await;
    fake.script(|ctx| hold_at(ctx, "never", "unreachable"));
    let launched = rpc
        .ok(
            "orchestration.launchThread",
            launch(&project, "cmd-launch", Some("work")),
        )
        .await;
    let thread = launched["threadId"].as_str().unwrap().to_owned();
    let run = format!("run:thread:{thread}:ordinal:1");
    let stream = rpc
        .subscribe("orchestration.subscribeThread", json!({"threadId": thread}))
        .await;
    rpc.next(stream).await;
    rpc.next_matching(stream, |i| {
        event_type(i) == Some("run.updated") && i["event"]["payload"]["status"] == "running"
    })
    .await;

    rpc.ok(
        "orchestration.dispatchCommand",
        json!({"type": "run.interrupt", "commandId": "cmd-stop", "threadId": thread, "runId": run}),
    )
    .await;
    rpc.next_matching(stream, |i| {
        event_type(i) == Some("run.updated") && i["event"]["payload"]["status"] == "interrupted"
    })
    .await;
    assert_eq!(fake.interrupts().len(), 1);
    rpc.next_matching(stream, |i| event_type(i) == Some("checkpoint.captured"))
        .await;
}

#[tokio::test]
async fn an_approval_request_waits_for_the_answer_and_the_turn_continues() {
    let fake = FakeProvider::new();
    let harness = Harness::start_fake(&fake).await;
    let repo = init_repo();
    let mut rpc = harness.rpc().await;
    let project = create_project(&mut rpc, repo.path()).await;
    fake.script(|ctx| approval_then_reply(ctx, "req-1", "all done"));
    let launched = rpc
        .ok(
            "orchestration.launchThread",
            launch(&project, "cmd-launch", Some("do it")),
        )
        .await;
    let thread = launched["threadId"].as_str().unwrap().to_owned();
    let stream = rpc
        .subscribe("orchestration.subscribeThread", json!({"threadId": thread}))
        .await;
    rpc.next(stream).await;
    let request = rpc
        .next_matching(stream, |i| event_type(i) == Some("runtime-request.updated"))
        .await;
    assert_eq!(request["event"]["payload"]["status"], "pending");

    rpc.ok(
        "orchestration.dispatchCommand",
        json!({"type": "runtime-request.respond", "commandId": "cmd-approve", "threadId": thread,
               "requestId": "req-1", "decision": "accept"}),
    )
    .await;
    rpc.next_matching(stream, |i| {
        event_type(i) == Some("run.updated") && i["event"]["payload"]["status"] == "completed"
    })
    .await;
    let responses = fake.responses();
    assert_eq!(responses.len(), 1);
    assert_eq!(responses[0].request_id, "req-1");
}

#[tokio::test]
async fn a_thread_subscription_resumes_after_a_disconnect_without_losing_events() {
    let fake = FakeProvider::new();
    let harness = Harness::start_fake(&fake).await;
    let repo = init_repo();
    let mut rpc = harness.rpc().await;
    let project = create_project(&mut rpc, repo.path()).await;
    fake.script(|ctx| reply(ctx, "first reply"));
    let launched = rpc
        .ok(
            "orchestration.launchThread",
            launch(&project, "cmd-launch", Some("one")),
        )
        .await;
    let thread = launched["threadId"].as_str().unwrap().to_owned();
    let stream = rpc
        .subscribe("orchestration.subscribeThread", json!({"threadId": thread}))
        .await;
    let snapshot = rpc.next(stream).await;
    let mut cursor = snapshot["snapshotSequence"].as_u64().unwrap();
    // Read until the first turn is over, tracking the cursor like a client.
    loop {
        let item = rpc.next(stream).await;
        cursor = item["sequence"].as_u64().unwrap_or(cursor);
        if event_type(&item) == Some("checkpoint.captured") {
            break;
        }
    }
    drop(rpc); // the phone loses its connection

    fake.script(|ctx| reply(ctx, "second reply"));
    let mut other = harness.rpc().await;
    other
        .ok(
            "orchestration.dispatchCommand",
            dispatch_message(&thread, "cmd-2", "two"),
        )
        .await;
    for _ in 0..100 {
        let projection = other
            .ok(
                "orchestration.getThreadProjection",
                json!({"threadId": thread}),
            )
            .await;
        if projection["runs"][1]["checkpointId"].is_string() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // Reconnect from the cursor: a replay, then the synchronized marker, no snapshot.
    let resumed = other
        .subscribe(
            "orchestration.subscribeThread",
            json!({"threadId": thread, "afterSequence": cursor, "requestCompletionMarker": true}),
        )
        .await;
    let mut kinds = Vec::new();
    let mut types = Vec::new();
    loop {
        let item = other.next(resumed).await;
        kinds.push(item["kind"].as_str().unwrap().to_owned());
        if let Some(t) = event_type(&item) {
            types.push(t.to_owned());
        }
        if item["kind"] == "synchronized" {
            break;
        }
    }
    assert!(!kinds.contains(&"snapshot".to_owned()), "{kinds:?}");
    assert!(types.contains(&"message.updated".to_owned()));
    assert!(types.contains(&"checkpoint.captured".to_owned()));

    // Shell resume from the thread's creation replays updates instead of a snapshot.
    let shell = other
        .subscribe(
            "orchestration.subscribeShell",
            json!({"afterSequence": 1, "requestCompletionMarker": true, "httpSnapshotFallback": true}),
        )
        .await;
    let first = other.next(shell).await;
    assert!(
        first["kind"] == "project.updated" || first["kind"] == "thread.updated",
        "{first}"
    );
}
