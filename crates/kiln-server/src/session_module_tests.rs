//! The session module's interface, called directly over the fake provider: no effect handler, no
//! HTTP server and no effect worker. Each test asserts on what the fake received and on the
//! thread's projection.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use kiln_protocol::ids::{ProviderSessionId, ProviderTurnId, RunId, ThreadId};
use kiln_protocol::orchestration::{
    CreationSource, ProviderSessionStatus, RunStatus, ThreadProjection,
};
use kiln_providers::background::{
    BackgroundKind, BackgroundTask, NoticeOutcome, NoticeSource, WakeNotice,
};
use kiln_providers::error::ProviderError;
use kiln_providers::events::{CodexSubagent, ItemStatus, ProviderEvent};
use kiln_providers::models::{ModelSelection, OptionValue};
use kiln_providers::provider::{NativeThread, RuntimeRequestResponse, TurnMessage};
use serde_json::{Value, json};

use crate::session_harness::SessionHarness;
use crate::session_harness::fake_provider::{Step, approval_then_reply, hold_at, reply};
use crate::sessions::{
    SessionError, Turn, await_background_tasks, detach_session, end_all_sessions, end_session,
    interrupt_turn, mcp_sign_in_complete, mcp_sign_in_start, respond_to_request, run_turn,
    steer_turn,
};

/// Asks the module to run `run_id`, as the effect handler does for a run that is starting.
pub(crate) async fn request(
    harness: &SessionHarness,
    thread_id: &str,
    run_id: &RunId,
    cwd: &Path,
    wake: bool,
    baseline: impl Future<Output = ()> + Send,
) -> Result<(), String> {
    let projection = harness.projection(thread_id).await;
    request_of(harness, &projection, run_id, cwd, wake, baseline).await
}

/// [`request`] with the thread as the test says it stands.
async fn request_of(
    harness: &SessionHarness,
    projection: &ThreadProjection,
    run_id: &RunId,
    cwd: &Path,
    wake: bool,
    baseline: impl Future<Output = ()> + Send,
) -> Result<(), String> {
    let run = projection.runs.iter().find(|r| &r.id == run_id).unwrap();
    assert_eq!(run.status, RunStatus::Starting);
    let message = projection
        .messages
        .iter()
        .find(|m| m.id == run.user_message_id)
        .unwrap();
    let turn = Turn {
        fork: None,
        projection,
        run,
        cwd,
        message: TurnMessage {
            message_id: message.id.to_string(),
            text: message.text.clone(),
            attachments: Vec::new(),
        },
        attachments: &message.attachments,
        wake,
    };
    run_turn(&harness.orchestrator, turn, baseline).await
}

/// Runs a turn to its end and settles what it queued.
pub(crate) async fn finish(
    harness: &SessionHarness,
    thread_id: &str,
    run_id: &RunId,
) -> ThreadProjection {
    finish_in(harness, thread_id, run_id, harness.workspace()).await
}

async fn finish_in(
    harness: &SessionHarness,
    thread_id: &str,
    run_id: &RunId,
    cwd: &Path,
) -> ThreadProjection {
    request(harness, thread_id, run_id, cwd, false, async {})
        .await
        .unwrap();
    let projection = harness
        .wait_for_run(thread_id, run_id, RunStatus::Completed)
        .await;
    harness.settle().await;
    projection
}

/// A thread with one finished turn, so with a live session.
pub(crate) async fn thread_with_session(harness: &SessionHarness, thread_id: &str) {
    harness.create_thread(thread_id).await;
    let run_id = harness.send(thread_id, "first").await;
    finish(harness, thread_id, &run_id).await;
}

async fn send_with(
    harness: &SessionHarness,
    thread_id: &str,
    text: &str,
    selection: Value,
) -> RunId {
    let mut message = harness.message(thread_id, text);
    message["modelSelection"] = selection;
    harness.start(message).await
}

fn other_model() -> Value {
    json!({"instanceId": "claudeAgent", "model": "other-model",
        "options": [{"id": "effort", "value": "high"}]})
}

fn wanted() -> ModelSelection {
    ModelSelection::new("other-model").with_option("effort", OptionValue::Text("high".into()))
}

fn resumed(native: &NativeThread) -> bool {
    matches!(native, NativeThread::Resume(_))
}

