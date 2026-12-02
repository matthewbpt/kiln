//! Regressions found by reviewing the orchestration server: retries and replays must not lose
//! work or change the answer.

mod support;

use std::time::Duration;

use serde_json::{Value, json};
use support::fake_provider::*;
use support::{Harness, init_repo};

fn launch(project: &str, command_id: &str, text: Option<&str>) -> Value {
    json!({
        "commandId": command_id, "projectId": project, "title": "Work", "generateTitle": false,
        "modelSelection": {"instanceId": "claudeAgent", "model": "fake-model"},
        "runtimeMode": "full-access", "interactionMode": "default",
        "workspaceStrategy": {"type": "root"},
        "initialMessage": text.map(|t| json!({"text": t, "attachments": []})),
    })
}

#[tokio::test]
async fn retrying_a_launch_sends_the_first_message_the_earlier_attempt_never_dispatched() {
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
    fake.script(|ctx| reply(ctx, "ok"));

    // An attempt that created the thread and died before dispatching the message.
    let first = rpc
        .ok(
            "orchestration.launchThread",
            launch("project-1", "cmd-launch", None),
        )
        .await;
    let thread = first["threadId"].as_str().unwrap().to_owned();
    assert_eq!(first["projection"]["messages"], json!([]));

    let mut retry = launch("project-1", "cmd-launch", Some("hello"));
    retry["threadId"] = json!(thread);
    let second = rpc.ok("orchestration.launchThread", retry).await;
    assert_eq!(second["resumed"], true);
    assert_eq!(second["projection"]["messages"][0]["text"], "hello");

    // And a further retry replays instead of sending it twice.
    let mut again = launch("project-1", "cmd-launch", Some("hello"));
    again["threadId"] = json!(thread);
    let third = rpc.ok("orchestration.launchThread", again).await;
    assert_eq!(third["projection"]["messages"].as_array().unwrap().len(), 1);
    // Wait for the one turn to start (the effect worker is async), then make sure no second
    // one follows.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while fake.turns().is_empty() && std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(fake.turns().len(), 1);
}

#[tokio::test]
async fn replaying_a_project_delete_returns_the_deleted_project() {
    let harness = Harness::start().await;
    let repo = init_repo();
    let mut rpc = harness.rpc().await;
    rpc.ok(
        "projects.mutate",
        json!({"type": "project.create", "commandId": "p", "projectId": "project-1",
               "title": "Demo", "workspaceRoot": repo.path().display().to_string()}),
    )
    .await;
    let delete = json!({"type": "project.delete", "commandId": "d", "projectId": "project-1"});
    let first = rpc.ok("projects.mutate", delete.clone()).await;
    assert_eq!(first["id"], "project-1");
    assert!(first["deletedAt"].is_string());
    let replay = rpc.ok("projects.mutate", delete).await;
    assert_eq!(replay["id"], "project-1");
    assert_eq!(replay["deletedAt"], first["deletedAt"]);
}

#[tokio::test]
async fn one_live_project_per_workspace_root() {
    let harness = Harness::start().await;
    let repo = init_repo();
    let root = repo.path().display().to_string();
    let mut rpc = harness.rpc().await;
    let create = |id: &str, project: &str| {
        json!({"type": "project.create", "commandId": id, "projectId": project,
               "title": "Demo", "workspaceRoot": root})
    };
    rpc.ok("projects.mutate", create("a", "project-1")).await;
    let refused = rpc
        .call("projects.mutate", create("b", "project-2"))
        .await
        .unwrap_err();
    assert!(
        refused
            .to_string()
            .contains("already exists for workspace root"),
        "{refused}"
    );
    // Once the first is gone the root is free again.
    rpc.ok(
        "projects.mutate",
        json!({"type": "project.delete", "commandId": "d", "projectId": "project-1"}),
    )
    .await;
    rpc.ok("projects.mutate", create("c", "project-2")).await;
}

#[tokio::test]
async fn pinning_twice_keeps_the_first_pin_time() {
    let harness = Harness::start().await;
    let repo = init_repo();
    let mut rpc = harness.rpc().await;
    rpc.ok(
        "projects.mutate",
        json!({"type": "project.create", "commandId": "p", "projectId": "project-1",
               "title": "Demo", "workspaceRoot": repo.path().display().to_string()}),
    )
    .await;
    let pin = |id: &str| json!({"type": "project.update", "commandId": id, "projectId": "project-1", "pinned": true});
    let first = rpc.ok("projects.mutate", pin("a")).await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    let second = rpc.ok("projects.mutate", pin("b")).await;
    assert!(first["pinnedAt"].is_string());
    assert_eq!(first["pinnedAt"], second["pinnedAt"]);
}

