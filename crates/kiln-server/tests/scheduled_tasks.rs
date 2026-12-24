//! Scheduled tasks over the real WebSocket RPC with a scripted fake provider and a clock the
//! test moves: nothing here waits for a minute to pass.

mod support;

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Duration as Span, FixedOffset, Utc};
use kiln_server::scheduled_tasks::{ScheduleZone, SchedulerOptions};
use kiln_store::ManualClock;
use serde_json::{Value, json};
use support::fake_provider::*;
use support::rpc::Rpc;
use support::{Harness, init_repo};

fn at(text: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(text)
        .unwrap()
        .with_timezone(&Utc)
}

/// 2030-01-01 10:00 UTC, in a zone two hours east of it.
fn start(
    fake: &FakeProvider,
) -> (
    Arc<ManualClock>,
    std::pin::Pin<Box<dyn std::future::Future<Output = Harness>>>,
) {
    let clock = Arc::new(ManualClock::new(at("2030-01-01T10:00:00Z")));
    let options = SchedulerOptions {
        clock: clock.clone(),
        zone: ScheduleZone::Fixed(
            FixedOffset::east_opt(2 * 3600).unwrap(),
            "Test/Plus2".into(),
        ),
        // Only the test runs due work.
        tick: Duration::from_secs(3600),
    };
    let fake = fake.clone();
    (
        clock,
        Box::pin(async move { Harness::start_scheduled(&fake, options).await }),
    )
}

async fn project(rpc: &mut Rpc, root: &std::path::Path) {
    rpc.ok(
        "projects.mutate",
        json!({"type": "project.create", "commandId": "p", "projectId": "project-1",
               "title": "Demo", "workspaceRoot": root.display().to_string()}),
    )
    .await;
}

fn upsert(id: &str, schedule: Value) -> Value {
    json!({
        "id": id, "title": "Check inbox", "prompt": "Look at the inbox.", "enabled": true,
        "schedule": schedule, "projectId": "project-1", "threadId": null,
        "workspaceStrategy": {"type": "root"},
        "modelSelection": {"instanceId": "claudeAgent", "model": "fake-model"},
        "runtimeMode": "full-access", "interactionMode": "default",
    })
}

