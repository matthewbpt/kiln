//! Approvals and questions: a provider opens one, the user answers, the provider is told.

mod support;

use kiln_domain::Rejection;
use kiln_protocol::orchestration::{
    ItemStatus, NodeStatus, RunStatus, RuntimeRequestKind, RuntimeRequestStatus, TurnItemBody,
};
use serde_json::json;
use support::*;

fn respond(request: &str, extra: serde_json::Value) -> serde_json::Value {
    let mut command = json!({
        "type": "runtime-request.respond",
        "commandId": format!("answer-{request}"),
        "threadId": THREAD,
        "requestId": request,
    });
    for (key, value) in extra.as_object().unwrap() {
        command[key] = value.clone();
    }
    command
}

#[test]
fn an_opened_approval_shows_in_the_shell_until_it_is_answered() {
    let mut h = running_thread();
    let plan = h
        .ingest(approval_opened(1, "rr-1", live_capability()))
        .unwrap();
    assert_eq!(
        event_types(&plan),
        [
            "runtime-request.updated",
            "node.updated",
            "turn-item.updated"
        ]
    );
    let request = &h.projection().runtime_requests[0];
    assert_eq!(request.status, RuntimeRequestStatus::Pending);
    let node = h
        .projection()
        .nodes
        .iter()
        .find(|node| node.id == request.node_id)
        .unwrap();
    assert_eq!(node.status, NodeStatus::Waiting);
    let item = h.item_of(|b| matches!(b, TurnItemBody::ApprovalRequest(_)))[0];
    assert_eq!(item.status, ItemStatus::Waiting);
    assert_eq!(item.id.as_str(), "turn-item:runtime-request:rr-1");

    let pending = h
        .shell()
        .pending_runtime_request
        .expect("a pending request");
    assert_eq!(pending.id.as_str(), "rr-1");
    assert_eq!(pending.kind, RuntimeRequestKind::Command);
    assert_eq!(pending.blocking, Some(true));
    // The run itself keeps running: only the node and item wait.
    assert_eq!(
        h.shell().activity_run_status,
        Some(Some(kiln_protocol::orchestration::RunStatus::Running))
    );

    // Answering resolves everything and asks the worker to tell the provider.
    let plan = h
        .dispatch(respond("rr-1", json!({"decision": "acceptForSession"})))
        .unwrap();
    assert_eq!(
        event_types(&plan),
        [
            "runtime-request.updated",
            "node.updated",
            "turn-item.updated"
        ]
    );
    assert_eq!(effect_types(&plan), ["runtime-request.respond"]);
    assert_eq!(
        plan.effects[0].id,
        "effect:answer-rr-1:runtime-request.respond:rr-1"
    );
    let request = &h.projection().runtime_requests[0];
    assert_eq!(request.status, RuntimeRequestStatus::Resolved);
    assert!(request.resolved_at.is_some());
    let item = h.item_of(|b| matches!(b, TurnItemBody::ApprovalRequest(_)))[0];
    assert_eq!(item.status, ItemStatus::Completed);
    assert!(h.shell().pending_runtime_request.is_none());
}

#[test]
fn declining_cancels_the_node_and_item() {
    let mut h = running_thread();
    h.ingest(approval_opened(1, "rr-1", live_capability()))
        .unwrap();
    h.dispatch(respond(
        "rr-1",
        json!({"decision": "decline", "feedback": "not that"}),
    ))
    .unwrap();
    let item = h.item_of(|b| matches!(b, TurnItemBody::ApprovalRequest(_)))[0];
    assert_eq!(item.status, ItemStatus::Cancelled);
    assert_eq!(
        h.projection().runtime_requests[0].feedback.as_deref(),
        Some("not that")
    );
}

#[test]
fn feedback_needs_a_declined_live_approval_that_supports_it() {
    let mut h = running_thread();
    h.ingest(approval_opened(1, "rr-1", live_capability()))
        .unwrap();
    let error = h
        .dispatch(respond(
            "rr-1",
            json!({"decision": "accept", "feedback": "hm"}),
        ))
        .unwrap_err();
    assert_eq!(error, Rejection::InvalidFeedback);

    let mut h = running_thread();
    h.ingest(approval_opened(
        1,
        "rr-2",
        json!({"type": "live", "providerSessionId": "provider-session:codex:thread-1"}),
    ))
    .unwrap();
    let error = h
        .dispatch(respond(
            "rr-2",
            json!({"decision": "decline", "feedback": "no"}),
        ))
        .unwrap_err();
    assert_eq!(error, Rejection::InvalidFeedback);
}

