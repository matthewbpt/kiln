//! Slice 4: the effect outbox — per-thread FIFO, retry/backoff, reconcile.

mod common;

use chrono::Duration;
use kiln_store::{
    AggregateKind, Clock, CommandReceipt, Commit, EffectCancel, EffectClaim, EffectRecord,
    EffectStatus, MAX_ATTEMPTS, NewEffect, REPLAY_SAFE_EFFECT_TYPES, RetryOutcome, Store,
    retry_delay,
};
use serde_json::json;

fn effect(id: &str, thread: &str, effect_type: &str) -> NewEffect {
    NewEffect {
        command_id: None,
        effect_id: id.into(),
        thread_id: thread.into(),
        effect_type: effect_type.into(),
        payload: json!({ "id": id }),
    }
}

fn lease() -> Duration {
    Duration::minutes(5)
}

fn claim(store: &Store, worker: &str, lease: Duration) -> EffectRecord {
    let claim = store.claim_effect(worker, lease).unwrap();
    let EffectClaim::Claimed(record) = claim else {
        panic!("expected an effect to run, got {claim:?}");
    };
    *record
}

#[test]
fn backoff_is_100ms_doubling_capped_at_30s() {
    let ms: Vec<i64> = (1..=12)
        .map(|n| retry_delay(n).num_milliseconds())
        .collect();
    assert_eq!(
        ms,
        vec![
            100, 200, 400, 800, 1600, 3200, 6400, 12800, 25600, 30000, 30000, 30000
        ]
    );
}

#[test]
fn effects_commit_with_their_events_and_claim_in_fifo_order_per_thread() {
    let t = common::open();
    t.store
        .commit(Commit {
            command_receipt: Some(CommandReceipt {
                command_id: "cmd-1".into(),
                aggregate_kind: AggregateKind::Thread,
                aggregate_id: "a".into(),
                command_type: "message.dispatch".into(),
            }),
            effects: vec![
                effect("a1", "a", "provider-turn.start"),
                effect("a2", "a", "checkpoint.capture"),
                effect("b1", "b", "provider-turn.start"),
            ],
            ..Commit::default()
        })
        .unwrap();
    // Enqueueing an existing effect id is a no-op.
    t.store
        .enqueue_effect(&effect("a1", "a", "provider-turn.start"))
        .unwrap();

    let first = claim(&t.store, "w1", lease());
    assert_eq!(first.effect_id, "a1");
    assert_eq!(first.command_id.as_ref().unwrap().as_str(), "cmd-1");
    assert_eq!(first.status, EffectStatus::Running);
    assert_eq!(first.attempt_count, 1);
    // a2 waits behind a1 (same thread); b1 is on another lane.
    let second = claim(&t.store, "w2", lease());
    assert_eq!(second.effect_id, "b1");
    assert!(matches!(
        t.store.claim_effect("w3", lease()).unwrap(),
        EffectClaim::Idle { .. }
    ));

    assert!(t.store.succeed_effect(&first).unwrap());
    assert!(!t.store.succeed_effect(&first).unwrap(), "already settled");
    let third = claim(&t.store, "w1", lease());
    assert_eq!(third.effect_id, "a2");
    assert_eq!(
        t.store.effect("a1").unwrap().unwrap().status,
        EffectStatus::Succeeded
    );
}

#[test]
fn a_failed_attempt_backs_off_and_blocks_its_lane() {
    let t = common::open();
    for e in [
        effect("a1", "a", "provider-turn.start"),
        effect("a2", "a", "checkpoint.capture"),
        effect("b1", "b", "checkpoint.capture"),
    ] {
        t.store.enqueue_effect(&e).unwrap();
    }
    let start = Clock::now(&*t.clock);
    let a1 = claim(&t.store, "w", lease());
    let outcome = t.store.fail_effect_attempt(&a1, "boom").unwrap().unwrap();
    let RetryOutcome::Retrying { available_at } = outcome else {
        panic!("{outcome:?}")
    };
    assert_eq!(
        available_at.as_datetime(),
        start + Duration::milliseconds(100)
    );
    assert_eq!(
        t.store.effect("a1").unwrap().unwrap().last_error.as_deref(),
        Some("boom")
    );

    // Other lane proceeds; a2 must not overtake the retrying a1.
    assert_eq!(claim(&t.store, "w", lease()).effect_id, "b1");
    assert!(matches!(
        t.store.claim_effect("w", lease()).unwrap(),
        EffectClaim::Idle { .. }
    ));
    t.clock.advance(Duration::milliseconds(99));
    assert!(matches!(
        t.store.claim_effect("w", lease()).unwrap(),
        EffectClaim::Idle { .. }
    ));
    t.clock.advance(Duration::milliseconds(1));
    let again = claim(&t.store, "w", lease());
    assert_eq!((again.effect_id.as_str(), again.attempt_count), ("a1", 2));
}

