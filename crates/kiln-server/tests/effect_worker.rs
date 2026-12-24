//! The effect worker over a real store with a manual clock: per-thread FIFO, retry backoff that
//! blocks the lane, and giving up after the attempt limit.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use chrono::Duration;
use kiln_server::effects::{EffectHandler, EffectWorker};
use kiln_store::{
    Clock, EffectClaim, EffectRecord, EffectStatus, MAX_ATTEMPTS, ManualClock, NewEffect, Store,
};
use serde_json::json;
use tokio::sync::{Notify, watch};

#[derive(Default)]
struct Recorder {
    ran: Mutex<Vec<String>>,
    /// Effect id → how many more times it fails.
    failures: Mutex<HashMap<String, u32>>,
    exhausted: Mutex<Vec<String>>,
    fail_exhaustion_once: AtomicBool,
}

#[async_trait]
impl EffectHandler for Recorder {
    async fn run(&self, effect: &EffectRecord) -> Result<(), String> {
        self.ran.lock().unwrap().push(effect.effect_id.clone());
        let mut failures = self.failures.lock().unwrap();
        match failures.get_mut(&effect.effect_id) {
            Some(left) if *left > 0 => {
                *left -= 1;
                Err("boom".into())
            }
            _ => Ok(()),
        }
    }

    async fn exhausted(&self, effect: &EffectRecord, _error: &str) -> Result<(), String> {
        self.exhausted
            .lock()
            .unwrap()
            .push(effect.effect_id.clone());
        if self.fail_exhaustion_once.swap(false, Ordering::Relaxed) {
            return Err("settlement temporarily unavailable".into());
        }
        Ok(())
    }
}

fn setup() -> (
    Store,
    Arc<ManualClock>,
    Arc<Recorder>,
    EffectWorker,
    tempfile::TempDir,
) {
    let dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(ManualClock::new(
        "2026-11-29T12:00:00.000Z".parse().unwrap(),
    ));
    let store = Store::open_with_clock(dir.path().join("t3.sqlite"), clock.clone()).unwrap();
    let recorder = Arc::new(Recorder::default());
    let worker = EffectWorker::new(store.clone(), recorder.clone(), "test");
    (store, clock, recorder, worker, dir)
}

fn enqueue(store: &Store, id: &str, thread: &str) {
    store
        .enqueue_effect(&NewEffect {
            command_id: None,
            effect_id: id.into(),
            thread_id: thread.into(),
            effect_type: "checkpoint.capture".into(),
            payload: json!({"type": "checkpoint.capture"}),
        })
        .unwrap();
}

async fn drain(worker: &EffectWorker) {
    while worker.step().await {}
}

#[tokio::test]
async fn a_failing_effect_holds_its_threads_lane_but_not_other_threads() {
    let (store, clock, recorder, worker, _dir) = setup();
    recorder.failures.lock().unwrap().insert("a1".into(), 1);
    enqueue(&store, "a1", "thread-a");
    enqueue(&store, "a2", "thread-a");
    enqueue(&store, "b1", "thread-b");

    drain(&worker).await;
    // a1 failed once; a2 waits behind it; b1 ran on its own lane.
    assert_eq!(*recorder.ran.lock().unwrap(), ["a1", "b1"]);
    let a1 = store.effect("a1").unwrap().unwrap();
    assert_eq!(a1.status, EffectStatus::Pending);
    assert_eq!(a1.attempt_count, 1);

    // Nothing moves until the backoff has passed.
    clock.advance(Duration::milliseconds(50));
    drain(&worker).await;
    assert_eq!(recorder.ran.lock().unwrap().len(), 2);

    clock.advance(Duration::milliseconds(100));
    drain(&worker).await;
    assert_eq!(*recorder.ran.lock().unwrap(), ["a1", "b1", "a1", "a2"]);
    assert_eq!(
        store.effect("a2").unwrap().unwrap().status,
        EffectStatus::Succeeded
    );
}

#[tokio::test]
async fn an_effect_that_never_succeeds_is_given_up_on_after_the_attempt_limit() {
    let (store, clock, recorder, worker, _dir) = setup();
    recorder.failures.lock().unwrap().insert("a1".into(), 99);
    enqueue(&store, "a1", "thread-a");
    for _ in 0..MAX_ATTEMPTS + 2 {
        drain(&worker).await;
        clock.advance(Duration::seconds(60));
    }
    assert_eq!(recorder.ran.lock().unwrap().len(), MAX_ATTEMPTS as usize);
    assert_eq!(
        store.effect("a1").unwrap().unwrap().status,
        EffectStatus::Failed
    );
    assert_eq!(*recorder.exhausted.lock().unwrap(), ["a1"]);
}