#[tokio::test]
async fn a_second_turn_uses_the_open_session() {
    let harness = SessionHarness::new().await;
    thread_with_session(&harness, "t-1").await;

    let second = harness.send("t-1", "second").await;
    finish(&harness, "t-1", &second).await;

    assert_eq!(harness.fake.opened().len(), 1);
    assert_eq!(harness.fake.turns().len(), 2);
    assert!(harness.fake.applied().is_empty());
}

#[tokio::test]
async fn a_changed_working_directory_ends_the_session_and_resumes_in_another() {
    let harness = SessionHarness::new().await;
    thread_with_session(&harness, "t-1").await;
    let elsewhere = tempfile::tempdir().unwrap();

    let second = harness.send("t-1", "second").await;
    finish_in(&harness, "t-1", &second, elsewhere.path()).await;

    let opened = harness.fake.opened();
    assert_eq!(opened.len(), 2);
    assert_eq!(opened[1].cwd, elsewhere.path());
    assert!(resumed(&opened[1].native_thread));
    assert_eq!(opened[1].native_thread.id(), opened[0].native_thread.id());
    assert!(opened[1].append_system_prompt.is_none());
    assert_eq!(harness.fake.closed_sessions(), [0]);
}

#[tokio::test]
async fn a_changed_instance_ends_the_session_and_opens_another() {
    let harness = SessionHarness::new().await;
    thread_with_session(&harness, "t-1").await;

    // The switch queued a detach as well, but the turn gets there first.
    let selection = json!({"instanceId": "codex", "model": "fake-model"});
    let second = send_with(&harness, "t-1", "second", selection).await;
    let projection = finish(&harness, "t-1", &second).await;

    assert_eq!(harness.fake.opened().len(), 2);
    assert_eq!(harness.fake.closed_sessions(), [0]);
    assert_eq!(harness.fake.opened()[1].resume_session_at, None);
    // Only the new provider's session is on record.
    let instances: Vec<&str> = projection
        .provider_sessions
        .iter()
        .map(|session| session.provider_instance_id.as_str())
        .collect();
    assert_eq!(instances, ["codex"]);
}

#[tokio::test]
async fn claude_resumes_at_the_conversation_head() {
    let harness = SessionHarness::new().await;
    thread_with_session(&harness, "t-1").await;
    let elsewhere = tempfile::tempdir().unwrap();

    let second = harness.send("t-1", "second").await;
    finish_in(&harness, "t-1", &second, elsewhere.path()).await;

    let head = format!("cursor:{}", harness.fake.turns()[0].provider_turn_id);
    let opened = harness.fake.opened();
    assert_eq!(opened[0].resume_session_at, None);
    assert_eq!(opened[1].resume_session_at, Some(head));
}

#[tokio::test]
async fn a_model_change_the_session_takes_keeps_it() {
    let harness = SessionHarness::new().await;
    thread_with_session(&harness, "t-1").await;

    let second = send_with(&harness, "t-1", "second", other_model()).await;
    finish(&harness, "t-1", &second).await;

    assert_eq!(harness.fake.opened().len(), 1);
    assert_eq!(harness.fake.applied(), [(1, wanted())]);
}

#[tokio::test]
async fn an_unsupported_model_change_reopens_an_idle_session() {
    let harness = SessionHarness::new().await;
    thread_with_session(&harness, "t-1").await;
    harness.fake.fix_selection();

    let second = send_with(&harness, "t-1", "second", other_model()).await;
    finish(&harness, "t-1", &second).await;

    let opened = harness.fake.opened();
    assert_eq!(opened.len(), 2);
    assert_eq!(opened[1].model_selection, wanted());
    assert!(resumed(&opened[1].native_thread));
    assert_eq!(harness.fake.closed_sessions(), [0]);
}

