//! `queued-run.reorder` and the order queued runs start in (`QueuedRunOrder.ts`).

mod support;

use kiln_domain::{Plan, TurnOutcome};
use kiln_protocol::orchestration::{EventBody, RunStatus};
use serde_json::{Value, json};
use support::*;

fn reorder(run: u64, before: Option<u64>) -> Value {
    json!({
        "type": "queued-run.reorder", "commandId": format!("cmd-reorder-{run}-{before:?}"),
        "threadId": THREAD, "runId": run_id(run), "beforeRunId": before.map(run_id),
    })
}

fn queue(h: &mut Harness, id: &str, extra: Value) {
    let mut message = dispatch_message(id, id, json!({"type": "queue_after_active"}));
    for (key, value) in extra.as_object().unwrap() {
        message[key] = value.clone();
    }
    h.dispatch(message).unwrap();
}

fn completion() -> Value {
    json!({"createdBy": "agent", "creationSource": "server",
        "delegatedCompletion": {"parentRunId": run_id(1), "generation": 1, "taskIds": []}})
}

fn notification() -> Value {
    json!({"createdBy": "agent", "creationSource": "server",
        "notification": {"source": {"kind": "monitor"}, "outcome": "updated", "summary": "s"}})
}

/// Run 1 is running; runs 2, 3 and 4 wait.
fn three_queued() -> Harness {
    let mut h = running_thread();
    for id in ["m2", "m3", "m4"] {
        queue(&mut h, id, json!({}));
    }
    h
}

/// The run ordinals and positions a plan's `run.updated` events carry.
fn positions(plan: &Plan) -> Vec<(u64, u64)> {
    plan.events
        .iter()
        .map(|event| match &event.body {
            EventBody::RunUpdated(run) => (run.ordinal, run.queue_position.flatten().unwrap()),
            other => panic!("unexpected {}", other.event_type()),
        })
        .collect()
}

/// The queued run that starts when the running one ends.
fn starts_next(h: &mut Harness) -> u64 {
    h.ingest(turn_ended(1, TurnOutcome::Completed)).unwrap();
    h.ingest(capture_landed(1)).unwrap();
    let started = h
        .projection()
        .runs
        .iter()
        .find(|run| run.status == RunStatus::Starting)
        .expect("a run started");
    started
        .user_message_id
        .as_str()
        .trim_start_matches('m')
        .parse()
        .unwrap()
}

#[test]
fn moving_a_run_forward_renumbers_what_moved() {
    let mut h = three_queued();
    let plan = h.dispatch(reorder(4, Some(2))).unwrap();
    assert_eq!(positions(&plan), [(4, 1), (2, 2), (3, 3)]);
    assert!(plan.effects.is_empty());
    assert_eq!(starts_next(&mut h), 4);
}

#[test]
fn moving_a_run_back_or_to_the_end_renumbers_what_moved() {
    let mut h = three_queued();
    let plan = h.dispatch(reorder(2, Some(4))).unwrap();
    assert_eq!(positions(&plan), [(3, 1), (2, 2)]);

    let plan = h.dispatch(reorder(3, None)).unwrap();
    assert_eq!(positions(&plan), [(2, 1), (4, 2), (3, 3)]);
}

#[test]
fn a_reorder_that_changes_nothing_emits_nothing() {
    let mut h = three_queued();
    let plan = h.dispatch(reorder(4, None)).unwrap();
    assert!(plan.events.is_empty());
}

#[test]
fn a_held_queue_stays_held() {
    let mut h = three_queued();
    h.dispatch(json!({"type": "thread.stop", "commandId": "cmd-stop", "threadId": THREAD}))
        .unwrap();
    h.dispatch(reorder(4, Some(2))).unwrap();
    assert_eq!(h.run(4).queue_held, Some(true));
}

#[test]
fn a_run_that_is_not_queued_cannot_move_or_be_a_target() {
    let mut h = three_queued();
    let error = h.dispatch(reorder(1, None)).unwrap_err();
    assert_eq!(
        error.to_string(),
        format!("Run {} is not queued.", run_id(1))
    );
    let error = h.dispatch(reorder(2, Some(1))).unwrap_err();
    assert_eq!(
        error.to_string(),
        format!("Queue target {} is not queued.", run_id(1))
    );
}

#[test]
fn automatic_deliveries_are_not_reordered_and_stay_ahead() {
    let mut h = running_thread();
    queue(&mut h, "m2", completion());
    queue(&mut h, "m3", json!({}));
    queue(&mut h, "m4", json!({}));
    queue(&mut h, "m5", notification());

    for run in [2, 5] {
        let error = h.dispatch(reorder(run, None)).unwrap_err();
        assert_eq!(
            error.to_string(),
            "Automatic completion deliveries cannot be reordered."
        );
    }
    let error = h.dispatch(reorder(4, Some(2))).unwrap_err();
    assert_eq!(
        error.to_string(),
        "Queued messages cannot be reordered ahead of automatic completion delivery."
    );
    // A notification is an ordinary row to the others: they may go ahead of it.
    let plan = h.dispatch(reorder(4, Some(3))).unwrap();
    assert_eq!(positions(&plan), [(4, 2), (3, 3)]);
}

#[test]
fn a_completion_starts_in_request_order_between_messages() {
    let mut h = running_thread();
    queue(&mut h, "m2", json!({}));
    queue(&mut h, "m3", completion());
    queue(&mut h, "m4", json!({}));
    // This gives the completion the first position; it was still asked for after m2.
    let plan = h.dispatch(reorder(4, None)).unwrap();
    assert_eq!(positions(&plan), [(3, 1), (2, 2)]);
    assert_eq!(starts_next(&mut h), 2);
}

#[test]
fn an_automatic_delivery_cannot_be_edited() {
    let mut h = running_thread();
    queue(&mut h, "m2", completion());
    queue(&mut h, "m3", notification());
    for run in [2, 3] {
        let error = h
            .dispatch(
                json!({"type": "queued-run.edit", "commandId": format!("cmd-edit-{run}"),
                "threadId": THREAD, "runId": run_id(run), "text": "mine"}),
            )
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "Automatic completion deliveries cannot be edited."
        );
    }
}
