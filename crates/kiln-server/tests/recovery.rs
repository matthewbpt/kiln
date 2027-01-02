//! Crash safety: what a restart on the same home does with the work a dead process left behind,
//! and effects that outlive the run they were meant for.

mod support;

use std::sync::Arc;
use std::time::Duration;

use kiln_domain::{ProviderInput, TurnOutcome};
use kiln_protocol::ids::{RunId, ThreadId};
use kiln_protocol::orchestration::{CheckpointStatus, EventBody};
use kiln_protocol::peer::McpClientAccess;
use kiln_store::{
    EffectClaim, EffectStatus, MAX_ATTEMPTS, ManualClock, NewEffect, NewEvent,
    REPLAY_SAFE_EFFECT_TYPES, Store,
};
use serde_json::{Value, json};
use support::fake_provider::*;
use support::peers::{Env, link};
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

fn send(thread: &str, command: &str, text: &str) -> Value {
    json!({
        "type": "message.dispatch", "createdBy": "user", "creationSource": "mobile",
        "commandId": command, "threadId": thread, "messageId": format!("m-{command}"),
        "text": text, "attachments": [], "dispatchMode": {"type": "start_immediately"},
    })
}

async fn wait_for(rpc: &mut Rpc, thread: &str, ready: impl Fn(&Value) -> bool) -> Value {
    let mut last = Value::Null;
    for _ in 0..200 {
        last = rpc
            .ok(
                "orchestration.getThreadProjection",
                json!({"threadId": thread}),
            )
            .await;
        if ready(&last) {
            return last;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("the thread never reached the expected state: {last:#}");
}

fn store_of(home: &std::path::Path) -> Store {
    Store::open(home.join("state.sqlite")).unwrap()
}

/// An outbox row for the provider turn of `projection`'s run `run`, as the domain would write it.
fn provider_effect(
    id: &str,
    thread: &str,
    kind: &str,
    projection: &Value,
    run: usize,
) -> NewEffect {
    // One provider turn per run, in run order.
    let turn = projection["providerTurns"][run].clone();
    let thread_row = &projection["providerThreads"][0];
    let mut payload = json!({
        "type": kind,
        "providerSessionId": thread_row["providerSessionId"],
        "providerThreadId": thread_row["id"],
        "providerTurnId": turn["id"],
    });
    match kind {
        "provider-turn.steer" => payload["messageId"] = json!("m-late"),
        "runtime-request.respond" => {
            payload = json!({
                "type": kind,
                "providerSessionId": thread_row["providerSessionId"],
                "requestId": "req-1",
                "decision": "accept",
            })
        }
        _ => {}
    }
    NewEffect {
        command_id: None,
        effect_id: id.to_owned(),
        thread_id: ThreadId::new(thread),
        effect_type: kind.to_owned(),
        payload,
    }
}

/// A second `kiln-server serve` on the home of a running server must not recover, as after a crash,
/// what that server is still working on.
#[tokio::test]
async fn a_refused_start_leaves_the_running_turn_and_the_runtime_state_alone() {
    let fake = FakeProvider::new();
    let harness = Harness::start_fake(&fake).await;
    let repo = init_repo();
    let mut rpc = harness.rpc().await;
    project(&mut rpc, repo.path()).await;
    rpc.ok("orchestration.dispatchCommand", create_thread("t-1", "c-1"))
        .await;
    fake.script(|ctx| hold_at(ctx, "go", "done"));
    rpc.ok("orchestration.dispatchCommand", send("t-1", "c-2", "one"))
        .await;
    wait_for(&mut rpc, "t-1", |p| p["runs"][0]["status"] == "running").await;
    let runtime = harness.home.path().join("server-runtime.json");
    let before = (
        std::fs::read(&runtime).unwrap(),
        std::fs::metadata(&runtime).unwrap().modified().unwrap(),
    );

    let refused = tokio::process::Command::new(env!("CARGO_BIN_EXE_kiln-server"))
        .env("KILN_HOME", harness.home.path())
        .env("HOME", harness.home.path())
        .env("SHELL", "/bin/sh")
        .args(["serve", "--host", "127.0.0.1", "--port", "0"])
        .kill_on_drop(true)
        .output();
    let refused = tokio::time::timeout(Duration::from_secs(20), refused)
        .await
        .expect("it was not refused")
        .unwrap();
    assert!(!refused.status.success());

    let after = (
        std::fs::read(&runtime).unwrap(),
        std::fs::metadata(&runtime).unwrap().modified().unwrap(),
    );
    assert_eq!(after, before);
    let still = wait_for(&mut rpc, "t-1", |_| true).await;
    assert_eq!(still["runs"][0]["status"], "running");
    fake.release("go");
    wait_for(&mut rpc, "t-1", |p| p["runs"][0]["status"] == "completed").await;
}

#[tokio::test]
async fn a_stale_interrupt_cannot_end_a_newer_run() {
    let fake = FakeProvider::new();
    let harness = Harness::start_fake(&fake).await;
    let repo = init_repo();
    let mut rpc = harness.rpc().await;
    project(&mut rpc, repo.path()).await;
    rpc.ok("orchestration.dispatchCommand", create_thread("t-1", "c-1"))
        .await;
    fake.script(|ctx| reply(ctx, "first"));
    rpc.ok("orchestration.dispatchCommand", send("t-1", "c-2", "one"))
        .await;
    wait_for(&mut rpc, "t-1", |p| {
        p["runs"][0]["checkpointId"].is_string()
    })
    .await;
    fake.script(|ctx| hold_at(ctx, "go", "second"));
    rpc.ok("orchestration.dispatchCommand", send("t-1", "c-3", "two"))
        .await;
    let running = wait_for(&mut rpc, "t-1", |p| p["runs"][1]["status"] == "running").await;

    // An interrupt aimed at the first run's turn turns up late (a retry, a lost race).
    let stale = provider_effect("stale-int", "t-1", "provider-turn.interrupt", &running, 0);
    harness
        .server
        .orchestrator()
        .store()
        .enqueue_effect(&stale)
        .unwrap();
    wait_effect(&harness, "stale-int", EffectStatus::Succeeded).await;
    assert!(
        fake.interrupts().is_empty(),
        "the stale interrupt reached the provider: {:?}",
        fake.interrupts()
    );

    fake.release("go");
    let done = wait_for(&mut rpc, "t-1", |p| p["runs"][1]["status"] == "completed").await;
    assert_eq!(done["runs"][0]["status"], "completed");
}

async fn wait_effect(harness: &Harness, id: &str, status: EffectStatus) {
    let store = harness.server.orchestrator().store().clone();
    for _ in 0..200 {
        if store
            .effect(id)
            .unwrap()
            .is_some_and(|e| e.status == status)
        {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!(
        "effect {id} never became {status:?}: {:?}",
        store.effect(id)
    );
}

#[tokio::test]
async fn a_restart_retires_provider_effects_aimed_at_the_lost_process_and_settles_their_runs() {
    let fake = FakeProvider::new();
    let harness = Harness::start_fake(&fake).await;
    let repo = init_repo();
    let mut rpc = harness.rpc().await;
    project(&mut rpc, repo.path()).await;
    rpc.ok("orchestration.dispatchCommand", create_thread("t-1", "c-1"))
        .await;
    fake.script(|ctx| approval_then_reply(ctx, "req-1", "unreachable"));
    rpc.ok("orchestration.dispatchCommand", send("t-1", "c-2", "work"))
        .await;
    let waiting = wait_for(&mut rpc, "t-1", |p| {
        p["runtimeRequests"][0]["status"] == "pending"
    })
    .await;
    drop(rpc);
    let home = harness.stop().await;

    // The old process left an interrupt, a steer and an answer behind.
    let store = store_of(home.path());
    for (id, kind) in [
        ("int", "provider-turn.interrupt"),
        ("steer", "provider-turn.steer"),
        ("respond", "runtime-request.respond"),
    ] {
        store
            .enqueue_effect(&provider_effect(id, "t-1", kind, &waiting, 0))
            .unwrap();
    }
    drop(store);

    let fake = FakeProvider::new();
    let harness = Harness::start_fake_in(home, &fake).await;
    let mut rpc = harness.rpc().await;
    for id in ["int", "steer", "respond"] {
        wait_effect(&harness, id, EffectStatus::Cancelled).await;
    }
    let settled = wait_for(&mut rpc, "t-1", |p| {
        p["runs"][0]["checkpointId"].is_string()
    })
    .await;
    assert_eq!(settled["runs"][0]["status"], "interrupted");
    assert_eq!(settled["runtimeRequests"][0]["status"], "cancelled");
    assert!(
        fake.interrupts().is_empty() && fake.steers().is_empty() && fake.responses().is_empty()
    );

    // The thread works again, and nothing stale ends the new run.
    rpc.ok("orchestration.dispatchCommand", send("t-1", "c-3", "again"))
        .await;
    wait_for(&mut rpc, "t-1", |p| p["runs"][1]["status"] == "completed").await;
}

/// Commits what a provider would have reported, as a process that died right after it did.
fn commit_as_crashed_process(store: &Store, thread: &str, input: ProviderInput) {
    let thread_id = ThreadId::new(thread);
    let projection = store.thread_projection(&thread_id).unwrap().unwrap();
    let caps = kiln_domain::Caps {
        driver: "claudeAgent".into(),
        provider_session_id: "provider-session:test".into(),
        workspace_root: String::new(),
        turns: Default::default(),
        can_rollback_thread: false,
        checkpoint_restore_isolated: false,
        session_busy: false,
        fork_from: None,
        transfer_source: None,
        terminal: false,
        instances: Default::default(),
    };
    struct Ids;
    impl kiln_domain::IdSource for Ids {
        fn uuid(&mut self) -> String {
            uuid::Uuid::new_v4().to_string()
        }
    }
    let plan = kiln_domain::ingest(
        &input,
        &projection,
        &caps,
        kiln_protocol::time::Timestamp::new(chrono::Utc::now()),
        &mut Ids,
    )
    .unwrap();
    store
        .commit(kiln_store::Commit {
            command_receipt: None,
            events: plan.events.into_iter().map(NewEvent::Thread).collect(),
            effects: vec![],
            cancel_effects: vec![],
            terminal_thread: None,
        })
        .unwrap();
}

/// Lose every attempt, leaving the last one leased by the dead process.
fn leave_final_attempt_running(store: &Store, clock: &ManualClock, kind: &str) -> String {
    let claim = || {
        let EffectClaim::Claimed(effect) = store
            .claim_effect("vanished", chrono::Duration::seconds(1))
            .unwrap()
        else {
            panic!("expected to claim {kind}");
        };
        assert_eq!(effect.effect_type, kind);
        effect.effect_id
    };
    for _ in 1..MAX_ATTEMPTS {
        claim();
        clock.advance(chrono::Duration::seconds(2));
    }
    claim()
}

fn enqueue_crashed_capture(store: &Store, projection: &Value) -> RunId {
    let run_id = RunId::new(projection["runs"][0]["id"].as_str().unwrap());
    commit_as_crashed_process(
        store,
        "capture",
        ProviderInput::TurnCompleted {
            run_id: run_id.clone(),
            outcome: TurnOutcome::Completed,
        },
    );
    store
        .enqueue_effect(&NewEffect {
            command_id: None,
            effect_id: format!("effect:checkpoint.capture:{run_id}"),
            thread_id: ThreadId::new("capture"),
            effect_type: "checkpoint.capture".into(),
            payload: json!({"type": "checkpoint.capture", "runId": run_id,
                            "scopeId": projection["checkpointScopes"][0]["id"]}),
        })
        .unwrap();
    run_id
}

fn error_checkpoint_count(store: &Store, run_id: &RunId) -> usize {
    store
        .read_events_after(0, Some(&ThreadId::new("capture")), None)
        .unwrap()
        .iter()
        .filter(|logged| {
            matches!(&logged.event, NewEvent::Thread(event)
                if matches!(&event.body, EventBody::CheckpointCaptured(checkpoint)
                    if checkpoint.run_id.as_ref() == Some(run_id)
                        && checkpoint.status == CheckpointStatus::Error))
        })
        .count()
}

#[tokio::test]
async fn restart_settles_lost_final_attempts_for_turn_start_and_checkpoint_capture() {
    let fake = FakeProvider::new();
    let harness = Harness::start_fake(&fake).await;
    let repo = init_repo();
    let mut rpc = harness.rpc().await;
    project(&mut rpc, repo.path()).await;
    rpc.ok(
        "orchestration.dispatchCommand",
        create_thread("start", "c-1"),
    )
    .await;
    rpc.ok(
        "orchestration.dispatchCommand",
        create_thread("capture", "c-2"),
    )
    .await;
    fake.script(|ctx| hold_at(ctx, "pending", "reply"));
    rpc.ok(
        "orchestration.dispatchCommand",
        send("capture", "c-3", "first"),
    )
    .await;
    let running = wait_for(&mut rpc, "capture", |p| p["runs"][0]["status"] == "running").await;
    let mut queued = send("capture", "c-4", "second");
    queued["dispatchMode"] = json!({"type": "queue_after_active"});
    rpc.ok("orchestration.dispatchCommand", queued).await;
    let orchestrator = harness.server.orchestrator().clone();
    drop(rpc);
    let home = harness.stop().await;

    // The restart must deliver a callback that was claimed but never reached its handler.
    orchestrator
        .dispatch(serde_json::from_value(send("start", "c-5", "start me")).unwrap())
        .await
        .unwrap();
    let clock = Arc::new(ManualClock::new(chrono::Utc::now()));
    let store = Store::open_with_clock(home.path().join("state.sqlite"), clock.clone()).unwrap();
    let start = leave_final_attempt_running(&store, &clock, "provider-turn.start");
    clock.advance(chrono::Duration::seconds(2));
    let claimed = store
        .claim_effect("reporter", chrono::Duration::minutes(1))
        .unwrap();
    assert!(matches!(claimed, EffectClaim::Exhausted(effect) if effect.effect_id == start));

    // The restart must also retire a final attempt still marked running.
    let run_id = enqueue_crashed_capture(&store, &running);
    let capture = leave_final_attempt_running(&store, &clock, "checkpoint.capture");
    drop(store);
    drop(orchestrator);
    // The failed effect can outlive its checkpoint scope. Its run still needs to be settled.
    rusqlite::Connection::open(home.path().join("state.sqlite"))
        .unwrap()
        .execute(
            "DELETE FROM projection_checkpoint_scopes WHERE thread_id = 'capture'",
            [],
        )
        .unwrap();

    let harness = Harness::start_fake_in(home, &FakeProvider::new()).await;
    let mut rpc = harness.rpc().await;
    let started = rpc
        .ok(
            "orchestration.getThreadProjection",
            json!({"threadId": "start"}),
        )
        .await;
    assert_eq!(started["runs"][0]["status"], "failed");
    assert_eq!(
        error_checkpoint_count(harness.server.orchestrator().store(), &run_id),
        1
    );
    wait_for(&mut rpc, "capture", |p| {
        p["runs"][1]["status"] == "completed"
    })
    .await;
    for effect in [start, capture] {
        wait_effect(&harness, &effect, EffectStatus::Failed).await;
    }
}

#[tokio::test]
async fn restart_after_a_lost_acknowledgement_lands_only_one_error_checkpoint() {
    let fake = FakeProvider::new();
    let harness = Harness::start_fake(&fake).await;
    let repo = init_repo();
    let mut rpc = harness.rpc().await;
    project(&mut rpc, repo.path()).await;
    rpc.ok(
        "orchestration.dispatchCommand",
        create_thread("capture", "c-1"),
    )
    .await;
    fake.script(|ctx| hold_at(ctx, "pending", "reply"));
    rpc.ok(
        "orchestration.dispatchCommand",
        send("capture", "c-2", "first"),
    )
    .await;
    let running = wait_for(&mut rpc, "capture", |p| p["runs"][0]["status"] == "running").await;
    drop(rpc);
    let home = harness.stop().await;

    let path = home.path().join("state.sqlite");
    let clock = Arc::new(ManualClock::new(chrono::Utc::now()));
    let store = Store::open_with_clock(&path, clock.clone()).unwrap();
    let run_id = enqueue_crashed_capture(&store, &running);
    leave_final_attempt_running(&store, &clock, "checkpoint.capture");
    drop(store);

    // Let the handler commit its events and fail only the separate acknowledgement write.
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER lose_exhaustion_ack BEFORE UPDATE OF completed_at ON effect_outbox
             WHEN OLD.status = 'failed' AND NEW.completed_at IS NOT NULL
             BEGIN SELECT RAISE(FAIL, 'lost acknowledgement'); END;",
        )
        .unwrap();
    let harness = Harness::start_fake_in(home, &FakeProvider::new()).await;
    assert_eq!(
        error_checkpoint_count(harness.server.orchestrator().store(), &run_id),
        1
    );
    let home = harness.stop().await;
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute_batch("DROP TRIGGER lose_exhaustion_ack")
        .unwrap();

    let harness = Harness::start_fake_in(home, &FakeProvider::new()).await;
    let home = harness.stop().await;
    let store = store_of(home.path());
    assert_eq!(error_checkpoint_count(&store, &run_id), 1);
    assert!(
        store
            .reconcile_outbox(REPLAY_SAFE_EFFECT_TYPES)
            .unwrap()
            .exhausted
            .is_empty()
    );
}

#[tokio::test]
async fn a_child_that_finished_as_the_server_died_is_settled_on_the_next_boot() {
    let fake = FakeProvider::new();
    let harness = Harness::start_fake(&fake).await;
    let repo = init_repo();
    let mut rpc = harness.rpc().await;
    project(&mut rpc, repo.path()).await;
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
    wait_for(&mut rpc, &parent, |p| p["runs"][0]["status"] == "running").await;
    let config = fake.opened()[0].mcp.clone().unwrap();
    let mut mcp = support::mcp::Mcp::connect(&config.endpoint, &config.authorization_header).await;
    fake.script(|ctx| hold_at(ctx, "child", "child result"));
    let task = mcp
        .tool(
            "delegate_task",
            json!({"task": "do the child work", "mode": "async"}),
        )
        .await
        .expect("delegate");
    let child = task["childThreadId"].as_str().unwrap().to_owned();
    let working = wait_for(&mut rpc, &child, |p| p["runs"][0]["status"] == "running").await;
    drop(rpc);
    let home = harness.stop().await;

    // The child's run ended, and the process died before anyone told the parent.
    let store = store_of(home.path());
    commit_as_crashed_process(
        &store,
        &child,
        ProviderInput::TurnCompleted {
            run_id: RunId::new(working["runs"][0]["id"].as_str().unwrap()),
            outcome: TurnOutcome::Completed,
        },
    );
    let child_id = ThreadId::new(&child);
    assert_eq!(
        store.thread_projection(&child_id).unwrap().unwrap().runs[0].status,
        kiln_protocol::orchestration::RunStatus::Completed
    );
    drop(store);

    let fake = FakeProvider::new();
    fake.script(|ctx| reply(ctx, "noted"));
    let harness = Harness::start_fake_in(home, &fake).await;
    let mut rpc = harness.rpc().await;
    // The parent's own run died with the process; the child's result wakes it with a new run.
    // Settling a finished wake is a follow-up commit after the run's own, so wait for the
    // delivery too: the run completing alone is visible a moment before it.
    let woken = wait_for(&mut rpc, &parent, |p| {
        p["runs"][1]["status"] == "completed"
            && p["subagents"][0]["completionDelivery"]["state"] == "delivered"
    })
    .await;
    assert_eq!(woken["runs"][0]["status"], "interrupted");
    let wake = fake.turns().pop().expect("the wake turn");
    assert!(wake.text.contains("Delegated task"), "{}", wake.text);
    assert!(wake.text.contains("[completed]"), "{}", wake.text);
    assert_eq!(woken["subagents"][0]["status"], "completed");
    assert_eq!(
        woken["subagents"][0]["completionDelivery"]["state"],
        "delivered"
    );
}

#[tokio::test]
async fn a_remote_task_delivered_as_the_server_died_is_marked_delivered_on_the_next_boot() {
    let mut a = Env::start("project-a").await;
    let b = Env::start("project-b").await;
    let b_env = link(&mut a, &b, McpClientAccess::Auto).await["environmentId"]
        .as_str()
        .unwrap()
        .to_owned();
    a.fake.script(|ctx| hold_at(ctx, "parent", "parent done"));
    let (mut agent, parent) = a.agent_thread("project-a", "full-access").await;
    a.until(&parent, |p| p["runs"][0]["status"] == "running")
        .await;
    b.fake.script(|ctx| reply(ctx, "remote result"));
    agent
        .tool(
            "delegate_task",
            json!({"task": "do the remote work", "mode": "async",
                   "target": {"environmentId": b_env, "projectId": "project-b"}}),
        )
        .await
        .expect("delegate");
    a.until(&parent, |p| p["subagents"][0]["result"] == "remote result")
        .await;

    // The parent's turn ends and the result wakes it; the wake is still running ...
    a.fake.script(|ctx| hold_at(ctx, "wake", "noted"));
    a.fake.release("parent");
    let waking = a
        .until(&parent, |p| p["runs"][1]["status"] == "running")
        .await;
    let wake_run = RunId::new(waking["runs"][1]["id"].as_str().unwrap());
    let turns = a.fake.turns().len();

    // ... when the process dies, right after the wake's run ended and before the task was marked.
    let child = parent.clone();
    let mut a = a
        .restart_with(|home| {
            commit_as_crashed_process(
                &store_of(home),
                &child,
                ProviderInput::TurnCompleted {
                    run_id: wake_run,
                    outcome: TurnOutcome::Completed,
                },
            );
        })
        .await;

    // Nothing offers the parent's only task again; the restart marks it delivered.
    let settled = a
        .until(&parent, |p| {
            p["subagents"][0]["completionDelivery"]["state"] == "delivered"
        })
        .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(a.fake.turns().len(), turns, "no second wake");
    assert_eq!(
        a.projection(&parent).await["runs"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert_eq!(settled["runs"][1]["status"], "completed");
}

#[tokio::test]
async fn a_restart_does_not_read_delegations_that_were_already_delivered() {
    let fake = FakeProvider::new();
    let harness = Harness::start_fake(&fake).await;
    let repo = init_repo();
    let mut rpc = harness.rpc().await;
    project(&mut rpc, repo.path()).await;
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
    wait_for(&mut rpc, &parent, |p| p["runs"][0]["status"] == "running").await;
    let config = fake.opened()[0].mcp.clone().unwrap();
    let mut mcp = support::mcp::Mcp::connect(&config.endpoint, &config.authorization_header).await;
    for n in 0..3 {
        mcp.tool(
            "delegate_task",
            json!({"task": format!("child work {n}"), "mode": "async"}),
        )
        .await
        .expect("delegate");
    }
    wait_for(&mut rpc, &parent, |p| {
        p["subagents"].as_array().is_some_and(|tasks| {
            tasks.len() == 3 && tasks.iter().all(|task| task["result"].is_string())
        })
    })
    .await;
    fake.release("parent");
    // Settled, checkpoints included: a capture still queued at shutdown runs after the restart
    // and reads its thread.
    let settled_parent = wait_for(&mut rpc, &parent, |p| {
        p["subagents"]
            .as_array()
            .unwrap()
            .iter()
            .all(|task| task["completionDelivery"]["state"] == "delivered")
            && p["runs"]
                .as_array()
                .unwrap()
                .iter()
                .all(|run| run["status"] == "completed")
            && support::settled(p)
    })
    .await;
    for task in settled_parent["subagents"].as_array().unwrap() {
        let child = task["childThreadId"].as_str().unwrap();
        wait_for(&mut rpc, child, support::settled).await;
    }
    drop(mcp);
    drop(rpc);
    let home = harness.stop().await;

    // Every task is settled and delivered: a restart has nothing to replay, so it reads none of
    // the threads in full.
    let fake = FakeProvider::new();
    let harness = Harness::start_fake_in(home, &fake).await;
    let store = harness.server.orchestrator().store().clone();
    // Stopping waits for the restart's settlement replay to finish.
    harness.stop().await;
    assert_eq!(store.projection_loads(), 0);
}
