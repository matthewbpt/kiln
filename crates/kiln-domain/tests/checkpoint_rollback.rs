//! `checkpoint.rollback`: the decision, the provider's report that the rewind landed, and what
//! the rewound thread shows afterwards. Expected shapes come from a real T3 server
//! (`docs/reference/fixtures/ws/oracle/checkpoints.json`).

mod support;

use kiln_domain::{ProviderInput, Rejection, RollbackApplied, TurnOutcome};
use kiln_protocol::ids::{self, ThreadId};
use kiln_protocol::orchestration::{CheckpointStatus, NodeStatus, RunStatus};
use serde_json::json;
use support::*;

fn scope() -> kiln_protocol::ids::CheckpointScopeId {
    ids::checkpoint_scope(&ThreadId::from(THREAD), "root")
}

/// A thread with `turns` finished runs, each with its checkpoint (and the first run's baseline).
fn thread_with_turns(turns: u64) -> Harness {
    let mut h = Harness::with_thread();
    for ordinal in 1..=turns {
        h.dispatch(dispatch_message(
            &format!("m{ordinal}"),
            &format!("turn {ordinal}"),
            json!({"type": "start_immediately"}),
        ))
        .unwrap();
        h.ingest(turn_started(ordinal)).unwrap();
        h.ingest(assistant_item(
            ordinal,
            &format!("a{ordinal}"),
            "done",
            false,
        ))
        .unwrap();
        h.ingest(turn_ended(ordinal, TurnOutcome::Completed))
            .unwrap();
        if ordinal == 1 {
            h.ingest(baseline(0)).unwrap();
        }
        h.ingest(capture_landed(ordinal)).unwrap();
    }
    h
}

fn baseline(ordinal: u64) -> ProviderInput {
    let checkpoint = serde_json::from_value(json!({
        "id": ids::checkpoint(&scope(), &ordinal.to_string()),
        "threadId": THREAD,
        "scopeId": scope(),
        "runId": null,
        "nodeId": ids::root_node(&run_id(ordinal + 1)),
        "parentCheckpointId": null,
        "ordinalWithinScope": ordinal,
        "appRunOrdinal": null,
        "ref": "refs/t3/orchestration-v2/checkpoints/x/ordinal/0",
        "status": "ready",
        "files": [],
        "capturedAt": "2026-11-27T21:42:06.000Z",
    }))
    .unwrap();
    ProviderInput::BaselineCaptured(checkpoint)
}

fn rollback(id: &str, ordinal: u64, restore_files: Option<bool>) -> serde_json::Value {
    let mut command = json!({
        "type": "checkpoint.rollback",
        "commandId": id,
        "threadId": THREAD,
        "scopeId": scope(),
        "checkpointId": ids::checkpoint(&scope(), &ordinal.to_string()),
    });
    if let Some(restore) = restore_files {
        command["restoreFiles"] = json!(restore);
    }
    command
}

fn with_worktree(h: &mut Harness) {
    h.dispatch(json!({
        "type": "thread.metadata.update", "commandId": "wt", "threadId": THREAD,
        "worktreePath": "/work/wt", "branch": "t3/x",
    }))
    .unwrap();
}

fn applied(target: u64, h: &Harness) -> ProviderInput {
    let provider_thread = h
        .projection()
        .provider_threads
        .first()
        .expect("a provider thread")
        .clone();
    ProviderInput::RollbackApplied(RollbackApplied {
        request_id: h
            .projection()
            .thread
            .rollback_request_id
            .clone()
            .expect("a rollback was requested"),
        scope_id: scope(),
        target_ordinal: target,
        provider_thread,
    })
}

#[test]
fn a_rollback_records_the_request_and_enqueues_the_provider_rewind() {
    let mut h = thread_with_turns(2);
    with_worktree(&mut h);
    let plan = h.dispatch(rollback("rb-1", 1, Some(true))).unwrap();

    assert_eq!(
        event_types(&plan),
        ["thread.metadata-updated", "checkpoint.rollback-requested"]
    );
    assert_eq!(effect_types(&plan), ["provider-thread.rollback"]);
    let thread = &h.projection().thread;
    assert_eq!(
        thread.rollback_request_id.as_ref().unwrap().as_str(),
        "rb-1"
    );
    assert_eq!(thread.rollback_failure, Some(None));
    assert!(
        plan.effects[0]
            .id
            .starts_with("effect:rb-1:provider-thread.rollback:")
    );
    // Nothing is rolled back until the provider has rewound.
    assert_eq!(h.run_status(2), RunStatus::Completed);
}

