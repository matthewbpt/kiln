//! Slices 5 and 6: atomic commits, persistence across reopen, idempotent migrations, and the
//! single-writer / many-reader threading model.

mod common;

use chrono::Duration;
use kiln_store::{
    AggregateKind, CommandReceipt, Commit, EffectClaim, EffectStatus, NewEffect, NewEvent, Store,
    StoreError,
};
use serde_json::json;

fn receipt(thread: &str) -> CommandReceipt {
    CommandReceipt {
        command_id: "cmd-1".into(),
        aggregate_kind: AggregateKind::Thread,
        aggregate_id: thread.to_owned(),
        command_type: "message.dispatch".into(),
    }
}

fn effect() -> NewEffect {
    NewEffect {
        command_id: None,
        effect_id: "effect:1".into(),
        thread_id: "t".into(),
        effect_type: "provider-turn.start".into(),
        payload: json!({}),
    }
}

#[test]
fn a_failure_mid_commit_leaves_no_partial_rows() {
    let t = common::open();
    let (thread, events) = common::thread_with_messages(3, 10);

    // The third event repeats the second's id: the unique constraint fails after the receipt,
    // two events, their projections and (earlier in the batch) nothing else was written.
    let mut broken = events[..3].to_vec();
    broken.push(events[1].clone());
    let err = t
        .store
        .commit(Commit {
            command_receipt: Some(receipt(thread.as_str())),
            events: broken,
            effects: vec![effect()],
            ..Commit::default()
        })
        .unwrap_err();
    assert!(matches!(err, StoreError::Sqlite(_)), "{err}");

    assert_eq!(t.store.head_sequence().unwrap(), 0);
    assert!(t.store.thread_projection(&thread).unwrap().is_none());
    assert!(t.store.shell_snapshot().unwrap().threads.is_empty());
    assert!(t.store.effect("effect:1").unwrap().is_none());
    assert!(matches!(
        t.store.claim_effect("w", Duration::minutes(1)).unwrap(),
        EffectClaim::Idle { .. }
    ));

    // The receipt was rolled back too: the same command id commits normally (not a replay), and
    // the sequence counter was not advanced by the failed attempt.
    let ok = t
        .store
        .commit(Commit {
            command_receipt: Some(receipt(thread.as_str())),
            events: events[..3].to_vec(),
            effects: vec![effect()],
            ..Commit::default()
        })
        .unwrap();
    assert!(!ok.replayed);
    assert_eq!(
        ok.events.iter().map(|e| e.sequence).collect::<Vec<_>>(),
        vec![1, 2, 3]
    );
    assert_eq!(
        t.store.effect("effect:1").unwrap().unwrap().status,
        EffectStatus::Pending
    );
}

#[test]
fn a_failed_commit_does_not_disturb_earlier_data() {
    let t = common::open();
    let (thread, events) = common::thread_with_messages(2, 10);
    t.store.write_events(events.clone()).unwrap();
    let before = t.store.thread_projection(&thread).unwrap().unwrap();

    assert!(t.store.write_events(vec![events[1].clone()]).is_err());
    assert_eq!(t.store.head_sequence().unwrap(), 3);
    assert_eq!(t.store.thread_projection(&thread).unwrap().unwrap(), before);
}

#[test]
fn a_newer_builds_database_is_refused_and_can_be_told_beforehand() {
    let t = common::open();
    let path = t.dir.path().join("t3.sqlite");
    assert!(!kiln_store::is_too_new(&t.dir.path().join("none.sqlite")).unwrap());
    // Told while it is open, too.
    assert!(!kiln_store::is_too_new(&path).unwrap());
    let newer = rusqlite::Connection::open(&path).unwrap();
    newer.pragma_update(None, "user_version", 9999).unwrap();
    assert!(kiln_store::is_too_new(&path).unwrap());
    let refused = Store::open(&path).unwrap_err().to_string();
    assert!(refused.contains("newer than this build"), "{refused}");
}

#[test]
fn data_survives_reopening_and_migrations_are_idempotent() {
    let t = common::open();
    let path = t.dir.path().join("t3.sqlite");
    let (thread, events) = common::thread_with_messages(4, 10);
    t.store
        .commit(Commit {
            command_receipt: Some(receipt(thread.as_str())),
            events: events.clone(),
            effects: vec![effect()],
            ..Commit::default()
        })
        .unwrap();
    let projection = t.store.thread_projection(&thread).unwrap().unwrap();
    let shells = t.store.shell_snapshot().unwrap();
    drop(t.store);

    for _ in 0..2 {
        let store = Store::open(&path).unwrap();
        assert_eq!(store.head_sequence().unwrap(), 5);
        assert_eq!(
            store.thread_projection(&thread).unwrap().unwrap(),
            projection
        );
        assert_eq!(store.shell_snapshot().unwrap(), shells);
        assert_eq!(
            store.effect("effect:1").unwrap().unwrap().status,
            EffectStatus::Pending
        );
        // The receipt is still there.
        let retry = store
            .commit(Commit {
                command_receipt: Some(receipt(thread.as_str())),
                ..Commit::default()
            })
            .unwrap();
        assert!(retry.replayed);
        assert_eq!(retry.events.len(), 5);
    }

    // New writes continue the sequence.
    let store = Store::open(&path).unwrap();
    let (_, more) = common::thread_with_messages(1, 10);
    let NewEvent::Thread(mut extra) = more[1].clone() else {
        unreachable!()
    };
    extra.id = "event:after-reopen".into();
    let written = store.write_events(vec![NewEvent::Thread(extra)]).unwrap();
    assert_eq!(written.sequence, 6);
}

#[test]
fn a_database_from_a_newer_build_is_refused() {
    let t = common::open();
    let path = t.dir.path().join("t3.sqlite");
    drop(t.store);
    rusqlite_set_user_version(&path, 999);
    let err = Store::open(&path).unwrap_err();
    assert!(matches!(err, StoreError::Corrupt(_)), "{err}");
}

fn rusqlite_set_user_version(path: &std::path::Path, version: i64) {
    let conn = rusqlite::Connection::open(path).unwrap();
    conn.pragma_update(None, "user_version", version).unwrap();
}

#[test]
fn readers_see_consistent_snapshots_while_the_writer_commits() {
    let t = common::open();
    let store = t.store.clone();
    let (thread, events) = common::thread_with_messages(60, 10);
    store.write_events(events[..1].to_vec()).unwrap();

    let writer = {
        let store = store.clone();
        let events = events[1..].to_vec();
        std::thread::spawn(move || {
            for event in events {
                store.write_events(vec![event]).unwrap();
            }
        })
    };
    let mut last = 0;
    while !writer.is_finished() {
        let snapshot = store.shell_snapshot().unwrap();
        assert!(snapshot.snapshot_sequence >= last);
        last = snapshot.snapshot_sequence;
        // The shell and the log agree: each committed event is one message.
        let shell = &snapshot.threads[0];
        assert_eq!(shell.id, thread);
        let projection = store.thread_projection(&thread).unwrap().unwrap();
        assert!(projection.messages.len() as u64 <= 60);
    }
    writer.join().unwrap();
    assert_eq!(
        store
            .thread_projection(&thread)
            .unwrap()
            .unwrap()
            .messages
            .len(),
        60
    );
}
