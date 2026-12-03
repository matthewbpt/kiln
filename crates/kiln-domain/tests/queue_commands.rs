//! `queued-run.*` and `queue.resume`.

mod support;

use kiln_domain::{Rejection, TurnOutcome};
use kiln_protocol::orchestration::{NodeStatus, RunAttemptStatus, RunStatus};
use serde_json::json;
use support::*;

fn cmd(kind: &str, extra: serde_json::Value) -> serde_json::Value {
    let mut command = json!({"type": kind, "commandId": format!("cmd-{kind}"), "threadId": THREAD});
    for (key, value) in extra.as_object().unwrap() {
        command[key] = value.clone();
    }
    command
}

fn two_queued() -> Harness {
    let mut h = running_thread();
    h.caps.turns = queue_only_caps();
    h.dispatch(dispatch_message(
        "m2",
        "two",
        json!({"type": "queue_after_active"}),
    ))
    .unwrap();
    h.dispatch(dispatch_message(
        "m3",
        "three",
        json!({"type": "queue_after_active"}),
    ))
    .unwrap();
    h
}

#[test]
fn cancelling_a_queued_run_ends_it_with_its_attempt_and_node() {
    let mut h = two_queued();
    let plan = h
        .dispatch(cmd("queued-run.cancel", json!({"runId": run_id(2)})))
        .unwrap();
    assert_eq!(
        event_types(&plan),
        ["run.updated", "run-attempt.updated", "node.updated"]
    );
    assert_eq!(h.run_status(2), RunStatus::Cancelled);
    assert_eq!(h.run(2).queue_position, Some(None));
    assert!(h.run(2).completed_at.is_some());
    let attempt = h
        .projection()
        .attempts
        .iter()
        .find(|a| a.run_id == run_id(2))
        .unwrap();
    assert_eq!(attempt.status, RunAttemptStatus::Cancelled);
    let node = h
        .projection()
        .nodes
        .iter()
        .find(|n| n.run_id.as_ref() == Some(&run_id(2)))
        .unwrap();
    assert_eq!(node.status, NodeStatus::Cancelled);

    // The cancelled run is out of the way: when run 1 is done, run 3 starts.
    h.ingest(turn_ended(1, TurnOutcome::Interrupted)).unwrap();
    assert_eq!(h.run_status(3), RunStatus::Starting);
}

#[test]
fn only_a_queued_run_can_be_cancelled() {
    let mut h = two_queued();
    let error = h
        .dispatch(cmd("queued-run.cancel", json!({"runId": run_id(1)})))
        .unwrap_err();
    assert!(matches!(error, Rejection::RunNotQueued(_)));
}

#[test]
fn editing_a_queued_run_rewrites_its_message() {
    let mut h = two_queued();
    let plan = h
        .dispatch(cmd(
            "queued-run.edit",
            json!({"runId": run_id(2), "text": "two, but better"}),
        ))
        .unwrap();
    assert_eq!(event_types(&plan), ["message.updated"]);
    let message = h
        .projection()
        .messages
        .iter()
        .find(|m| m.id.as_str() == "m2")
        .unwrap();
    assert_eq!(message.text, "two, but better");

    let error = h
        .dispatch(cmd(
            "queued-run.edit",
            json!({"runId": run_id(2), "text": "   "}),
        ))
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        format!(
            "Queued run {} cannot be edited to an empty message.",
            run_id(2)
        )
    );
}

#[test]
fn a_queued_run_that_follows_the_thread_pick_starts_on_the_new_model() {
    let mut h = two_queued();
    h.dispatch(cmd(
        "thread.model-selection.set",
        json!({"modelSelection": {"instanceId": "codex", "model": "gpt-5.5"}}),
    ))
    .unwrap();
    h.ingest(turn_ended(1, TurnOutcome::Interrupted)).unwrap();
    assert_eq!(h.run(2).model_selection.model, "gpt-5.5");
}

#[test]
fn start_sends_one_queued_message_now_while_the_thread_is_stopped() {
    let mut h = two_queued();
    let busy = h
        .dispatch(cmd("queued-run.start", json!({"runId": run_id(3)})))
        .unwrap_err();
    assert!(
        matches!(busy, Rejection::Invalid(_)),
        "a running thread takes it in order"
    );

    h.dispatch(cmd("thread.stop", json!({}))).unwrap();
    h.ingest(turn_ended(1, TurnOutcome::Interrupted)).unwrap();
    assert_eq!(h.run_status(2), RunStatus::Queued, "stop held the queue");

    // Skip ahead: run 3 goes first.
    let plan = h
        .dispatch(cmd("queued-run.start", json!({"runId": run_id(3)})))
        .unwrap();
    assert!(effect_types(&plan).contains(&"provider-turn.start"));
    assert_eq!(h.run_status(3), RunStatus::Starting);
    assert_eq!(h.run_status(2), RunStatus::Queued);
    assert_eq!(h.run(2).queue_held, Some(false));
}

