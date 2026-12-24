//! `queued-message.promote-to-steer`: a waiting message joins the running turn, or moves to
//! the front when it cannot be steered (`Orchestrator.ts`).

mod support;

use kiln_domain::{Effect, Plan, Rejection, TurnOutcome, promote_steers};
use kiln_protocol::orchestration::{
    ConversationMessage, InputIntent, ProviderTurnStatus, RunStatus, ThreadProjection, TurnItemBody,
};
use serde_json::{Value, json};
use std::sync::Arc;
use support::*;

fn promote(run: u64, target: u64) -> Value {
    json!({
        "type": "queued-message.promote-to-steer", "commandId": format!("cmd-promote-{run}"),
        "threadId": THREAD, "queuedRunId": run_id(run), "targetRunId": run_id(target),
    })
}

fn queue(h: &mut Harness, id: &str, text: &str, extra: Value) {
    let mut message = dispatch_message(id, text, json!({"type": "queue_after_active"}));
    for (key, value) in extra.as_object().unwrap() {
        message[key] = value.clone();
    }
    h.dispatch(message).unwrap();
}

/// Run 1 is running; run 2 waits with `text`.
fn with_queued(text: &str) -> Harness {
    let mut h = running_thread();
    queue(&mut h, "m2", text, json!({}));
    h
}

/// Run 1 runs `text`; runs 2 and 3 wait.
fn target_running(text: &str) -> Harness {
    let mut h = Harness::with_thread();
    h.dispatch(dispatch_message(
        "m1",
        text,
        json!({"type": "start_immediately"}),
    ))
    .unwrap();
    h.ingest(turn_started(1)).unwrap();
    queue(&mut h, "m2", "two", json!({}));
    queue(&mut h, "m3", "three", json!({}));
    h
}

fn edit_projection(h: &mut Harness, edit: impl FnOnce(&mut ThreadProjection)) {
    edit(h.projection.as_mut().unwrap());
}

fn steers(h: &Harness, run: u64, target: u64) -> bool {
    promote_steers(h.projection(), &run_id(run), &run_id(target))
}

/// The rejection text, with nothing emitted and the query agreeing that nothing is steered.
#[track_caller]
fn refused(h: &mut Harness, run: u64, target: u64) -> String {
    if h.caps.turns.supports_active_steering {
        assert!(!steers(h, run, target));
    }
    let before = h.events.len();
    let error = h.dispatch(promote(run, target)).unwrap_err();
    assert_eq!(h.events.len(), before);
    error.to_string()
}

fn message(h: &Harness, id: &str) -> ConversationMessage {
    h.projection()
        .messages
        .iter()
        .find(|message| message.id.as_str() == id)
        .unwrap()
        .clone()
}

#[test]
fn promoting_cancels_the_run_and_steers_its_message() {
    let mut h = with_queued("also this");
    let before = message(&h, "m2");
    assert!(steers(&h, 2, 1));
    let plan = h.dispatch(promote(2, 1)).unwrap();
    assert_eq!(
        event_types(&plan),
        [
            "run.updated",
            "run-attempt.updated",
            "node.updated",
            "message.updated",
            "turn-item.updated",
        ]
    );
    assert_eq!(effect_types(&plan), ["provider-turn.steer"]);
    assert!(matches!(
        &plan.effects[0].request,
        Effect::ProviderTurnSteer { message_id, .. } if message_id.as_str() == "m2"
    ));
    assert_eq!(h.run_status(2), RunStatus::Cancelled);

    let steered = message(&h, "m2");
    assert_eq!(steered.run_id, Some(run_id(1)));
    assert_eq!(steered.node_id, h.run(1).root_node_id);
    assert_eq!(steered.text, "also this");
    assert_eq!(steered.follows_thread_selection, None);
    assert!(steered.created_at.as_datetime() > before.created_at.as_datetime());
    let item = h
        .turn_items()
        .into_iter()
        .find(|item| {
            matches!(&item.body, TurnItemBody::UserMessage(user)
                if user.message_id.as_str() == "m2")
        })
        .unwrap();
    assert_eq!(item.run_id, Some(run_id(1)));
    let TurnItemBody::UserMessage(user) = &item.body else {
        unreachable!()
    };
    assert_eq!(user.input_intent, InputIntent::PromotedQueuedToSteer);
}