#[tokio::test]
async fn a_vanished_workers_final_attempt_is_reported_once() {
    let (store, clock, recorder, worker, _dir) = setup();
    enqueue(&store, "a1", "thread-a");
    for _ in 0..MAX_ATTEMPTS {
        assert!(matches!(
            store
                .claim_effect("vanished", Duration::seconds(1))
                .unwrap(),
            EffectClaim::Claimed(_)
        ));
        clock.advance(Duration::seconds(2));
    }

    let other = EffectWorker::new(store.clone(), recorder.clone(), "other");
    tokio::join!(drain(&worker), drain(&other));
    assert!(recorder.ran.lock().unwrap().is_empty());
    assert_eq!(*recorder.exhausted.lock().unwrap(), ["a1"]);
    let failed = store.effect("a1").unwrap().unwrap();
    assert_eq!(failed.status, EffectStatus::Failed);
    assert_eq!(failed.last_error.as_deref(), Some("lease expired"));
}

#[tokio::test]
async fn a_failed_exhaustion_is_redelivered_before_the_next_effect_on_the_thread() {
    let (store, clock, recorder, worker, _dir) = setup();
    recorder
        .failures
        .lock()
        .unwrap()
        .insert("a1".into(), MAX_ATTEMPTS);
    recorder.fail_exhaustion_once.store(true, Ordering::Relaxed);
    enqueue(&store, "a1", "thread-a");
    enqueue(&store, "a2", "thread-a");
    for _ in 0..MAX_ATTEMPTS {
        drain(&worker).await;
        clock.advance(Duration::seconds(2));
    }

    assert_eq!(*recorder.exhausted.lock().unwrap(), ["a1"]);
    assert_eq!(
        store.effect("a2").unwrap().unwrap().status,
        EffectStatus::Pending
    );
    clock.advance(Duration::minutes(3));
    drain(&worker).await;
    assert_eq!(*recorder.exhausted.lock().unwrap(), ["a1", "a1"]);
    assert_eq!(
        store.effect("a2").unwrap().unwrap().status,
        EffectStatus::Succeeded
    );
}

/// Wall time that follows tokio's (paused) clock, so a worker's timers and the store's view of
/// `available_at` and leases move together.
struct TokioClock {
    start: tokio::time::Instant,
    wall: chrono::DateTime<chrono::Utc>,
}

impl Clock for TokioClock {
    fn now(&self) -> chrono::DateTime<chrono::Utc> {
        self.wall + Duration::from_std(self.start.elapsed()).unwrap()
    }
}

#[derive(Default)]
struct SlowHandler {
    started: Notify,
    finish: Notify,
    error: Option<&'static str>,
    exhausted: AtomicBool,
}

#[async_trait]
impl EffectHandler for SlowHandler {
    async fn run(&self, _effect: &EffectRecord) -> Result<(), String> {
        self.started.notify_one();
        self.finish.notified().await;
        self.error.map_or(Ok(()), |error| Err(error.into()))
    }

    async fn exhausted(&self, _effect: &EffectRecord, _error: &str) -> Result<(), String> {
        self.exhausted.store(true, Ordering::Relaxed);
        Ok(())
    }
}

#[tokio::test(start_paused = true)]
async fn a_handler_running_past_its_initial_lease_is_not_run_twice() {
    let dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(TokioClock {
        start: tokio::time::Instant::now(),
        wall: "2026-11-29T12:00:00.000Z".parse().unwrap(),
    });
    let store = Store::open_with_clock(dir.path().join("t3.sqlite"), clock).unwrap();
    let handler = Arc::new(SlowHandler::default());
    let first = EffectWorker::new(store.clone(), handler.clone(), "first");
    let second = EffectWorker::new(store.clone(), Arc::new(Recorder::default()), "second");
    enqueue(&store, "a1", "thread-a");

    let running = tokio::spawn(async move { first.step().await });
    handler.started.notified().await;
    tokio::time::sleep(std::time::Duration::from_secs(250)).await;
    assert!(!second.step().await, "the running effect was claimed again");

    handler.finish.notify_one();
    assert!(running.await.unwrap());
    let effect = store.effect("a1").unwrap().unwrap();
    assert_eq!(
        (effect.status, effect.attempt_count),
        (EffectStatus::Succeeded, 1)
    );
}

#[tokio::test(start_paused = true)]
async fn a_workers_late_result_cannot_settle_the_newer_claim() {
    for error in [None, Some("late failure")] {
        let (store, clock, _, _, _dir) = setup();
        let stale_handler = Arc::new(SlowHandler {
            error,
            ..SlowHandler::default()
        });
        let current_handler = Arc::new(SlowHandler::default());
        let first = EffectWorker::new(store.clone(), stale_handler.clone(), "first");
        let second = EffectWorker::new(store.clone(), current_handler.clone(), "second");
        enqueue(&store, "a1", "thread-a");

        let stale = tokio::spawn(async move { first.step().await });
        stale_handler.started.notified().await;
        // Expire the claim in the store before the first worker's timer can fire.
        clock.advance(Duration::seconds(121));
        let current = tokio::spawn(async move { second.step().await });
        current_handler.started.notified().await;

        // Give the stale worker a heartbeat after the takeover, then let its handler finish.
        tokio::time::sleep(std::time::Duration::from_secs(45)).await;
        stale_handler.finish.notify_one();
        assert!(stale.await.unwrap());
        let effect = store.effect("a1").unwrap().unwrap();
        assert_eq!(
            (effect.status, effect.attempt_count),
            (EffectStatus::Running, 2)
        );
        assert!(!stale_handler.exhausted.load(Ordering::Relaxed));

        current_handler.finish.notify_one();
        assert!(current.await.unwrap());
        let effect = store.effect("a1").unwrap().unwrap();
        assert_eq!(
            (effect.status, effect.attempt_count),
            (EffectStatus::Succeeded, 2)
        );
    }
}

