//! A message becomes a run; the provider drives it to a terminal status; the queue follows.
//! Scenarios read as given (events applied) / when (command or provider input) / then
//! (events, effects, projection, shell).

mod support;

use kiln_domain::{ProviderInput, Rejection, TurnOutcome};
use kiln_protocol::orchestration::{
    EventBody, InputIntent, ItemStatus, NodeStatus, RunAttemptStatus, RunStatus, ShellThreadStatus,
    TurnItemBody,
};
use serde_json::{Value, json};
use support::*;

fn key_set(value: &Value) -> Vec<&str> {
    let mut keys: Vec<&str> = value
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    keys
}

/// The payload of the first stored TS event of `event_type`.
fn ts_payload(event_type: &str) -> Value {
    fixture("stored_events.json")
        .as_array()
        .unwrap()
        .iter()
        .find(|stored| stored["event"]["type"] == event_type)
        .unwrap_or_else(|| panic!("no {event_type} in the fixture"))["event"]["payload"]
        .clone()
}

#[test]
fn a_context_measurement_lands_on_the_running_turn_and_survives_its_end() {
    let mut h = Harness::with_thread();
    h.dispatch(dispatch_message(
        "m1",
        "build it",
        json!({"type": "start_immediately"}),
    ))
    .unwrap();
    h.ingest(turn_started(1)).unwrap();
    let plan = h
        .ingest(ProviderInput::TokenUsage {
            run_id: run_id(1),
            usage: serde_json::from_value(json!({
                "usedTokens": 11_797, "maxTokens": 200_000, "inputTokens": 11_796,
                "cachedInputTokens": 9455, "outputTokens": 1, "reasoningOutputTokens": 0,
                "updatedAt": "2026-12-02T10:00:00.000Z"
            }))
            .unwrap(),
        })
        .unwrap();
    assert_eq!(event_types(&plan), ["provider-turn.updated"]);
    let usage = h.projection().provider_turns[0]
        .token_usage
        .clone()
        .unwrap();
    assert_eq!(usage.used_tokens, 11_797);
    assert_eq!(usage.max_tokens, Some(Some(200_000)));

    h.ingest(turn_ended(1, TurnOutcome::Completed)).unwrap();
    let turn = &h.projection().provider_turns[0];
    assert_eq!(
        turn.status,
        kiln_protocol::orchestration::ProviderTurnStatus::Completed
    );
    assert_eq!(turn.token_usage.as_ref().unwrap().used_tokens, 11_797);
}

#[test]
fn first_message_starts_a_run_with_the_ids_and_shapes_the_ts_server_writes() {
    let mut h = Harness::with_thread();
    let plan = h
        .dispatch(dispatch_message(
            "m1",
            "build it",
            json!({"type": "start_immediately"}),
        ))
        .unwrap();

    assert_eq!(
        event_types(&plan),
        [
            "thread.metadata-updated", // the first send establishes a read watermark
            "provider-thread.updated",
            "run.created",
            "run-attempt.created",
            "node.updated",
            "checkpoint-scope.created",
            "message.updated",
            "turn-item.updated",
        ]
    );
    assert_eq!(effect_types(&plan), ["provider-turn.start"]);
    assert_eq!(
        plan.effects[0].id,
        "effect:cmd-m1:provider-turn.start:run:thread:thread-1:ordinal:1"
    );

    let run = h.run(1);
    assert_eq!(run.id.as_str(), "run:thread:thread-1:ordinal:1");
    assert_eq!(run.status, RunStatus::Starting);
    assert_eq!(run.user_message_id.as_str(), "m1");
    assert_eq!(
        run.root_node_id.as_ref().unwrap().as_str(),
        "node:run:run%3Athread%3Athread-1%3Aordinal%3A1:root"
    );
    assert_eq!(
        run.active_attempt_id.as_ref().unwrap().as_str(),
        "run-attempt:run:run%3Athread%3Athread-1%3Aordinal%3A1:attempt:1"
    );
    assert_eq!(
        run.provider_thread_id.as_ref().unwrap().as_str(),
        "provider-thread:provider:codex:native-thread:pending%3Arun%3Athread%3Athread-1%3Aordinal%3A1"
    );

    let items = h.turn_items();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].id.as_str(), "turn-item:message:m1");
    assert_eq!(items[0].ordinal, 1_000_001);
    let TurnItemBody::UserMessage(user) = &items[0].body else {
        panic!("expected the user message item");
    };
    assert_eq!(user.input_intent, InputIntent::TurnStart);

    let shell = h.shell();
    assert_eq!(shell.status, ShellThreadStatus::Starting);
    assert_eq!(shell.active_run_id, Some(run.id.clone()));
    assert_eq!(shell.item_count, 1);
    assert_eq!(shell.visible_item_count, 1);
    assert!(shell.last_visited_at.flatten().is_some());

    // Same keys as the entities the TS server wrote for a real first run.
    let payloads: Vec<Value> = plan
        .events
        .iter()
        .map(|event| serde_json::to_value(event).unwrap()["payload"].clone())
        .collect();
    let by_type = |t: &str| {
        let at = plan
            .events
            .iter()
            .position(|e| e.body.event_type() == t)
            .unwrap();
        payloads[at].clone()
    };
    let mut ours = by_type("run.created");
    let mut theirs = ts_payload("run.created");
    // `workspacePreparation` only exists on deferred starts.
    theirs
        .as_object_mut()
        .unwrap()
        .remove("workspacePreparation");
    ours.as_object_mut().unwrap().remove("queuePosition");
    theirs.as_object_mut().unwrap().remove("queuePosition");
    assert_eq!(key_set(&ours), key_set(&theirs), "run.created keys");
    for t in ["run-attempt.created", "node.updated", "message.updated"] {
        assert_eq!(key_set(&by_type(t)), key_set(&ts_payload(t)), "{t} keys");
    }
}