#[test]
fn an_effect_fails_for_good_after_five_attempts() {
    let t = common::open();
    t.store
        .enqueue_effect(&effect("a1", "a", "provider-turn.start"))
        .unwrap();
    t.store
        .enqueue_effect(&effect("a2", "a", "checkpoint.capture"))
        .unwrap();
    let mut delays = Vec::new();
    let mut last = None;
    for attempt in 1..=MAX_ATTEMPTS {
        t.clock.advance(Duration::minutes(1));
        let claimed = claim(&t.store, "w", lease());
        assert_eq!(
            (claimed.effect_id.as_str(), claimed.attempt_count),
            ("a1", attempt)
        );
        match t
            .store
            .fail_effect_attempt(&claimed, &format!("try {attempt}"))
            .unwrap()
            .unwrap()
        {
            RetryOutcome::Retrying { available_at } => {
                delays.push((available_at.as_datetime() - Clock::now(&*t.clock)).num_milliseconds())
            }
            RetryOutcome::Failed => assert_eq!(attempt, MAX_ATTEMPTS),
        }
        last = Some(claimed);
    }
    assert_eq!(delays, vec![100, 200, 400, 800]);
    let failed = t.store.effect("a1").unwrap().unwrap();
    assert_eq!(failed.status, EffectStatus::Failed);
    assert_eq!(failed.last_error.as_deref(), Some("try 5"));
    // A restart between recording the final error and calling its handler still reports it.
    let report = t.store.reconcile_outbox(REPLAY_SAFE_EFFECT_TYPES).unwrap();
    assert_eq!(report.exhausted, [failed]);
    t.store.complete_effect_exhaustion("a1").unwrap();
    assert_eq!(claim(&t.store, "w", lease()).effect_id, "a2");
    assert!(
        t.store
            .fail_effect_attempt(&last.unwrap(), "late")
            .unwrap()
            .is_none(),
        "not running any more"
    );
}

#[test]
fn cancelling_a_threads_unsettled_effects() {
    let t = common::open();
    for e in [
        effect("a1", "a", "provider-turn.start"),
        effect("a2", "a", "thread-title.generate"),
        effect("a3", "a", "provider-runtime.continue"),
        effect("b1", "b", "provider-turn.start"),
    ] {
        t.store.enqueue_effect(&e).unwrap();
    }
    let a1 = claim(&t.store, "w", lease());
    t.store.succeed_effect(&a1).unwrap();

    let only = ["thread-title.generate".to_owned()];
    assert_eq!(
        t.store
            .cancel_unsettled_effects(&"a".into(), Some(&only))
            .unwrap(),
        1
    );
    assert_eq!(
        t.store.effect("a2").unwrap().unwrap().status,
        EffectStatus::Cancelled
    );
    assert_eq!(
        t.store.effect("a3").unwrap().unwrap().status,
        EffectStatus::Pending
    );

    // Also from inside a commit.
    t.store
        .commit(Commit {
            cancel_effects: vec![EffectCancel {
                thread_id: "a".into(),
                effect_types: None,
            }],
            ..Commit::default()
        })
        .unwrap();
    assert_eq!(
        t.store.effect("a3").unwrap().unwrap().status,
        EffectStatus::Cancelled
    );
    assert_eq!(
        t.store.effect("a1").unwrap().unwrap().status,
        EffectStatus::Succeeded,
        "settled rows stay"
    );
    assert_eq!(
        t.store.effect("b1").unwrap().unwrap().status,
        EffectStatus::Pending
    );
}

