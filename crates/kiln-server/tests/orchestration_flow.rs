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
async fn a_question_asked_by_message_is_answered_with_the_next_turn() {
    let fake = FakeProvider::new();
    let harness = Harness::start_fake(&fake).await;
    let repo = init_repo();
    let mut rpc = harness.rpc().await;
    let project = create_project(&mut rpc, repo.path()).await;
    fake.script(|ctx| ask_by_message(ctx, "async:q"));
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
    assert_eq!(
        request["event"]["payload"]["responseCapability"],
        json!({"type": "message"})
    );
    rpc.next_matching(stream, |i| event_type(i) == Some("checkpoint.captured"))
        .await;

    fake.script(|ctx| reply(ctx, "posting"));
    rpc.ok(
        "orchestration.dispatchCommand",
        json!({"type": "runtime-request.respond", "commandId": "cmd-answer", "threadId": thread,
               "requestId": "async:q", "answers": {"post": "Post"}}),
    )
    .await;
    rpc.next_matching(stream, |i| {
        event_type(i) == Some("run.updated")
            && i["event"]["payload"]["ordinal"] == 2
            && i["event"]["payload"]["status"] == "completed"
    })
    .await;
    // The session was never asked to respond: the answer was the next turn's message.
    assert!(fake.responses().is_empty());
    assert_eq!(fake.turns().last().unwrap().text, "Post it?\nPost");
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

type TitleCall = (
    Value,
    String,
    tokio::sync::oneshot::Sender<Result<String, String>>,
);

#[derive(Debug)]
struct ScriptedTitles(tokio::sync::mpsc::UnboundedSender<TitleCall>);

#[async_trait::async_trait]
impl kiln_server::git_actions::text::TextGeneration for ScriptedTitles {
    async fn thread_title(
        &self,
        input: &kiln_server::git_actions::text::PromptInput<'_>,
    ) -> Result<String, String> {
        let (reply, result) = tokio::sync::oneshot::channel();
        self.0
            .send((input.selection.clone(), input.request.prompt.into(), reply))
            .unwrap();
        result.await.unwrap()
    }

    async fn commit_message(
        &self,
        _: &kiln_server::git_actions::text::CommitInput<'_>,
    ) -> Result<kiln_server::git_actions::text::GeneratedCommit, String> {
        unreachable!("these tests only write titles")
    }

    async fn pull_request(
        &self,
        _: &kiln_server::git_actions::text::PullRequestInput<'_>,
    ) -> Result<kiln_server::git_actions::text::GeneratedPullRequest, String> {
        unreachable!("these tests only write titles")
    }
}

async fn title_harness(
    home: tempfile::TempDir,
    fake: &FakeProvider,
) -> (Harness, tokio::sync::mpsc::UnboundedReceiver<TitleCall>) {
    let (send, receive) = tokio::sync::mpsc::unbounded_channel();
    let harness = Harness::start_fake_in_with(home, fake, |options| {
        options.effect_workers = 1;
        options.text_generation = Some(std::sync::Arc::new(ScriptedTitles(send)));
    })
    .await;
    (harness, receive)
}

async fn title_call(receive: &mut tokio::sync::mpsc::UnboundedReceiver<TitleCall>) -> TitleCall {
    tokio::time::timeout(Duration::from_secs(8), receive.recv())
        .await
        .unwrap()
        .unwrap()
}

async fn title_outcome(rpc: &mut Rpc, stream: u64, request: &str) -> Value {
    rpc.next_matching(stream, |item| {
        event_type(item) == Some("thread.metadata-updated")
            && item["event"]["payload"]["lastTitleRegeneration"]["requestId"] == request
    })
    .await["event"]["payload"]
        .clone()
}

#[tokio::test]
async fn title_generation_leaves_a_stand_in_and_lets_the_turn_handle_approvals() {
    let fake = FakeProvider::new();
    let (harness, mut titles) = title_harness(tempfile::tempdir().unwrap(), &fake).await;
    let repo = init_repo();
    let mut rpc = harness.rpc().await;
    let project = create_project(&mut rpc, repo.path()).await;
    rpc.ok(
        "server.updateSettings",
        json!({"patch": {"threadTitleInstructions": "  Use sentence case.  "}}),
    )
    .await;
    fake.script(|ctx| approval_then_reply(ctx, "req-title", "the assistant answer"));
    let launched = rpc
        .ok(
            "orchestration.launchThread",
            launch(&project, "launch-title", Some("inspect the caching bug")),
        )
        .await;
    let thread = launched["threadId"].as_str().unwrap();
    let (selection, prompt, complete) = title_call(&mut titles).await;
    assert_eq!(
        selection,
        json!({"instanceId": "claudeAgent", "model": "claude-haiku-5-5"})
    );
    assert!(prompt.contains("Use sentence case."));
    assert_eq!(
        launched["projection"]["thread"]["title"],
        "inspect the caching bug"
    );
    let stream = rpc
        .subscribe("orchestration.subscribeThread", json!({"threadId": thread}))
        .await;
    let snapshot = rpc.next(stream).await;
    assert!(snapshot["projection"]["thread"]["titleRegeneration"].is_object());
    if !snapshot["projection"]["runtimeRequests"]
        .as_array()
        .is_some_and(|requests| {
            requests
                .iter()
                .any(|request| request["id"] == "req-title" && request["status"] == "pending")
        })
    {
        rpc.next_matching(stream, |item| {
            event_type(item) == Some("runtime-request.updated")
                && item["event"]["payload"]["status"] == "pending"
        })
        .await;
    }

    rpc.ok(
        "orchestration.dispatchCommand",
        json!({
            "type": "runtime-request.respond", "commandId": "approve-title", "threadId": thread,
            "requestId": "req-title", "decision": "accept",
        }),
    )
    .await;
    rpc.next_matching(stream, |item| {
        event_type(item) == Some("run.updated") && item["event"]["payload"]["status"] == "completed"
    })
    .await;
    complete.send(Ok("\"Caching regression\"".into())).unwrap();
    let result = rpc
        .next_matching(stream, |item| {
            event_type(item) == Some("thread.metadata-updated")
                && item["event"]["payload"]["title"] == "Caching regression"
        })
        .await;
    assert_eq!(result["event"]["payload"]["titleRenamed"], false);
    assert_eq!(result["event"]["payload"]["titleRegeneration"], Value::Null);

    for (id, answer, status) in [
        ("rename-title", Ok("Cache key regression".into()), "renamed"),
        ("keep-title", Ok("Cache key regression".into()), "unchanged"),
        (
            "fail-title",
            Err("connection failed\nSign in again.\n".into()),
            "failed",
        ),
    ] {
        rpc.ok("orchestration.dispatchCommand", json!({
            "type": "thread.metadata.update", "threadId": thread, "commandId": id, "regenerateTitle": true,
        })).await;
        let (_, prompt, reply) = title_call(&mut titles).await;
        assert!(prompt.contains("the assistant answer"));
        assert!(prompt.contains("The previous title was"));
        reply.send(answer).unwrap();
        let result = title_outcome(&mut rpc, stream, id).await;
        assert_eq!(result["lastTitleRegeneration"]["status"], status);
        assert_eq!(result["title"], "Cache key regression");
        if status == "failed" {
            assert_eq!(result["lastTitleRegeneration"]["message"], "Sign in again.");
        }
    }

    rpc.ok("orchestration.dispatchCommand", json!({
        "type": "thread.metadata.update", "threadId": thread, "commandId": "race-title", "regenerateTitle": true,
    })).await;
    let (_, _, late) = title_call(&mut titles).await;
    rpc.ok("orchestration.dispatchCommand", json!({
        "type": "thread.metadata.update", "threadId": thread, "commandId": "user-rename", "title": "My cache notes",
    })).await;
    let _ = late.send(Ok("Late answer".into()));
    let stream = rpc
        .subscribe("orchestration.subscribeThread", json!({"threadId": thread}))
        .await;
    let state = rpc.next(stream).await;
    assert_eq!(state["projection"]["thread"]["title"], "My cache notes");
    assert_eq!(state["projection"]["thread"]["titleRenamed"], true);
    assert_eq!(
        state["projection"]["thread"]["titleRegeneration"],
        Value::Null
    );
}

#[tokio::test]
async fn pending_title_generation_restarts_and_deletion_cancels_the_model() {
    let fake = FakeProvider::new();
    let (harness, mut titles) = title_harness(tempfile::tempdir().unwrap(), &fake).await;
    let repo = init_repo();
    let mut rpc = harness.rpc().await;
    let project = create_project(&mut rpc, repo.path()).await;
    fake.script(|ctx| reply(ctx, "done"));
    let launched = rpc
        .ok(
            "orchestration.launchThread",
            launch(&project, "launch-again", Some("Find the leak")),
        )
        .await;
    let thread = launched["threadId"].as_str().unwrap();
    let (_, _, mut reply) = title_call(&mut titles).await;
    drop(rpc);
    let home = tokio::time::timeout(Duration::from_secs(8), harness.stop())
        .await
        .unwrap();
    reply.closed().await;
    let (harness, mut titles) = title_harness(home, &fake).await;
    let (_, _, reply) = title_call(&mut titles).await;
    let mut rpc = harness.rpc().await;
    let stream = rpc
        .subscribe("orchestration.subscribeThread", json!({"threadId": thread}))
        .await;
    rpc.next(stream).await;
    reply.send(Ok("Allocation leak".into())).unwrap();
    rpc.next_matching(stream, |item| {
        event_type(item) == Some("thread.metadata-updated")
            && item["event"]["payload"]["title"] == "Allocation leak"
    })
    .await;

    rpc.ok("orchestration.dispatchCommand", json!({
        "type": "thread.metadata.update", "threadId": thread, "commandId": "title-before-delete", "regenerateTitle": true,
    })).await;
    let (_, _, mut reply) = title_call(&mut titles).await;
    rpc.ok(
        "orchestration.dispatchCommand",
        json!({
            "type": "thread.delete", "threadId": thread, "commandId": "delete-with-title",
        }),
    )
    .await;
    tokio::time::timeout(Duration::from_secs(8), reply.closed())
        .await
        .unwrap();
}

#[tokio::test]
async fn initial_titles_retry_transient_failures_and_keep_the_seed_after_a_refusal() {
    let fake = FakeProvider::new();
    let (harness, mut titles) = title_harness(tempfile::tempdir().unwrap(), &fake).await;
    let repo = init_repo();
    let mut rpc = harness.rpc().await;
    let project = create_project(&mut rpc, repo.path()).await;
    fake.script(|ctx| reply(ctx, "done"));
    let launched = rpc
        .ok(
            "orchestration.launchThread",
            launch(&project, "launch-retry", Some("Investigate checkout lag")),
        )
        .await;
    let thread = launched["threadId"].as_str().unwrap();
    let stream = rpc
        .subscribe("orchestration.subscribeThread", json!({"threadId": thread}))
        .await;
    rpc.next(stream).await;
    for answer in [
        "Temporary connection error",
        "Temporary process error",
        "401 Unauthorized",
    ] {
        let (_, _, reply) = title_call(&mut titles).await;
        reply.send(Err(answer.into())).unwrap();
    }
    let complete = rpc
        .next_matching(stream, |item| {
            event_type(item) == Some("thread.metadata-updated")
                && item["event"]["payload"]["titleRegeneration"] == Value::Null
        })
        .await;
    assert_eq!(
        complete["event"]["payload"]["title"],
        "Investigate checkout lag"
    );
    assert_eq!(
        complete["event"]["payload"]["lastTitleRegeneration"],
        Value::Null
    );
}