#[test]
fn turn_started_moves_run_attempt_and_root_node_to_running() {
    let mut h = Harness::with_thread();
    h.dispatch(dispatch_message(
        "m1",
        "build it",
        json!({"type": "start_immediately"}),
    ))
    .unwrap();
    let plan = h.ingest(turn_started(1)).unwrap();
    assert!(event_types(&plan).contains(&"provider-turn.updated"));

    let run = h.run(1);
    assert_eq!(run.status, RunStatus::Running);
    assert_eq!(run.started_at, Some(h.now()));
    let projection = h.projection();
    let attempt = &projection.attempts[0];
    assert_eq!(attempt.status, RunAttemptStatus::Running);
    assert!(attempt.started_modes.is_some());
    assert_eq!(projection.nodes[0].status, NodeStatus::Running);
    assert_eq!(projection.provider_turns.len(), 1);
    assert_eq!(
        projection.thread.active_provider_thread_id, run.provider_thread_id,
        "the provider thread takes over once it is a real conversation"
    );

    let shell = h.shell();
    assert_eq!(shell.status, ShellThreadStatus::Running);
    assert_eq!(shell.activity_run_status, Some(Some(RunStatus::Running)));
}

#[test]
fn provider_items_are_numbered_and_upserted_by_id() {
    let mut h = running_thread();
    h.ingest(assistant_item(1, "item-a", "Working", true))
        .unwrap();
    h.ingest(assistant_item(1, "item-a", "Working on it.", false))
        .unwrap();
    h.ingest(assistant_item(1, "item-b", "Done", false))
        .unwrap();

    let items = h.turn_items();
    assert_eq!(items.len(), 3, "user message plus two assistant items");
    assert_eq!(items[1].ordinal, 1_000_002);
    assert_eq!(
        items[1].status,
        ItemStatus::Completed,
        "the second write replaced the first"
    );
    assert_eq!(items[2].ordinal, 1_000_003);
    assert_eq!(h.shell().visible_item_count, 3);
}

#[test]
fn a_finished_turn_waits_for_its_checkpoint_before_the_next_queued_run_starts() {
    let mut h = running_thread();
    // Two messages sent mid-turn on a provider that can queue but not steer.
    h.caps.turns = queue_only_caps();
    let q2 = h
        .dispatch(dispatch_message(
            "m2",
            "then this",
            json!({"type": "queue_after_active"}),
        ))
        .unwrap();
    assert_eq!(
        effect_types(&q2),
        Vec::<&str>::new(),
        "queuing starts nothing"
    );
    h.dispatch(dispatch_message(
        "m3",
        "and this",
        json!({"type": "queue_after_active"}),
    ))
    .unwrap();
    assert_eq!(h.run_status(2), RunStatus::Queued);
    assert_eq!(h.run(2).queue_position, Some(Some(1)));
    assert_eq!(h.run(3).queue_position, Some(Some(2)));
    assert_eq!(h.shell().status, ShellThreadStatus::Queued);

    // The turn ends: capture is enqueued and nothing starts yet.
    let ended = h.ingest(turn_ended(1, TurnOutcome::Completed)).unwrap();
    assert_eq!(effect_types(&ended), ["checkpoint.capture"]);
    assert_eq!(
        ended.effects[0].id,
        "effect:checkpoint.capture:run:thread:thread-1:ordinal:1"
    );
    assert_eq!(h.run_status(1), RunStatus::Completed);
    assert_eq!(h.run_status(2), RunStatus::Queued);

    // A message arriving now lines up behind the pending capture, as if the run were `waiting`.
    h.dispatch(dispatch_message(
        "m4",
        "late",
        json!({"type": "start_immediately"}),
    ))
    .unwrap();
    assert_eq!(h.run_status(4), RunStatus::Queued);
    assert_eq!(h.run(4).queue_position, Some(Some(3)));

    // The checkpoint lands: run 1 is stamped and run 2 (head of the queue) starts.
    let landed = h.ingest(capture_landed(1)).unwrap();
    assert!(event_types(&landed).contains(&"checkpoint.captured"));
    assert_eq!(effect_types(&landed), ["provider-turn.start"]);
    assert!(h.run(1).checkpoint_id.is_some());
    assert_eq!(h.run_status(2), RunStatus::Starting);
    assert_eq!(h.run(2).queue_position, Some(None));
    assert_eq!(h.run_status(3), RunStatus::Queued);
    let started_item = h
        .turn_items()
        .into_iter()
        .find(|item| item.id.as_str() == "turn-item:message:m2")
        .expect("the queued message gets its transcript row when it starts");
    let TurnItemBody::UserMessage(user) = &started_item.body else {
        panic!()
    };
    assert_eq!(user.input_intent, InputIntent::QueuedTurn);
    assert_eq!(started_item.ordinal, 2_000_001);
}