#[test]
fn reconcile_requeues_replay_safe_effects_and_cancels_process_bound_ones() {
    let t = common::open();
    t.store
        .enqueue_effect(&effect("cap", "a", "checkpoint.capture"))
        .unwrap();
    t.store
        .enqueue_effect(&effect("start", "b", "provider-turn.start"))
        .unwrap();
    t.store
        .enqueue_effect(&effect("waiting", "c", "provider-turn.start"))
        .unwrap();
    claim(&t.store, "dead-process", lease());
    claim(&t.store, "dead-process", lease());

    let report = t.store.reconcile_outbox(REPLAY_SAFE_EFFECT_TYPES).unwrap();
    // The turn start that was still waiting its turn is as dead as the running one: its
    // provider session went with the process.
    assert_eq!((report.requeued, report.cancelled), (1, 2));
    assert_eq!(
        t.store.effect("cap").unwrap().unwrap().status,
        EffectStatus::Pending
    );
    assert_eq!(
        t.store.effect("start").unwrap().unwrap().status,
        EffectStatus::Cancelled
    );
    assert_eq!(
        t.store.effect("waiting").unwrap().unwrap().status,
        EffectStatus::Cancelled
    );
    assert_eq!(claim(&t.store, "new", lease()).effect_id, "cap");
}

#[test]
fn an_expired_lease_is_released_by_the_next_claim() {
    let t = common::open();
    t.store
        .enqueue_effect(&effect("a1", "a", "checkpoint.capture"))
        .unwrap();
    claim(&t.store, "crashed", Duration::seconds(30));
    assert!(matches!(
        t.store.claim_effect("w", lease()).unwrap(),
        EffectClaim::Idle { .. }
    ));
    t.clock.advance(Duration::seconds(31));
    let again = claim(&t.store, "w", lease());
    assert_eq!((again.effect_id.as_str(), again.attempt_count), ("a1", 2));
}

#[test]
fn a_claim_can_renew_or_settle_past_its_deadline_until_taken_over() {
    let t = common::open();
    t.store
        .enqueue_effect(&effect("a1", "a", "checkpoint.capture"))
        .unwrap();
    let claimed = t
        .store
        .claim_next_effect("slow", Duration::seconds(30))
        .unwrap()
        .unwrap();

    t.clock.advance(Duration::seconds(31));
    assert!(t.store.renew_effect_lease(&claimed, lease()).unwrap());
    assert!(
        t.store
            .claim_next_effect("fast", lease())
            .unwrap()
            .is_none()
    );

    t.clock.advance(lease());
    assert!(t.store.succeed_effect(&claimed).unwrap());
    assert!(
        t.store
            .claim_next_effect("fast", lease())
            .unwrap()
            .is_none()
    );
}

#[test]
fn a_worker_whose_lease_expired_cannot_settle_the_newer_claim() {
    let t = common::open();
    t.store
        .enqueue_effect(&effect("a1", "a", "checkpoint.capture"))
        .unwrap();
    let stale = claim(&t.store, "slow", Duration::seconds(30));
    t.clock.advance(Duration::seconds(31));
    let fresh = claim(&t.store, "fast", lease());
    assert_eq!(fresh.attempt_count, 2);

    assert!(!t.store.renew_effect_lease(&stale, lease()).unwrap());
    assert!(!t.store.succeed_effect(&stale).unwrap());
    assert!(
        t.store
            .fail_effect_attempt(&stale, "late")
            .unwrap()
            .is_none()
    );

    // The attempt number alone cannot authorize a different worker to update this lease.
    let mut wrong_owner = fresh.clone();
    wrong_owner.lease_owner = stale.lease_owner;
    assert!(!t.store.renew_effect_lease(&wrong_owner, lease()).unwrap());
    assert!(!t.store.succeed_effect(&wrong_owner).unwrap());
    assert!(
        t.store
            .fail_effect_attempt(&wrong_owner, "wrong owner")
            .unwrap()
            .is_none()
    );
    assert_eq!(
        t.store.effect("a1").unwrap().unwrap().status,
        EffectStatus::Running
    );
    assert!(t.store.succeed_effect(&fresh).unwrap());
}