#[test]
fn answering_an_unknown_request_is_rejected() {
    let mut h = running_thread();
    let error = h
        .dispatch(respond("nope", json!({"decision": "accept"})))
        .unwrap_err();
    assert_eq!(error.to_string(), "Runtime request nope was not found.");
}

#[test]
fn answering_twice_is_rejected_with_the_requests_status() {
    let mut h = running_thread();
    h.ingest(approval_opened(1, "rr-1", live_capability()))
        .unwrap();
    h.dispatch(respond("rr-1", json!({"decision": "accept"})))
        .unwrap();
    let error = h
        .dispatch(respond("rr-1", json!({"decision": "accept"})))
        .unwrap_err();
    assert_eq!(error.to_string(), "Runtime request rr-1 is resolved.");
}

#[test]
fn a_request_that_cannot_survive_a_restart_says_why() {
    let mut h = running_thread();
    h.ingest(approval_opened(
        1,
        "rr-1",
        json!({"type": "not_resumable", "reason": "The session ended; ask again."}),
    ))
    .unwrap();
    let error = h
        .dispatch(respond("rr-1", json!({"decision": "accept"})))
        .unwrap_err();
    assert_eq!(error.to_string(), "The session ended; ask again.");
}

#[test]
fn a_turn_ending_cancels_requests_still_waiting() {
    let mut h = running_thread();
    h.ingest(approval_opened(1, "rr-1", live_capability()))
        .unwrap();
    h.ingest(turn_ended(1, kiln_domain::TurnOutcome::Interrupted))
        .unwrap();
    assert_eq!(
        h.projection().runtime_requests[0].status,
        RuntimeRequestStatus::Cancelled
    );
    assert!(h.shell().pending_runtime_request.is_none());
    let item = h.item_of(|b| matches!(b, TurnItemBody::ApprovalRequest(_)))[0];
    assert_eq!(item.status, ItemStatus::Interrupted);
}

#[test]
fn a_thread_waiting_on_an_approval_cannot_be_settled() {
    let mut h = running_thread();
    h.ingest(approval_opened(1, "rr-1", live_capability()))
        .unwrap();
    let error = h
        .dispatch(json!({"type": "thread.settle", "commandId": "s", "threadId": THREAD}))
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "Thread thread-1 is waiting on an approval or question. Answer it before settling."
    );
}

#[test]
fn a_native_answers_object_is_stored_and_forwarded_as_the_bare_array() {
    let mut h = running_thread();
    h.ingest(question_opened(1, "rr-1", live_capability()))
        .unwrap();
    let plan = h
        .dispatch(respond(
            "rr-1",
            json!({"answers": {"q": {"answers": ["A", "B"]}, "r": "x", "s": ["y"]}}),
        ))
        .unwrap();
    let expected = json!({"q": ["A", "B"], "r": "x", "s": ["y"]});
    assert_eq!(
        serde_json::to_value(h.projection().runtime_requests[0].answers.clone()).unwrap(),
        expected
    );
    let kiln_domain::Effect::RuntimeRequestRespond { answers, .. } = &plan.effects[0].request
    else {
        panic!("a respond effect");
    };
    assert_eq!(serde_json::to_value(answers).unwrap(), expected);
    let item = h.item_of(|b| matches!(b, TurnItemBody::UserInputRequest(_)))[0];
    let TurnItemBody::UserInputRequest(body) = &item.body else {
        unreachable!()
    };
    assert_eq!(body.question_answer.as_ref().unwrap()["answers"], expected);
}

#[test]
fn other_answer_values_are_rejected_without_events() {
    let mut h = running_thread();
    h.ingest(question_opened(1, "rr-1", live_capability()))
        .unwrap();
    for bad in [
        json!(3),
        json!({"answers": "A"}),
        json!({"other": ["A"]}),
        json!([1]),
    ] {
        let error = h
            .dispatch(respond("rr-1", json!({"answers": {"q": bad}})))
            .unwrap_err();
        assert_eq!(error, Rejection::InvalidAnswers);
    }
    assert_eq!(
        h.projection().runtime_requests[0].status,
        RuntimeRequestStatus::Pending
    );
}