#[test]
fn queue_runs_one_at_a_time_in_order() {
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
    h.ingest(turn_ended(1, TurnOutcome::Completed)).unwrap();
    h.ingest(capture_landed(1)).unwrap();
    h.ingest(turn_started(2)).unwrap();
    h.ingest(turn_ended(2, TurnOutcome::Completed)).unwrap();
    assert_eq!(
        h.run_status(3),
        RunStatus::Queued,
        "waits for run 2's capture"
    );
    h.ingest(capture_landed(2)).unwrap();
    assert_eq!(h.run_status(3), RunStatus::Starting);
}

/// T3's `makeProviderFailureTurnItem`: a failed turn leaves one `error` row, `failed`, titled by
/// its class. (BG1: the adapters published a second copy, so a usage limit showed twice.)
#[test]
fn a_failed_turn_leaves_one_failure_item_titled_as_t3_titles_it() {
    for (class, title) in [
        ("usage_limit", "Usage limit reached"),
        ("provider_error", "Provider error"),
    ] {
        let mut h = running_thread();
        let failure = serde_json::from_value(json!({
            "class": class, "message": "Claude API rate limit reached. Try again later.",
            "code": "api_error_429", "retryable": true
        }))
        .unwrap();
        h.ingest(turn_ended(1, TurnOutcome::Failed(failure)))
            .unwrap();
        let errors: Vec<_> = h
            .turn_items()
            .into_iter()
            .filter(|item| matches!(item.body, TurnItemBody::Error(_)))
            .collect();
        assert_eq!(errors.len(), 1, "{class}");
        assert_eq!(errors[0].status, ItemStatus::Failed);
        assert_eq!(errors[0].title.as_deref(), Some(title));
        // T3 finds the turn's limit notices by the failure's provider turn.
        assert!(errors[0].provider_turn_id.is_some(), "{class}");
    }
}

#[test]
fn a_failed_turn_holds_the_queue_and_the_shell_shows_the_error() {
    let mut h = running_thread();
    h.caps.turns = queue_only_caps();
    h.dispatch(dispatch_message(
        "m2",
        "two",
        json!({"type": "queue_after_active"}),
    ))
    .unwrap();
    let failure: kiln_protocol::orchestration::ProviderFailure = serde_json::from_value(json!({
        "class": "provider_error", "message": "the model fell over", "code": "boom", "retryable": false
    }))
    .unwrap();
    let plan = h
        .ingest(turn_ended(1, TurnOutcome::Failed(failure)))
        .unwrap();

    assert_eq!(h.run_status(1), RunStatus::Failed);
    assert_eq!(
        effect_types(&plan),
        Vec::<&str>::new(),
        "no capture for a failed run"
    );
    assert_eq!(
        h.run(2).queue_held,
        Some(true),
        "a failure holds waiting work for a person"
    );
    assert_eq!(h.run_status(2), RunStatus::Queued);
    let shell = h.shell();
    assert_eq!(
        shell.last_error,
        Some(Some("the model fell over".to_owned()))
    );
    assert_eq!(shell.last_error_code, Some(Some("boom".to_owned())));

    // Resuming releases the hold and starts the head of the queue.
    let plan = h
        .dispatch(json!({"type": "queue.resume", "commandId": "resume", "threadId": THREAD}))
        .unwrap();
    assert_eq!(effect_types(&plan), ["provider-turn.start"]);
    assert_eq!(h.run_status(2), RunStatus::Starting);
}

#[test]
fn interrupt_asks_the_provider_to_stop_then_the_confirmation_ends_the_run() {
    let mut h = running_thread();
    let plan = h
        .dispatch(json!({"type": "run.interrupt", "commandId": "stop-1", "threadId": THREAD, "runId": run_id(1)}))
        .unwrap();
    assert_eq!(event_types(&plan), ["turn-item.updated"]);
    assert_eq!(effect_types(&plan), ["provider-turn.interrupt"]);
    let TurnItemBody::RunInterruptRequest(request) = &h
        .item_of(|b| matches!(b, TurnItemBody::RunInterruptRequest(_)))[0]
        .body
        .clone()
    else {
        panic!()
    };
    assert_eq!(request.message, "Stopped by user");
    assert_eq!(
        h.run_status(1),
        RunStatus::Running,
        "the run ends when the provider confirms"
    );
    assert_eq!(h.shell().latest_run_stop_requested, Some(true));

    let ended = h.ingest(turn_ended(1, TurnOutcome::Interrupted)).unwrap();
    assert_eq!(h.run_status(1), RunStatus::Interrupted);
    assert!(effect_types(&ended).contains(&"checkpoint.capture"));
    assert_eq!(h.shell().status, ShellThreadStatus::Interrupted);
    assert_eq!(
        h.item_of(|b| matches!(b, TurnItemBody::RunInterruptResult(_)))
            .len(),
        1
    );
}

