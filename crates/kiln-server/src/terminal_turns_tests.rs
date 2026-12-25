//! Turns another program (`claude --resume` in a terminal) adds to a Chat thread's session, at
//! the session module's interface. The transcripts have the shape Claude Code 2.1.358 writes.

use std::io::Write;

use kiln_protocol::ids::RunId;
use kiln_protocol::orchestration::{RunStatus, ThreadProjection};
use kiln_providers::background::{BackgroundKind, BackgroundTask};
use kiln_providers::events::{ProviderEvent, TurnStatus};
use serde_json::{Value, json};

use crate::session_harness::SessionHarness;
use crate::session_harness::fake_provider::{Step, reply, terminal, turn_running};
use crate::session_module_tests::{finish, request, thread_with_session};

const T: &str = "t-1";
const KILN: &str = "sdk-ts";
const TERMINAL: &str = "cli";

/// Writes the transcript of the thread's only native session.
struct Transcript<'a> {
    harness: &'a SessionHarness,
}

impl Transcript<'_> {
    fn append(&self, line: &str) {
        let session = self.harness.fake.opened()[0].native_thread.id().to_owned();
        let path = self.harness.transcript(&session);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut file = std::fs::File::options()
            .create(true)
            .append(true)
            .open(path)
            .unwrap();
        writeln!(file, "{line}").unwrap();
    }

    fn row(&self, by: &str, uuid: &str, parent: Option<&str>, rest: Value) {
        let mut row = json!({
            "uuid": uuid, "parentUuid": parent, "isSidechain": false, "entrypoint": by,
            "timestamp": self.harness.orchestrator.now().to_string(),
        });
        row.as_object_mut()
            .unwrap()
            .extend(rest.as_object().unwrap().clone());
        self.append(&row.to_string());
    }

    fn user(&self, by: &str, uuid: &str, parent: Option<&str>, content: Value) {
        let message = json!({"role": "user", "content": content});
        self.row(
            by,
            uuid,
            parent,
            json!({"type": "user", "message": message}),
        );
    }

    fn assistant(&self, by: &str, uuid: &str, parent: &str, content: Value) {
        let message = json!({"id": format!("msg-{uuid}"), "role": "assistant",
            "model": "claude-haiku", "content": content});
        self.row(
            by,
            uuid,
            Some(parent),
            json!({"type": "assistant", "message": message}),
        );
    }

    /// A prompt, what Claude attaches to it, and the reply, whose uuid is `reply`.
    fn turn(&self, by: &str, parent: Option<&str>, reply: &str) {
        let (prompt, context) = (format!("{reply}-prompt"), format!("{reply}-context"));
        self.user(by, &prompt, parent, json!("Do it"));
        self.row(
            by,
            &context,
            Some(&prompt),
            json!({"type": "attachment", "attachment": {"type": "date"}}),
        );
        self.assistant(by, reply, &context, json!([{"type": "text", "text": "ok"}]));
        self.append(r#"{"type":"last-prompt","sessionId":"s"}"#);
    }
}

/// What the fake says Claude's last message in its `turn`th turn was.
fn head(harness: &SessionHarness, turn: usize) -> String {
    format!("cursor:{}", harness.fake.turns()[turn].provider_turn_id)
}

/// A thread with one finished turn, a live session, and that turn in its transcript.
async fn thread(harness: &SessionHarness) -> (Transcript<'_>, String) {
    thread_with_session(harness, T).await;
    let transcript = Transcript { harness };
    let first = head(harness, 0);
    transcript.turn(KILN, None, &first);
    (transcript, first)
}

async fn turn(harness: &SessionHarness, text: &str) -> ThreadProjection {
    let run_id = harness.send(T, text).await;
    finish(harness, T, &run_id).await
}

/// As after a server restart: no live session.
async fn close_session(harness: &SessionHarness) {
    crate::sessions::end_session(&harness.orchestrator, &T.into()).await;
}

