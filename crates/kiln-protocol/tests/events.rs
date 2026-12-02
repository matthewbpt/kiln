//! Stored domain events written by the TypeScript server decode and re-encode unchanged.
//!
//! `fixtures/stored_events.json` holds every distinct payload shape per event type (and per turn
//! item type) from a real `statev2.sqlite`, with free text and paths redacted.

mod common;

use kiln_protocol::orchestration::{EventBody, StoredEvent, TurnItem};
use serde_json::Value;

#[test]
fn stored_events_round_trip_as_known_variants() {
    let Value::Array(events) = common::fixture("stored_events.json") else {
        panic!("expected an array");
    };
    assert!(events.len() > 50);
    for json in &events {
        let stored: StoredEvent = common::round_trip(json);
        let body = &stored.event.body;
        assert!(
            !matches!(body, EventBody::Unknown { .. }),
            "{} decoded as unknown",
            json["event"]["type"]
        );
        if let EventBody::TurnItemUpdated(item) = body {
            assert!(
                !matches!(item, TurnItem::Unknown(_)),
                "turn item {} decoded as unknown",
                json["event"]["payload"]["type"]
            );
        }
    }
}
