//! ORC6: a thread stopped by a usage limit carries on by itself once the limit resets, when
//! `autoResumeLimitedThreads` is on (T3's `UsageLimitRecoveryWorker`). The sweep runs here on
//! a virtual clock: `recover_limited_threads` is handed the time.

mod support;

use std::time::Duration;

use chrono::{DateTime, Utc};
use kiln_domain::LimitRecoveryPrefs;
use kiln_server::limit_recovery::recover_limited_threads;
use serde_json::{Value, json};
use support::fake_provider::*;
use support::mcp::Mcp;
use support::{Harness, init_repo};

const AUTO: LimitRecoveryPrefs = LimitRecoveryPrefs {
    auto_resume: true,
    snooze: false,
};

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

fn statuses(projection: &Value) -> Vec<String> {
    projection["runs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|run| run["status"].as_str().unwrap_or_default().to_owned())
        .collect()
}

fn wakes(projection: &Value) -> usize {
    projection["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|message| !message["delegatedCompletion"].is_null())
        .count()
}

/// A reset two hours out, as Claude reports it.
fn reset_in_two_hours() -> (DateTime<Utc>, String) {
    let reset = Utc::now() + chrono::Duration::hours(2);
    let reset = DateTime::from_timestamp_millis(reset.timestamp_millis()).unwrap();
    (
        reset,
        reset.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
    )
}

async fn create_project(rpc: &mut support::Rpc) -> tempfile::TempDir {
    let repo = init_repo();
    rpc.ok(
        "projects.mutate",
        json!({"type": "project.create", "commandId": "p", "projectId": "project-1",
               "title": "Demo", "workspaceRoot": repo.path().display().to_string()}),
    )
    .await;
    repo
}

async fn launch(rpc: &mut support::Rpc, text: &str) -> String {
    let launched = rpc
        .ok(
            "orchestration.launchThread",
            json!({"commandId": format!("launch-{text}"), "projectId": "project-1", "title": text,
                   "modelSelection": {"instanceId": "claudeAgent", "model": "fake-model"},
                   "runtimeMode": "full-access", "interactionMode": "default",
                   "workspaceStrategy": {"type": "root"},
                   "initialMessage": {"text": text, "attachments": []}}),
        )
        .await;
    launched["threadId"].as_str().unwrap().to_owned()
}

#[tokio::test]
async fn a_limited_thread_resumes_by_itself_once_after_the_reset() {
    let fake = FakeProvider::new();
    let harness = Harness::start_fake(&fake).await;
    let mut rpc = harness.rpc().await;
    let _repo = create_project(&mut rpc).await;
    // Turned on the way Settings does it.
    rpc.ok(
        "server.updateSettings",
        json!({"patch": {"autoResumeLimitedThreads": true}}),
    )
    .await;

    let (reset, reset_text) = reset_in_two_hours();
    let limited = reset_text.clone();
    fake.script(move |ctx| usage_limited(ctx, &limited));
    let thread = launch(&mut rpc, "build it").await;
    until(async || statuses(&projection(&mut rpc, &thread).await) == ["failed"]).await;

    let orchestrator = harness.server.orchestrator();
    // The server's own worker arms it as soon as the failure lands, with the live setting.
    until(async || {
        projection(&mut rpc, &thread).await["thread"]["limitRecovery"]["autoResume"] == true
    })
    .await;
    let recovery = projection(&mut rpc, &thread).await["thread"]["limitRecovery"].clone();
    assert_eq!(recovery["autoResume"], true, "{recovery}");
    assert_eq!(recovery["resetAt"], reset_text.as_str());

    // A minute before the reset: nothing starts, and the sweep knows when to look again.
    let early =
        recover_limited_threads(orchestrator, reset - chrono::Duration::minutes(1), AUTO).await;
    assert_eq!(early.acted, 0);
    assert_eq!(early.wake_at, Some(reset));
    assert_eq!(fake.turns().len(), 1);

    // After the reset: one resume, and the provider (out of its limit now) carries on.
    let due =
        recover_limited_threads(orchestrator, reset + chrono::Duration::seconds(1), AUTO).await;
    assert_eq!(due.acted, 1);
    until(async || statuses(&projection(&mut rpc, &thread).await) == ["failed", "completed"]).await;
    let turns = fake.turns();
    assert_eq!(turns.len(), 2);
    assert_eq!(turns[1].text, "Continue where you left off.");
    let resumed = projection(&mut rpc, &thread).await;
    let message = resumed["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["text"] == "Continue where you left off.")
        .cloned()
        .unwrap();
    assert_eq!(message["createdBy"], "agent");

    // Later sweeps find nothing more to do.
    for later in [chrono::Duration::seconds(5), chrono::Duration::hours(3)] {
        let swept = recover_limited_threads(orchestrator, reset + later, AUTO).await;
        assert_eq!(swept.acted, 0);
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(fake.turns().len(), 2);
}

#[tokio::test]
async fn with_auto_resume_off_a_limited_thread_waits_for_the_user() {
    let fake = FakeProvider::new();
    let harness = Harness::start_fake(&fake).await;
    let mut rpc = harness.rpc().await;
    let _repo = create_project(&mut rpc).await;
    let (reset, reset_text) = reset_in_two_hours();
    fake.script(move |ctx| usage_limited(ctx, &reset_text));
    let thread = launch(&mut rpc, "build it").await;
    until(async || statuses(&projection(&mut rpc, &thread).await) == ["failed"]).await;

    let orchestrator = harness.server.orchestrator();
    let settings = kiln_server::limit_recovery::prefs(
        &rpc.ok("server.getConfig", json!({})).await["settings"],
    );
    assert_eq!(settings, LimitRecoveryPrefs::default(), "off by default");
    for at in [Utc::now(), reset + chrono::Duration::minutes(1)] {
        assert_eq!(
            recover_limited_threads(orchestrator, at, settings)
                .await
                .acted,
            0
        );
    }
    assert!(projection(&mut rpc, &thread).await["thread"]["limitRecovery"].is_null());
    assert_eq!(fake.turns().len(), 1);
}

#[tokio::test]
async fn an_armed_resume_survives_a_restart() {
    let fake = FakeProvider::new();
    let harness = Harness::start_fake(&fake).await;
    let mut rpc = harness.rpc().await;
    let repo = create_project(&mut rpc).await;
    let (reset, reset_text) = reset_in_two_hours();
    fake.script(move |ctx| usage_limited(ctx, &reset_text));
    let thread = launch(&mut rpc, "build it").await;
    until(async || statuses(&projection(&mut rpc, &thread).await) == ["failed"]).await;
    recover_limited_threads(harness.server.orchestrator(), Utc::now(), AUTO).await;
    drop(rpc);

    let home = harness.stop().await;
    let harness = Harness::start_fake_in(home, &fake).await;
    let mut rpc = harness.rpc().await;
    assert_eq!(
        projection(&mut rpc, &thread).await["thread"]["limitRecovery"]["autoResume"],
        true
    );
    let swept = recover_limited_threads(
        harness.server.orchestrator(),
        reset + chrono::Duration::seconds(1),
        AUTO,
    )
    .await;
    assert_eq!(swept.acted, 1);
    until(async || statuses(&projection(&mut rpc, &thread).await) == ["failed", "completed"]).await;
    assert_eq!(
        fake.turns().last().unwrap().text,
        "Continue where you left off."
    );
    drop(repo);
}

/// A delegated child stopped by the limit resumes like any thread; its new result reaches the
/// parent once, as a follow-up task, and nothing loops.
#[tokio::test]
async fn a_resumed_child_wakes_its_parent_once() {
    let fake = FakeProvider::new();
    let harness = Harness::start_fake(&fake).await;
    let mut rpc = harness.rpc().await;
    let _repo = create_project(&mut rpc).await;
    fake.script(|ctx| hold_at(ctx, "parent", "parent done"));
    let parent = launch(&mut rpc, "parent task").await;
    until(async || !fake.opened().is_empty() && !fake.turns().is_empty()).await;
    let config = fake.opened()[0].mcp.clone().unwrap();
    let mut mcp = Mcp::connect(&config.endpoint, &config.authorization_header).await;
    until(async || projection(&mut rpc, &parent).await["runs"][0]["status"] == "running").await;

    let (reset, reset_text) = reset_in_two_hours();
    fake.script(move |ctx| usage_limited(ctx, &reset_text));
    let task = mcp
        .tool(
            "delegate_task",
            json!({"task": "do the child work", "mode": "async"}),
        )
        .await
        .expect("delegate");
    let child = task["childThreadId"].as_str().unwrap().to_owned();
    until(async || statuses(&projection(&mut rpc, &child).await) == ["failed"]).await;

    // The parent finishes and hears of the child's failure once.
    fake.release("parent");
    until(async || statuses(&projection(&mut rpc, &parent).await) == ["completed", "completed"])
        .await;
    assert_eq!(wakes(&projection(&mut rpc, &parent).await), 1);

    let orchestrator = harness.server.orchestrator();
    recover_limited_threads(orchestrator, Utc::now(), AUTO).await;
    let swept =
        recover_limited_threads(orchestrator, reset + chrono::Duration::seconds(1), AUTO).await;
    assert_eq!(swept.acted, 1, "only the child is limited");
    until(async || statuses(&projection(&mut rpc, &child).await) == ["failed", "completed"]).await;
    until(async || statuses(&projection(&mut rpc, &parent).await).len() == 3).await;
    until(async || {
        statuses(&projection(&mut rpc, &parent).await) == ["completed", "completed", "completed"]
    })
    .await;

    // Sweeps keep finding nothing, and nothing else starts.
    for later in [chrono::Duration::seconds(10), chrono::Duration::hours(1)] {
        assert_eq!(
            recover_limited_threads(orchestrator, reset + later, AUTO)
                .await
                .acted,
            0
        );
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    let parent_now = projection(&mut rpc, &parent).await;
    assert_eq!(statuses(&parent_now).len(), 3);
    assert_eq!(
        wakes(&parent_now),
        2,
        "the failure, then the resumed result"
    );
    let turns = fake.turns();
    assert_eq!(
        turns
            .iter()
            .filter(|turn| turn.text == "Continue where you left off.")
            .count(),
        1
    );
    assert_eq!(turns.len(), 5, "parent, child, wake, resume, wake");
}

#[tokio::test]
async fn nothing_resumes_a_terminal_thread() {
    let fake = FakeProvider::new();
    let harness = Harness::start_fake(&fake).await;
    let mut rpc = harness.rpc().await;
    let _repo = create_project(&mut rpc).await;
    let (reset, reset_text) = reset_in_two_hours();
    let limited = reset_text.clone();
    fake.script(move |ctx| usage_limited(ctx, &limited));
    let thread = launch(&mut rpc, "build it").await;
    until(async || statuses(&projection(&mut rpc, &thread).await) == ["failed"]).await;
    support::make_terminal(&harness, &thread);

    // Neither the setting nor a client's "resume at the reset" arms it.
    let orchestrator = harness.server.orchestrator();
    for at in [Utc::now(), reset + chrono::Duration::minutes(1)] {
        let swept = recover_limited_threads(orchestrator, at, AUTO).await;
        assert_eq!((swept.acted, swept.wake_at), (0, None));
    }
    let shown = projection(&mut rpc, &thread).await;
    let refused = rpc
        .call(
            "orchestration.dispatchCommand",
            json!({"type": "thread.metadata.update", "commandId": "resume", "threadId": thread,
                   "limitRecovery": {"runId": shown["runs"][0]["id"], "resetAt": reset_text,
                                     "autoResume": true}}),
        )
        .await
        .unwrap_err();
    assert_eq!(
        refused["cause"][0]["error"]["message"],
        "This thread runs in the terminal. Open its terminal to continue after the limit resets."
    );

    // With snoozing on too, it is snoozed and still not resumed.
    let both = LimitRecoveryPrefs {
        auto_resume: true,
        snooze: true,
    };
    let now = Utc::now();
    assert_eq!(
        recover_limited_threads(orchestrator, now, both).await.acted,
        1
    );
    let recovery = projection(&mut rpc, &thread).await["thread"]["limitRecovery"].clone();
    assert_eq!(
        (&recovery["snooze"], &recovery["autoResume"]),
        (&json!(true), &json!(false))
    );
    let due = recover_limited_threads(orchestrator, reset + chrono::Duration::minutes(1), both);
    assert_eq!(due.await.acted, 0);
    assert_eq!(fake.turns().len(), 1);
}