fn notices(projection: &ThreadProjection) -> Vec<String> {
    let items = serde_json::to_value(&projection.turn_items).unwrap();
    let notices = items.as_array().unwrap().iter();
    notices
        .filter(|item| item["type"] == "system_notice")
        .map(|item| item["message"].as_str().unwrap().to_owned())
        .collect()
}

fn resumed_at(harness: &SessionHarness) -> Vec<Option<String>> {
    let opened = harness.fake.opened().into_iter();
    opened.map(|input| input.resume_session_at).collect()
}

const INCLUDED: &str = "Turns added to this conversation outside Kiln, for example in a terminal, were included. They are not shown in this thread.";

#[tokio::test]
async fn an_open_session_is_reopened_at_the_terminals_last_message() {
    let harness = SessionHarness::new().await;
    let (transcript, first) = thread(&harness).await;
    transcript.turn(TERMINAL, Some(&first), "t1");
    transcript.turn(TERMINAL, Some("t1"), "t2");

    let projection = turn(&harness, "second").await;

    assert_eq!(harness.fake.closed_sessions(), [0]);
    assert_eq!(resumed_at(&harness), [None, Some("t2".into())]);
    assert_eq!(harness.fake.turns()[1].text, "second");
    assert_eq!(notices(&projection), [INCLUDED]);

    // Said once: the turns are part of the conversation now.
    transcript.turn(KILN, Some("t2"), &head(&harness, 1));
    let projection = turn(&harness, "third").await;
    assert_eq!(harness.fake.opened().len(), 2);
    assert_eq!(notices(&projection).len(), 1);

    // And said again when it happens again.
    transcript.turn(KILN, Some(&head(&harness, 1)), &head(&harness, 2));
    transcript.turn(TERMINAL, Some(&head(&harness, 2)), "t3");
    let projection = turn(&harness, "fourth").await;
    assert_eq!(resumed_at(&harness)[2..], [Some("t3".into())]);
    assert_eq!(notices(&projection).len(), 2);
}

#[tokio::test]
async fn a_closed_session_opens_at_the_terminals_last_message() {
    let harness = SessionHarness::new().await;
    let (transcript, first) = thread(&harness).await;
    close_session(&harness).await;
    transcript.turn(TERMINAL, Some(&first), "t1");

    let projection = turn(&harness, "second").await;

    assert_eq!(resumed_at(&harness), [None, Some("t1".into())]);
    assert_eq!(notices(&projection), [INCLUDED]);
}

#[tokio::test]
async fn a_transcript_with_nothing_added_changes_nothing() {
    let harness = SessionHarness::new().await;
    let (transcript, first) = thread(&harness).await;
    // Opened in a terminal and left again, after a command that is not a turn.
    let command = "<command-name>/status</command-name>";
    transcript.user(TERMINAL, "c1", Some(&first), json!(command));
    transcript.row(
        TERMINAL,
        "c2",
        Some("c1"),
        json!({"type": "system", "subtype": "away_summary"}),
    );
    // What Kiln's own session writes after its last message is not news either.
    transcript.user(KILN, "k1", Some("c2"), json!("unanswered"));

    let projection = turn(&harness, "second").await;
    assert_eq!(harness.fake.opened().len(), 1);
    assert!(notices(&projection).is_empty());

    close_session(&harness).await;
    let projection = turn(&harness, "third").await;
    assert_eq!(resumed_at(&harness)[1], Some(head(&harness, 1)));
    assert!(notices(&projection).is_empty());
}