#[test]
fn only_a_queued_user_message_of_an_active_thread_is_promoted() {
    let mut h = with_queued("two");
    assert_eq!(
        refused(&mut h, 1, 1),
        format!("Queued run {} is not queued.", run_id(1))
    );
    edit_projection(&mut h, |p| {
        Arc::make_mut(&mut p.messages).retain(|m| m.id.as_str() != "m2")
    });
    assert_eq!(
        refused(&mut h, 2, 1),
        format!(
            "Queued run {} is missing message or execution state.",
            run_id(2)
        )
    );

    let mut h = with_queued("two");
    h.dispatch(json!({"type": "thread.archive", "commandId": "cmd-a", "threadId": THREAD}))
        .unwrap();
    assert_eq!(
        refused(&mut h, 2, 1),
        format!("Thread {THREAD} is not active.")
    );

    let mut h = running_thread();
    queue(
        &mut h,
        "m2",
        "woke",
        json!({"createdBy": "agent", "creationSource": "server",
            "notification": {"source": {"kind": "monitor"}, "outcome": "updated",
                "summary": "s"}}),
    );
    assert_eq!(
        refused(&mut h, 2, 1),
        "Automatic completion deliveries cannot be promoted to Steer."
    );
}

#[test]
fn a_message_that_needs_its_own_turn_is_refused() {
    let mut h = running_thread();
    queue(&mut h, "m2", "fresh", json!({"freshContext": true}));
    assert_eq!(
        refused(&mut h, 2, 1),
        "A message that starts a fresh session can't steer the current turn."
    );
    let mut h = running_thread();
    queue(&mut h, "m2", "result", json!({"outputSchema": {}}));
    assert_eq!(
        refused(&mut h, 2, 1),
        "A message that asks for a result can't steer the current turn."
    );
}

#[test]
fn a_turn_that_is_not_running_yet_takes_no_steer() {
    let mut h = Harness::with_thread();
    h.dispatch(dispatch_message(
        "m1",
        "one",
        json!({"type": "start_immediately"}),
    ))
    .unwrap();
    queue(&mut h, "m2", "two", json!({}));
    assert_eq!(
        refused(&mut h, 2, 1),
        "The current turn is not running yet. Try again once it is."
    );
}

#[test]
fn the_target_must_be_able_to_take_a_steer() {
    let mut h = with_queued("two");
    assert_eq!(
        refused(&mut h, 2, 9),
        format!("Target run {} was not found.", run_id(9))
    );

    let mut h = target_running("/logout");
    assert_eq!(
        refused(&mut h, 2, 1),
        "Wait for sign-out to finish before steering the thread."
    );

    let mut h = with_queued("two");
    edit_projection(&mut h, |p| p.runs[0].root_node_id = None);
    assert_eq!(
        refused(&mut h, 2, 1),
        format!("Target run {} has no root node.", run_id(1))
    );

    let mut h = with_queued("two");
    h.ingest(turn_ended(1, TurnOutcome::Completed)).unwrap();
    assert_eq!(
        refused(&mut h, 2, 1),
        format!(
            "Target run {} is completed and cannot be steered.",
            run_id(1)
        )
    );

    let mut h = with_queued("two");
    h.dispatch(
        json!({"type": "run.interrupt", "commandId": "cmd-i", "threadId": THREAD,
        "runId": run_id(1), "holdQueue": true}),
    )
    .unwrap();
    assert_eq!(
        refused(&mut h, 2, 1),
        format!(
            "Target run {} is stopping and cannot be steered.",
            run_id(1)
        )
    );
    assert_eq!(h.run_status(2), RunStatus::Queued);
    assert_eq!(h.run(2).queue_held, Some(true));

    let mut h = with_queued("two");
    edit_projection(&mut h, |p| {
        for thread in &mut p.provider_threads {
            thread.provider_session_id = None;
        }
    });
    assert!(refused(&mut h, 2, 1).contains("has no active provider session for steering."));

    // A waiting turn is not running, whatever its provider turn says.
    let mut h = with_queued("two");
    edit_projection(&mut h, |p| {
        p.provider_turns[0].status = ProviderTurnStatus::Completed;
        p.runs[0].status = RunStatus::Waiting;
    });
    assert_eq!(
        refused(&mut h, 2, 1),
        format!("Target run {} is waiting and cannot be steered.", run_id(1))
    );

    let mut h = with_queued("two");
    h.caps.turns = queue_only_caps();
    assert_eq!(
        refused(&mut h, 2, 1),
        "steering for provider codex is not supported yet."
    );
}