/// A harness whose running turn asked a question by message (Codex's `delivery: "async"`).
fn asked_by_message(turns: kiln_domain::TurnCaps) -> Harness {
    let mut h = Harness::with_thread_and_caps(turns);
    h.dispatch(dispatch_message(
        "m1",
        "build it",
        json!({"type": "start_immediately"}),
    ))
    .unwrap();
    h.ingest(turn_started(1)).unwrap();
    h.ingest(question_opened(1, "rr-1", json!({"type": "message"})))
        .unwrap();
    h
}

fn request_status(h: &Harness) -> RuntimeRequestStatus {
    h.projection().runtime_requests[0].status
}

fn message_texts(h: &Harness) -> Vec<&str> {
    h.projection()
        .messages
        .iter()
        .map(|message| message.text.as_str())
        .collect()
}

#[test]
fn a_question_asked_by_message_outlives_its_turn() {
    for outcome in [
        kiln_domain::TurnOutcome::Completed,
        kiln_domain::TurnOutcome::Interrupted,
    ] {
        let mut h = asked_by_message(steering_caps());
        h.ingest(turn_ended(1, outcome)).unwrap();
        assert_eq!(request_status(&h), RuntimeRequestStatus::Pending);
        let item = h.item_of(|b| matches!(b, TurnItemBody::UserInputRequest(_)))[0];
        assert_eq!(item.status, ItemStatus::Waiting);
        let request = &h.projection().runtime_requests[0];
        let node = h
            .projection()
            .nodes
            .iter()
            .find(|node| node.id == request.node_id)
            .unwrap();
        assert_eq!(node.status, NodeStatus::Waiting);
        assert!(!node.counts_for_run);
        assert_eq!(
            h.shell().pending_runtime_request.unwrap().blocking,
            Some(false)
        );
    }
}

#[test]
fn answering_by_message_steers_the_running_turn() {
    let mut h = asked_by_message(steering_caps());
    let plan = h
        .dispatch(respond("rr-1", json!({"answers": {"0": "x", "q": " A "}})))
        .unwrap();
    assert_eq!(request_status(&h), RuntimeRequestStatus::Resolved);
    let item = h.item_of(|b| matches!(b, TurnItemBody::UserInputRequest(_)))[0];
    assert_eq!(item.status, ItemStatus::Completed);
    assert_eq!(message_texts(&h), ["build it", "Which?\nA"]);
    assert_eq!(h.projection().messages[1].id.as_str(), "async-answer:rr-1");
    assert_eq!(h.projection().runs.len(), 1, "steered, not queued");
    assert!(!effect_types(&plan).contains(&"runtime-request.respond"));
}

#[test]
fn answering_by_message_queues_for_a_provider_that_cannot_steer() {
    let mut h = asked_by_message(queue_only_caps());
    h.dispatch(respond("rr-1", json!({"answers": {"q": "A"}})))
        .unwrap();
    assert_eq!(h.run_status(2), RunStatus::Queued);
}

#[test]
fn answering_by_message_after_the_turn_starts_another() {
    let mut h = asked_by_message(steering_caps());
    h.ingest(turn_ended(1, kiln_domain::TurnOutcome::Completed))
        .unwrap();
    h.dispatch(respond("rr-1", json!({"answers": {"q": "A"}})))
        .unwrap();
    assert_eq!(h.run(2).user_message_id.as_str(), "async-answer:rr-1");
}

#[test]
fn an_unanswered_question_cannot_be_sent_by_message() {
    let mut h = asked_by_message(steering_caps());
    for answers in [json!({}), json!({"q": "  "}), json!({"other": []})] {
        h.dispatch(respond("rr-1", json!({"answers": answers})))
            .unwrap_err();
    }
    assert_eq!(request_status(&h), RuntimeRequestStatus::Pending);
}

#[test]
fn dismissing_a_question_sends_nothing() {
    let mut h = asked_by_message(steering_caps());
    let dismiss = json!({"type": "thread.user-input.dismiss", "commandId": "d",
        "threadId": THREAD, "requestId": "rr-1"});
    h.dispatch(dismiss).unwrap();
    assert_eq!(request_status(&h), RuntimeRequestStatus::Resolved);
    let item = h.item_of(|b| matches!(b, TurnItemBody::UserInputRequest(_)))[0];
    assert_eq!(item.status, ItemStatus::Cancelled);
    assert_eq!(message_texts(&h), ["build it"]);
}

#[test]
fn a_question_the_turn_waits_on_cannot_be_dismissed() {
    let mut h = running_thread();
    h.ingest(question_opened(1, "rr-1", live_capability()))
        .unwrap();
    let error = h
        .dispatch(
            json!({"type": "thread.user-input.dismiss", "commandId": "d",
            "threadId": THREAD, "requestId": "rr-1"}),
        )
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "This question needs an answer. Answer it or stop the turn."
    );
}

