//! A fork in the store: the transfer on both threads, and the timeline it inherits.

mod common;

use kiln_domain::{
    Caps, Plan, ProviderInput, SequentialIds, TurnCaps, TurnOutcome, TurnStarted, decide, ingest,
};
use kiln_protocol::ids::{self, ProviderDriverKind, ThreadId};
use kiln_protocol::orchestration::{
    Command, ContextTransferStatus, ThreadProjection, TurnItemBody,
};
use kiln_protocol::time::Timestamp;
use kiln_store::{Commit, NewEvent};
use serde_json::{Value, json};

struct World {
    t: common::TestStore,
    ids: SequentialIds,
    clock: i64,
}

impl World {
    fn new() -> Self {
        let mut world = World {
            t: common::open(),
            ids: SequentialIds::new(),
            clock: 1_795_815_724_000,
        };
        world.command(
            None,
            json!({"type": "thread.create", "commandId": "create", "threadId": "source",
                "projectId": "project-1", "title": "Source",
                "modelSelection": {"instanceId": "codex", "model": "gpt-5.5"},
                "runtimeMode": "full-access", "interactionMode": "default",
                "branch": null, "worktreePath": null,
                "createdBy": "user", "creationSource": "web"}),
        );
        world
    }

    fn caps() -> Caps {
        Caps {
            driver: ProviderDriverKind::from("codex"),
            provider_session_id: "provider-session:codex".into(),
            workspace_root: "/work".into(),
            turns: TurnCaps {
                supports_active_steering: true,
                supports_queued_messages: true,
                supports_steering_by_interrupt_restart: false,
                supports_interrupt: true,
            },
            can_rollback_thread: true,
            checkpoint_restore_isolated: true,
            session_busy: false,
            fork_from: None,
            transfer_source: None,
            terminal: false,
            instances: Default::default(),
        }
    }

    fn now(&mut self) -> Timestamp {
        self.clock += 1000;
        Timestamp::new(chrono::DateTime::from_timestamp_millis(self.clock).unwrap())
    }

    fn commit(&mut self, plan: Plan) {
        self.t
            .store
            .commit(Commit {
                events: plan.events.into_iter().map(NewEvent::Thread).collect(),
                ..Commit::default()
            })
            .unwrap();
    }

    fn projection(&self, thread: &str) -> ThreadProjection {
        self.t
            .store
            .thread_projection(&ThreadId::from(thread))
            .unwrap()
            .unwrap()
    }

    fn command(&mut self, thread: Option<&str>, command: Value) {
        let command: Command = serde_json::from_value(command).unwrap();
        let projection = thread.map(|thread| self.projection(thread));
        let now = self.now();
        let plan = decide(
            &command,
            projection.as_ref(),
            &Self::caps(),
            now,
            &mut self.ids,
        )
        .unwrap();
        self.commit(plan);
    }

    fn ingest(&mut self, thread: &str, input: ProviderInput) {
        let projection = self.projection(thread);
        let now = self.now();
        let plan = ingest(&input, &projection, &Self::caps(), now, &mut self.ids).unwrap();
        self.commit(plan);
    }

    /// A finished, checkpointed turn of `thread` that was asked `text`.
    fn turn(&mut self, thread: &str, text: &str) {
        let message = format!("m-{thread}-{text}").replace(' ', "-");
        self.command(
            Some(thread),
            json!({"type": "message.dispatch", "commandId": format!("cmd-{message}"),
                "createdBy": "user", "creationSource": "web", "threadId": thread,
                "messageId": message, "text": text, "attachments": [],
                "dispatchMode": {"type": "start_immediately"}}),
        );
        let run = self.projection(thread).runs.last().unwrap().clone();
        let driver = ProviderDriverKind::from("codex");
        let reference = |id: String| {
            serde_json::from_value(json!({"driver": "codex", "nativeId": id, "strength": "strong"}))
                .unwrap()
        };
        self.ingest(
            thread,
            ProviderInput::TurnStarted(TurnStarted {
                run_id: run.id.clone(),
                provider_turn_id: ids::provider_turn(&driver, run.id.as_str()),
                native_turn_ref: Some(reference(format!("turn-{}", run.id))),
                native_thread_ref: Some(reference(format!("native-{thread}"))),
                provider_session: None,
            }),
        );
        self.ingest(
            thread,
            ProviderInput::TurnCompleted {
                run_id: run.id.clone(),
                outcome: TurnOutcome::Completed,
            },
        );
        let scope = ids::checkpoint_scope(&ThreadId::from(thread), "root");
        let checkpoint = serde_json::from_value(json!({
            "id": ids::checkpoint(&scope, &run.ordinal.to_string()), "threadId": thread,
            "scopeId": scope, "runId": run.id, "nodeId": run.root_node_id,
            "parentCheckpointId": null, "ordinalWithinScope": run.ordinal,
            "appRunOrdinal": run.ordinal, "ref": "refs/x", "status": "ready", "files": [],
            "capturedAt": "2026-11-27T21:45:59.006Z"}))
        .unwrap();
        self.ingest(
            thread,
            ProviderInput::CheckpointCaptured {
                run_id: run.id,
                checkpoint,
            },
        );
    }