#[tokio::test]
async fn an_unsupported_model_change_keeps_a_session_with_background_work() {
    let harness = SessionHarness::new().await;
    harness.create_thread("t-1").await;
    harness.fake.script(|ctx| {
        let mut steps = vec![Step::Emit(ProviderEvent::BackgroundTasksUpdated {
            tasks: vec![BackgroundTask {
                task_id: "shell-1".into(),
                kind: BackgroundKind::Command,
                description: None,
                tool_use_id: None,
                awaited: false,
            }],
        })];
        steps.extend(reply(ctx, "started it"));
        steps
    });
    let first = harness.send("t-1", "first").await;
    finish(&harness, "t-1", &first).await;
    harness
        .wait_for("t-1", |p| {
            p.provider_threads.iter().any(|thread| {
                thread
                    .pending_background_tasks
                    .as_ref()
                    .is_some_and(|tasks| !tasks.is_empty())
            })
        })
        .await;
    harness.fake.fix_options();

    let second = send_with(&harness, "t-1", "second", other_model()).await;
    finish(&harness, "t-1", &second).await;

    assert_eq!(harness.fake.opened().len(), 1);
    assert!(harness.fake.closed_sessions().is_empty());
    // The options stay; the model alone is taken.
    assert_eq!(
        harness.fake.applied(),
        [(1, ModelSelection::new("other-model"))]
    );

    // A session that takes neither keeps both, and the turn still runs.
    harness.fake.fix_selection();
    let selection = json!({"instanceId": "claudeAgent", "model": "third-model"});
    let third = send_with(&harness, "t-1", "third", selection).await;
    finish(&harness, "t-1", &third).await;

    assert_eq!(harness.fake.opened().len(), 1);
    assert_eq!(harness.fake.applied().len(), 1);
    assert_eq!(harness.fake.turns().len(), 3);
}

#[tokio::test]
async fn a_model_change_that_fails_otherwise_reopens_the_session() {
    let harness = SessionHarness::new().await;
    thread_with_session(&harness, "t-1").await;
    harness.fake.fail_apply_with("half applied");

    let second = send_with(&harness, "t-1", "second", other_model()).await;
    finish(&harness, "t-1", &second).await;

    assert_eq!(harness.fake.opened().len(), 2);
    assert_eq!(harness.fake.opened()[1].model_selection, wanted());
    assert_eq!(harness.fake.closed_sessions(), [0]);
}

#[tokio::test]
async fn a_wake_turn_with_another_selection_leaves_the_session_as_it_is() {
    let harness = SessionHarness::new().await;
    thread_with_session(&harness, "t-1").await;

    let second = send_with(&harness, "t-1", "woke", other_model()).await;
    request(&harness, "t-1", &second, harness.workspace(), true, async {
    })
    .await
    .unwrap();
    harness
        .wait_for_run("t-1", &second, RunStatus::Completed)
        .await;

    assert_eq!(harness.fake.opened().len(), 1);
    assert!(harness.fake.applied().is_empty());
    assert!(harness.fake.turns()[1].wake);
}

/// Runs a turn whose script ends with `event`, and returns the message the wake queued.
async fn wake_message(event: ProviderEvent) -> (CreationSource, Value, String) {
    let harness = SessionHarness::new().await;
    harness.create_thread("t-1").await;
    harness.fake.script(move |ctx| {
        let mut steps = reply(ctx, "started it");
        steps.push(Step::Emit(event.clone()));
        steps
    });
    let first = harness.send("t-1", "start it").await;
    request(&harness, "t-1", &first, harness.workspace(), false, async {
    })
    .await
    .unwrap();
    let projection = harness.wait_for("t-1", |p| p.runs.len() == 2).await;
    let message = projection
        .messages
        .iter()
        .find(|m| m.id == projection.runs[1].user_message_id)
        .unwrap();
    (
        message.creation_source,
        serde_json::to_value(&message.notification).unwrap(),
        message.text.clone(),
    )
}

#[tokio::test]
async fn a_provider_wake_queues_a_message_of_the_providers_own() {
    let (source, notification, text) = wake_message(ProviderEvent::WakeRequested {
        notice: WakeNotice {
            source: NoticeSource {
                kind: BackgroundKind::Command,
            },
            outcome: NoticeOutcome::Completed,
            summary: "The command finished".into(),
        },
        detail: None,
    })
    .await;

    assert_eq!(source, CreationSource::Provider);
    assert!(!notification.is_null());
    assert_eq!(text, "Background task completed.");
}

#[tokio::test]
async fn a_finished_codex_subagent_queues_a_message_of_the_servers() {
    let (source, notification, text) = wake_message(ProviderEvent::CodexSubagentWake {
        subagent: Box::new(CodexSubagent {
            native_thread_id: "child".into(),
            parent_native_thread_id: None,
            parent_provider_turn_id: "turn".into(),
            native_item_id: "item".into(),
            spawn_item_id: "spawn".into(),
            title: Some("Look around".into()),
            prompt: "look".into(),
            model: None,
            effort: None,
            status: ItemStatus::Completed,
            progress: None,
            result: Some("Found it".into()),
            ordinal: 0,
            turn_ordinal: 0,
            turn: None,
            turn_token_usage: None,
        }),
    })
    .await;

    assert_eq!(source, CreationSource::Server);
    assert!(!notification.is_null());
    assert_eq!(text, "Subagent completed: Look around\n\nResult:\nFound it");
}

