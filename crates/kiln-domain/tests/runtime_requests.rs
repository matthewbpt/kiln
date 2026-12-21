//! Approvals and questions: a provider opens one, the user answers, the provider is told.

mod support;

use kiln_domain::Rejection;
use kiln_protocol::orchestration::{
    ItemStatus, NodeStatus, RuntimeRequestKind, RuntimeRequestStatus, TurnItemBody,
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