#[test]
fn interrupting_a_run_that_never_reached_the_provider_ends_it_at_once() {
    let mut h = Harness::with_thread();
    h.dispatch(dispatch_message(
        "m1",
        "build it",
        json!({"type": "start_immediately"}),
    ))
    .unwrap();
    let plan = h
        .dispatch(json!({"type": "run.interrupt", "commandId": "stop-1", "threadId": THREAD, "runId": run_id(1)}))
        .unwrap();
    assert_eq!(h.run_status(1), RunStatus::Interrupted);
    assert!(effect_types(&plan).is_empty());
    assert_eq!(
        h.projection().attempts[0].status,
        RunAttemptStatus::Interrupted
    );
    assert_eq!(h.shell().status, ShellThreadStatus::Interrupted);
}

#[test]
fn interrupting_an_unknown_or_finished_run_is_rejected() {
    let mut h = running_thread();
    let error = h
        .dispatch(json!({"type": "run.interrupt", "commandId": "x", "threadId": THREAD, "runId": "run:thread:thread-1:ordinal:9"}))
        .unwrap_err();
    assert!(matches!(error, Rejection::RunNotInterruptible(_)));
    h.ingest(turn_ended(1, TurnOutcome::Completed)).unwrap();
    h.ingest(capture_landed(1)).unwrap();
    let error = h
        .dispatch(json!({"type": "run.interrupt", "commandId": "y", "threadId": THREAD, "runId": run_id(1)}))
        .unwrap_err();
    assert!(matches!(error, Rejection::RunNotInterruptible(_)));
}

#[test]
fn stop_with_hold_queue_keeps_queued_messages_until_the_queue_resumes() {
    let mut h = running_thread();
    h.caps.turns = queue_only_caps();
    h.dispatch(dispatch_message(
        "m2",
        "two",
        json!({"type": "queue_after_active"}),
    ))
    .unwrap();
    let plan = h
        .dispatch(json!({"type": "thread.stop", "commandId": "stop", "threadId": THREAD}))
        .unwrap();
    assert_eq!(effect_types(&plan), ["provider-turn.interrupt"]);
    assert_eq!(h.run(2).queue_held, Some(true));

    h.ingest(turn_ended(1, TurnOutcome::Interrupted)).unwrap();
    assert_eq!(
        h.run_status(2),
        RunStatus::Queued,
        "a stopped thread does not drain its queue"
    );

    h.dispatch(json!({"type": "queue.resume", "commandId": "resume", "threadId": THREAD}))
        .unwrap();
    assert_eq!(h.run_status(2), RunStatus::Starting);
}

#[test]
fn stopping_an_idle_thread_succeeds_without_events() {
    let mut h = Harness::with_thread();
    let plan = h
        .dispatch(json!({"type": "thread.stop", "commandId": "stop", "threadId": THREAD}))
        .unwrap();
    assert!(plan.events.is_empty() && plan.effects.is_empty());
}

#[test]
fn a_plain_interrupt_lets_the_queue_drain() {
    let mut h = running_thread();
    h.caps.turns = queue_only_caps();
    h.dispatch(dispatch_message(
        "m2",
        "two",
        json!({"type": "queue_after_active"}),
    ))
    .unwrap();
    h.dispatch(json!({"type": "run.interrupt", "commandId": "stop", "threadId": THREAD, "runId": run_id(1)}))
        .unwrap();
    let plan = h.ingest(turn_ended(1, TurnOutcome::Interrupted)).unwrap();
    assert_eq!(h.run_status(2), RunStatus::Starting);
    assert!(effect_types(&plan).contains(&"provider-turn.start"));
}