/// ORC5, as T3's `usageLimitHoldsQueue`: a limited provider would fail and consume every waiting
/// message, so only the user's own next message goes ahead; the queue follows once it ran.
#[test]
fn a_usage_limit_holds_the_queue_until_the_user_sends_a_message() {
    let mut h = two_queued();
    let limit: kiln_protocol::orchestration::ProviderFailure = serde_json::from_value(json!({
        "class": "usage_limit", "message": "Claude API rate limit reached. Try again later.",
        "code": "api_error_429", "retryable": true, "resetAt": "2026-12-03T16:40:00.000Z"
    }))
    .unwrap();
    h.ingest(turn_ended(1, TurnOutcome::Failed(limit))).unwrap();
    assert_eq!(h.run_status(2), RunStatus::Queued);
    assert_eq!(h.run(2).queue_held, Some(true));

    for command in [
        cmd("queue.resume", json!({})),
        cmd("queued-run.start", json!({"runId": run_id(3)})),
    ] {
        let error = h.dispatch(command).unwrap_err();
        assert!(
            matches!(&error, Rejection::Invalid(message) if message == "Continue the limited thread before resuming its queue."),
            "{error:?}"
        );
    }
    assert_eq!(h.run_status(2), RunStatus::Queued);
    assert_eq!(h.run_status(3), RunStatus::Queued);

    // The user's message runs first; the released queue follows it.
    h.dispatch(dispatch_message(
        "m4",
        "continue",
        json!({"type": "start_immediately"}),
    ))
    .unwrap();
    assert_eq!(h.run_status(4), RunStatus::Starting);
    assert_eq!(h.run_status(2), RunStatus::Queued);
    h.ingest(turn_started(4)).unwrap();
    h.ingest(turn_ended(4, TurnOutcome::Completed)).unwrap();
    h.ingest(capture_landed(4)).unwrap();
    // It starts renumbered after the run that went ahead of it.
    let second = h
        .projection()
        .runs
        .iter()
        .find(|run| run.id == run_id(2))
        .unwrap();
    assert_eq!(second.status, RunStatus::Starting);
}

#[test]
fn queue_commands_on_an_archived_thread_are_rejected() {
    let mut h = two_queued();
    h.dispatch(cmd("thread.archive", json!({}))).unwrap();
    let error = h.dispatch(cmd("queue.resume", json!({}))).unwrap_err();
    assert!(matches!(error, Rejection::ThreadNotActive(_)));
}

#[test]
fn resuming_an_empty_queue_still_commits_an_event() {
    let mut h = Harness::with_thread();
    let plan = h.dispatch(cmd("queue.resume", json!({}))).unwrap();
    assert_eq!(event_types(&plan), ["thread.metadata-updated"]);
}

#[test]
fn deleting_a_thread_cancels_its_queue_and_interrupts_the_running_turn() {
    let mut h = two_queued();
    let plan = h.dispatch(cmd("thread.delete", json!({}))).unwrap();
    assert_eq!(h.run_status(2), RunStatus::Cancelled);
    assert_eq!(h.run_status(3), RunStatus::Cancelled);
    assert_eq!(effect_types(&plan), ["provider-turn.interrupt"]);
    let cancelled = plan
        .cancel_unsettled
        .expect("pending title and continue effects die");
    assert!(cancelled.effect_types.contains(&"thread-title.generate"));
}

#[test]
fn the_timeline_is_ordered_by_ordinal_even_when_a_row_arrives_late() {
    let mut h = two_queued();
    h.ingest(turn_ended(1, TurnOutcome::Interrupted)).unwrap();
    // Run 2 started after run 1's rows were written, and a late item for run 1 still sorts
    // before run 2's user message.
    h.ingest(assistant_item(1, "late", "late reply", false))
        .unwrap();
    let ordinals: Vec<u64> = h
        .projection()
        .visible_turn_items
        .iter()
        .filter_map(|row| row.item.known().map(|item| item.ordinal))
        .collect();
    let mut sorted = ordinals.clone();
    sorted.sort_unstable();
    assert_eq!(ordinals, sorted);
}

#[test]
fn a_steer_whose_turn_already_completed_starts_a_new_turn_instead() {
    let mut h = running_thread();
    h.ingest(turn_ended(1, TurnOutcome::Completed)).unwrap();
    h.ingest(capture_landed(1)).unwrap();
    let plan = h
        .dispatch(dispatch_message(
            "m2",
            "too late",
            json!({"type": "steer_active", "targetRunId": run_id(1)}),
        ))
        .unwrap();
    assert_eq!(effect_types(&plan), ["provider-turn.start"]);
    assert_eq!(h.run_status(2), RunStatus::Starting);
}
