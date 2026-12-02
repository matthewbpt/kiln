//! Slice 2: command receipts make a retried command id idempotent.

mod common;

use kiln_protocol::orchestration::DomainEvent;
use kiln_store::{AggregateKind, CommandReceipt, Commit, NewEvent, StoreError};

fn receipt(command_id: &str, thread: &str) -> CommandReceipt {
    CommandReceipt {
        command_id: command_id.into(),
        aggregate_kind: AggregateKind::Thread,
        aggregate_id: thread.to_owned(),
        command_type: "thread.create".into(),
    }
}

fn thread_id(events: &[NewEvent]) -> String {
    match &events[0] {
        NewEvent::Thread(DomainEvent { thread_id, .. }) => thread_id.to_string(),
        _ => unreachable!(),
    }
}

#[test]
fn retrying_a_command_id_returns_the_original_events_and_writes_nothing() {
    let t = common::open();
    let events = common::busiest_thread_events();
    let thread = thread_id(&events);
    let (first, rest) = events.split_at(3);

    let original = t
        .store
        .commit(Commit {
            command_receipt: Some(receipt("cmd-1", &thread)),
            events: first.to_vec(),
            ..Commit::default()
        })
        .unwrap();
    assert!(!original.replayed);
    assert!(
        original
            .events
            .iter()
            .all(|e| e.command_id.as_ref().is_some_and(|c| c.as_str() == "cmd-1"))
    );
    assert_eq!(original.sequence, 3);

    // Another command lands in between, then the client retries cmd-1 (with different events,
    // as a re-decided retry might produce).
    t.store
        .commit(Commit {
            command_receipt: Some(receipt("cmd-2", &thread)),
            events: rest.to_vec(),
            ..Commit::default()
        })
        .unwrap();
    let head = t.store.head_sequence().unwrap();

    let retry = t
        .store
        .commit(Commit {
            command_receipt: Some(receipt("cmd-1", &thread)),
            events: rest.to_vec(),
            ..Commit::default()
        })
        .unwrap();
    assert!(retry.replayed);
    assert_eq!(retry.sequence, original.sequence);
    assert_eq!(retry.events, original.events);
    assert_eq!(
        t.store.head_sequence().unwrap(),
        head,
        "nothing new was written"
    );
}

#[test]
fn a_command_without_events_still_gets_a_receipt_at_the_thread_head() {
    let t = common::open();
    let events = common::busiest_thread_events();
    let thread = thread_id(&events);
    t.store.write_events(events[..2].to_vec()).unwrap();

    let stop = t
        .store
        .commit(Commit {
            command_receipt: Some(receipt("stop-1", &thread)),
            ..Commit::default()
        })
        .unwrap();
    assert_eq!(stop.sequence, 2);
    assert!(stop.events.is_empty());
    let again = t
        .store
        .commit(Commit {
            command_receipt: Some(receipt("stop-1", &thread)),
            ..Commit::default()
        })
        .unwrap();
    assert!(again.replayed);
    assert_eq!(again.sequence, 2);
}

#[test]
fn a_command_id_for_another_aggregate_conflicts() {
    let t = common::open();
    let events = common::busiest_thread_events();
    let thread = thread_id(&events);
    t.store
        .commit(Commit {
            command_receipt: Some(receipt("cmd-1", &thread)),
            events: events[..1].to_vec(),
            ..Commit::default()
        })
        .unwrap();
    let err = t
        .store
        .commit(Commit {
            command_receipt: Some(receipt("cmd-1", "other-thread")),
            ..Commit::default()
        })
        .unwrap_err();
    assert!(matches!(err, StoreError::CommandIdConflict { .. }), "{err}");
}

#[test]
fn a_rejected_command_fails_the_same_way_on_retry() {
    let t = common::open();
    let events = common::busiest_thread_events();
    let thread = thread_id(&events);
    t.store
        .record_rejected(&receipt("bad-1", &thread), "thread is archived")
        .unwrap();

    let err = t
        .store
        .commit(Commit {
            command_receipt: Some(receipt("bad-1", &thread)),
            events: events[..1].to_vec(),
            ..Commit::default()
        })
        .unwrap_err();
    match err {
        StoreError::CommandPreviouslyRejected { error, .. } => {
            assert_eq!(error, "thread is archived")
        }
        other => panic!("{other}"),
    }
    assert_eq!(t.store.head_sequence().unwrap(), 0);
}

#[test]
fn a_known_command_can_be_looked_up_without_writing() {
    let t = common::open();
    let events = common::busiest_thread_events();
    let thread = thread_id(&events);
    assert!(
        t.store
            .replay_command(&receipt("cmd-1", &thread))
            .unwrap()
            .is_none()
    );
    // Looking up must not reserve the id.
    let original = t
        .store
        .commit(Commit {
            command_receipt: Some(receipt("cmd-1", &thread)),
            events: events[..3].to_vec(),
            ..Commit::default()
        })
        .unwrap();
    let replay = t
        .store
        .replay_command(&receipt("cmd-1", &thread))
        .unwrap()
        .unwrap();
    assert!(replay.replayed);
    assert_eq!(replay.sequence, original.sequence);
    assert_eq!(replay.events, original.events);

    assert!(matches!(
        t.store.replay_command(&receipt("cmd-1", "other-thread")),
        Err(StoreError::CommandIdConflict { .. })
    ));
    t.store
        .record_rejected(&receipt("cmd-2", &thread), "nope")
        .unwrap();
    assert!(matches!(
        t.store.replay_command(&receipt("cmd-2", &thread)),
        Err(StoreError::CommandPreviouslyRejected { .. })
    ));
}