#[test]
fn steer_when_the_provider_can_steer_otherwise_queue() {
    // Explicit steer_active against a provider that steers.
    let mut h = running_thread();
    let plan = h
        .dispatch(dispatch_message(
            "m2",
            "use rust",
            json!({"type": "steer_active", "targetRunId": run_id(1)}),
        ))
        .unwrap();
    assert_eq!(event_types(&plan), ["message.updated", "turn-item.updated"]);
    assert_eq!(effect_types(&plan), ["provider-turn.steer"]);
    let steer = h
        .turn_items()
        .into_iter()
        .find(|i| i.id.as_str() == "turn-item:message:m2")
        .unwrap();
    let TurnItemBody::UserMessage(user) = &steer.body else {
        panic!()
    };
    assert_eq!(user.input_intent, InputIntent::Steer);
    assert_eq!(
        h.projection().runs.len(),
        1,
        "a steer joins the running turn"
    );

    // A provider that cannot steer takes the same message after the turn.
    let mut h = running_thread();
    h.caps.turns = queue_only_caps();
    let plan = h
        .dispatch(dispatch_message(
            "m2",
            "use rust",
            json!({"type": "steer_active", "targetRunId": run_id(1)}),
        ))
        .unwrap();
    assert_eq!(effect_types(&plan), Vec::<&str>::new());
    assert_eq!(h.run_status(2), RunStatus::Queued);

    // A provider with no way to take it at all refuses.
    let mut h = running_thread();
    h.caps.turns = Default::default();
    let error = h
        .dispatch(dispatch_message(
            "m2",
            "use rust",
            json!({"type": "steer_active", "targetRunId": run_id(1)}),
        ))
        .unwrap_err();
    assert!(matches!(error, Rejection::Unsupported(_)));
}

#[test]
fn delivery_intent_auto_picks_steer_queue_or_start_from_the_runs_state() {
    let auto = |id: &str| {
        let mut command = dispatch_message(id, "next", json!({"type": "start_immediately"}));
        command["deliveryIntent"] = json!("auto");
        command
    };

    // Nothing active: start.
    let mut h = Harness::with_thread();
    let plan = h.dispatch(auto("m1")).unwrap();
    assert_eq!(effect_types(&plan), ["provider-turn.start"]);

    // Active run still starting (no provider turn yet): queue, even for a steering provider.
    let plan = h.dispatch(auto("m2")).unwrap();
    assert!(effect_types(&plan).is_empty());
    assert_eq!(h.run_status(2), RunStatus::Queued);

    // A running turn on a steering provider: steer.
    let mut h = running_thread();
    let plan = h.dispatch(auto("m2")).unwrap();
    assert_eq!(effect_types(&plan), ["provider-turn.steer"]);

    // A running turn on a provider that can only queue: queue.
    let mut h = running_thread();
    h.caps.turns = queue_only_caps();
    h.dispatch(auto("m2")).unwrap();
    assert_eq!(h.run_status(2), RunStatus::Queued);

    // Explicit steer intent against a run that is still starting is refused.
    let mut h = Harness::with_thread();
    h.dispatch(auto("m1")).unwrap();
    let mut steer = auto("m2");
    steer["deliveryIntent"] = json!("steer");
    let error = h.dispatch(steer).unwrap_err();
    assert!(matches!(error, Rejection::CannotSteer { .. }));
}

#[test]
fn a_slash_command_never_steers() {
    let mut h = running_thread();
    h.dispatch(dispatch_message(
        "m2",
        "/compact",
        json!({"type": "steer_active", "targetRunId": run_id(1)}),
    ))
    .unwrap();
    assert_eq!(h.run_status(2), RunStatus::Queued);
}

#[test]
fn a_user_send_releases_a_held_queue_and_an_idle_thread_starts_the_new_message_first() {
    let mut h = running_thread();
    h.caps.turns = queue_only_caps();
    h.dispatch(dispatch_message(
        "m2",
        "two",
        json!({"type": "queue_after_active"}),
    ))
    .unwrap();
    h.dispatch(json!({"type": "thread.stop", "commandId": "stop", "threadId": THREAD}))
        .unwrap();
    h.ingest(turn_ended(1, TurnOutcome::Interrupted)).unwrap();
    assert_eq!(h.run(2).queue_held, Some(true));

    // The thread is idle, so the new message starts at once; the release lets run 2 follow it.
    h.dispatch(dispatch_message(
        "m3",
        "three",
        json!({"type": "start_immediately"}),
    ))
    .unwrap();
    assert_eq!(h.run_status(3), RunStatus::Starting);
    assert_eq!(h.run_status(2), RunStatus::Queued);
    assert_eq!(h.run(2).queue_held, Some(false));
}

#[test]
fn explicit_queue_marks_the_run() {
    let mut h = running_thread();
    h.caps.turns = queue_only_caps();
    let mut queued = dispatch_message("m2", "two", json!({"type": "queue_after_active"}));
    queued["explicitQueue"] = json!(true);
    h.dispatch(queued).unwrap();
    assert_eq!(h.run(2).explicit_queue, Some(true));
}

#[test]
fn messages_to_an_archived_or_deleted_thread_are_rejected() {
    let mut h = Harness::with_thread();
    h.dispatch(json!({"type": "thread.archive", "commandId": "a", "threadId": THREAD}))
        .unwrap();
    let error = h
        .dispatch(dispatch_message(
            "m1",
            "hi",
            json!({"type": "start_immediately"}),
        ))
        .unwrap_err();
    assert!(matches!(error, Rejection::ThreadArchived(_)));

    let mut h = Harness::with_thread();
    h.dispatch(json!({"type": "thread.delete", "commandId": "d", "threadId": THREAD}))
        .unwrap();
    let error = h
        .dispatch(dispatch_message(
            "m1",
            "hi",
            json!({"type": "start_immediately"}),
        ))
        .unwrap_err();
    assert!(matches!(error, Rejection::ThreadDeleted(_)));
}

