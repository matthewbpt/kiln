//! Thread and shell subscription stream items decode and re-encode unchanged.

mod common;

use kiln_protocol::orchestration::{EventBody, ShellStreamItem, ThreadStreamItem, TurnItem};
use serde_json::{Value, json};

fn items(name: &str) -> Vec<Value> {
    match common::fixture(name) {
        Value::Array(items) => items,
        other => panic!("{name}: expected an array, got {other}"),
    }
}

/// Snapshots built from a real thread's projection rows (`thread_snapshots.json`).
#[test]
fn thread_snapshots_round_trip_with_every_item_known() {
    for json in items("thread_snapshots.json") {
        let ThreadStreamItem::Snapshot(snapshot) = common::round_trip(&json) else {
            panic!("expected a snapshot");
        };
        let projection = &snapshot.projection;
        assert!(!projection.turn_items.is_empty());
        assert!(
            projection
                .turn_items
                .iter()
                .all(|item| item.known().is_some())
        );
        assert!(
            projection
                .visible_turn_items
                .iter()
                .all(|row| row.item.known().is_some())
        );
    }
}

/// Shapes from `apps/server/src/orchestration-v2/ShellStream.test.ts`.
#[test]
fn shell_stream_items_round_trip() {
    let kinds: Vec<String> = items("shell_stream.json")
        .iter()
        .map(|json| {
            let item: ShellStreamItem = common::round_trip(json);
            serde_json::to_value(&item).unwrap()["kind"]
                .as_str()
                .unwrap()
                .to_owned()
        })
        .collect();
    assert_eq!(
        kinds,
        [
            "snapshot",
            "synchronized",
            "snapshot-required",
            "project.updated",
            "project.removed",
            "thread.updated",
            "thread.removed"
        ]
    );
}

/// From "skips turn item types from a newer server" and "decodes thread event types from a newer
/// server as skippable items" in `packages/contracts/src/orchestrationV2.test.ts`. Unlike the
/// TypeScript client, which drops them, unknown members are kept so they re-encode unchanged.
#[test]
fn unknown_turn_items_and_event_types_are_kept_and_re_encode_unchanged() {
    let decoded: Vec<ThreadStreamItem> = items("thread_stream_unknown.json")
        .iter()
        .map(common::round_trip)
        .collect();

    let ThreadStreamItem::Snapshot(snapshot) = &decoded[0] else {
        panic!("expected a snapshot");
    };
    let projection = &snapshot.projection;
    assert!(matches!(&projection.turn_items[0], TurnItem::Unknown(raw) if raw["beam"] == "ref-1"));
    assert!(projection.turn_items[1].known().is_some());
    assert!(matches!(
        projection.visible_turn_items[0].item,
        TurnItem::Unknown(_)
    ));

    let bodies: Vec<&EventBody> = decoded[1..]
        .iter()
        .map(|item| match item {
            ThreadStreamItem::Event { event, .. } => &event.body,
            other => panic!("expected an event, got {other:?}"),
        })
        .collect();
    assert!(matches!(
        bodies[0],
        EventBody::TurnItemUpdated(TurnItem::Unknown(_))
    ));
    assert!(matches!(
        bodies[1],
        EventBody::Unknown { event_type, .. } if event_type == "run.from-a-future-server"
    ));
    assert!(matches!(bodies[2], EventBody::ProviderSessionDetached(_)));
}

#[test]
fn a_known_type_must_decode_in_full() {
    let broken_item = json!({
        "id": "item-broken", "type": "system_notice", "threadId": "thread-1", "runId": null,
        "nodeId": null, "providerThreadId": null, "providerTurnId": null, "nativeItemRef": null,
        "parentItemId": null, "ordinal": 1, "status": "completed", "title": null,
        "startedAt": null, "completedAt": null, "updatedAt": "2026-04-20T00:00:00.000Z"
    });
    assert!(serde_json::from_value::<TurnItem>(broken_item).is_err());

    let broken_event = json!({
        "kind": "event", "sequence": 4,
        "event": {
            "id": "event-4", "type": "provider-session.detached", "threadId": "thread-1",
            "occurredAt": "2026-04-20T00:00:00.000Z", "payload": {}
        }
    });
    assert!(serde_json::from_value::<ThreadStreamItem>(broken_event).is_err());
}

/// `StoredThreadTags`: a tag list a later tag rule cannot read leaves the thread readable.
#[test]
fn unreadable_thread_tags_read_as_empty() {
    let mut item = items("shell_stream.json")[5].clone();
    item["thread"]["tags"] = json!([42, { "not": "a tag" }]);
    let ShellStreamItem::ThreadUpdated { thread, .. } = serde_json::from_value(item).unwrap()
    else {
        panic!("expected thread.updated");
    };
    assert_eq!(thread.tags, Some(vec![]));
}
