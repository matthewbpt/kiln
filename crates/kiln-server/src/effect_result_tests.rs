//! What the effect handler makes of the session module's results for interrupt, steer and
//! answer (the "Effect results to preserve" of #83), over the harness and the fake provider.
//! Each effect is queued by a real command, claimed, and run once the thread is as the case says.

use kiln_domain::{ProviderInput, TurnOutcome, TurnStarted};
use kiln_protocol::ids::{self, RunId};
use kiln_protocol::orchestration::RunStatus;
use kiln_store::EffectRecord;
use serde_json::json;

use crate::effects::EffectHandler;
use crate::orchestrator::EventMapper;
use crate::session_harness::SessionHarness;
use crate::session_harness::fake_provider::{Step, TurnCtx, approval_then_reply, hold_at};

const STEER_GONE: &str = "The provider session is gone, so the message cannot be delivered.";
const ANSWER_GONE: &str = "The provider session is gone, so the request cannot be answered.";

/// Takes the next effect of `effect_type`, running whatever is due before it except turn starts:
/// each test starts its turns itself.
async fn claim(harness: &SessionHarness, effect_type: &str) -> EffectRecord {
    while let Some(record) = harness.claim() {
        if record.effect_type == effect_type {
            return record;
        }
        if record.effect_type != "provider-turn.start" {
            harness.effects.run(&record).await.unwrap();
        }
        harness
            .orchestrator
            .store()
            .succeed_effect(&record)
            .unwrap();
    }
    panic!("no {effect_type} effect is due");
}

/// Records a turn as started with no session behind it: what a restart leaves.
async fn started_without_a_session(harness: &SessionHarness, thread_id: &str, run_id: &RunId) {
    harness.settle().await;
    let input = ProviderInput::TurnStarted(TurnStarted {
        run_id: run_id.clone(),
        provider_turn_id: ids::provider_turn(&"claudeAgent".into(), run_id.as_str()),
        native_turn_ref: None,
        native_thread_ref: None,
        provider_session: None,
    });
    let thread_id = thread_id.into();
    harness
        .orchestrator
        .ingest(&thread_id, input)
        .await
        .unwrap();
}

async fn end_run(harness: &SessionHarness, thread_id: &str, run_id: &RunId) {
    let input = ProviderInput::TurnCompleted {
        run_id: run_id.clone(),
        outcome: TurnOutcome::Failed(crate::orchestrator::failure("over")),
    };
    let thread_id = thread_id.into();
    harness
        .orchestrator
        .ingest(&thread_id, input)
        .await
        .unwrap();
}

/// A thread whose turn runs on a live session until the gate `go` is released.
async fn running_turn(harness: &SessionHarness, thread_id: &str) -> RunId {
    harness.create_thread(thread_id).await;
    harness.fake.script(|ctx| hold_at(ctx, "go", "done"));
    let run_id = harness.send(thread_id, "first").await;
    harness.run_effects().await;
    harness
        .wait_for_run(thread_id, &run_id, RunStatus::Running)
        .await;
    run_id
}

/// A thread whose turn is recorded as running, with no live session.
async fn orphaned_turn(harness: &SessionHarness, thread_id: &str) -> RunId {
    harness.create_thread(thread_id).await;
    let run_id = harness.send(thread_id, "first").await;
    started_without_a_session(harness, thread_id, &run_id).await;
    run_id
}

/// A thread with a finished turn and a second one that is running but that the live session
/// does not own.
async fn turn_of_no_session(harness: &SessionHarness, thread_id: &str) -> RunId {
    harness.create_thread(thread_id).await;
    let first = harness.send(thread_id, "first").await;
    harness.run_effects().await;
    harness
        .wait_for_run(thread_id, &first, RunStatus::Completed)
        .await;
    harness.settle().await;
    let second = harness.send(thread_id, "second").await;
    started_without_a_session(harness, thread_id, &second).await;
    second
}

async fn interrupt(harness: &SessionHarness, thread_id: &str, run_id: &RunId) -> EffectRecord {
    harness
        .dispatch(json!({
            "type": "run.interrupt", "commandId": harness.command_id(),
            "threadId": thread_id, "runId": run_id,
        }))
        .await;
    claim(harness, "provider-turn.interrupt").await
}

/// Queues a steer of `run_id`; `change` alters the steering message before it is sent.
async fn steer(harness: &SessionHarness, thread_id: &str, run_id: &RunId) -> EffectRecord {
    let mut message = harness.message(thread_id, "and this");
    message["dispatchMode"] = json!({"type": "steer_active", "targetRunId": run_id});
    harness.dispatch(message).await;
    claim(harness, "provider-turn.steer").await
}

