//! Slice 3: reading the log after a cursor, and the replay-versus-snapshot decision.

mod common;

use chrono::Duration;
use kiln_protocol::orchestration::EventBody;
use kiln_store::{NewEvent, ShellResume, ThreadResume};

fn replayed(resume: ThreadResume) -> Option<usize> {
    match resume {
        ThreadResume::Replay(events) => Some(events.len()),
        ThreadResume::Snapshot => None,
    }
}

#[test]
fn thread_cursor_at_head_replays_nothing_and_past_head_needs_a_snapshot() {
    let t = common::open();
    let (thread, events) = common::thread_with_messages(5, 10);
    t.store.write_events(events).unwrap();
    let head = t.store.head_sequence().unwrap();
    assert_eq!(
        replayed(t.store.thread_resume(&thread, head).unwrap()),
        Some(0)
    );
    assert_eq!(
        replayed(t.store.thread_resume(&thread, head + 1).unwrap()),
        None
    );
    assert_eq!(
        replayed(t.store.thread_resume(&thread, head - 2).unwrap()),
        Some(2)
    );
}

#[test]
fn thread_replay_is_limited_to_128_events() {
    let t = common::open();
    let (thread, events) = common::thread_with_messages(129, 10);
    t.store.write_events(events).unwrap();
    // events 2..=130 are messages; the cursor after the created event.
    assert_eq!(
        replayed(t.store.thread_resume(&thread, 2).unwrap()),
        Some(128)
    );
    assert_eq!(
        replayed(t.store.thread_resume(&thread, 1).unwrap()),
        None,
        "129 events"
    );
}

#[test]
fn thread_replay_is_limited_to_one_mib_of_payload() {
    let t = common::open();
    let (thread, events) = common::thread_with_messages(1, 10);
    t.store.write_events(events).unwrap();
    let (_, big) = common::thread_with_messages(1, 1024 * 1024 + 1);
    t.store
        .write_events(big[1..].iter().cloned().map(rename("big")).collect())
        .unwrap();
    assert_eq!(replayed(t.store.thread_resume(&thread, 2).unwrap()), None);

    let small = common::open();
    let (thread, events) = common::thread_with_messages(1, 10);
    small.store.write_events(events).unwrap();
    let (_, ok) = common::thread_with_messages(1, 900 * 1024);
    small
        .store
        .write_events(ok[1..].iter().cloned().map(rename("ok")).collect())
        .unwrap();
    assert_eq!(
        replayed(small.store.thread_resume(&thread, 2).unwrap()),
        Some(1)
    );
}

fn rename(prefix: &'static str) -> impl Fn(NewEvent) -> NewEvent {
    move |e| match e {
        NewEvent::Thread(mut d) => {
            d.id = format!("{prefix}:{}", d.id).into();
            NewEvent::Thread(d)
        }
        other => other,
    }
}

#[test]
fn a_cursor_below_pruned_through_needs_a_snapshot() {
    let t = common::open();
    let (thread, events) = common::thread_with_messages(10, 10);
    t.store.write_events(events).unwrap();
    // Everything is "old" a week later; prune keeps only a day.
    t.clock.advance(Duration::days(7));
    let report = t.store.prune_events_older_than(Duration::days(1)).unwrap();
    assert_eq!(report.pruned_through, 11);
    assert_eq!(t.store.pruned_through().unwrap(), 11);

    assert_eq!(replayed(t.store.thread_resume(&thread, 5).unwrap()), None);
    assert_eq!(
        replayed(t.store.thread_resume(&thread, 11).unwrap()),
        Some(0)
    );
    assert!(matches!(
        t.store.shell_resume(5).unwrap(),
        ShellResume::Snapshot
    ));
    assert!(matches!(t.store.shell_resume(11).unwrap(), ShellResume::Replay(e) if e.is_empty()));
}

#[test]
fn pruning_keeps_projections_creation_events_and_the_newest_row_per_stream() {
    let t = common::open();
    let (thread, events) = common::thread_with_messages(10, 10);
    t.store.write_events(events).unwrap();
    t.clock.advance(Duration::days(7));
    t.store
        .write_events(vec![{
            let (_, e) = common::thread_with_messages(1, 10);
            let NewEvent::Thread(mut late) = rename("late")(e[1].clone()) else {
                unreachable!()
            };
            late.occurred_at = "2026-12-06T12:00:00.000Z".parse().unwrap();
            NewEvent::Thread(late)
        }])
        .unwrap();
    let head = t.store.head_sequence().unwrap();
    assert_eq!(head, 12);

    let before = t.store.thread_projection(&thread).unwrap().unwrap();
    let report = t.store.prune_events_older_than(Duration::days(1)).unwrap();
    assert_eq!(report.pruned_through, 11);
    // Deleted: old messages 2..=10 and 11 is the newest of... the late event (12) is newest, so 11 goes too.
    assert_eq!(report.deleted, 10);
    let left = t.store.read_events_after(0, None, None).unwrap();
    let sequences: Vec<u64> = left.iter().map(|e| e.sequence).collect();
    assert_eq!(
        sequences,
        vec![1, 12],
        "thread.created and the newest row remain"
    );
    assert_eq!(t.store.head_sequence().unwrap(), head);
    assert_eq!(
        t.store
            .thread_projection(&thread)
            .unwrap()
            .unwrap()
            .messages
            .len(),
        before.messages.len()
    );
}

