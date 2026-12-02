//! The card `request_secret` shows (`secret_request.record`, server-only): it opens waiting in
//! the asking run and closes saved, declined or cancelled. Values never pass through here.

mod support;

use kiln_domain::Rejection;
use kiln_protocol::orchestration::{ItemStatus, SecretRequestStatus, TurnItemBody};
use serde_json::{Value, json};
use support::*;

const CARD: &str = "turn-item:secret-request:thread-1:run-1";

fn record(status: &str, node: &str) -> Value {
    json!({
        "type": "secret_request.record",
        "commandId": format!("secret-{status}"),
        "threadId": THREAD,
        "runId": run_id(1),
        "nodeId": node,
        "turnItemId": CARD,
        "label": "GitHub token",
        "reason": "To push the branch",
        "delivery": "file",
        "secretStatus": status,
    })
}

fn card(h: &Harness) -> (ItemStatus, SecretRequestStatus, String) {
    let cards = h.item_of(|b| matches!(b, TurnItemBody::SecretRequest(_)));
    let [card] = cards.as_slice() else {
        panic!("{cards:?}")
    };
    let TurnItemBody::SecretRequest(body) = &card.body else {
        unreachable!()
    };
    (
        card.status,
        body.secret_status,
        card.title.clone().unwrap_or_default(),
    )
}

#[test]
fn a_secret_card_opens_waiting_in_the_asking_run_and_closes_saved() {
    let mut h = running_thread();
    let root = h.run(1).root_node_id.clone().unwrap();
    let plan = h.dispatch(record("pending", root.as_str())).unwrap();
    assert_eq!(event_types(&plan), ["turn-item.updated"]);
    assert_eq!(
        card(&h),
        (
            ItemStatus::Waiting,
            SecretRequestStatus::Pending,
            "GitHub token".into()
        )
    );

    h.dispatch(record("saved", root.as_str())).unwrap();
    assert_eq!(
        card(&h),
        (
            ItemStatus::Completed,
            SecretRequestStatus::Saved,
            "GitHub token".into()
        )
    );
    // An answered card stays answered.
    let again = h.dispatch(record("cancelled", root.as_str())).unwrap();
    assert!(event_types(&again).is_empty());
    assert_eq!(card(&h).1, SecretRequestStatus::Saved);
}

#[test]
fn a_new_card_must_belong_to_its_runs_current_root() {
    let mut h = running_thread();
    let refused = h.dispatch(record("pending", "node:elsewhere")).unwrap_err();
    assert!(matches!(refused, Rejection::Invalid(_)), "{refused:?}");
}