#[test]
fn a_message_queued_for_another_provider_is_not_steered() {
    let mut h = with_queued("two");
    edit_projection(&mut h, |p| {
        Arc::make_mut(&mut p.messages)[1].follows_thread_selection = None;
        p.runs[1].model_selection.instance_id = "claude".into();
    });
    assert!(!steers(&h, 2, 1));
    let error = h.dispatch(promote(2, 1)).unwrap_err();
    assert_eq!(
        error,
        Rejection::Invalid(
            "A message for another provider can't join this turn. It runs when the turn ends."
                .into()
        )
    );
}

fn run_positions(h: &Harness) -> Vec<u64> {
    (2..=3)
        .map(|n| h.run(n).queue_position.flatten().unwrap())
        .collect()
}

fn interrupt_requests(plan: &Plan, h: &Harness) -> usize {
    assert!(!effect_types(plan).contains(&"provider-turn.steer"));
    h.item_of(|body| matches!(body, TurnItemBody::RunInterruptRequest(_)))
        .len()
}

#[test]
fn a_compacting_turn_is_skipped() {
    let mut h = target_running("/compact");
    assert!(!steers(&h, 3, 1));
    let plan = h.dispatch(promote(3, 1)).unwrap();
    assert_eq!(run_positions(&h), [2, 1]);
    assert_eq!(effect_types(&plan), ["provider-turn.interrupt"]);
    assert_eq!(interrupt_requests(&plan, &h), 1);
    assert_eq!(h.run_status(3), RunStatus::Queued);
}

/// A compaction the provider never saw ends at once, so the moves have to come first.
#[test]
fn skipping_a_compaction_that_has_not_started_starts_the_promoted_message() {
    let mut h = Harness::with_thread();
    h.dispatch(dispatch_message(
        "m1",
        "/compact",
        json!({"type": "start_immediately"}),
    ))
    .unwrap();
    queue(&mut h, "m2", "two", json!({}));
    queue(&mut h, "m3", "three", json!({}));
    h.dispatch(promote(3, 1)).unwrap();
    assert_eq!(h.run_status(1), RunStatus::Interrupted);
    assert_eq!(h.run_status(3), RunStatus::Starting);
    assert_eq!(h.run_status(2), RunStatus::Queued);
}

#[test]
fn a_slash_command_only_moves_to_the_front() {
    let mut h = running_thread();
    queue(&mut h, "m2", "queued", json!({}));
    queue(&mut h, "m3", "/context", json!({}));
    assert!(!steers(&h, 3, 1));
    let plan = h.dispatch(promote(3, 1)).unwrap();
    assert_eq!(event_types(&plan), ["run.updated", "run.updated"]);
    assert!(plan.effects.is_empty());
    assert_eq!(run_positions(&h), [2, 1]);
}