fn session_gone_notices(projection: &ThreadProjection) -> usize {
    serde_json::to_value(&projection.turn_items)
        .unwrap()
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| {
            item["id"]
                .as_str()
                .is_some_and(|id| id.starts_with("import:session-gone:"))
        })
        .count()
}

#[tokio::test]
async fn an_imported_session_with_no_transcript_starts_anew_and_says_so_once() {
    let harness = SessionHarness::new().await;
    let thread = "import:claudeAgent:session-module-test-gone";
    thread_with_session(&harness, thread).await;
    // As after a server restart: no live session, and no transcript on this computer.
    harness.fake.end_session(0);
    harness
        .wait_for(thread, |p| {
            p.provider_sessions[0].status == ProviderSessionStatus::Stopped
        })
        .await;

    let second = harness.send(thread, "second").await;
    let projection = finish(&harness, thread, &second).await;

    let opened = harness.fake.opened();
    assert_eq!(opened.len(), 2);
    assert!(!resumed(&opened[1].native_thread));
    let preamble = opened[1].append_system_prompt.as_deref().unwrap();
    assert!(preamble.contains("first"), "{preamble}");
    assert_eq!(session_gone_notices(&projection), 1);
}

#[tokio::test]
async fn a_failed_open_leaves_the_turn_unstarted_and_can_be_retried() {
    let harness = SessionHarness::new().await;
    harness.create_thread("t-1").await;
    let run_id = harness.send("t-1", "hello").await;
    harness.fake.fail_open_with("no such binary");
    let baseline = AtomicBool::new(false);

    let error = request(
        &harness,
        "t-1",
        &run_id,
        harness.workspace(),
        false,
        async {
            baseline.store(true, Ordering::SeqCst);
        },
    )
    .await
    .unwrap_err();

    assert!(error.contains("no such binary"), "{error}");
    assert!(!baseline.load(Ordering::SeqCst));
    assert!(harness.fake.turns().is_empty());
    let projection = harness.projection("t-1").await;
    assert_eq!(projection.runs[0].status, RunStatus::Starting);
    assert!(projection.provider_sessions.is_empty());

    finish(&harness, "t-1", &run_id).await;
    assert_eq!(harness.fake.opened().len(), 1);
    assert_eq!(harness.fake.turns().len(), 1);
}

#[tokio::test]
async fn a_failed_reopen_leaves_no_live_session() {
    let harness = SessionHarness::new().await;
    thread_with_session(&harness, "t-1").await;
    let elsewhere = tempfile::tempdir().unwrap();
    let second = harness.send("t-1", "second").await;
    harness.fake.fail_open_with("no such binary");

    request(&harness, "t-1", &second, elsewhere.path(), false, async {})
        .await
        .unwrap_err();

    assert_eq!(harness.fake.closed_sessions(), [0]);
    let projection = harness.projection("t-1").await;
    assert_eq!(
        projection.provider_sessions[0].status,
        ProviderSessionStatus::Stopped
    );
    // The first session matches this directory: were it still live, nothing would be opened.
    finish(&harness, "t-1", &second).await;
    assert_eq!(harness.fake.opened().len(), 2);
}

#[tokio::test]
async fn the_baseline_step_runs_between_the_open_and_the_turn_starting() {
    let harness = SessionHarness::new().await;
    harness.create_thread("t-1").await;
    harness.fake.script(|ctx| hold_at(ctx, "go", "done"));
    let run_id = harness.send("t-1", "hello").await;
    let ran = AtomicBool::new(false);

    request(
        &harness,
        "t-1",
        &run_id,
        harness.workspace(),
        false,
        async {
            assert_eq!(harness.fake.opened().len(), 1);
            assert!(harness.fake.turns().is_empty());
            let projection = harness.projection("t-1").await;
            assert_eq!(projection.runs[0].status, RunStatus::Starting);
            assert!(projection.provider_turns.is_empty());
            ran.store(true, Ordering::SeqCst);
        },
    )
    .await
    .unwrap();

    assert!(ran.load(Ordering::SeqCst));
    let projection = harness.projection("t-1").await;
    assert_eq!(projection.runs[0].status, RunStatus::Running);
    assert_eq!(
        projection.provider_sessions[0].status,
        ProviderSessionStatus::Running
    );
    harness.fake.release("go");
}

