//! Fixture helpers: real stored events from a live `statev2.sqlite` (via `kiln-protocol`'s fixtures).
#![allow(dead_code)]

use std::collections::BTreeMap;
use std::sync::Arc;

use kiln_protocol::orchestration::{DomainEvent, EventBody, StoredEvent};
use kiln_store::{ManualClock, NewEvent, Store};
use serde_json::Value;

pub fn fixture_events() -> Vec<StoredEvent> {
    let path = format!(
        "{}/../kiln-protocol/tests/fixtures/stored_events.json",
        env!("CARGO_MANIFEST_DIR")
    );
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
    serde_json::from_str(&text).expect("fixture decodes")
}

/// The thread with the most events in the fixture, as `NewEvent`s that start with a
/// `thread.created` (synthesised from the first `thread.metadata-updated` when the fixture has
/// none, since it keeps one sample per payload shape).
pub fn busiest_thread_events() -> Vec<NewEvent> {
    let events = fixture_events();
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for e in &events {
        *counts.entry(e.event.thread_id.to_string()).or_default() += 1;
    }
    let (thread_id, _) = counts.into_iter().max_by_key(|(_, n)| *n).unwrap();
    let mut mine: Vec<DomainEvent> = events
        .into_iter()
        .filter(|e| e.event.thread_id.as_str() == thread_id)
        .map(|e| e.event)
        .collect();
    if !mine
        .iter()
        .any(|e| matches!(e.body, EventBody::ThreadCreated(_)))
    {
        let template = mine
            .iter()
            .find_map(|e| match &e.body {
                EventBody::ThreadChanged(_, thread) => Some((e.clone(), thread.clone())),
                _ => None,
            })
            .expect("a full thread payload");
        let mut created = template.0;
        created.id = "event:synthetic-created".into();
        created.body = EventBody::ThreadCreated(template.1);
        mine.insert(0, created);
    }
    mine.into_iter().map(NewEvent::Thread).collect()
}

pub fn json(event: &NewEvent) -> Value {
    match event {
        NewEvent::Thread(e) => serde_json::to_value(e).unwrap(),
        NewEvent::Project(_) => unreachable!(),
    }
}

pub struct TestStore {
    pub store: Store,
    pub clock: Arc<ManualClock>,
    pub dir: tempfile::TempDir,
}

pub fn open() -> TestStore {
    let dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(ManualClock::new(
        "2026-11-29T12:00:00.000Z".parse().unwrap(),
    ));
    let store = Store::open_with_clock(dir.path().join("t3.sqlite"), clock.clone()).unwrap();
    TestStore { store, clock, dir }
}

/// The thread's `thread.created` plus `n` further `message.updated` events (distinct event ids),
/// each message carrying `text_bytes` of text. Cheap filler with a realistic payload.
pub fn thread_with_messages(
    n: usize,
    text_bytes: usize,
) -> (kiln_protocol::ids::ThreadId, Vec<NewEvent>) {
    let base = busiest_thread_events();
    let NewEvent::Thread(created) = &base[0] else {
        unreachable!()
    };
    let thread_id = created.thread_id.clone();
    let template = base
        .iter()
        .find_map(|e| match e {
            NewEvent::Thread(d) if matches!(d.body, EventBody::MessageUpdated(_)) => {
                Some(d.clone())
            }
            _ => None,
        })
        .expect("a message event");
    let mut events = vec![base[0].clone()];
    for i in 0..n {
        let mut e = template.clone();
        e.id = format!("event:filler:{i}").into();
        if let EventBody::MessageUpdated(m) = &mut e.body {
            m.id = format!("message:filler:{i}").into();
            m.text = "x".repeat(text_bytes);
        }
        events.push(NewEvent::Thread(e));
    }
    (thread_id, events)
}