#[test]
fn a_replay_that_recreates_a_live_thread_needs_a_snapshot() {
    let t = common::open();
    let (thread, events) = common::thread_with_messages(2, 10);
    t.store.write_events(events.clone()).unwrap();
    // thread.created again for the same live thread (e.g. an import re-run).
    let NewEvent::Thread(mut again) = events[0].clone() else {
        unreachable!()
    };
    again.id = "event:recreated".into();
    t.store.write_events(vec![NewEvent::Thread(again)]).unwrap();
    assert_eq!(replayed(t.store.thread_resume(&thread, 2).unwrap()), None);
}

#[test]
fn a_replay_starts_at_the_last_thread_deleted() {
    let t = common::open();
    let (thread, events) = common::thread_with_messages(3, 10);
    t.store.write_events(events.clone()).unwrap();
    let NewEvent::Thread(created) = &events[0] else {
        unreachable!()
    };
    let EventBody::ThreadCreated(thread_payload) = &created.body else {
        unreachable!()
    };
    let mut deleted = created.clone();
    deleted.id = "event:deleted".into();
    let mut payload = thread_payload.clone();
    payload.deleted_at = Some("2026-11-29T12:00:00.000Z".parse().unwrap());
    deleted.body =
        EventBody::ThreadChanged(kiln_protocol::orchestration::ThreadChange::Deleted, payload);
    t.store
        .write_events(vec![NewEvent::Thread(deleted)])
        .unwrap();

    let ThreadResume::Replay(replay) = t.store.thread_resume(&thread, 1).unwrap() else {
        panic!("snapshot")
    };
    assert_eq!(replay.len(), 1);
    assert_eq!(replay[0].event.body.event_type(), "thread.deleted");
}

#[test]
fn shell_replay_is_limited_to_1000_events_and_8_mib() {
    let t = common::open();
    let (_, events) = common::thread_with_messages(1001, 10);
    t.store.write_events(events).unwrap();
    let ShellResume::Replay(r) = t.store.shell_resume(2).unwrap() else {
        panic!("snapshot")
    };
    assert_eq!(r.len(), 1000);
    assert!(matches!(
        t.store.shell_resume(1).unwrap(),
        ShellResume::Snapshot
    ));

    let big = common::open();
    let (_, events) = common::thread_with_messages(1, 10);
    big.store.write_events(events).unwrap();
    let (_, huge) = common::thread_with_messages(1, 8 * 1024 * 1024 + 1);
    big.store
        .write_events(huge[1..].iter().cloned().map(rename("huge")).collect())
        .unwrap();
    assert!(matches!(
        big.store.shell_resume(2).unwrap(),
        ShellResume::Snapshot
    ));
    assert!(matches!(
        big.store.shell_resume(1).unwrap(),
        ShellResume::Snapshot
    ));
}

#[test]
fn pruning_stops_at_the_first_event_that_is_not_old_enough() {
    let t = common::open();
    let (_, events) = common::thread_with_messages(4, 10);
    // Stamp the fourth event recent while the fifth is old again, as out-of-order ingestion would.
    let events: Vec<NewEvent> = events
        .into_iter()
        .enumerate()
        .map(|(i, e)| match e {
            NewEvent::Thread(mut d) if i == 3 => {
                d.occurred_at = "2026-12-06T12:00:00.000Z".parse().unwrap();
                NewEvent::Thread(d)
            }
            other => other,
        })
        .collect();
    t.store.write_events(events).unwrap();
    t.clock.advance(Duration::days(7));
    let report = t.store.prune_events_older_than(Duration::days(1)).unwrap();
    assert_eq!(
        report.pruned_through, 3,
        "sequence 4 is recent, so 5 stays too"
    );
    let kept: Vec<u64> = t
        .store
        .read_events_after(0, None, None)
        .unwrap()
        .iter()
        .map(|e| e.sequence)
        .collect();
    assert_eq!(kept, vec![1, 4, 5]);
}