#[test]
fn a_message_ends_a_settled_threads_settlement() {
    let mut h = Harness::with_thread();
    h.dispatch(json!({"type": "thread.settle", "commandId": "s", "threadId": THREAD}))
        .unwrap();
    let plan = h
        .dispatch(dispatch_message(
            "m1",
            "back again",
            json!({"type": "start_immediately"}),
        ))
        .unwrap();
    assert!(event_types(&plan).contains(&"thread.unsettled"));
    assert_eq!(h.shell().settled_at, None);
}

#[test]
fn a_thread_with_a_running_or_queued_run_cannot_be_settled() {
    let mut h = running_thread();
    let error = h
        .dispatch(json!({"type": "thread.settle", "commandId": "s", "threadId": THREAD}))
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "Thread thread-1 is still running. Stop it before settling."
    );
}

#[test]
fn a_title_seed_on_the_first_message_asks_for_a_generated_title() {
    let mut h = Harness::with_thread();
    let mut first = dispatch_message(
        "m1",
        "fix the build please",
        json!({"type": "start_immediately"}),
    );
    first["titleSeed"] = json!("fix the build please");
    let plan = h.dispatch(first).unwrap();
    assert!(effect_types(&plan).contains(&"thread-title.generate"));
    assert_eq!(h.projection().thread.title, "fix the build please");
}

#[test]
fn event_stream_replayed_into_a_fresh_projection_matches_the_decided_one() {
    // The server and the client both run `apply`; replaying the log must give the same state.
    let mut h = running_thread();
    h.ingest(assistant_item(1, "a", "ok", false)).unwrap();
    h.ingest(turn_ended(1, TurnOutcome::Completed)).unwrap();
    h.ingest(capture_landed(1)).unwrap();

    let mut replay = None;
    for event in &h.events {
        if let EventBody::ThreadCreated(thread) = &event.body {
            replay = Some(kiln_domain::empty_projection(
                (**thread).clone(),
                event.occurred_at,
            ));
        }
        kiln_domain::apply(replay.as_mut().unwrap(), event);
    }
    assert_eq!(replay.as_ref(), h.projection.as_ref());
    // And the wire encoding of every event survives a round trip.
    for event in &h.events {
        let json = serde_json::to_value(event).unwrap();
        let back: kiln_protocol::orchestration::DomainEvent = serde_json::from_value(json).unwrap();
        assert_eq!(&back, event);
    }
}

#[allow(dead_code)]
fn _unused(_: ProviderInput) {}

fn deferred(id: &str) -> Value {
    dispatch_message(
        id,
        "build it",
        json!({"type": "defer_start", "workspaceStrategy": {"type": "worktree", "baseRef": "main"}}),
    )
}

fn prepared(kind: &str, extra: Value) -> Value {
    let mut command = json!({
        "type": kind, "commandId": format!("cmd-{kind}"), "threadId": THREAD,
        "runId": run_id(1),
    });
    for (key, value) in extra.as_object().unwrap() {
        command[key] = value.clone();
    }
    command
}

#[test]
fn a_deferred_message_makes_a_preparing_run_that_waits_for_its_workspace() {
    let mut h = Harness::with_thread();
    let plan = h.dispatch(deferred("m1")).unwrap();
    assert!(plan.effects.is_empty(), "nothing starts before the release");
    assert!(
        !event_types(&plan).contains(&"checkpoint-scope.created"),
        "{:?}",
        event_types(&plan)
    );
    assert_eq!(h.run_status(1), RunStatus::Preparing);
    assert_eq!(
        serde_json::to_value(&h.run(1).workspace_preparation).unwrap(),
        json!({"type": "worktree", "baseRef": "main"})
    );
    let rows: Vec<_> = h.turn_items().into_iter().map(|i| &i.body).collect();
    assert!(rows.iter().any(|b| matches!(
        b,
        TurnItemBody::CommandExecution(c) if c.input == "Preparing workspace"
    )));
    // Preparing counts as active: a second message queues behind it.
    let queued = h
        .dispatch(dispatch_message(
            "m2",
            "more",
            json!({"type": "start_immediately"}),
        ))
        .unwrap();
    assert!(queued.effects.is_empty());
    assert_eq!(h.run_status(2), RunStatus::Queued);
}