#[tokio::test]
async fn a_refused_prompt_fails_the_run_and_the_request_succeeds() {
    let harness = SessionHarness::new().await;
    harness.create_thread("t-1").await;
    let run_id = harness.send("t-1", "hello").await;
    harness.fake.fail_start_with("prompt refused");

    request(
        &harness,
        "t-1",
        &run_id,
        harness.workspace(),
        false,
        async {},
    )
    .await
    .unwrap();

    harness
        .wait_for_run("t-1", &run_id, RunStatus::Failed)
        .await;
}

#[tokio::test]
async fn opening_again_invalidates_the_threads_previous_mcp_token() {
    let harness = SessionHarness::new().await;
    thread_with_session(&harness, "t-1").await;
    let elsewhere = tempfile::tempdir().unwrap();
    let token = |session: usize| {
        let mcp = harness.fake.opened()[session].mcp.clone().unwrap();
        let header = mcp.authorization_header;
        header.strip_prefix("Bearer ").unwrap().to_owned()
    };
    let tokens = harness.orchestrator.mcp_tokens();
    assert!(tokens.resolve(&token(0)).is_some());

    let second = harness.send("t-1", "second").await;
    finish_in(&harness, "t-1", &second, elsewhere.path()).await;

    assert!(tokens.resolve(&token(0)).is_none());
    assert!(tokens.resolve(&token(1)).is_some());
}

fn steering() -> TurnMessage {
    TurnMessage {
        message_id: "steering".into(),
        text: "and this".into(),
        attachments: Vec::new(),
    }
}

/// Steers `turn`, recording whether the module asked for the message.
async fn steer(
    harness: &SessionHarness,
    turn: &ProviderTurnId,
    asked: &AtomicBool,
) -> Result<(), SessionError> {
    let thread_id = ThreadId::from("t-1");
    steer_turn(&harness.orchestrator, &thread_id, turn, || {
        asked.store(true, Ordering::SeqCst);
        Ok(steering())
    })
    .await
}

async fn interrupt(harness: &SessionHarness, turn: &ProviderTurnId) -> Result<(), SessionError> {
    let thread_id = ThreadId::from("t-1");
    interrupt_turn(&harness.orchestrator, &thread_id, turn).await
}

fn provider_turn(harness: &SessionHarness, turn: usize) -> ProviderTurnId {
    harness.fake.turns()[turn].provider_turn_id.as_str().into()
}

#[tokio::test]
async fn steer_and_interrupt_say_there_is_no_session() {
    let harness = SessionHarness::new().await;
    harness.create_thread("t-1").await;
    let turn = ProviderTurnId::from("turn");
    let asked = AtomicBool::new(false);

    let steered = steer(&harness, &turn, &asked).await;
    let interrupted = interrupt(&harness, &turn).await;

    assert!(matches!(steered, Err(SessionError::NoSession)));
    assert!(matches!(interrupted, Err(SessionError::NoSession)));
    assert!(!asked.load(Ordering::SeqCst));
}

#[tokio::test]
async fn steer_and_interrupt_say_the_turn_is_over() {
    let harness = SessionHarness::new().await;
    thread_with_session(&harness, "t-1").await;
    let turn = provider_turn(&harness, 0);
    let asked = AtomicBool::new(false);

    let steered = steer(&harness, &turn, &asked).await;
    let interrupted = interrupt(&harness, &turn).await;

    assert!(matches!(steered, Err(SessionError::TurnOver)));
    assert!(matches!(interrupted, Err(SessionError::TurnOver)));
    assert!(!asked.load(Ordering::SeqCst));
    assert!(harness.fake.steers().is_empty());
    assert!(harness.fake.interrupts().is_empty());
}

#[tokio::test]
async fn steer_and_interrupt_reach_a_live_turn() {
    let harness = SessionHarness::new().await;
    harness.create_thread("t-1").await;
    harness.fake.script(|ctx| hold_at(ctx, "go", "done"));
    let run_id = harness.send("t-1", "hello").await;
    request(
        &harness,
        "t-1",
        &run_id,
        harness.workspace(),
        false,
        async {},
    )
    .await
    .unwrap();
    let turn = provider_turn(&harness, 0);
    let asked = AtomicBool::new(false);

    steer(&harness, &turn, &asked).await.unwrap();
    interrupt(&harness, &turn).await.unwrap();

    assert_eq!(
        harness.fake.steers(),
        [(turn.to_string(), "and this".to_owned())]
    );
    assert_eq!(harness.fake.interrupts(), [turn.to_string()]);
    harness
        .wait_for_run("t-1", &run_id, RunStatus::Interrupted)
        .await;
}

