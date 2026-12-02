//! The effect worker over a real store with a manual clock: per-thread FIFO, retry backoff that
//! blocks the lane, and giving up after the attempt limit.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use chrono::Duration;
use kiln_server::effects::{EffectHandler, EffectWorker};
use kiln_store::{EffectRecord, EffectStatus, MAX_ATTEMPTS, ManualClock, NewEffect, Store};
use serde_json::json;

#[derive(Default)]
struct Recorder {
    ran: Mutex<Vec<String>>,
    /// Effect id → how many more times it fails.
    failures: Mutex<HashMap<String, u32>>,
    exhausted: Mutex<Vec<String>>,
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

    async fn exhausted(&self, effect: &EffectRecord, _error: &str) {
        self.exhausted
            .lock()
            .unwrap()
            .push(effect.effect_id.clone());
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