#[test]
fn releasing_a_prepared_run_starts_it_and_progress_retitles_the_row() {
    let mut h = Harness::with_thread();
    h.dispatch(deferred("m1")).unwrap();
    h.dispatch(prepared(
        "prepared-run.progress",
        json!({"phase": "worktree"}),
    ))
    .unwrap();
    let title = |h: &Harness| {
        h.turn_items()
            .into_iter()
            .find(|i| matches!(&i.body, TurnItemBody::CommandExecution(_)))
            .unwrap()
            .title
            .clone()
    };
    assert_eq!(title(&h).as_deref(), Some("Preparing worktree"));
    h.dispatch(prepared("prepared-run.progress", json!({"phase": "setup"})))
        .unwrap();
    assert_eq!(title(&h).as_deref(), Some("Starting setup script"));

    let plan = h
        .dispatch(prepared("prepared-run.release", json!({})))
        .unwrap();
    assert_eq!(effect_types(&plan), ["provider-turn.start"]);
    assert_eq!(h.run_status(1), RunStatus::Starting);
    assert!(
        event_types(&plan).contains(&"checkpoint-scope.created"),
        "the checkpoint scope is made once the workspace exists"
    );
    let item = h
        .turn_items()
        .into_iter()
        .find(|i| matches!(&i.body, TurnItemBody::CommandExecution(_)))
        .unwrap();
    assert_eq!(item.status, ItemStatus::Completed);
    // Released twice is refused: it is no longer preparing.
    let again = h
        .dispatch(prepared("prepared-run.release", json!({})))
        .unwrap_err();
    assert!(
        again
            .to_string()
            .contains("not awaiting workspace preparation"),
        "{again}"
    );
}

#[test]
fn a_preparing_run_can_fail_and_the_failure_closes_the_row() {
    let mut h = Harness::with_thread();
    h.dispatch(deferred("m1")).unwrap();
    let failure = kiln_protocol::orchestration::ProviderFailure {
        class: kiln_protocol::orchestration::ProviderFailureClass::ValidationError,
        message: "Setup script failed".into(),
        code: Some("workspace_preparation_failed".into()),
        retryable: Some(false),
        reset_at: None,
        verification_url: None,
    };
    h.ingest(turn_ended(1, TurnOutcome::Failed(failure)))
        .unwrap();
    assert_eq!(h.run_status(1), RunStatus::Failed);
    let item = h
        .turn_items()
        .into_iter()
        .find(|i| matches!(&i.body, TurnItemBody::CommandExecution(_)))
        .unwrap();
    assert_eq!(item.status, ItemStatus::Failed);
}

fn session(
    status: &str,
    phase: Option<&str>,
    last_error: Option<&str>,
) -> kiln_protocol::orchestration::ProviderSession {
    serde_json::from_value(json!({
        "id": "provider-session:codex:thread-1", "driver": "codex", "providerInstanceId": "codex",
        "status": status, "cwd": "/work", "model": "m",
        "capabilities": live_capability_set(),
        "startupPhase": phase,
        "createdAt": "2026-01-01T00:00:00.000Z", "updatedAt": "2026-01-01T00:00:00.000Z",
        "lastError": last_error,
    }))
    .unwrap()
}

fn live_capability_set() -> Value {
    fixture("stored_events.json")
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["event"]["type"] == "provider-session.attached")
        .map(|e| e["event"]["payload"]["capabilities"].clone())
        .expect("a captured session carries its capabilities")
}

#[test]
fn a_session_update_attaches_then_updates_the_sessions_record() {
    let mut h = Harness::with_thread();
    let attached = h
        .ingest(ProviderInput::SessionUpdated(Box::new(session(
            "starting",
            Some("launch"),
            None,
        ))))
        .unwrap();
    assert_eq!(event_types(&attached), ["provider-session.attached"]);
    let updated = h
        .ingest(ProviderInput::SessionUpdated(Box::new(session(
            "error",
            None,
            Some("it died"),
        ))))
        .unwrap();
    assert_eq!(event_types(&updated), ["provider-session.updated"]);
    let record = &h.projection().provider_sessions[0];
    assert_eq!(serde_json::to_value(record.status).unwrap(), "error");
    assert_eq!(record.last_error.as_deref(), Some("it died"));
}

/// A provider-started turn (a background task reported back) is a message the provider made,
/// carrying its notification. Its row is T3's `notification` item, not a user message
/// (`notificationTurnItem`), and it starts at once on an idle thread.
#[test]
fn a_provider_wake_message_shows_as_its_notification() {
    let mut h = Harness::with_thread();
    let mut command = dispatch_message(
        "wake-1",
        "Background command \"sleep\" completed (exit code 0)",
        json!({"type": "queue_after_active"}),
    );
    command["createdBy"] = json!("agent");
    command["creationSource"] = json!("provider");
    command["notification"] = json!({
        "source": {"kind": "command"}, "outcome": "completed",
        "summary": "Command \"sleep\" finished (exit 0)",
    });
    h.dispatch(command).unwrap();
    assert_eq!(h.run_status(1), RunStatus::Starting);
    let rows = h.item_of(|b| matches!(b, TurnItemBody::Notification(_)));
    let [row] = rows.as_slice() else {
        panic!("{:?}", h.turn_items())
    };
    let TurnItemBody::Notification(notification) = &row.body else {
        unreachable!()
    };
    assert_eq!(notification.summary, "Command \"sleep\" finished (exit 0)");
    assert!(
        h.item_of(|b| matches!(b, TurnItemBody::UserMessage(_)))
            .is_empty()
    );
    // The message itself keeps its text and notification.
    assert!(h.projection().messages[0].notification.is_some());
}