fn accept(request_id: &str) -> RuntimeRequestResponse {
    RuntimeRequestResponse {
        request_id: request_id.into(),
        decision: None,
        feedback: Some("go on".into()),
        answers: None,
    }
}

#[tokio::test]
async fn an_answer_reaches_the_session() {
    let harness = SessionHarness::new().await;
    harness.create_thread("t-1").await;
    harness
        .fake
        .script(|ctx| approval_then_reply(ctx, "request-1", "done"));
    let run_id = harness.send("t-1", "hello").await;
    request(
        &harness,
        "t-1",
        &run_id,
        harness.workspace(),
        false,
        async {},
    )
    .await
    .unwrap();

    respond_to_request(&harness.orchestrator, &"t-1".into(), accept("request-1"))
        .await
        .unwrap();

    assert_eq!(harness.fake.responses()[0].request_id, "request-1");
    harness
        .wait_for_run("t-1", &run_id, RunStatus::Completed)
        .await;
}

#[tokio::test]
async fn an_answer_with_no_session_says_so() {
    let harness = SessionHarness::new().await;
    harness.create_thread("t-1").await;

    let answered =
        respond_to_request(&harness.orchestrator, &"t-1".into(), accept("request-1")).await;

    assert!(matches!(answered, Err(SessionError::NoSession)));
    assert!(harness.fake.responses().is_empty());
}

#[tokio::test]
async fn awaiting_background_tasks_reaches_the_live_session() {
    let harness = SessionHarness::new().await;
    harness.create_thread("t-1").await;
    let thread_id = ThreadId::from("t-1");
    let tasks = vec!["shell-1".to_owned(), "other".to_owned()];
    harness.fake.set_background(&["shell-1"]);

    let without =
        await_background_tasks(&harness.orchestrator, &thread_id, tasks.clone(), true).await;
    assert!(matches!(without, Err(SessionError::NoSession)));

    let run_id = harness.send("t-1", "first").await;
    finish(&harness, "t-1", &run_id).await;
    let matched = await_background_tasks(&harness.orchestrator, &thread_id, tasks, true)
        .await
        .unwrap();

    assert_eq!(matched, ["shell-1"]);
    harness
        .wait_for("t-1", |p| {
            p.provider_threads.iter().any(|thread| {
                let tasks = thread.pending_background_tasks.as_ref();
                tasks.is_some_and(|tasks| !tasks.is_empty())
            })
        })
        .await;
}

#[tokio::test]
async fn a_sign_in_aimed_at_another_session_is_refused() {
    let harness = SessionHarness::new().await;
    thread_with_session(&harness, "t-1").await;
    let thread_id = ThreadId::from("t-1");
    let projection = harness.projection("t-1").await;
    let live = projection.provider_sessions[0].id.clone();
    let other = ProviderSessionId::from("another-session");
    let orchestrator = &harness.orchestrator;
    let start = |session| mcp_sign_in_start(orchestrator, &thread_id, session, "linear".into());
    let complete = |session| {
        let callback = "http://localhost/?code=1".into();
        mcp_sign_in_complete(orchestrator, &thread_id, session, "linear".into(), callback)
    };

    assert!(matches!(start(&other).await, Err(SessionError::NoSession)));
    assert!(matches!(
        complete(&other).await,
        Err(SessionError::NoSession)
    ));
    // The fake cannot sign in: that it says so is the request having reached it.
    assert!(matches!(
        start(&live).await,
        Err(SessionError::Provider(ProviderError::Unsupported { .. }))
    ));
    assert!(matches!(
        complete(&live).await,
        Err(SessionError::Provider(ProviderError::Unsupported { .. }))
    ));
}

const ENDED_MID_TURN: &str = "The provider session ended before the turn finished.";

/// A thread whose first turn is running, held before its reply, and the thread as it was just
/// before that turn started.
async fn thread_with_open_turn(
    harness: &SessionHarness,
    thread_id: &str,
) -> (RunId, ThreadProjection) {
    harness.create_thread(thread_id).await;
    harness.fake.script(|ctx| hold_at(ctx, "never", "done"));
    let run_id = harness.send(thread_id, "hello").await;
    let starting = harness.projection(thread_id).await;
    request_of(
        harness,
        &starting,
        &run_id,
        harness.workspace(),
        false,
        async {},
    )
    .await
    .unwrap();
    (run_id, starting)
}