#[test]
fn lease_expiry_counts_towards_the_attempt_cap() {
    let t = common::open();
    t.store
        .enqueue_effect(&effect("a1", "a", "checkpoint.capture"))
        .unwrap();
    for _ in 0..MAX_ATTEMPTS {
        claim(&t.store, "crashy", Duration::seconds(1));
        t.clock.advance(Duration::seconds(2));
    }
    assert!(matches!(
        t.store.claim_effect("w", lease()).unwrap(),
        EffectClaim::Exhausted(_)
    ));
    let effect = t.store.effect("a1").unwrap().unwrap();
    assert_eq!(effect.status, EffectStatus::Failed);
    assert_eq!(effect.attempt_count, MAX_ATTEMPTS);
}

#[test]
fn upgrades_report_lease_failures_stranded_by_an_older_build() {
    let t = common::open();
    t.store
        .enqueue_effect(&effect("a1", "a", "checkpoint.capture"))
        .unwrap();
    drop(t.store);
    let path = t.dir.path().join("t3.sqlite");
    let old = rusqlite::Connection::open(&path).unwrap();
    old.pragma_update(None, "user_version", 3).unwrap();
    old.execute(
        "UPDATE effect_outbox SET status = 'failed', completed_at = updated_at,
           last_error = 'lease expired', attempt_count = ?1 WHERE effect_id = 'a1'",
        [MAX_ATTEMPTS],
    )
    .unwrap();
    drop(old);

    let store = kiln_store::Store::open_with_clock(&path, t.clock.clone()).unwrap();
    let report = store.reconcile_outbox(REPLAY_SAFE_EFFECT_TYPES).unwrap();
    assert_eq!(report.exhausted, [store.effect("a1").unwrap().unwrap()]);
    store.complete_effect_exhaustion("a1").unwrap();
    drop(store);

    let store = kiln_store::Store::open_with_clock(&path, t.clock).unwrap();
    let report = store.reconcile_outbox(REPLAY_SAFE_EFFECT_TYPES).unwrap();
    assert!(report.exhausted.is_empty());
}

#[test]
fn reconcile_retires_pending_provider_effects_but_keeps_pending_replay_safe_ones() {
    let t = common::open();
    for (id, thread, kind) in [
        ("int", "a", "provider-turn.interrupt"),
        ("steer", "b", "provider-turn.steer"),
        ("respond", "c", "runtime-request.respond"),
        ("restart", "d", "provider-turn.restart"),
        ("model", "e", "provider-session.apply-model-selection"),
        ("cap", "f", "checkpoint.capture"),
        ("title", "g", "thread-title.generate"),
    ] {
        t.store.enqueue_effect(&effect(id, thread, kind)).unwrap();
    }
    let report = t.store.reconcile_outbox(REPLAY_SAFE_EFFECT_TYPES).unwrap();
    assert_eq!((report.requeued, report.cancelled), (0, 5));
    for id in ["int", "steer", "respond", "restart", "model"] {
        let row = t.store.effect(id).unwrap().unwrap();
        assert_eq!(row.status, EffectStatus::Cancelled, "{id}");
        assert!(row.last_error.unwrap().contains("restart"), "{id}");
    }
    for id in ["cap", "title"] {
        assert_eq!(
            t.store.effect(id).unwrap().unwrap().status,
            EffectStatus::Pending,
            "{id}"
        );
    }
}

fn idle_for(t: &common::TestStore) -> Option<Duration> {
    match t.store.claim_effect("w", lease()).unwrap() {
        EffectClaim::Idle { next_due_in } => next_due_in,
        EffectClaim::Claimed(record) => panic!("claimed {}", record.effect_id),
        EffectClaim::Exhausted(record) => panic!("exhausted {}", record.effect_id),
    }
}

#[test]
fn an_idle_outbox_is_checked_without_a_write_transaction() {
    let t = common::open();
    assert_eq!(idle_for(&t), None);
    // Settled effects are not work either.
    t.store
        .enqueue_effect(&effect("a1", "a", "checkpoint.capture"))
        .unwrap();
    let a1 = claim(&t.store, "w", lease());
    t.store.succeed_effect(&a1).unwrap();
    let before = t.store.outbox_claim_transactions();
    for _ in 0..3 {
        assert_eq!(idle_for(&t), None);
    }
    assert_eq!(t.store.outbox_claim_transactions(), before);
}

