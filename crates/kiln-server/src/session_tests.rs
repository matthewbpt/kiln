//! Session behaviour through today's effect handler, called directly: no HTTP server and no
//! effect worker.

use kiln_protocol::orchestration::{CreationSource, RunStatus};
use kiln_providers::background::{BackgroundKind, NoticeOutcome, NoticeSource, WakeNotice};
use kiln_providers::events::ProviderEvent;
use serde_json::json;

use crate::session_harness::SessionHarness;
use crate::session_harness::fake_provider::{Step, hold_at, reply};

#[tokio::test]
async fn a_turn_reaches_the_provider_and_its_reply_lands_in_the_thread() {
    let harness = SessionHarness::new().await;
    harness.create_thread("t-1").await;

    let run_id = harness.send("t-1", "hello").await;
    harness.run_effects().await;
    let projection = harness
        .wait_for_run("t-1", &run_id, RunStatus::Completed)
        .await;

    let turns = harness.fake.turns();
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].text, "hello");
    assert_eq!(turns[0].cwd, harness.workspace());
    assert!(!turns[0].wake);
    assert_eq!(harness.fake.opened()[0].thread_id, "t-1");
    let texts: Vec<&str> = projection
        .messages
        .iter()
        .map(|message| message.text.as_str())
        .collect();
    assert_eq!(texts, ["hello", "ok"]);
}

#[tokio::test]
async fn a_provider_that_ends_its_stream_mid_turn_fails_the_run() {
    let harness = SessionHarness::new().await;
    harness.create_thread("t-1").await;
    harness.fake.script(|ctx| hold_at(ctx, "never", "done"));
    let run_id = harness.send("t-1", "hello").await;
    harness.run_effects().await;
    harness
        .wait_for("t-1", |p| p.messages.iter().any(|m| m.text == "working"))
        .await;

    harness.fake.end_session(0);

    let projection = harness
        .wait_for_run("t-1", &run_id, RunStatus::Failed)
        .await;
    let session = &projection.provider_sessions[0];
    assert_eq!(
        session.last_error.as_deref(),
        Some("The provider session ended before the turn finished.")
    );
    assert!(harness.fake.closed().is_empty());
}

#[tokio::test]
async fn a_session_replaced_by_a_new_one_is_closed() {
    let harness = SessionHarness::new().await;
    harness.create_thread("t-1").await;
    harness.fake.fix_selection();
    let first = harness.send("t-1", "one").await;
    harness.run_effects().await;
    harness
        .wait_for_run("t-1", &first, RunStatus::Completed)
        .await;

    let mut message = harness.message("t-1", "two");
    message["modelSelection"] = json!({"instanceId": "claudeAgent", "model": "other-model"});
    let second = harness.start(message).await;
    harness.run_effects().await;
    harness
        .wait_for_run("t-1", &second, RunStatus::Completed)
        .await;

    assert_eq!(harness.fake.opened().len(), 2);
    assert_eq!(harness.fake.closed(), [0]);
}

#[tokio::test]
async fn a_provider_wake_is_played_as_a_wake_turn() {
    let harness = SessionHarness::new().await;
    harness.create_thread("t-1").await;
    harness.fake.script(|ctx| {
        let mut steps = reply(ctx, "started it");
        steps.push(Step::Emit(ProviderEvent::WakeRequested {
            notice: WakeNotice {
                source: NoticeSource {
                    kind: BackgroundKind::Command,
                },
                outcome: NoticeOutcome::Completed,
                summary: "The command finished".into(),
            },
            detail: None,
        }));
        steps
    });
    harness.send("t-1", "start it").await;
    harness.run_effects().await;
    // The wake queues a message of the provider's own, and that run's start is a new effect.
    let projection = harness.wait_for("t-1", |p| p.runs.len() == 2).await;
    harness
        .wait_for_run("t-1", &projection.runs[0].id, RunStatus::Completed)
        .await;
    harness.run_effects().await;
    let projection = harness
        .wait_for_run("t-1", &projection.runs[1].id, RunStatus::Completed)
        .await;

    let turns = harness.fake.turns();
    assert_eq!(turns.len(), 2);
    assert!(turns[1].wake);
    assert_eq!(harness.fake.opened().len(), 1);
    let wake = projection
        .messages
        .iter()
        .find(|m| m.id == projection.runs[1].user_message_id)
        .unwrap();
    assert_eq!(wake.creation_source, CreationSource::Provider);
}
