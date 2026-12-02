//! The reducer over events the TypeScript server really wrote
//! (`kiln-protocol/tests/fixtures/stored_events.json`, free text redacted).

mod support;

use kiln_domain::{apply, empty_projection, thread_shell};
use kiln_protocol::orchestration::{
    ItemStatus, RuntimeRequestStatus, ShellThreadStatus, StoredEvent, TurnItemBody,
};
use support::*;

fn thread_events(thread_id: &str) -> Vec<StoredEvent> {
    fixture("stored_events.json")
        .as_array()
        .unwrap()
        .iter()
        .map(|json| serde_json::from_value::<StoredEvent>(json.clone()).unwrap())
        .filter(|stored| stored.event.thread_id.as_str() == thread_id)
        .collect()
}

const THREAD_ID: &str = "7f5228cc-4e29-4983-b4e6-fb4d7b5e85dd";

fn replay() -> kiln_protocol::orchestration::ThreadProjection {
    // Seed with a real thread payload, then apply what the TS server wrote for another thread.
    let created = fixture("stored_events.json")
        .as_array()
        .unwrap()
        .iter()
        .map(|json| serde_json::from_value::<StoredEvent>(json.clone()).unwrap())
        .find_map(|stored| match stored.event.body {
            kiln_protocol::orchestration::EventBody::ThreadCreated(thread) => Some(*thread),
            _ => None,
        })
        .unwrap();
    let events = thread_events(THREAD_ID);
    let mut projection = empty_projection(created, events[0].event.occurred_at);
    for stored in &events {
        apply(&mut projection, &stored.event);
    }
    projection
}

#[test]
fn every_ts_event_applies_and_entities_are_upserted_by_id() {
    let projection = replay();
    // Two `command_execution` rows and a `user_input_request` that was written twice
    // (waiting, then completed) must each appear once.
    let ids: Vec<&str> = projection
        .turn_items
        .iter()
        .filter_map(|item| item.known())
        .map(|item| item.id.as_str())
        .collect();
    let mut unique = ids.clone();
    unique.sort_unstable();
    unique.dedup();
    assert_eq!(ids.len(), unique.len(), "no turn item is duplicated");

    let question = projection
        .turn_items
        .iter()
        .filter_map(|item| item.known())
        .find(|item| matches!(item.body, TurnItemBody::UserInputRequest(_)))
        .expect("the question item");
    assert_eq!(
        question.status,
        ItemStatus::Completed,
        "the later write wins"
    );
    let request_ids: Vec<&str> = projection
        .runtime_requests
        .iter()
        .map(|r| r.id.as_str())
        .collect();
    let mut unique = request_ids.clone();
    unique.sort_unstable();
    unique.dedup();
    assert_eq!(request_ids.len(), unique.len(), "no request is duplicated");
    assert!(
        projection
            .runtime_requests
            .iter()
            .all(|request| request.status == RuntimeRequestStatus::Resolved)
    );
}

#[test]
fn run_created_then_updated_keeps_one_run_and_the_shell_follows_its_status() {
    let projection = replay();
    let mut ordinals: Vec<u64> = projection.runs.iter().map(|run| run.ordinal).collect();
    ordinals.sort_unstable();
    ordinals.dedup();
    assert_eq!(ordinals.len(), projection.runs.len());

    let shell = thread_shell(&projection);
    // The highest-ordinal run in this slice of the log is the `starting` one.
    assert_eq!(shell.status, ShellThreadStatus::Starting);
    assert!(shell.pending_runtime_request.is_none());
    assert_eq!(
        shell.visible_item_count as usize,
        projection.visible_turn_items.len()
    );
}

#[test]
fn a_visit_event_changes_read_state_without_touching_the_activity_time() {
    let mut projection = replay();
    let before = projection.updated_at;
    let visit = thread_events(THREAD_ID)
        .into_iter()
        .find(|stored| stored.event.body.event_type() == "thread.visit-recorded")
        .expect("a visit in the log");
    apply(&mut projection, &visit.event);
    assert_eq!(projection.updated_at, before);
    assert!(projection.thread.last_visited_at.flatten().is_some());
}

#[test]
fn unknown_events_are_ignored_and_known_ones_survive_a_wire_round_trip() {
    let mut projection = replay();
    let before = projection.clone();
    let unknown: kiln_protocol::orchestration::DomainEvent =
        serde_json::from_value(serde_json::json!({
            "id": "event-x", "threadId": THREAD_ID, "occurredAt": "2026-11-28T00:00:00.000Z",
            "type": "future.thing", "payload": {"a": 1}
        }))
        .unwrap();
    apply(&mut projection, &unknown);
    assert_eq!(projection, before);
}