#[test]
fn an_idle_outbox_says_when_a_backoff_ends_even_behind_a_blocked_lane() {
    let t = common::open();
    t.store
        .enqueue_effect(&effect("a1", "a", "checkpoint.capture"))
        .unwrap();
    t.store
        .enqueue_effect(&effect("a2", "a", "checkpoint.capture"))
        .unwrap();
    let a1 = claim(&t.store, "w", lease());
    t.store.fail_effect_attempt(&a1, "boom").unwrap();
    let before = t.store.outbox_claim_transactions();
    // a2 is due but waits behind a1, whose retry is due in 100ms: that is the next wake.
    assert_eq!(idle_for(&t), Some(retry_delay(1)));
    t.clock.advance(Duration::milliseconds(40));
    assert_eq!(idle_for(&t), Some(Duration::milliseconds(60)));
    assert_eq!(t.store.outbox_claim_transactions(), before);
    t.clock.advance(Duration::milliseconds(60));
    let again = claim(&t.store, "w", lease());
    assert_eq!(again.effect_id, "a1");
}

#[test]
fn an_idle_outbox_says_when_a_running_lease_expires() {
    let t = common::open();
    t.store
        .enqueue_effect(&effect("a1", "a", "checkpoint.capture"))
        .unwrap();
    t.store
        .enqueue_effect(&effect("a2", "a", "checkpoint.capture"))
        .unwrap();
    claim(&t.store, "crashed", Duration::seconds(30));
    let before = t.store.outbox_claim_transactions();
    assert_eq!(idle_for(&t), Some(Duration::seconds(30)));
    assert_eq!(t.store.outbox_claim_transactions(), before);
    t.clock.advance(Duration::seconds(30));
    let again = claim(&t.store, "w", lease());
    assert_eq!((again.effect_id.as_str(), again.attempt_count), ("a1", 2));
}

#[test]
fn an_exhausted_expired_lease_is_failed_even_with_nothing_to_claim() {
    let t = common::open();
    t.store
        .enqueue_effect(&effect("a1", "a", "checkpoint.capture"))
        .unwrap();
    for _ in 0..MAX_ATTEMPTS {
        claim(&t.store, "crashy", Duration::seconds(1));
        t.clock.advance(Duration::seconds(2));
    }
    let EffectClaim::Exhausted(effect) = t.store.claim_effect("w", lease()).unwrap() else {
        panic!("lost final attempt was not reported");
    };
    assert_eq!(effect.status, EffectStatus::Failed);
    t.store
        .complete_effect_exhaustion(&effect.effect_id)
        .unwrap();
    // Once failed, nothing is left to do and the outbox stays read-only.
    let before = t.store.outbox_claim_transactions();
    assert_eq!(idle_for(&t), None);
    assert_eq!(t.store.outbox_claim_transactions(), before);
}

#[test]
fn title_claims_leave_capacity_and_the_thread_lane_free() {
    let t = common::open();
    for row in [
        effect("title-a", "a", "thread-title.generate"),
        effect("title-b", "b", "thread-title.generate"),
        effect("turn-a", "a", "provider-turn.start"),
    ] {
        t.store.enqueue_effect(&row).unwrap();
    }
    let take = |worker| match t
        .store
        .claim_effect_in_lane(
            worker,
            lease(),
            kiln_store::EffectLane::Both { title_limit: 1 },
        )
        .unwrap()
    {
        kiln_store::EffectClaim::Claimed(record) => *record,
        claim => panic!("expected a claim, found {claim:?}"),
    };
    let title = take("first");
    assert_eq!(title.effect_id, "title-a");
    assert_eq!(take("second").effect_id, "turn-a");
    assert!(matches!(
        t.store
            .claim_effect_in_lane(
                "third",
                lease(),
                kiln_store::EffectLane::Both { title_limit: 1 }
            )
            .unwrap(),
        kiln_store::EffectClaim::Idle { .. }
    ));
    t.store.succeed_effect(&title).unwrap();
    assert_eq!(take("first").effect_id, "title-b");
}
