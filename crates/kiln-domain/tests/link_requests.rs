//! The card `t3_environment_link` shows (`link_request.record`, server-only,
//! `dispatchLinkRequestRecord` in `Orchestrator.ts`): it opens waiting in the asking run, closes
//! linked, declined, cancelled or failed, and the answer that closes it wakes the agent with a
//! notification. The pairing code never passes through here.

mod support;

use kiln_domain::Rejection;
use kiln_protocol::orchestration::{ItemStatus, LinkRequestStatus, TurnItemBody};
use serde_json::{Value, json};
use support::*;

const CARD: &str = "turn-item:link-request:thread-1:ns:one";

fn record(card: &str, node: &str, fields: Value) -> Value {
    let mut command = json!({
        "type": "link_request.record",
        "commandId": format!("link-{card}-{}", fields["linkStatus"].as_str().unwrap()),
        "threadId": THREAD,
        "runId": run_id(1),
        "nodeId": node,
        "turnItemId": card,
        "reason": "To run the tests on the Linux box",
        "hint": "linux",
    });
    command
        .as_object_mut()
        .unwrap()
        .extend(fields.as_object().unwrap().clone());
    command
}

fn cards(h: &Harness) -> Vec<(String, ItemStatus, LinkRequestStatus, String)> {
    h.item_of(|b| matches!(b, TurnItemBody::LinkRequest(_)))
        .into_iter()
        .map(|item| {
            let TurnItemBody::LinkRequest(body) = &item.body else {
                unreachable!()
            };
            (
                item.id.to_string(),
                item.status,
                body.link_status,
                item.title.clone().unwrap_or_default(),
            )
        })
        .collect()
}

fn linked_wake() -> Value {
    json!({
        "linkStatus": "linked",
        "linkedEnvironmentId": "env-linux",
        "linkedLabel": "linux",
        "linkedAccess": "auto",
        "wake": {
            "messageId": format!("message:link-request:{CARD}"),
            "text": "The user linked linux with auto access. Pass environmentId env-linux to act there.",
            "notification": {
                "source": {"kind": "background_task"},
                "outcome": "completed",
                "summary": "Linked linux",
            },
        },
    })
}

#[test]
fn a_link_card_opens_waiting_and_its_answer_wakes_the_agent() {
    let mut h = running_thread();
    let root = h.run(1).root_node_id.clone().unwrap();
    let plan = h
        .dispatch(record(
            CARD,
            root.as_str(),
            json!({"linkStatus": "pending"}),
        ))
        .unwrap();
    assert_eq!(event_types(&plan), ["turn-item.updated"]);
    assert_eq!(
        cards(&h),
        [(
            CARD.into(),
            ItemStatus::Waiting,
            LinkRequestStatus::Pending,
            "Link an environment".into()
        )]
    );

    let plan = h
        .dispatch(record(CARD, root.as_str(), linked_wake()))
        .unwrap();
    let types = event_types(&plan);
    assert_eq!(types[0], "turn-item.updated", "{types:?}");
    assert!(types.contains(&"message.updated"), "{types:?}");
    assert_eq!(cards(&h)[0].1, ItemStatus::Completed);
    assert_eq!(cards(&h)[0].2, LinkRequestStatus::Linked);
    let wake = h
        .projection
        .as_ref()
        .unwrap()
        .messages
        .iter()
        .find(|m| m.id.as_str() == format!("message:link-request:{CARD}"))
        .expect("the wake message");
    assert!(
        wake.text.starts_with("The user linked linux"),
        "{}",
        wake.text
    );
    assert_eq!(
        wake.notification.as_ref().map(|n| n.summary.as_str()),
        Some("Linked linux")
    );

    // An answered card stays answered, and nothing wakes again.
    let again = h
        .dispatch(record(
            CARD,
            root.as_str(),
            json!({"linkStatus": "declined"}),
        ))
        .unwrap();
    assert!(event_types(&again).is_empty(), "{:?}", event_types(&again));
    assert_eq!(cards(&h)[0].2, LinkRequestStatus::Linked);
}

#[test]
fn a_declined_or_failed_card_closes_cancelled_or_failed() {
    let mut h = running_thread();
    let root = h.run(1).root_node_id.clone().unwrap();
    let other = "turn-item:link-request:thread-1:ns:two";
    h.dispatch(record(
        CARD,
        root.as_str(),
        json!({"linkStatus": "pending"}),
    ))
    .unwrap();
    h.dispatch(record(
        other,
        root.as_str(),
        json!({"linkStatus": "pending"}),
    ))
    .unwrap();
    h.dispatch(record(
        CARD,
        root.as_str(),
        json!({"linkStatus": "declined"}),
    ))
    .unwrap();
    h.dispatch(record(
        other,
        root.as_str(),
        json!({"linkStatus": "failed", "failure": "The pairing code was refused."}),
    ))
    .unwrap();
    let statuses: Vec<_> = cards(&h).into_iter().map(|c| (c.1, c.2)).collect();
    assert_eq!(
        statuses,
        [
            (ItemStatus::Cancelled, LinkRequestStatus::Declined),
            (ItemStatus::Failed, LinkRequestStatus::Failed)
        ]
    );
}

#[test]
fn a_link_closes_older_cards_asking_for_the_same_machine() {
    let mut h = running_thread();
    let root = h.run(1).root_node_id.clone().unwrap();
    let older = "turn-item:link-request:thread-1:ns:older";
    let answering = "turn-item:link-request:thread-1:ns:answering";
    h.dispatch(record(
        older,
        root.as_str(),
        json!({"linkStatus": "pending"}),
    ))
    .unwrap();
    h.dispatch(record(
        answering,
        root.as_str(),
        json!({"linkStatus": "pending"}),
    ))
    .unwrap();
    h.dispatch(record(
        CARD,
        root.as_str(),
        json!({"linkStatus": "pending"}),
    ))
    .unwrap();
    let mut linked = linked_wake();
    linked["answeringTurnItemIds"] = json!([answering]);
    h.dispatch(record(CARD, root.as_str(), linked)).unwrap();
    let statuses: Vec<_> = cards(&h).into_iter().map(|c| (c.0, c.2)).collect();
    assert_eq!(
        statuses,
        [
            (older.into(), LinkRequestStatus::Cancelled),
            (answering.into(), LinkRequestStatus::Pending),
            (CARD.into(), LinkRequestStatus::Linked),
        ]
    );
}

#[test]
fn a_new_card_must_belong_to_its_runs_current_root() {
    let mut h = running_thread();
    let refused = h
        .dispatch(record(
            CARD,
            "node:elsewhere",
            json!({"linkStatus": "pending"}),
        ))
        .unwrap_err();
    assert!(matches!(refused, Rejection::Invalid(_)), "{refused:?}");
}

#[test]
fn stopping_the_thread_closes_its_waiting_cards_without_waking_anyone() {
    let mut h = running_thread();
    let root = h.run(1).root_node_id.clone().unwrap();
    h.dispatch(record(
        CARD,
        root.as_str(),
        json!({"linkStatus": "pending"}),
    ))
    .unwrap();
    h.dispatch(json!({"type": "thread.stop", "commandId": "stop", "threadId": THREAD}))
        .unwrap();
    assert_eq!(cards(&h)[0].2, LinkRequestStatus::Cancelled);
    assert_eq!(cards(&h)[0].1, ItemStatus::Cancelled);
}