/// The effect as it stands once its thread is gone from the store: a deleted thread, to the
/// handler, is one with no projection (`thread.delete` alone keeps it).
fn of_a_deleted_thread(mut effect: EffectRecord) -> EffectRecord {
    effect.thread_id = "thread-gone".into();
    effect
}

async fn status(harness: &SessionHarness, thread_id: &str, run_id: &RunId) -> RunStatus {
    let projection = harness.projection(thread_id).await;
    let run = projection.runs.iter().find(|run| &run.id == run_id);
    run.unwrap().status
}

#[tokio::test]
async fn an_interrupt_with_no_session_ends_the_open_run_as_interrupted() {
    let harness = SessionHarness::new().await;
    let run_id = orphaned_turn(&harness, "t-1").await;
    let effect = interrupt(&harness, "t-1", &run_id).await;

    harness.effects.run(&effect).await.unwrap();

    assert_eq!(
        status(&harness, "t-1", &run_id).await,
        RunStatus::Interrupted
    );
}

#[tokio::test]
async fn an_interrupt_with_no_session_leaves_a_finished_run_alone() {
    let harness = SessionHarness::new().await;
    let run_id = orphaned_turn(&harness, "t-1").await;
    let effect = interrupt(&harness, "t-1", &run_id).await;
    end_run(&harness, "t-1", &run_id).await;

    harness.effects.run(&effect).await.unwrap();

    assert_eq!(status(&harness, "t-1", &run_id).await, RunStatus::Failed);
}

#[tokio::test]
async fn an_interrupt_of_a_turn_the_session_does_not_own_does_nothing() {
    let harness = SessionHarness::new().await;
    let run_id = turn_of_no_session(&harness, "t-1").await;
    let effect = interrupt(&harness, "t-1", &run_id).await;

    harness.effects.run(&effect).await.unwrap();

    assert!(harness.fake.interrupts().is_empty());
    assert_eq!(status(&harness, "t-1", &run_id).await, RunStatus::Running);
}

#[tokio::test]
async fn an_interrupt_for_a_deleted_thread_does_nothing() {
    let harness = SessionHarness::new().await;
    let run_id = orphaned_turn(&harness, "t-1").await;
    let effect = interrupt(&harness, "t-1", &run_id).await;
    harness
        .effects
        .run(&of_a_deleted_thread(effect))
        .await
        .unwrap();

    assert!(harness.fake.interrupts().is_empty());
}

#[tokio::test]
async fn a_steer_with_no_session_is_retried_while_its_run_is_open() {
    let harness = SessionHarness::new().await;
    let run_id = orphaned_turn(&harness, "t-1").await;
    let effect = steer(&harness, "t-1", &run_id).await;

    let error = harness.effects.run(&effect).await.unwrap_err();

    assert_eq!(error, STEER_GONE);
}

#[tokio::test]
async fn a_steer_the_session_does_not_own_is_retried_while_its_run_is_open() {
    let harness = SessionHarness::new().await;
    let run_id = turn_of_no_session(&harness, "t-1").await;
    let effect = steer(&harness, "t-1", &run_id).await;

    let error = harness.effects.run(&effect).await.unwrap_err();

    assert_eq!(error, STEER_GONE);
    assert!(harness.fake.steers().is_empty());
}

#[tokio::test]
async fn a_steer_of_a_finished_turn_succeeds_without_its_message() {
    let harness = SessionHarness::new().await;
    let run_id = running_turn(&harness, "t-1").await;
    let mut effect = steer(&harness, "t-1", &run_id).await;
    harness.fake.release("go");
    harness
        .wait_for_run("t-1", &run_id, RunStatus::Completed)
        .await;
    effect.payload["messageId"] = json!("message-missing");

    harness.effects.run(&effect).await.unwrap();

    assert!(harness.fake.steers().is_empty());
}

/// Queues a steer with an attached file, then loses the file.
async fn steer_with_a_lost_attachment(
    harness: &SessionHarness,
    thread_id: &str,
    run_id: &RunId,
) -> EffectRecord {
    let dir = harness.orchestrator.inner.attachments.dir().to_path_buf();
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("notes.txt");
    std::fs::write(&file, "n").unwrap();
    let mut message = harness.message(thread_id, "and this");
    message["dispatchMode"] = json!({"type": "steer_active", "targetRunId": run_id});
    message["attachments"] = json!([{
        "type": "file", "id": "notes", "name": "notes.txt",
        "mimeType": "text/plain", "sizeBytes": 1,
    }]);
    harness.dispatch(message).await;
    let effect = claim(harness, "provider-turn.steer").await;
    std::fs::remove_file(file).unwrap();
    effect
}

