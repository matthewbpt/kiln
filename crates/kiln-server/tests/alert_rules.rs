//! Evaluate alerts from the server's own orchestration projections.

mod support;

use chrono::Utc;
use kiln_domain::alerts::{Reason, ThreadState, Watcher};
use kiln_protocol::ids::ThreadId;
use serde_json::json;
use support::fake_provider::{FakeProvider, Step, ask_question, turn_running};
use support::{Harness, init_repo};

#[tokio::test]
async fn a_question_in_server_thread_state_earns_one_alert() {
    let fake = FakeProvider::new();
    fake.script(|ctx| {
        let mut steps = vec![turn_running(ctx), Step::Gate("ask".into())];
        steps.extend(ask_question(ctx, "question-1"));
        steps
    });
    let harness = Harness::start_fake(&fake).await;
    let repo = init_repo();
    let mut rpc = harness.rpc().await;
    rpc.ok(
        "projects.mutate",
        json!({"type": "project.create", "commandId": "p", "projectId": "p",
               "title": "Demo", "workspaceRoot": repo.path()}),
    )
    .await;
    let stream = rpc
        .subscribe("orchestration.subscribeShell", json!({}))
        .await;
    assert_eq!(rpc.next(stream).await["kind"], "snapshot");
    let launched = rpc
        .ok(
            "orchestration.launchThread",
            json!({"commandId": "launch", "projectId": "p", "title": "Question thread",
                   "modelSelection": {"instanceId": "claudeAgent", "model": "fake-model"},
                   "runtimeMode": "full-access", "interactionMode": "default",
                   "workspaceStrategy": {"type": "root"},
                   "initialMessage": {"text": "ask", "attachments": []}}),
        )
        .await;
    let id = ThreadId::new(launched["threadId"].as_str().unwrap());
    rpc.next_matching(stream, |item| {
        item["thread"]["id"] == id.as_str() && item["thread"]["status"] == "running"
    })
    .await;
    let store = harness.server.orchestrator().store();
    let running = store.thread_projection(&id).unwrap().unwrap();
    let mut watcher = Watcher::default();
    let now = Utc::now();
    assert!(
        watcher
            .observe(&[ThreadState::from(&running)], now)
            .is_empty()
    );

    fake.release("ask");
    rpc.next_matching(stream, |item| {
        item["thread"]["id"] == id.as_str()
            && item["thread"]["pendingRuntimeRequest"]["id"] == "question-1"
    })
    .await;
    let pending = store.thread_projection(&id).unwrap().unwrap();
    let alerts = watcher.observe(&[ThreadState::from(&pending)], now);
    assert_eq!(alerts.len(), 1);
    assert_eq!(alerts[0].thread, id);
    assert_eq!(alerts[0].reason, Reason::Input);
    assert!(
        watcher
            .observe(&[ThreadState::from(&pending)], now)
            .is_empty()
    );
}