    fn fork(&mut self, source: &str, target: &str) {
        self.command(
            Some(source),
            json!({"type": "thread.fork", "commandId": format!("fork-{target}"),
                "sourceThreadId": source, "targetThreadId": target,
                "sourcePoint": {"type": "latest_stable"},
                "createdBy": "agent", "creationSource": "mcp"}),
        );
    }

    /// The timeline as `(visibility, what it shows)`, checking positions and the shell's count.
    fn timeline(&self, thread: &str) -> Vec<(String, String)> {
        let projection = self.projection(thread);
        let rows: Vec<(String, String)> = projection
            .visible_turn_items
            .iter()
            .enumerate()
            .filter_map(|(position, row)| {
                assert_eq!(row.position, position as u64);
                let text = match &row.item.known().unwrap().body {
                    TurnItemBody::UserMessage(m) => m.text.clone(),
                    TurnItemBody::Fork(f) => format!(
                        "fork of {}",
                        serde_json::to_value(&f.source).unwrap()["threadId"]
                            .as_str()
                            .unwrap()
                    ),
                    _ => return None,
                };
                let visibility = serde_json::to_value(row.visibility).unwrap();
                Some((visibility.as_str().unwrap().to_owned(), text))
            })
            .collect();
        let shell = self
            .t
            .store
            .thread_shell(&ThreadId::from(thread))
            .unwrap()
            .unwrap();
        assert_eq!(
            shell.visible_item_count,
            projection.visible_turn_items.len() as u64,
            "{thread}"
        );
        rows
    }
}

fn rows(expected: &[(&str, &str)]) -> Vec<(String, String)> {
    expected
        .iter()
        .map(|(a, b)| (a.to_string(), b.to_string()))
        .collect()
}

#[test]
fn the_transfer_is_in_both_threads_and_an_update_keeps_its_place() {
    let mut w = World::new();
    w.turn("source", "one");
    w.fork("source", "first");
    w.fork("source", "second");
    let ids = |projection: &ThreadProjection| {
        projection
            .context_transfers
            .iter()
            .map(|t| (t.target_thread_id.to_string(), t.status))
            .collect::<Vec<_>>()
    };
    let pending = ContextTransferStatus::Pending;
    assert_eq!(
        ids(&w.projection("source")),
        [
            ("first".to_owned(), pending),
            ("second".to_owned(), pending)
        ]
    );
    assert_eq!(ids(&w.projection("first")), [("first".to_owned(), pending)]);

    let run_message = json!({"type": "message.dispatch", "commandId": "f", "createdBy": "user",
        "creationSource": "web", "threadId": "first", "messageId": "f1", "text": "go",
        "attachments": [], "dispatchMode": {"type": "start_immediately"}, "freshContext": true});
    w.command(Some("first"), run_message);
    assert_eq!(
        ids(&w.projection("source")),
        [
            ("first".to_owned(), ContextTransferStatus::Superseded),
            ("second".to_owned(), pending)
        ]
    );
}

#[test]
fn a_fork_reads_the_source_up_to_the_fork_run() {
    let mut w = World::new();
    w.turn("source", "one");
    w.fork("source", "fork");
    w.turn("source", "two");
    assert_eq!(
        w.timeline("fork"),
        rows(&[("inherited", "one"), ("synthetic", "fork of source")])
    );

    w.turn("fork", "mine");
    assert_eq!(
        w.timeline("fork"),
        rows(&[
            ("inherited", "one"),
            ("synthetic", "fork of source"),
            ("local", "mine")
        ])
    );

    w.fork("fork", "again");
    assert_eq!(
        w.timeline("again"),
        rows(&[
            ("inherited", "one"),
            ("synthetic", "fork of source"),
            ("inherited", "mine"),
            ("synthetic", "fork of fork")
        ])
    );
}

#[test]
fn a_rollback_of_the_source_hides_a_run_only_when_it_came_before_the_fork() {
    let mut w = World::new();
    w.turn("source", "one");
    w.turn("source", "two");
    w.fork("source", "before");
    let roll_back = |w: &mut World| {
        let mut run = w.projection("source").runs[0].clone();
        run.status = kiln_protocol::orchestration::RunStatus::RolledBack;
        run.completed_at = Some(w.now());
        let at = run.completed_at.unwrap();
        let event = serde_json::from_value(json!({
            "id": "rolled", "type": "run.updated", "threadId": "source",
            "occurredAt": at, "payload": run}))
        .unwrap();
        w.t.store
            .commit(Commit {
                events: vec![NewEvent::Thread(event)],
                ..Commit::default()
            })
            .unwrap();
    };
    roll_back(&mut w);
    assert_eq!(
        w.timeline("before"),
        rows(&[
            ("inherited", "one"),
            ("inherited", "two"),
            ("synthetic", "fork of source")
        ])
    );
    w.fork("source", "after");
    assert_eq!(
        w.timeline("after"),
        rows(&[("inherited", "two"), ("synthetic", "fork of source")])
    );
}