#[tokio::test]
async fn unknown_rows_are_ignored() {
    let harness = SessionHarness::new().await;
    let (transcript, first) = thread(&harness).await;
    transcript.append("not json");
    transcript.append(r#"{"type":"user"}"#);
    transcript.append(r#"[1, null]"#);
    transcript.turn(TERMINAL, Some(&first), "t1");
    transcript.append(r#"{"type":"brand-new","uuid":"n1","parentUuid":null}"#);
    transcript.append(r#"{"type":"user","uuid":"s1","parentUuid":null,"isSidechain":true}"#);
    transcript.append(r#"{"type":"assistant","uuid":"half"#);

    turn(&harness, "second").await;

    assert_eq!(resumed_at(&harness), [None, Some("t1".into())]);
}

#[tokio::test]
async fn a_missing_or_unreadable_transcript_resumes_where_kiln_left_off() {
    let harness = SessionHarness::new().await;
    thread_with_session(&harness, T).await;
    turn(&harness, "second").await;
    assert_eq!(harness.fake.opened().len(), 1);

    let session = harness.fake.opened()[0].native_thread.id().to_owned();
    std::fs::create_dir_all(harness.transcript(&session)).unwrap();
    close_session(&harness).await;
    let projection = turn(&harness, "third").await;

    assert_eq!(resumed_at(&harness)[1], Some(head(&harness, 1)));
    assert!(notices(&projection).is_empty());
}

#[tokio::test]
async fn a_forked_transcript_is_followed_by_parent_links() {
    let harness = SessionHarness::new().await;
    let (transcript, first) = thread(&harness).await;
    // Two branches written at the same time: the last message says which is active.
    transcript.user(
        TERMINAL,
        "t1-prompt",
        Some(&first),
        json!("In the terminal"),
    );
    transcript.turn(KILN, Some(&first), "stale");
    transcript.assistant(
        TERMINAL,
        "t1",
        "t1-prompt",
        json!([{"type": "text", "text": "ok"}]),
    );

    turn(&harness, "second").await;
    assert_eq!(resumed_at(&harness), [None, Some("t1".into())]);

    // The terminal's turn is on the branch that was left.
    let second = head(&harness, 1);
    transcript.turn(KILN, Some("t1"), &second);
    transcript.turn(TERMINAL, Some("stale"), "t2");
    transcript.turn(KILN, Some(&second), "k-late");
    let projection = turn(&harness, "third").await;
    assert_eq!(harness.fake.opened().len(), 2);
    assert_eq!(notices(&projection).len(), 1);
}

#[tokio::test]
async fn a_compaction_in_the_terminal_does_not_hide_its_turns() {
    let harness = SessionHarness::new().await;
    let (transcript, first) = thread(&harness).await;
    transcript.turn(TERMINAL, Some(&first), "t1");
    // The logical parent is often a row Claude never wrote.
    transcript.row(
        TERMINAL,
        "boundary",
        None,
        json!({"type": "system", "subtype": "compact_boundary",
            "logicalParentUuid": "never-written"}),
    );
    transcript.row(
        TERMINAL,
        "summary",
        Some("boundary"),
        json!({"type": "user", "isCompactSummary": true,
            "message": {"role": "user", "content": "This session is being continued"}}),
    );

    turn(&harness, "second").await;

    assert_eq!(resumed_at(&harness), [None, Some("summary".into())]);
}

#[tokio::test]
async fn a_long_exchange_in_the_terminal_is_found_whole() {
    let harness = SessionHarness::new().await;
    let (transcript, first) = thread(&harness).await;
    let long = "x".repeat(3 * 1024 * 1024);
    transcript.user(TERMINAL, "t0", Some(&first), json!(long));
    transcript.turn(TERMINAL, Some("t0"), "t1");

    turn(&harness, "second").await;

    assert_eq!(resumed_at(&harness), [None, Some("t1".into())]);
}

#[tokio::test]
async fn an_interrupt_in_the_terminal_is_not_a_place_to_resume_at() {
    let harness = SessionHarness::new().await;
    let (transcript, first) = thread(&harness).await;
    let call = json!([{"type": "tool_use", "id": "u1", "name": "Bash", "input": {}}]);
    transcript.user(TERMINAL, "p", Some(&first), json!("Run it"));
    transcript.assistant(TERMINAL, "call", "p", call);
    let refused = "The user doesn't want to proceed with this tool use. The tool use was rejected";
    transcript.user(
        TERMINAL,
        "refused",
        Some("call"),
        json!([{"type": "tool_result", "tool_use_id": "u1", "is_error": true, "content": refused}]),
    );
    transcript.user(
        TERMINAL,
        "stopped",
        Some("refused"),
        json!([{"type": "text", "text": "[Request interrupted by user for tool use]"}]),
    );

    turn(&harness, "second").await;

    assert_eq!(resumed_at(&harness), [None, Some("call".into())]);
}

/// The conversation stood at a parallel tool call when it was cut short: its messages are
/// separate rows, and only one of them has to be on the way to what came next.
#[tokio::test]
async fn a_head_among_parallel_tool_calls_is_found() {
    let harness = SessionHarness::new().await;
    thread_with_session(&harness, T).await;
    let transcript = Transcript { harness: &harness };
    let call = |uuid: &str, parent: &str, id: &str| {
        let message = json!({"id": "msg-shared", "role": "assistant", "model": "claude-haiku",
            "content": [{"type": "tool_use", "id": id, "name": "Bash", "input": {}}]});
        let row = json!({"type": "assistant", "message": message});
        transcript.row(KILN, uuid, Some(parent), row);
    };
    transcript.user(KILN, "p", None, json!("Do both"));
    call("call-1", "p", "u1");
    call(&head(&harness, 0), "call-1", "u2");
    let result = json!([{"type": "tool_result", "tool_use_id": "u1", "content": "done"}]);
    transcript.user(KILN, "result-1", Some("call-1"), result);
    transcript.turn(TERMINAL, Some("result-1"), "t1");

    turn(&harness, "second").await;

    assert_eq!(resumed_at(&harness), [None, Some("t1".into())]);
}

async fn rewind_to_first(harness: &SessionHarness) {
    let projection = harness.projection(T).await;
    let target = projection
        .checkpoints
        .iter()
        .find(|checkpoint| checkpoint.app_run_ordinal == Some(1))
        .unwrap();
    harness
        .dispatch(json!({
            "type": "checkpoint.rollback", "commandId": harness.command_id(), "threadId": T,
            "scopeId": target.scope_id, "checkpointId": target.id, "restoreFiles": false,
        }))
        .await;
    harness.run_effects().await;
    let runs = harness.projection(T).await.runs;
    assert_eq!(runs[1].status, RunStatus::RolledBack);
}

#[tokio::test]
async fn rewound_turns_stay_discarded_with_all_that_follows_them() {
    let harness = SessionHarness::new().await;
    let (transcript, first) = thread(&harness).await;
    turn(&harness, "second").await;
    transcript.turn(KILN, Some(&first), &head(&harness, 1));
    // Also a terminal turn from before the rewind.
    transcript.turn(TERMINAL, Some(&head(&harness, 1)), "t1");
    rewind_to_first(&harness).await;
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    // The CLI ignores rewinds: a terminal carries on from what was undone.
    transcript.turn(TERMINAL, Some("t1"), "t2");

    let projection = turn(&harness, "third").await;

    assert_eq!(resumed_at(&harness), [None, Some(first)]);
    assert!(notices(&projection).is_empty());

    // Turns added to what replaced them count as ever.
    let third = head(&harness, 2);
    transcript.turn(KILN, Some(&head(&harness, 0)), &third);
    transcript.turn(TERMINAL, Some(&third), "t3");
    let projection = turn(&harness, "fourth").await;
    assert_eq!(resumed_at(&harness)[2], Some("t3".into()));
    assert_eq!(notices(&projection), [INCLUDED]);
}

/// Fails before Claude says anything, so it leaves no message to resume at.
#[tokio::test]
async fn a_failed_turn_keeps_the_terminal_turns_it_was_given() {
    let harness = SessionHarness::new().await;
    let (transcript, first) = thread(&harness).await;
    transcript.turn(TERMINAL, Some(&first), "t1");
    harness
        .fake
        .script(|ctx| vec![turn_running(ctx), terminal(ctx, TurnStatus::Failed)]);
    let run_id = harness.send(T, "second").await;
    request(&harness, T, &run_id, harness.workspace(), false, async {})
        .await
        .unwrap();
    harness.wait_for_run(T, &run_id, RunStatus::Failed).await;
    harness.settle().await;
    close_session(&harness).await;

    let projection = turn(&harness, "third").await;

    let t1 = Some("t1".to_owned());
    assert_eq!(resumed_at(&harness), [None, t1.clone(), t1]);
    assert_eq!(notices(&projection), [INCLUDED]);
}

const LEFT_BEHIND: &str = "Turns added to this conversation outside Kiln, for example in a terminal, are not part of it any more";

/// Claude is woken by its background work in the session Kiln has open, which knows nothing of the
/// terminal's turns: it goes on from its own last message.
#[tokio::test]
async fn terminal_turns_a_wake_left_behind_are_told_of_once() {
    let harness = SessionHarness::new().await;
    let (transcript, first) = thread(&harness).await;
    transcript.turn(TERMINAL, Some(&first), "t1");
    let woken = harness.send(T, "a report").await;
    request(&harness, T, &woken, harness.workspace(), true, async {})
        .await
        .unwrap();
    let projection = harness.wait_for_run(T, &woken, RunStatus::Completed).await;
    harness.settle().await;
    assert!(notices(&projection).is_empty());
    let wake = head(&harness, 1);
    transcript.turn(KILN, Some(&first), &wake);

    let projection = turn(&harness, "second").await;

    // Claude goes on from where the wake left it.
    assert_eq!(resumed_at(&harness), [None]);
    let said = notices(&projection);
    assert_eq!(said.len(), 1, "{said:?}");
    assert!(said[0].starts_with(LEFT_BEHIND), "{said:?}");

    let second = head(&harness, 2);
    transcript.turn(KILN, Some(&wake), &second);
    // What the terminal adds to Kiln's branch is included, as ever.
    transcript.turn(TERMINAL, Some(&second), "t2");
    let projection = turn(&harness, "third").await;
    assert_eq!(notices(&projection)[1..], [INCLUDED]);
}

/// Sends a message, runs it, and returns why it failed.
async fn refused(harness: &SessionHarness, message: Value) -> (RunId, String) {
    let run_id = harness.start(message).await;
    request(harness, T, &run_id, harness.workspace(), false, async {})
        .await
        .unwrap();
    let projection = harness.wait_for_run(T, &run_id, RunStatus::Failed).await;
    harness.settle().await;
    let items = serde_json::to_value(&projection.turn_items).unwrap();
    let error = items
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["type"] == "error" && item["runId"] == run_id.as_str())
        .expect("the thread says why");
    (run_id, error["failure"]["message"].as_str().unwrap().into())
}

#[tokio::test]
async fn background_work_is_ended_only_after_a_warning() {
    let harness = SessionHarness::new().await;
    harness.create_thread(T).await;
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
    turn(&harness, "first").await;
    let transcript = Transcript { harness: &harness };
    let first = head(&harness, 0);
    transcript.turn(KILN, None, &first);

    // With nothing added there is nothing to warn about.
    turn(&harness, "second").await;
    let second = head(&harness, 1);
    transcript.turn(KILN, Some(&first), &second);
    transcript.turn(TERMINAL, Some(&second), "t1");

    let (_, why) = refused(&harness, harness.message(T, "third")).await;
    assert!(why.contains("background work"), "{why}");
    assert!(why.contains("Send your message again"), "{why}");
    assert_eq!(harness.fake.opened().len(), 1);
    assert_eq!(harness.fake.turns().len(), 2);
    assert!(harness.fake.closed_sessions().is_empty());

    // An agent's message is not the person's word on it.
    let mut message = harness.message(T, "from an agent");
    message["createdBy"] = json!("agent");
    refused(&harness, message).await;
    assert!(harness.fake.closed_sessions().is_empty());

    let projection = turn(&harness, "third again").await;
    assert_eq!(harness.fake.closed_sessions(), [0]);
    assert_eq!(resumed_at(&harness), [None, Some("t1".into())]);
    assert_eq!(harness.fake.turns()[2].text, "third again");
    let said = notices(&projection);
    assert_eq!(said.len(), 1);
    assert!(said[0].starts_with(INCLUDED), "{}", said[0]);
    assert!(said[0].contains("background work"), "{}", said[0]);
}