/// The thread's session record: its status and last error.
fn record(projection: &ThreadProjection) -> (ProviderSessionStatus, Option<&str>) {
    let session = &projection.provider_sessions[0];
    (session.status, session.last_error.as_deref())
}

const STOPPED: (ProviderSessionStatus, Option<&str>) = (ProviderSessionStatus::Stopped, None);

/// Long enough for a pump that was left running to have failed the runs.
async fn give_a_pump_time() {
    tokio::time::sleep(Duration::from_millis(200)).await;
}

#[tokio::test]
async fn a_replaced_session_is_stopped_and_closed_and_its_run_left_alone() {
    let harness = SessionHarness::new().await;
    let (run_id, starting) = thread_with_open_turn(&harness, "t-1").await;
    let elsewhere = tempfile::tempdir().unwrap();
    harness.fake.hold_closes("closing");
    harness.fake.fail_open_with("no such binary");

    // The new session does not open, so what is recorded is the old one's end.
    let replacing = request_of(
        &harness,
        &starting,
        &run_id,
        elsewhere.path(),
        false,
        async {},
    );
    let (replaced, ()) = tokio::join!(replacing, async {
        give_a_pump_time().await;
        harness.fake.release("closing");
    });

    replaced.unwrap_err();
    assert_eq!(harness.fake.closed_sessions(), [0]);
    let projection = harness.projection("t-1").await;
    assert_eq!(record(&projection), STOPPED);
    assert_eq!(projection.runs[0].status, RunStatus::Running);
}

#[tokio::test]
async fn ending_a_session_for_a_rollback_stops_and_closes_it_and_leaves_its_run_alone() {
    let harness = SessionHarness::new().await;
    let (_, _) = thread_with_open_turn(&harness, "t-1").await;
    harness.fake.hold_closes("closing");
    let thread_id = ThreadId::from("t-1");

    tokio::join!(end_session(&harness.orchestrator, &thread_id), async {
        give_a_pump_time().await;
        harness.fake.release("closing");
    });

    assert_eq!(harness.fake.closed_sessions(), [0]);
    let projection = harness.projection("t-1").await;
    assert_eq!(record(&projection), STOPPED);
    assert_eq!(projection.runs[0].status, RunStatus::Running);
    let answered = respond_to_request(&harness.orchestrator, &thread_id, accept("r")).await;
    assert!(matches!(answered, Err(SessionError::NoSession)));
}

#[tokio::test]
async fn detaching_a_session_closes_it_and_removes_its_record_and_token() {
    let harness = SessionHarness::new().await;
    thread_with_open_turn(&harness, "t-1").await;
    let thread_id = ThreadId::from("t-1");
    let left = harness.projection("t-1").await.provider_sessions[0]
        .id
        .clone();
    let mcp = harness.fake.opened()[0].mcp.clone().unwrap();
    let token = mcp.authorization_header.strip_prefix("Bearer ").unwrap();
    let tokens = harness.orchestrator.mcp_tokens();
    assert!(tokens.resolve(token).is_some());
    harness.fake.hold_closes("closing");

    tokio::join!(
        detach_session(&harness.orchestrator, &thread_id, &left, None),
        async {
            give_a_pump_time().await;
            harness.fake.release("closing");
        }
    );

    assert_eq!(harness.fake.closed_sessions(), [0]);
    assert!(tokens.resolve(token).is_none());
    let projection = harness.projection("t-1").await;
    assert!(projection.provider_sessions.is_empty());
    assert_eq!(projection.runs[0].status, RunStatus::Running);
}

#[tokio::test]
async fn detaching_another_session_spares_the_live_one() {
    let harness = SessionHarness::new().await;
    thread_with_session(&harness, "t-1").await;
    let other = ProviderSessionId::from("another-session");

    detach_session(&harness.orchestrator, &"t-1".into(), &other, None).await;

    assert!(harness.fake.closed_sessions().is_empty());
    let second = harness.send("t-1", "second").await;
    finish(&harness, "t-1", &second).await;
    assert_eq!(harness.fake.opened().len(), 1);
}

#[tokio::test]
async fn ending_a_thread_with_no_session_does_nothing() {
    let harness = SessionHarness::new().await;
    harness.create_thread("t-1").await;

    end_session(&harness.orchestrator, &"t-1".into()).await;

    assert!(harness.fake.closed_sessions().is_empty());
    assert!(harness.projection("t-1").await.provider_sessions.is_empty());
}