struct Running {
    store: Store,
    recorder: Arc<Recorder>,
    wake: Arc<Notify>,
    _shutdown: watch::Sender<bool>,
    _dir: tempfile::TempDir,
}

/// `workers` workers running against a store on tokio's clock (call under paused time).
fn running(workers: usize, recorder: Recorder) -> Running {
    let dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(TokioClock {
        start: tokio::time::Instant::now(),
        wall: "2026-11-29T12:00:00.000Z".parse().unwrap(),
    });
    let store = Store::open_with_clock(dir.path().join("t3.sqlite"), clock).unwrap();
    let recorder = Arc::new(recorder);
    let wake = Arc::new(Notify::new());
    let (shutdown, watching) = watch::channel(false);
    for n in 0..workers {
        let worker = Arc::new(EffectWorker::new(
            store.clone(),
            recorder.clone(),
            format!("worker-{n}"),
        ));
        tokio::spawn(worker.run(wake.clone(), watching.clone()));
    }
    Running {
        store,
        recorder,
        wake,
        _shutdown: shutdown,
        _dir: dir,
    }
}

impl Running {
    fn ran(&self) -> Vec<String> {
        self.recorder.ran.lock().unwrap().clone()
    }

    /// Waits (in tokio time) until `count` effects have run; how long that took.
    async fn until_ran(&self, count: usize) -> std::time::Duration {
        let started = tokio::time::Instant::now();
        while self.ran().len() < count {
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            assert!(started.elapsed() < std::time::Duration::from_secs(600));
        }
        started.elapsed()
    }
}

#[tokio::test(start_paused = true)]
async fn idle_workers_rarely_look_at_the_outbox_and_never_take_the_write_lock() {
    let r = running(4, Recorder::default());
    tokio::time::sleep(std::time::Duration::from_secs(60)).await;
    // Four workers over a minute: at most one look each per few seconds, never a write.
    let checks = r.store.outbox_claim_checks();
    assert!(checks <= 4 * 15, "{checks} looks while idle");
    assert_eq!(r.store.outbox_claim_transactions(), 0);
}

#[tokio::test(start_paused = true)]
async fn a_wake_promptly_runs_newly_enqueued_effects() {
    let r = running(4, Recorder::default());
    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    enqueue(&r.store, "a1", "thread-a");
    enqueue(&r.store, "b1", "thread-b");
    r.wake.notify_waiters();
    let took = r.until_ran(2).await;
    assert!(took < std::time::Duration::from_millis(20), "took {took:?}");
}

#[tokio::test(start_paused = true)]
async fn a_retry_runs_when_its_backoff_ends_without_a_wake() {
    let recorder = Recorder::default();
    recorder.failures.lock().unwrap().insert("a1".into(), 1);
    let r = running(2, recorder);
    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    enqueue(&r.store, "a1", "thread-a");
    r.wake.notify_waiters();
    r.until_ran(1).await;
    // The 100ms backoff, not a poll interval and not a wake, brings the retry.
    let took = r.until_ran(2).await;
    assert!(
        took >= std::time::Duration::from_millis(90),
        "took {took:?}"
    );
    assert!(
        took < std::time::Duration::from_millis(150),
        "took {took:?}"
    );
    assert_eq!(r.ran(), ["a1", "a1"]);
}

#[tokio::test(start_paused = true)]
async fn an_expired_lease_is_recovered_without_a_wake() {
    let r = running(1, Recorder::default());
    // A worker of a process that vanished holds it (a lease off the safety net's 5s beat).
    // Claimed before this test first yields, so the running worker cannot take it first.
    enqueue(&r.store, "a1", "thread-a");
    assert!(matches!(
        r.store
            .claim_effect("vanished", Duration::seconds(122))
            .unwrap(),
        EffectClaim::Claimed(_)
    ));
    tokio::time::sleep(std::time::Duration::from_secs(121)).await;
    assert!(r.ran().is_empty());
    let took = r.until_ran(1).await;
    assert!(took <= std::time::Duration::from_secs(2), "took {took:?}");
    let a1 = r.store.effect("a1").unwrap().unwrap();
    assert_eq!((a1.status, a1.attempt_count), (EffectStatus::Succeeded, 2));
}