#[test]
fn the_rewind_landing_rolls_back_later_runs_and_stales_their_checkpoints() {
    let mut h = thread_with_turns(3);
    with_worktree(&mut h);
    h.dispatch(rollback("rb-1", 1, Some(true))).unwrap();
    let input = applied(1, &h);
    let plan = h.ingest(input).unwrap();

    assert_eq!(
        event_types(&plan),
        [
            "provider-thread.updated",
            "checkpoint.captured",
            "checkpoint.captured",
            "run.updated",
            "node.updated",
            "run.updated",
            "node.updated",
        ]
    );
    assert_eq!(h.run_status(1), RunStatus::Completed);
    assert_eq!(h.run_status(2), RunStatus::RolledBack);
    assert_eq!(h.run_status(3), RunStatus::RolledBack);
    let rolled_root = h
        .projection()
        .nodes
        .iter()
        .find(|n| n.id == ids::root_node(&run_id(2)));
    assert_eq!(rolled_root.unwrap().status, NodeStatus::RolledBack);
    let statuses: Vec<_> = h
        .projection()
        .checkpoints
        .iter()
        .map(|c| (c.ordinal_within_scope, c.status))
        .collect();
    assert_eq!(
        statuses,
        [
            (0, CheckpointStatus::Ready),
            (1, CheckpointStatus::Ready),
            (2, CheckpointStatus::Stale),
            (3, CheckpointStatus::Stale),
        ]
    );
    assert_eq!(h.projection().provider_threads[0].last_run_ordinal, Some(1));
}

#[test]
fn rolled_back_runs_leave_the_visible_transcript() {
    let mut h = thread_with_turns(2);
    with_worktree(&mut h);
    h.dispatch(rollback("rb-1", 1, None)).unwrap();
    let input = applied(1, &h);
    h.ingest(input).unwrap();

    let visible_runs: Vec<_> = h
        .projection()
        .visible_turn_items
        .iter()
        .filter_map(|p| p.item.known().and_then(|k| k.run_id.clone()))
        .collect();
    assert!(!visible_runs.is_empty());
    assert!(
        visible_runs.iter().all(|r| r == &run_id(1)),
        "{visible_runs:?}"
    );
}

#[test]
fn rolling_back_to_the_thread_start_rolls_back_every_run() {
    let mut h = thread_with_turns(2);
    with_worktree(&mut h);
    h.dispatch(rollback("rb-0", 0, Some(true))).unwrap();
    let input = applied(0, &h);
    h.ingest(input).unwrap();
    assert_eq!(h.run_status(1), RunStatus::RolledBack);
    assert_eq!(h.run_status(2), RunStatus::RolledBack);
    assert_eq!(h.projection().provider_threads[0].last_run_ordinal, None);
}

#[test]
fn a_run_after_a_rewind_takes_the_next_ordinal_and_old_ordinals_stay_unique() {
    let mut h = thread_with_turns(2);
    with_worktree(&mut h);
    h.dispatch(rollback("rb-1", 1, None)).unwrap();
    let input = applied(1, &h);
    h.ingest(input).unwrap();
    h.dispatch(dispatch_message(
        "m3",
        "again",
        json!({"type": "start_immediately"}),
    ))
    .unwrap();
    assert_eq!(h.run(3).ordinal, 3);
    assert_eq!(h.run_status(2), RunStatus::RolledBack);
}

#[test]
fn a_failed_rewind_is_recorded_on_the_thread() {
    let mut h = thread_with_turns(2);
    with_worktree(&mut h);
    h.dispatch(rollback("rb-1", 1, Some(true))).unwrap();
    h.ingest(ProviderInput::RollbackFailed {
        request_id: "rb-1".into(),
        message: "boom".into(),
    })
    .unwrap();
    let failure = h
        .projection()
        .thread
        .rollback_failure
        .clone()
        .unwrap()
        .unwrap();
    assert_eq!(failure, json!({"requestId": "rb-1", "message": "boom"}));
    assert_eq!(h.run_status(2), RunStatus::Completed);

    // A failure for an older request is refused.
    let stale = h.ingest(ProviderInput::RollbackFailed {
        request_id: "rb-0".into(),
        message: "late".into(),
    });
    assert!(matches!(stale, Err(Rejection::Invalid(_))));
}