#[test]
fn a_request_out_of_time_still_waits_but_takes_no_answer() {
    let mut h = running_thread();
    h.ingest(approval_opened(1, "rr-1", live_capability()))
        .unwrap();
    let out_of_time = || kiln_domain::ProviderInput::RuntimeRequestUnanswerable {
        request_id: "rr-1".into(),
        reason: "Answer it there.".into(),
    };
    h.ingest(out_of_time()).unwrap();
    let request = &h.projection().runtime_requests[0];
    assert_eq!(request.status, RuntimeRequestStatus::Pending);
    let item = h.item_of(|b| matches!(b, TurnItemBody::ApprovalRequest(_)))[0];
    assert_eq!(item.status, ItemStatus::Waiting);
    let TurnItemBody::ApprovalRequest(asked) = &item.body else {
        unreachable!()
    };
    assert_eq!(asked.reason.as_deref(), Some("Answer it there."));
    assert!(h.shell().pending_runtime_request.is_some());
    assert_eq!(
        h.dispatch(respond("rr-1", json!({"decision": "accept"}))),
        Err(Rejection::RequestNotResumable("Answer it there.".into()))
    );

    // One that was answered in time stays so.
    h.ingest(approval_opened(1, "rr-2", live_capability()))
        .unwrap();
    h.dispatch(respond("rr-2", json!({"decision": "accept"})))
        .unwrap();
    let late = kiln_domain::ProviderInput::RuntimeRequestUnanswerable {
        request_id: "rr-2".into(),
        reason: "Answer it there.".into(),
    };
    assert!(h.ingest(late).unwrap().events.is_empty());
}

fn answer_lost(request: &str) -> kiln_domain::ProviderInput {
    kiln_domain::ProviderInput::RuntimeRequestAnswerLost {
        request_id: request.into(),
    }
}

/// It shows as `request_closed` leaves one answered in the provider's own interface: resolved,
/// and with no word of how.
#[test]
fn an_answer_that_did_not_count_is_taken_back() {
    let mut h = running_thread();
    h.ingest(approval_opened(1, "rr-1", live_capability()))
        .unwrap();
    h.dispatch(respond("rr-1", json!({"decision": "decline"})))
        .unwrap();
    h.ingest(answer_lost("rr-1")).unwrap();

    let request = &h.projection().runtime_requests[0];
    assert_eq!(request.status, RuntimeRequestStatus::Resolved);
    assert_eq!(request.decision, None);
    let node = h.projection().nodes.iter();
    let node = node
        .clone()
        .find(|node| node.id == request.node_id)
        .unwrap();
    assert_eq!(node.status, NodeStatus::Completed);
    let item = h.item_of(|b| matches!(b, TurnItemBody::ApprovalRequest(_)))[0];
    assert_eq!(item.status, ItemStatus::Completed);
    // Once is enough.
    assert!(h.ingest(answer_lost("rr-1")).unwrap().events.is_empty());
}

#[test]
fn the_answers_to_a_question_that_did_not_count_are_not_shown() {
    let mut h = running_thread();
    h.ingest(question_opened(1, "rr-1", live_capability()))
        .unwrap();
    h.dispatch(respond("rr-1", json!({"answers": {"q": "A"}})))
        .unwrap();
    h.ingest(answer_lost("rr-1")).unwrap();

    assert_eq!(h.projection().runtime_requests[0].answers, None);
    let item = h.item_of(|b| matches!(b, TurnItemBody::UserInputRequest(_)))[0];
    let TurnItemBody::UserInputRequest(asked) = &item.body else {
        unreachable!()
    };
    assert_eq!(asked.question_answer, None);
}

#[test]
fn only_a_recorded_answer_can_be_lost() {
    let mut h = running_thread();
    h.ingest(approval_opened(1, "rr-1", live_capability()))
        .unwrap();
    // Still waiting, unknown, and answered where nobody says how.
    assert!(h.ingest(answer_lost("rr-1")).unwrap().events.is_empty());
    assert!(h.ingest(answer_lost("rr-9")).unwrap().events.is_empty());
    h.ingest(kiln_domain::ProviderInput::RuntimeRequestAnswered {
        request_id: "rr-1".into(),
    })
    .unwrap();
    assert!(h.ingest(answer_lost("rr-1")).unwrap().events.is_empty());
}