/// The background work a provider still runs lands on the thread's provider thread
/// (`pendingBackgroundTasks`) and on the thread's shell, where clients read it.
#[test]
fn background_work_lands_on_the_provider_thread_and_the_shell() {
    let mut h = Harness::with_thread();
    h.dispatch(dispatch_message(
        "m1",
        "build it",
        json!({"type": "start_immediately"}),
    ))
    .unwrap();
    h.ingest(turn_started(1)).unwrap();
    let task = serde_json::from_value(json!({
        "kind": "command", "taskId": "bnwpph4sl", "description": "Sleep", "awaited": true,
    }))
    .unwrap();
    let plan = h
        .ingest(ProviderInput::BackgroundTasks { tasks: vec![task] })
        .unwrap();
    assert_eq!(event_types(&plan), ["provider-thread.updated"]);
    let pending = h.projection().provider_threads[0]
        .pending_background_tasks
        .clone()
        .unwrap();
    assert_eq!(pending[0].task_id, "bnwpph4sl");
    assert_eq!(pending[0].awaited, Some(true));
    assert_eq!(
        h.shell().pending_background_tasks.unwrap()[0].task_id,
        "bnwpph4sl"
    );

    h.ingest(ProviderInput::BackgroundTasks { tasks: vec![] })
        .unwrap();
    assert_eq!(h.shell().pending_background_tasks, Some(vec![]));
}

#[test]
fn title_completion_only_applies_to_the_current_request() {
    let mut h = Harness::with_thread();
    let regenerate = |id: &str| {
        json!({
            "type": "thread.metadata.update", "threadId": "thread-1",
            "commandId": id, "regenerateTitle": true,
        })
    };
    let complete = |id: &str| {
        json!({
            "type": "thread.title.regeneration.complete", "threadId": "thread-1",
            "commandId": format!("{id}:title-complete"), "requestId": id,
            "title": "Generated title", "outcome": {"status": "renamed"},
        })
    };
    h.dispatch(regenerate("old")).unwrap();
    h.dispatch(json!({
        "type": "thread.metadata.update", "threadId": "thread-1",
        "commandId": "rename", "title": "My title",
    }))
    .unwrap();
    assert!(h.dispatch(complete("old")).unwrap().events.is_empty());
    assert_eq!(h.projection().thread.title, "My title");
    h.dispatch(regenerate("current")).unwrap();
    assert_eq!(h.dispatch(complete("current")).unwrap().events.len(), 1);
    let thread = &h.projection().thread;
    assert_eq!(thread.title, "Generated title");
    assert_eq!(thread.title_renamed, Some(false));
    assert_eq!(thread.title_regeneration, Some(None));
    let outcome = thread
        .last_title_regeneration
        .as_ref()
        .unwrap()
        .as_ref()
        .unwrap();
    assert_eq!(outcome["status"], "renamed");
    assert_eq!(outcome["requestId"], "current");
    assert!(outcome["completedAt"].is_string());
}

/// The CLI has the prompt and takes the turn up whatever Kiln says.
#[test]
fn a_terminal_turn_that_has_not_begun_is_not_shown_as_stopped() {
    let mut h = Harness::with_thread();
    h.dispatch(dispatch_message(
        "m1",
        "build it",
        json!({"type": "start_immediately"}),
    ))
    .unwrap();
    h.caps.terminal = true;
    let stop = json!({"type": "thread.stop", "commandId": "stop", "threadId": "thread-1"});
    let refused = h.dispatch(serde_json::from_value(stop).unwrap());
    assert!(matches!(refused, Err(Rejection::TerminalThread(_))));
    assert_eq!(h.run(1).status, RunStatus::Starting);
}

#[test]
fn a_stop_the_provider_ignores_is_told_of_while_the_run_goes_on() {
    let unanswered = || ProviderInput::StopUnanswered {
        run_id: run_id(1),
        notice_id: "notice".into(),
        message: "It goes on.".into(),
    };
    let mut h = Harness::with_thread();
    h.dispatch(dispatch_message(
        "m1",
        "build it",
        json!({"type": "start_immediately"}),
    ))
    .unwrap();
    h.ingest(turn_started(1)).unwrap();
    assert!(event_types(&h.ingest(unanswered()).unwrap()).is_empty());

    let stop = json!({"type": "thread.stop", "commandId": "stop", "threadId": "thread-1"});
    h.dispatch(serde_json::from_value(stop).unwrap()).unwrap();
    let plan = h.ingest(unanswered()).unwrap();
    assert_eq!(
        event_types(&plan),
        ["turn-item.updated", "turn-item.updated"]
    );
    assert_eq!(h.run(1).status, RunStatus::Running);

    // Told too late: the run is over.
    h.ingest(turn_ended(1, TurnOutcome::Interrupted)).unwrap();
    assert!(event_types(&h.ingest(unanswered()).unwrap()).is_empty());
}