#[test]
fn the_rollback_is_refused_when_it_cannot_work() {
    let mut h = thread_with_turns(2);
    with_worktree(&mut h);
    let unknown = h
        .dispatch(json!({
            "type": "checkpoint.rollback", "commandId": "rb", "threadId": THREAD,
            "scopeId": scope(), "checkpointId": "checkpoint:nope",
        }))
        .unwrap_err();
    // The oracle's wording.
    assert_eq!(
        unknown.to_string(),
        "Checkpoint checkpoint:nope was not found."
    );

    let wrong_scope = h
        .dispatch(json!({
            "type": "checkpoint.rollback", "commandId": "rb", "threadId": THREAD,
            "scopeId": "checkpoint-scope:other",
            "checkpointId": ids::checkpoint(&scope(), "1"),
        }))
        .unwrap_err();
    assert!(
        wrong_scope.to_string().contains("belongs to scope"),
        "{wrong_scope}"
    );

    // A stale checkpoint cannot be restored.
    h.dispatch(rollback("rb-1", 1, None)).unwrap();
    let input = applied(1, &h);
    h.ingest(input).unwrap();
    let stale = h.dispatch(rollback("rb-2", 2, None)).unwrap_err();
    assert!(
        stale
            .to_string()
            .contains("is stale and cannot be restored"),
        "{stale}"
    );
}

#[test]
fn restoring_files_needs_a_worktree_the_thread_owns() {
    let mut h = thread_with_turns(2);
    let shared = h.dispatch(rollback("rb-1", 1, Some(true))).unwrap_err();
    assert!(
        shared
            .to_string()
            .starts_with("File restore requires an isolated worktree."),
        "{shared}"
    );
    // Without restoring files the same rewind is fine.
    assert!(h.dispatch(rollback("rb-2", 1, Some(false))).is_ok());
}

#[test]
fn a_running_turn_blocks_the_rollback() {
    let mut h = thread_with_turns(1);
    with_worktree(&mut h);
    h.dispatch(dispatch_message(
        "m2",
        "more",
        json!({"type": "start_immediately"}),
    ))
    .unwrap();
    h.ingest(turn_started(2)).unwrap();
    let busy = h.dispatch(rollback("rb-1", 1, Some(false))).unwrap_err();
    assert!(
        busy.to_string().contains("Interrupt the current turn"),
        "{busy}"
    );
}

#[test]
fn a_provider_that_cannot_rewind_refuses() {
    let mut h = thread_with_turns(2);
    with_worktree(&mut h);
    h.caps.can_rollback_thread = false;
    let refused = h.dispatch(rollback("rb-1", 1, Some(false))).unwrap_err();
    assert!(
        refused
            .to_string()
            .contains("conversation rollback is unavailable"),
        "{refused}"
    );
}

#[test]
fn the_turn_cursor_becomes_the_provider_threads_head() {
    let mut h = Harness::with_thread();
    h.dispatch(dispatch_message(
        "m1",
        "go",
        json!({"type": "start_immediately"}),
    ))
    .unwrap();
    h.ingest(turn_started(1)).unwrap();
    h.ingest(ProviderInput::TurnCursor {
        run_id: run_id(1),
        native_turn_ref: native_ref("assistant-uuid-9"),
    })
    .unwrap();
    let thread = &h.projection().provider_threads[0];
    let head = thread.native_conversation_head_ref.as_ref().unwrap();
    assert_eq!(head.native_id.as_deref(), Some("assistant-uuid-9"));
    let turn = &h.projection().provider_turns[0];
    assert_eq!(
        turn.native_turn_ref.as_ref().unwrap().native_id.as_deref(),
        Some("assistant-uuid-9")
    );
}

#[test]
fn a_rewind_that_is_no_longer_the_current_request_changes_nothing() {
    let mut h = thread_with_turns(2);
    with_worktree(&mut h);
    h.dispatch(rollback("rb-1", 1, Some(false))).unwrap();
    let mut input = applied(1, &h);
    if let ProviderInput::RollbackApplied(applied) = &mut input {
        applied.request_id = "rb-0".into();
    }
    assert!(matches!(h.ingest(input), Err(Rejection::Invalid(_))));
    assert_eq!(h.run_status(2), RunStatus::Completed);
}

#[test]
fn the_servers_isolation_decision_applies_only_to_file_restore() {
    let mut h = thread_with_turns(2);
    with_worktree(&mut h);
    h.caps.checkpoint_restore_isolated = false;

    for (id, restore) in [("explicit", Some(true)), ("default", None)] {
        let refused = h.dispatch(rollback(id, 1, restore)).unwrap_err();
        assert!(
            refused
                .to_string()
                .starts_with("File restore requires an isolated worktree.")
        );
    }
    let keep_files = h.dispatch(rollback("keep-files", 1, Some(false))).unwrap();
    assert_eq!(effect_types(&keep_files), ["provider-thread.rollback"]);
}