#[tokio::test]
async fn a_steer_of_a_finished_turn_succeeds_without_its_attachment() {
    let harness = SessionHarness::new().await;
    let run_id = running_turn(&harness, "t-1").await;
    let effect = steer_with_a_lost_attachment(&harness, "t-1", &run_id).await;
    harness.fake.release("go");
    harness
        .wait_for_run("t-1", &run_id, RunStatus::Completed)
        .await;

    harness.effects.run(&effect).await.unwrap();

    assert!(harness.fake.steers().is_empty());
}

#[tokio::test]
async fn a_steer_of_a_live_turn_needs_its_message_and_attachment() {
    let harness = SessionHarness::new().await;
    let run_id = running_turn(&harness, "t-1").await;
    let mut effect = steer_with_a_lost_attachment(&harness, "t-1", &run_id).await;

    let error = harness.effects.run(&effect).await.unwrap_err();
    assert_eq!(error, "Attachment 'notes.txt' is no longer available.");

    effect.payload["messageId"] = json!("message-missing");
    let error = harness.effects.run(&effect).await.unwrap_err();
    assert_eq!(error, "The steering message is missing.");
    assert!(harness.fake.steers().is_empty());
}

#[tokio::test]
async fn a_steer_for_a_deleted_thread_does_nothing() {
    let harness = SessionHarness::new().await;
    let run_id = running_turn(&harness, "t-1").await;
    let effect = steer(&harness, "t-1", &run_id).await;
    harness
        .effects
        .run(&of_a_deleted_thread(effect))
        .await
        .unwrap();

    assert!(harness.fake.steers().is_empty());
}

/// The command that accepts the thread's pending request, and the effect it queues.
async fn accept(harness: &SessionHarness, thread_id: &str) -> EffectRecord {
    let projection = harness
        .wait_for(thread_id, |p| !p.runtime_requests.is_empty())
        .await;
    harness
        .dispatch(json!({
            "type": "runtime-request.respond", "commandId": harness.command_id(),
            "threadId": thread_id, "requestId": projection.runtime_requests[0].id,
            "decision": "accept",
        }))
        .await;
    claim(harness, "runtime-request.respond").await
}

/// A thread waiting on an approval with no live session: the request's events are mapped and
/// ingested as the pump does, for a turn recorded without a session.
async fn orphaned_request(harness: &SessionHarness, thread_id: &str) -> (RunId, EffectRecord) {
    let run_id = orphaned_turn(harness, thread_id).await;
    let provider_turn_id = ids::provider_turn(&"claudeAgent".into(), run_id.as_str());
    let mut mapper = EventMapper::new(
        thread_id.into(),
        "claudeAgent".into(),
        "session-gone".into(),
    );
    mapper.register_turn(provider_turn_id.as_str(), run_id.clone());
    let ctx = TurnCtx {
        provider_turn_id: provider_turn_id.to_string(),
        native_thread_id: "native".into(),
        text: String::new(),
        attachments: Vec::new(),
        cwd: harness.workspace().to_path_buf(),
        wake: false,
    };
    for step in approval_then_reply(&ctx, "request-1", "done") {
        // Up to where the script waits for the answer.
        let Step::Emit(event) = step else { break };
        let (target, inputs) = mapper.map_routed(event, harness.orchestrator.now());
        for input in inputs {
            harness.orchestrator.ingest(&target, input).await.unwrap();
        }
    }
    let effect = accept(harness, thread_id).await;
    (run_id, effect)
}

#[tokio::test]
async fn an_answer_with_no_session_is_retried_while_the_request_can_be_answered() {
    let harness = SessionHarness::new().await;
    let (_, effect) = orphaned_request(&harness, "t-1").await;

    let error = harness.effects.run(&effect).await.unwrap_err();

    assert_eq!(error, ANSWER_GONE);
}

#[tokio::test]
async fn an_answer_for_a_finished_run_does_nothing() {
    let harness = SessionHarness::new().await;
    let (run_id, effect) = orphaned_request(&harness, "t-1").await;
    end_run(&harness, "t-1", &run_id).await;

    harness.effects.run(&effect).await.unwrap();

    assert!(harness.fake.responses().is_empty());
}

#[tokio::test]
async fn an_answer_for_a_deleted_thread_does_nothing() {
    let harness = SessionHarness::new().await;
    let (_, effect) = orphaned_request(&harness, "t-1").await;
    harness
        .effects
        .run(&of_a_deleted_thread(effect))
        .await
        .unwrap();

    assert!(harness.fake.responses().is_empty());
}