#[tokio::test]
async fn shutdown_ends_the_sessions_together_and_leaves_their_runs_alone() {
    let harness = SessionHarness::new().await;
    thread_with_open_turn(&harness, "t-1").await;
    thread_with_session(&harness, "t-2").await;
    harness.fake.hold_closes("closing");

    let mut ending = end_all_sessions(&harness.orchestrator);
    // Both are told to close while neither has finished closing.
    let both = async {
        while harness.fake.closed_sessions().len() < 2 {
            tokio::task::yield_now().await;
        }
    };
    tokio::time::timeout(Duration::from_secs(10), both)
        .await
        .expect("a session waited for another to close");
    give_a_pump_time().await;
    harness.fake.release("closing");
    while let Some(ended) = ending.join_next().await {
        ended.unwrap();
    }

    let open = harness.projection("t-1").await;
    assert_eq!(record(&open), STOPPED);
    assert_eq!(open.runs[0].status, RunStatus::Running);
    assert_eq!(record(&harness.projection("t-2").await), STOPPED);
}

#[tokio::test]
async fn a_provider_that_ends_mid_turn_fails_the_run() {
    let harness = SessionHarness::new().await;
    let (run_id, _) = thread_with_open_turn(&harness, "t-1").await;

    harness.fake.end_session(0);
    let projection = harness
        .wait_for_run("t-1", &run_id, RunStatus::Failed)
        .await;

    assert_eq!(
        record(&projection),
        (ProviderSessionStatus::Error, Some(ENDED_MID_TURN))
    );
    let items = serde_json::to_string(&projection.turn_items).unwrap();
    assert!(items.contains(ENDED_MID_TURN), "{items}");
    // It is already over: nothing closes it.
    assert!(harness.fake.closed_sessions().is_empty());
}

#[tokio::test]
async fn a_provider_that_ends_between_turns_is_recorded_as_stopped() {
    let harness = SessionHarness::new().await;
    thread_with_session(&harness, "t-1").await;

    harness.fake.end_session(0);
    let projection = harness
        .wait_for("t-1", |p| record(p).0 == ProviderSessionStatus::Stopped)
        .await;

    assert_eq!(record(&projection), STOPPED);
    assert_eq!(projection.runs[0].status, RunStatus::Completed);
    assert!(harness.fake.closed_sessions().is_empty());
}

#[tokio::test]
async fn a_session_that_ends_after_it_was_replaced_leaves_its_replacement() {
    let harness = SessionHarness::new().await;
    harness.create_thread("t-1").await;
    let first = harness.send("t-1", "first").await;
    let starting = harness.projection("t-1").await;
    harness.fake.hold_open("opening");

    // Two requests open a session at once: the one that finishes last takes the thread, and the
    // other session is left behind with its pump still running.
    let held = request_of(
        &harness,
        &starting,
        &first,
        harness.workspace(),
        false,
        async {},
    );
    let (held, ()) = tokio::join!(held, async {
        while !harness.fake.open_held() {
            tokio::task::yield_now().await;
        }
        finish(&harness, "t-1", &first).await;
        harness.fake.release("opening");
    });
    // The run had completed by then, so the late request could not start it.
    held.unwrap_err();
    assert_eq!(harness.fake.opened().len(), 2);

    harness.fake.end_session(0);
    harness
        .wait_for("t-1", |p| record(p).0 == ProviderSessionStatus::Stopped)
        .await;

    let second = harness.send("t-1", "second").await;
    finish(&harness, "t-1", &second).await;
    assert_eq!(harness.fake.opened().len(), 2);
}

#[tokio::test]
async fn no_session_is_opened_for_a_terminal_thread() {
    let harness = SessionHarness::new().await;
    harness.create_thread("thread-1").await;
    let run_id = harness.send("thread-1", "hello").await;
    // No message reaches such a thread, so its surface is set behind the run's back.
    harness
        .orchestrator
        .commit(kiln_store::Commit {
            terminal_thread: Some(kiln_store::TerminalThread {
                thread_id: "thread-1".into(),
                native_session_id: Some("session-1".into()),
                first_message: None,
            }),
            ..Default::default()
        })
        .await
        .unwrap();
    let refused = request(
        &harness,
        "thread-1",
        &run_id,
        harness.workspace(),
        false,
        async { panic!("no turn is prepared") },
    )
    .await
    .unwrap_err();
    assert!(refused.contains("runs in the terminal"), "{refused}");
    assert!(harness.fake.opened().is_empty());
}