#[tokio::test]
async fn deleting_a_project_deletes_its_threads() {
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
    let launched = rpc
        .ok(
            "orchestration.launchThread",
            launch("project-1", "cmd-launch", None),
        )
        .await;
    let thread = launched["threadId"].as_str().unwrap().to_owned();
    rpc.ok(
        "projects.mutate",
        json!({"type": "project.delete", "commandId": "d", "projectId": "project-1"}),
    )
    .await;
    let projection = rpc
        .ok(
            "orchestration.getThreadProjection",
            json!({"threadId": thread}),
        )
        .await;
    assert!(projection["thread"]["deletedAt"].is_string());
}

fn session_event(status: kiln_providers::events::SessionStatus, phase: Option<&str>) -> Step {
    Step::Emit(kiln_providers::events::ProviderEvent::SessionUpdated {
        session: kiln_providers::events::ProviderSessionState {
            status,
            native_thread_id: "native".into(),
            cwd: "/somewhere".into(),
            model: Some("fake-model".into()),
            startup_phase: phase.map(str::to_owned),
            last_error: None,
        },
    })
}

#[tokio::test]
async fn the_provider_sessions_own_updates_reach_the_threads_session_record() {
    use kiln_providers::events::SessionStatus;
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
    fake.script(|ctx| {
        let mut steps = vec![session_event(SessionStatus::Starting, Some("resume"))];
        steps.extend(reply(ctx, "ok"));
        steps.push(session_event(SessionStatus::Ready, None));
        steps
    });
    let launched = rpc
        .ok(
            "orchestration.launchThread",
            launch("project-1", "cmd", Some("hi")),
        )
        .await;
    let thread = launched["threadId"].as_str().unwrap().to_owned();
    for _ in 0..100 {
        let p = rpc
            .ok(
                "orchestration.getThreadProjection",
                json!({"threadId": thread}),
            )
            .await;
        let session = &p["providerSessions"][0];
        if session["status"] == "ready" && p["runs"][0]["status"] == "completed" {
            assert_eq!(session["cwd"], "/somewhere");
            assert!(session.get("startupPhase").is_none() || session["startupPhase"].is_null());
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("the session record never reached `ready`");
}

#[tokio::test]
async fn usage_limit_windows_from_the_provider_reach_server_config_and_its_stream() {
    use kiln_providers::events::{ProviderEvent, UsageWindow, UsageWindowKind};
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
    let config = rpc.subscribe("subscribeServerConfig", json!({})).await;
    assert_eq!(rpc.next(config).await["type"], "snapshot");

    fake.script(|ctx| {
        let mut steps = vec![Step::Emit(ProviderEvent::UsageLimitsUpdated {
            windows: vec![UsageWindow {
                id: "weekly".into(),
                kind: UsageWindowKind::Weekly,
                label: "Weekly".into(),
                used_percent: 91.5,
                resets_at_epoch_secs: Some(1_800_000_000),
                window_duration_mins: Some(10_080),
            }],
        })];
        steps.extend(reply(ctx, "ok"));
        steps
    });
    rpc.ok(
        "orchestration.launchThread",
        launch("project-1", "cmd", Some("hi")),
    )
    .await;
    let update = rpc
        .next_matching(config, |item| item["type"] == "providerStatuses")
        .await;
    let limits = &update["payload"]["providers"][0]["usageLimits"];
    assert_eq!(limits["windows"][0]["id"], "weekly");
    assert_eq!(limits["windows"][0]["usedPercent"], 91.5);
    assert_eq!(limits["windows"][0]["resetsAt"], "2027-01-15T08:00:00.000Z");

    let now = rpc.ok("server.getConfig", json!({})).await;
    assert_eq!(
        now["providers"][0]["usageLimits"]["windows"][0]["id"],
        "weekly"
    );
}

#[tokio::test]
async fn two_callers_opening_the_scratch_project_at_once_get_one_project() {
    let harness = Harness::start().await;
    let (mut first, mut second) = (harness.rpc().await, harness.rpc().await);
    let (a, b) = tokio::join!(
        first.ok("projects.ensureScratch", json!({})),
        second.ok("projects.ensureScratch", json!({}))
    );
    assert_eq!(a, b);
    let shell = first
        .ok("orchestration.getArchivedShellSnapshot", json!({}))
        .await;
    assert_eq!(shell["projects"].as_array().unwrap().len(), 1);
}