async fn task(rpc: &mut Rpc, id: &str) -> Value {
    let stream = rpc.subscribe("scheduledTasks.subscribe", json!({})).await;
    let list = rpc.next(stream).await;
    rpc.interrupt(stream).await;
    list["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["id"] == id)
        .cloned()
        .unwrap_or(Value::Null)
}

fn threads(harness: &Harness) -> Vec<Value> {
    let snapshot = harness
        .server
        .orchestrator()
        .store()
        .shell_snapshot()
        .unwrap();
    snapshot
        .threads
        .iter()
        .map(|thread| serde_json::to_value(thread).unwrap())
        .collect()
}

/// Waits until `check` holds for the task.
async fn until(rpc: &mut Rpc, id: &str, check: impl Fn(&Value) -> bool) -> Value {
    for _ in 0..100 {
        let current = task(rpc, id).await;
        if check(&current) {
            return current;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("task never reached the state: {}", task(rpc, id).await);
}

#[tokio::test]
async fn an_interval_task_is_listed_with_its_zone_and_runs_into_a_new_thread_each_time() {
    let fake = FakeProvider::new();
    fake.script(|ctx| reply(ctx, "first"));
    fake.script(|ctx| reply(ctx, "second"));
    let (clock, harness) = start(&fake);
    let harness = harness.await;
    let repo = init_repo();
    let mut rpc = harness.rpc().await;
    project(&mut rpc, repo.path()).await;

    let saved = rpc
        .ok(
            "scheduledTasks.upsert",
            upsert(
                "scheduled-task:a",
                json!({"type": "interval", "everyMs": 900000}),
            ),
        )
        .await;
    let created = &saved["task"];
    assert_eq!(created["nextRunAt"], "2030-01-01T10:15:00.000Z");
    assert_eq!(created["lastRunStatus"], "never");
    assert_eq!(created["threadMode"], "new_thread");
    assert_eq!(created["runCount"], 0);

    let stream = rpc.subscribe("scheduledTasks.subscribe", json!({})).await;
    let listed = rpc.next(stream).await;
    assert_eq!(listed["timeZone"], "Test/Plus2");
    assert_eq!(listed["tasks"][0]["id"], "scheduled-task:a");

    // Not due yet: nothing happens.
    clock.set(at("2030-01-01T10:14:59Z"));
    harness.server.scheduled_tasks().run_due().await;
    assert!(threads(&harness).is_empty());

    clock.set(at("2030-01-01T10:15:00Z"));
    harness.server.scheduled_tasks().run_due().await;
    // The change reaches subscribers.
    let changed = rpc
        .next_matching(stream, |list| list["tasks"][0]["runCount"] == 1)
        .await;
    assert_eq!(changed["tasks"][0]["lastRunStatus"], "succeeded");
    assert_eq!(changed["tasks"][0]["lastRunAt"], "2030-01-01T10:15:00.000Z");
    assert_eq!(changed["tasks"][0]["nextRunAt"], "2030-01-01T10:30:00.000Z");
    assert_eq!(
        changed["tasks"][0]["threadId"],
        Value::Null,
        "a new thread each run is not bound"
    );

    let made = threads(&harness);
    assert_eq!(made.len(), 1);
    assert_eq!(made[0]["title"], "Check inbox");
    for _ in 0..100 {
        if !fake.turns().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(fake.turns()[0].text, "Look at the inbox.");

    // The prompt arrived as the task's message, so clients can mark it as scheduled.
    let projection = rpc
        .ok(
            "orchestration.getThreadProjection",
            json!({"threadId": made[0]["id"]}),
        )
        .await;
    assert_eq!(
        projection["messages"][0]["scheduledTaskId"],
        "scheduled-task:a"
    );

    clock.set(at("2030-01-01T10:45:00Z"));
    harness.server.scheduled_tasks().run_due().await;
    until(&mut rpc, "scheduled-task:a", |t| t["runCount"] == 2).await;
    assert_eq!(threads(&harness).len(), 2);
    harness.stop().await;
}

#[tokio::test]
async fn a_late_interval_catches_up_once_but_a_late_fixed_time_is_skipped() {
    let fake = FakeProvider::new();
    fake.script(|ctx| reply(ctx, "ok"));
    fake.script(|ctx| reply(ctx, "ok"));
    let (clock, harness) = start(&fake);
    let harness = harness.await;
    let repo = init_repo();
    let mut rpc = harness.rpc().await;
    project(&mut rpc, repo.path()).await;
    // 09:00 in UTC+2 is 07:00 UTC: tomorrow's, as it is already 10:00 UTC.
    rpc.ok(
        "scheduledTasks.upsert",
        upsert(
            "scheduled-task:daily",
            json!({"type": "fixed_time", "timeOfDay": "09:00"}),
        ),
    )
    .await;
    rpc.ok(
        "scheduledTasks.upsert",
        upsert(
            "scheduled-task:every",
            json!({"type": "interval", "everyMs": 60000}),
        ),
    )
    .await;
    let daily = task(&mut rpc, "scheduled-task:daily").await;
    assert_eq!(daily["nextRunAt"], "2030-01-02T07:00:00.000Z");

    // The server was off for two days.
    clock.set(at("2030-01-04T12:00:00Z"));
    harness.server.scheduled_tasks().run_due().await;
    let daily = task(&mut rpc, "scheduled-task:daily").await;
    assert_eq!(daily["lastRunStatus"], "failed");
    assert_eq!(
        daily["lastRunError"],
        "Missed a scheduled run because the server was not running at that time."
    );
    assert_eq!(daily["runCount"], 0, "a skipped run is not a run");
    assert_eq!(daily["nextRunAt"], "2030-01-05T07:00:00.000Z");
    let every = until(&mut rpc, "scheduled-task:every", |t| t["runCount"] == 1).await;
    assert_eq!(
        every["nextRunAt"], "2030-01-04T12:01:00.000Z",
        "counted from the run, not the miss"
    );
    assert_eq!(
        threads(&harness).len(),
        1,
        "one catch-up run, not one per missed minute"
    );

    // Within the ten minutes of grace a fixed time still runs.
    clock.set(at("2030-01-05T07:09:00Z"));
    harness.server.scheduled_tasks().run_due().await;
    until(&mut rpc, "scheduled-task:daily", |t| t["runCount"] == 1).await;
    harness.stop().await;
}

#[tokio::test]
async fn a_continuing_task_binds_its_first_thread_and_later_runs_post_there() {
    let fake = FakeProvider::new();
    fake.script(|ctx| reply(ctx, "one"));
    fake.script(|ctx| reply(ctx, "two"));
    let (clock, harness) = start(&fake);
    let harness = harness.await;
    let repo = init_repo();
    let mut rpc = harness.rpc().await;
    project(&mut rpc, repo.path()).await;
    let mut input = upsert(
        "scheduled-task:thread",
        json!({"type": "interval", "everyMs": 60000}),
    );
    input["threadMode"] = json!("continue");
    rpc.ok("scheduledTasks.upsert", input).await;

    clock.advance(Span::minutes(1));
    harness.server.scheduled_tasks().run_due().await;
    let first = until(&mut rpc, "scheduled-task:thread", |t| t["runCount"] == 1).await;
    let thread = first["threadId"]
        .as_str()
        .expect("the first run binds its thread")
        .to_owned();
    // Let the first turn finish so the second run starts straight away.
    for _ in 0..100 {
        let projection = rpc
            .ok(
                "orchestration.getThreadProjection",
                json!({"threadId": thread}),
            )
            .await;
        if projection["runs"][0]["status"] == "completed" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    clock.advance(Span::minutes(2));
    harness.server.scheduled_tasks().run_due().await;
    let second = until(&mut rpc, "scheduled-task:thread", |t| t["runCount"] == 2).await;
    assert_eq!(second["threadId"], thread.as_str());
    assert_eq!(
        threads(&harness).len(),
        1,
        "the second run posted into the same thread"
    );
    let projection = rpc
        .ok(
            "orchestration.getThreadProjection",
            json!({"threadId": thread}),
        )
        .await;
    assert_eq!(projection["runs"].as_array().unwrap().len(), 2);
    harness.stop().await;
}

#[tokio::test]
async fn deleting_the_thread_a_task_posts_to_deletes_the_task() {
    let fake = FakeProvider::new();
    fake.script(|ctx| reply(ctx, "one"));
    let (clock, harness) = start(&fake);
    let harness = harness.await;
    let repo = init_repo();
    let mut rpc = harness.rpc().await;
    project(&mut rpc, repo.path()).await;
    let mut input = upsert(
        "scheduled-task:thread",
        json!({"type": "interval", "everyMs": 60000}),
    );
    input["threadMode"] = json!("continue");
    rpc.ok("scheduledTasks.upsert", input).await;
    clock.advance(Span::minutes(1));
    harness.server.scheduled_tasks().run_due().await;
    let bound = until(&mut rpc, "scheduled-task:thread", |t| {
        t["threadId"].is_string()
    })
    .await;
    let thread = bound["threadId"].as_str().unwrap().to_owned();
    for _ in 0..100 {
        let projection = rpc
            .ok(
                "orchestration.getThreadProjection",
                json!({"threadId": thread}),
            )
            .await;
        if projection["runs"][0]["status"] == "completed" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    rpc.ok(
        "orchestration.dispatchCommand",
        json!({"type": "thread.delete", "commandId": "del", "threadId": thread}),
    )
    .await;
    for _ in 0..100 {
        if task(&mut rpc, "scheduled-task:thread").await.is_null() {
            harness.stop().await;
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("the task outlived its thread");
}

#[tokio::test]
async fn a_one_time_task_runs_once_and_is_spent_when_its_turn_completes() {
    let fake = FakeProvider::new();
    fake.script(|ctx| reply(ctx, "done"));
    let (clock, harness) = start(&fake);
    let harness = harness.await;
    let repo = init_repo();
    let mut rpc = harness.rpc().await;
    project(&mut rpc, repo.path()).await;

    let past = rpc
        .call(
            "scheduledTasks.upsert",
            upsert(
                "scheduled-task:past",
                json!({"type": "once", "runAt": "2030-01-01T09:00:00Z"}),
            ),
        )
        .await
        .unwrap_err();
    assert_eq!(
        past["cause"][0]["error"]["_tag"], "ScheduledTaskError",
        "{past}"
    );
    assert_eq!(
        past["cause"][0]["error"]["message"],
        "The run time has passed. Pick a time in the future."
    );

    let saved = rpc
        .ok(
            "scheduledTasks.upsert",
            upsert(
                "scheduled-task:once",
                json!({"type": "once", "runAt": "2030-01-01T12:00:00+01:00"}),
            ),
        )
        .await;
    // Stored in UTC, as T3 does.
    assert_eq!(
        saved["task"]["schedule"]["runAt"],
        "2030-01-01T11:00:00.000Z"
    );
    // 12:00+01:00 is 11:00Z.
    clock.set(at("2030-01-01T11:00:01Z"));
    harness.server.scheduled_tasks().run_due().await;
    for _ in 0..100 {
        if task(&mut rpc, "scheduled-task:once").await.is_null() {
            assert_eq!(threads(&harness).len(), 1, "its thread stays");
            harness.stop().await;
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("the spent one-time task was not removed");
}

#[tokio::test]
async fn a_failed_dispatch_is_recorded_and_the_next_run_still_advances() {
    let fake = FakeProvider::new();
    let (clock, harness) = start(&fake);
    let harness = harness.await;
    let repo = init_repo();
    let mut rpc = harness.rpc().await;
    project(&mut rpc, repo.path()).await;
    let mut input = upsert(
        "scheduled-task:bad",
        json!({"type": "interval", "everyMs": 60000}),
    );
    input["workspaceStrategy"] =
        json!({"type": "existing_worktree", "worktreePath": "/definitely/not/there"});
    rpc.ok("scheduledTasks.upsert", input).await;
    clock.advance(Span::minutes(1));
    harness.server.scheduled_tasks().run_due().await;
    let failed = task(&mut rpc, "scheduled-task:bad").await;
    assert_eq!(failed["lastRunStatus"], "failed");
    assert_eq!(
        failed["lastRunError"],
        "Worktree /definitely/not/there does not exist."
    );
    assert_eq!(failed["runCount"], 1);
    assert_eq!(failed["nextRunAt"], "2030-01-01T10:02:00.000Z");
    harness.stop().await;
}

#[tokio::test]
async fn pause_resume_run_now_and_delete() {
    let fake = FakeProvider::new();
    fake.script(|ctx| reply(ctx, "manual"));
    let (clock, harness) = start(&fake);
    let harness = harness.await;
    let repo = init_repo();
    let mut rpc = harness.rpc().await;
    project(&mut rpc, repo.path()).await;
    rpc.ok(
        "scheduledTasks.upsert",
        upsert(
            "scheduled-task:a",
            json!({"type": "interval", "everyMs": 3600000}),
        ),
    )
    .await;

    let paused = rpc
        .ok(
            "scheduledTasks.setEnabled",
            json!({"id": "scheduled-task:a", "enabled": false}),
        )
        .await;
    assert_eq!(paused["task"]["enabled"], false);
    assert_eq!(paused["task"]["nextRunAt"], Value::Null);
    clock.advance(Span::hours(5));
    harness.server.scheduled_tasks().run_due().await;
    assert!(threads(&harness).is_empty(), "a paused task never runs");

    let resumed = rpc
        .ok(
            "scheduledTasks.setEnabled",
            json!({"id": "scheduled-task:a", "enabled": true}),
        )
        .await;
    assert_eq!(resumed["task"]["nextRunAt"], "2030-01-01T16:00:00.000Z");

    let ran = rpc
        .ok("scheduledTasks.runNow", json!({"id": "scheduled-task:a"}))
        .await;
    assert_eq!(ran["task"]["lastRunStatus"], "succeeded");
    assert_eq!(ran["task"]["runCount"], 1);
    assert_eq!(threads(&harness).len(), 1);

    let missing = rpc
        .call(
            "scheduledTasks.runNow",
            json!({"id": "scheduled-task:nope"}),
        )
        .await
        .unwrap_err();
    assert_eq!(
        missing["cause"][0]["error"]["message"],
        "Schedule task not found."
    );
    assert_eq!(
        missing["cause"][0]["error"]["taskId"],
        "scheduled-task:nope"
    );

    let deleted = rpc
        .ok("scheduledTasks.delete", json!({"id": "scheduled-task:a"}))
        .await;
    assert_eq!(deleted, json!({"id": "scheduled-task:a"}));
    assert!(task(&mut rpc, "scheduled-task:a").await.is_null());
    harness.stop().await;
}

#[tokio::test]
async fn editing_keeps_a_pending_run_but_changing_the_schedule_restarts_the_clock() {
    let fake = FakeProvider::new();
    let (clock, harness) = start(&fake);
    let harness = harness.await;
    let repo = init_repo();
    let mut rpc = harness.rpc().await;
    project(&mut rpc, repo.path()).await;
    rpc.ok(
        "scheduledTasks.upsert",
        upsert(
            "scheduled-task:a",
            json!({"type": "interval", "everyMs": 900000}),
        ),
    )
    .await;
    clock.advance(Span::minutes(5));
    let mut renamed = upsert(
        "scheduled-task:a",
        json!({"type": "interval", "everyMs": 900000}),
    );
    renamed["title"] = json!("Renamed");
    let renamed = rpc.ok("scheduledTasks.upsert", renamed).await;
    assert_eq!(renamed["task"]["title"], "Renamed");
    assert_eq!(
        renamed["task"]["nextRunAt"], "2030-01-01T10:15:00.000Z",
        "a rename does not postpone"
    );

    let changed = rpc
        .ok(
            "scheduledTasks.upsert",
            upsert(
                "scheduled-task:a",
                json!({"type": "interval", "everyMs": 1800000}),
            ),
        )
        .await;
    assert_eq!(changed["task"]["nextRunAt"], "2030-01-01T10:35:00.000Z");

    // An edit that expects the task refuses a deleted one instead of bringing it back.
    rpc.ok("scheduledTasks.delete", json!({"id": "scheduled-task:a"}))
        .await;
    let mut late = upsert(
        "scheduled-task:a",
        json!({"type": "interval", "everyMs": 900000}),
    );
    late["requireExisting"] = json!(true);
    let refused = rpc.call("scheduledTasks.upsert", late).await.unwrap_err();
    assert_eq!(
        refused["cause"][0]["error"]["message"],
        "Schedule task not found."
    );
    harness.stop().await;
}

#[tokio::test]
async fn a_task_left_running_by_a_crash_is_failed_on_recovery() {
    let fake = FakeProvider::new();
    let (clock, harness) = start(&fake);
    let harness = harness.await;
    let repo = init_repo();
    let mut rpc = harness.rpc().await;
    project(&mut rpc, repo.path()).await;
    rpc.ok(
        "scheduledTasks.upsert",
        upsert(
            "scheduled-task:a",
            json!({"type": "interval", "everyMs": 60000}),
        ),
    )
    .await;
    harness
        .server
        .orchestrator()
        .store()
        .mark_scheduled_task_running(
            &"scheduled-task:a".into(),
            kiln_protocol::time::Timestamp::new(kiln_store::Clock::now(clock.as_ref())),
        )
        .unwrap();
    harness.server.scheduled_tasks().recover_interrupted().await;
    let recovered = task(&mut rpc, "scheduled-task:a").await;
    assert_eq!(recovered["lastRunStatus"], "failed");
    assert_eq!(
        recovered["lastRunError"],
        "Run was interrupted by a server restart."
    );
    assert_eq!(recovered["nextRunAt"], "2030-01-01T10:01:00.000Z");
    harness.stop().await;
}

#[tokio::test]
async fn webhook_tasks_get_a_token_that_rotates_and_never_run_by_the_clock() {
    let fake = FakeProvider::new();
    let (clock, harness) = start(&fake);
    let harness = harness.await;
    let repo = init_repo();
    let mut rpc = harness.rpc().await;
    project(&mut rpc, repo.path()).await;
    let saved = rpc
        .ok(
            "scheduledTasks.upsert",
            upsert("scheduled-task:hook", json!({"type": "webhook"})),
        )
        .await;
    let task_json = &saved["task"];
    assert_eq!(task_json["nextRunAt"], Value::Null);
    assert_eq!(task_json["schedule"]["signature"], Value::Null);
    let path = task_json["webhook"]["path"].as_str().unwrap().to_owned();
    assert!(
        path.starts_with("/api/hooks/scheduled-task%3Ahook/"),
        "{path}"
    );
    assert_eq!(task_json["webhook"]["hasSecret"], false);

    let rotated = rpc
        .ok(
            "scheduledTasks.rotateWebhookToken",
            json!({"id": "scheduled-task:hook"}),
        )
        .await;
    assert_ne!(rotated["task"]["webhook"]["path"], path.as_str());

    let refused = rpc
        .call(
            "scheduledTasks.runNow",
            json!({"id": "scheduled-task:hook"}),
        )
        .await
        .unwrap_err();
    assert_eq!(
        refused["cause"][0]["error"]["message"],
        "Webhook tasks run when their URL receives a request."
    );
    clock.advance(Span::days(3));
    harness.server.scheduled_tasks().run_due().await;
    assert!(threads(&harness).is_empty());

    let plain = upsert(
        "scheduled-task:plain",
        json!({"type": "interval", "everyMs": 60000}),
    );
    rpc.ok("scheduledTasks.upsert", plain).await;
    let not_webhook = rpc
        .call(
            "scheduledTasks.rotateWebhookToken",
            json!({"id": "scheduled-task:plain"}),
        )
        .await
        .unwrap_err();
    assert_eq!(
        not_webhook["cause"][0]["error"]["message"],
        "Only webhook tasks have a URL token."
    );
    harness.stop().await;
}

// --- against what a real T3 server answered -------------------------------------------------

/// A frame with its values reduced to their kinds, so the keys, their order and the kinds of
/// value are compared and the instants, tokens and ids are not.
fn shape(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            Value::Object(map.iter().map(|(k, v)| (k.clone(), shape(v))).collect())
        }
        Value::Array(items) => Value::Array(items.iter().map(shape).collect()),
        Value::String(_) => json!("string"),
        Value::Number(_) => json!("number"),
        other => other.clone(),
    }
}

fn oracle() -> Value {
    serde_json::from_str(include_str!(
        "../../../docs/reference/fixtures/ws/oracle/scheduled-tasks.json"
    ))
    .unwrap()
}

fn keys(value: &Value) -> Vec<String> {
    value.as_object().unwrap().keys().cloned().collect()
}

#[tokio::test]
async fn our_frames_have_the_shape_a_real_t3_server_sent() {
    let oracle = oracle();
    let fake = FakeProvider::new();
    let (_clock, harness) = start(&fake);
    let harness = harness.await;
    let repo = init_repo();
    let mut rpc = harness.rpc().await;
    project(&mut rpc, repo.path()).await;

    let stream = rpc.subscribe("scheduledTasks.subscribe", json!({})).await;
    let empty = rpc.next(stream).await;
    assert_eq!(keys(&empty), keys(&oracle["subscribe-empty"]));

    let cases = [
        (
            "upsert-interval",
            "t-interval",
            json!({"type": "interval", "everyMs": 900000}),
        ),
        (
            "upsert-fixed",
            "t-fixed",
            json!({"type": "fixed_time", "timeOfDay": "9:05", "weekdays": [1, 3]}),
        ),
        (
            "upsert-once",
            "t-once",
            json!({"type": "once", "runAt": "2099-01-01T12:00:00+01:00"}),
        ),
        ("upsert-webhook", "t-hook", json!({"type": "webhook"})),
    ];
    for (label, id, schedule) in cases {
        let ours = rpc.ok("scheduledTasks.upsert", upsert(id, schedule)).await;
        assert_eq!(shape(&ours), shape(&oracle[label]), "{label}");
    }
    let mut fresh = upsert(
        "t-continue",
        json!({"type": "interval", "everyMs": 3600000}),
    );
    fresh["threadMode"] = json!("fresh_session");
    let ours = rpc.ok("scheduledTasks.upsert", fresh).await;
    assert_eq!(shape(&ours), shape(&oracle["upsert-fresh-session"]));
    assert_eq!(ours["task"]["threadMode"], "fresh_session");

    // The time zone is named, and the same list follows a change.
    let listed = rpc
        .next_matching(stream, |list| {
            list["tasks"].as_array().is_some_and(|t| t.len() == 5)
        })
        .await;
    assert_eq!(keys(&listed), keys(&oracle["subscribe-after-interval"]));

    // A create keyed by command id lands on the id T3 derives from it.
    let mut by_command = upsert("ignored", json!({"type": "interval", "everyMs": 3600000}));
    by_command.as_object_mut().unwrap().remove("id");
    by_command["commandId"] = json!("cmd-1");
    let ours = rpc.ok("scheduledTasks.upsert", by_command).await;
    assert_eq!(
        ours["task"]["id"],
        oracle["upsert-by-command-id"]["task"]["id"]
    );

    // A project that does not exist is not refused on save; its runs fail, and a failed run is
    // an answer, not an error.
    let mut orphan = upsert(
        "t-noproject",
        json!({"type": "interval", "everyMs": 3600000}),
    );
    orphan["projectId"] = json!("nope");
    rpc.ok("scheduledTasks.upsert", orphan).await;
    let ran = rpc
        .ok("scheduledTasks.runNow", json!({"id": "t-noproject"}))
        .await;
    assert_eq!(shape(&ran), shape(&oracle["run-now-unknown-project"]));
    assert_eq!(ran["task"]["lastRunStatus"], "failed");
    let error = ran["task"]["lastRunError"].as_str().unwrap();
    assert!(
        error.starts_with("Thread launch scheduled-task:t-noproject:")
            && error.ends_with(":manual failed during resolve-project."),
        "{error}"
    );

    // A worktree cannot be made in a folder that is not a repository: the task keeps the root.
    let plain = tempfile::tempdir().unwrap();
    rpc.ok(
        "projects.mutate",
        json!({"type": "project.create", "commandId": "p2", "projectId": "project-2",
               "title": "Plain", "workspaceRoot": plain.path().display().to_string()}),
    )
    .await;
    let mut worktree = upsert(
        "t-worktree",
        json!({"type": "interval", "everyMs": 3600000}),
    );
    worktree["projectId"] = json!("project-2");
    worktree["workspaceStrategy"] = json!({"type": "worktree", "baseRef": "main"});
    let ours = rpc.ok("scheduledTasks.upsert", worktree).await;
    assert_eq!(
        ours["task"]["workspaceStrategy"],
        oracle["upsert-worktree-on-non-git"]["task"]["workspaceStrategy"]
    );

    // Errors: the same exits, word for word.
    for (label, call, payload) in [
        (
            "upsert-once-past",
            "scheduledTasks.upsert",
            upsert(
                "t-past",
                json!({"type": "once", "runAt": "2001-01-01T12:00:00Z"}),
            ),
        ),
        (
            "upsert-interval-too-short",
            "scheduledTasks.upsert",
            upsert("t-short", json!({"type": "interval", "everyMs": 1000})),
        ),
        (
            "set-enabled-unknown",
            "scheduledTasks.setEnabled",
            json!({"id": "nope", "enabled": true}),
        ),
        (
            "rotate-not-webhook",
            "scheduledTasks.rotateWebhookToken",
            json!({"id": "t-interval"}),
        ),
        (
            "run-now-webhook",
            "scheduledTasks.runNow",
            json!({"id": "t-hook"}),
        ),
        (
            "run-now-unknown",
            "scheduledTasks.runNow",
            json!({"id": "nope"}),
        ),
        (
            "delivery-unknown",
            "scheduledTasks.getWebhookDelivery",
            json!({"id": "t-hook", "deliveryId": "x"}),
        ),
    ] {
        let ours = rpc.call(call, payload).await.unwrap_err();
        assert_eq!(ours, oracle[label]["exit"], "{label}");
    }
    assert_eq!(
        rpc.ok(
            "scheduledTasks.listWebhookDeliveries",
            json!({"id": "t-hook", "acceptAnyOutcome": true})
        )
        .await,
        oracle["deliveries"]
    );
    assert_eq!(
        rpc.ok("scheduledTasks.delete", json!({"id": "nope"})).await,
        oracle["delete-unknown"]
    );
    harness.stop().await;
}

#[tokio::test]
async fn a_terminal_thread_takes_no_task_and_an_existing_one_fails_with_the_reason() {
    let fake = FakeProvider::new();
    let (clock, harness) = start(&fake);
    let harness = harness.await;
    let repo = init_repo();
    let mut rpc = harness.rpc().await;
    project(&mut rpc, repo.path()).await;
    rpc.ok(
        "orchestration.dispatchCommand",
        json!({"type": "thread.create", "createdBy": "user", "creationSource": "web",
               "commandId": "create", "threadId": "t", "projectId": "project-1", "title": "t",
               "modelSelection": {"instanceId": "claudeAgent", "model": "fake-model"},
               "runtimeMode": "full-access", "interactionMode": "default",
               "branch": null, "worktreePath": null}),
    )
    .await;
    let bound = |id: &str| {
        let mut input = upsert(id, json!({"type": "interval", "everyMs": 900000}));
        input["threadId"] = json!("t");
        input["threadMode"] = json!("continue");
        input
    };
    rpc.ok("scheduledTasks.upsert", bound("scheduled-task:old"))
        .await;
    support::make_terminal(&harness, "t");

    let refused = rpc
        .call("scheduledTasks.upsert", bound("scheduled-task:new"))
        .await
        .unwrap_err();
    let error = &refused["cause"][0]["error"];
    assert_eq!(error["_tag"], "ScheduledTaskError");
    assert_eq!(
        error["message"],
        "That thread runs in the terminal, so scheduled tasks can't send to it. Pick another destination."
    );
    assert_eq!(task(&mut rpc, "scheduled-task:new").await, Value::Null);

    clock.set(at("2030-01-01T10:15:00Z"));
    harness.server.scheduled_tasks().run_due().await;
    let failed = task(&mut rpc, "scheduled-task:old").await;
    assert_eq!(failed["lastRunStatus"], "failed");
    assert_eq!(
        failed["lastRunError"],
        "This thread runs in the terminal. Open its terminal to reply."
    );
    assert_eq!(failed["nextRunAt"], "2030-01-01T10:30:00.000Z");
    assert!(fake.turns().is_empty());
    harness.stop().await;
}
