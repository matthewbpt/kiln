//! What clients read of a pull request, cached and shared: T3's `PullRequestService` read caches
//! (`DETAIL_CACHE_TTL`, `CHECKS_CACHE_TTL`).
//!
//! GitHub answers details and checks in one read, so both are served from it, each while it is
//! young enough for them. The conversation is a read of its own, kept as long as details. Callers asking for the same thing at once share one read, and its
//! failure. Failures are not kept.

use std::collections::HashMap;
use std::future::Future;
use std::path::Path;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use chrono::Utc;
use futures::FutureExt;
use futures::future::{BoxFuture, Shared};
use kiln_protocol::orchestration::{PullRequestKey, PullRequestState};
use kiln_protocol::pull_request::PullRequestFacts;

use super::source::{ActivityRead, SourceControl, SourceError};

const DETAIL_TTL: Duration = Duration::from_secs(60);
const MERGED_DETAIL_TTL: Duration = Duration::from_secs(10 * 60);
const CHECKS_TTL: Duration = Duration::from_secs(15);

/// How long a read of a pull request in this state answers the next one (`detailTimeToLive`).
fn detail_ttl(state: PullRequestState) -> Duration {
    match state {
        PullRequestState::Merged => MERGED_DETAIL_TTL,
        _ => DETAIL_TTL,
    }
}

/// An answer from the host.
#[derive(Debug)]
pub struct Observed<T> {
    pub value: Arc<T>,
    /// When the read began, in epoch milliseconds.
    pub at_ms: i64,
}

impl<T> Clone for Observed<T> {
    fn clone(&self) -> Self {
        Observed {
            value: self.value.clone(),
            at_ms: self.at_ms,
        }
    }
}

type Reading<T> = Shared<BoxFuture<'static, Result<Observed<T>, SourceError>>>;

/// The latest read of each pull request, under way or answered, by [`PullRequestKey::id`].
struct ReadCache<T>(Mutex<HashMap<String, Reading<T>>>);

impl<T: Send + Sync + 'static> ReadCache<T> {
    fn new() -> Self {
        ReadCache(Mutex::default())
    }

    fn slots(&self) -> MutexGuard<'_, HashMap<String, Reading<T>>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The answer held for `id` while it is younger than `ttl` says, else a new read, which
    /// everyone who asks meanwhile joins.
    async fn get(
        &self,
        id: String,
        now_ms: i64,
        ttl: impl Fn(&T) -> Duration,
        read: impl Future<Output = Result<T, SourceError>> + Send + 'static,
    ) -> Result<Observed<T>, SourceError> {
        let is_fresh =
            |answer: &Observed<T>, ttl: Duration| now_ms - answer.at_ms < ttl.as_millis() as i64;
        let reading = {
            let mut slots = self.slots();
            let usable = slots.get(&id).filter(|reading| match reading.peek() {
                None => true,
                Some(Ok(answer)) => is_fresh(answer, ttl(&answer.value)),
                Some(Err(_)) => false,
            });
            if let Some(reading) = usable {
                reading.clone()
            } else {
                // Nothing is kept longer than a merged pull request, so the rest can go.
                slots.retain(|_, reading| match reading.peek() {
                    None => true,
                    Some(Ok(answer)) => is_fresh(answer, MERGED_DETAIL_TTL),
                    Some(Err(_)) => false,
                });
                let reading: Reading<T> = async move {
                    let value = Arc::new(read.await?);
                    Ok(Observed {
                        value,
                        at_ms: now_ms,
                    })
                }
                .boxed()
                .shared();
                // It finishes even if everyone who asked has gone.
                tokio::spawn(reading.clone());
                slots.insert(id, reading.clone());
                reading
            }
        };
        reading.await
    }

    /// Drops the answer for `id`. A read under way still answers those waiting for it, but is
    /// not kept.
    fn forget(&self, id: &str) {
        self.slots().remove(id);
    }

    fn forget_all(&self) {
        self.slots().clear();
    }
}

/// Cached reads of single pull requests, whichever project they are asked through.
pub struct PullRequestReads {
    source: Arc<dyn SourceControl>,
    facts: ReadCache<PullRequestFacts>,
    activity: ReadCache<ActivityRead>,
    /// How far ahead of the wall clock the caches read time; tests move it.
    skew_ms: AtomicI64,
}

impl PullRequestReads {
    pub(super) fn new(source: Arc<dyn SourceControl>) -> Self {
        PullRequestReads {
            source,
            facts: ReadCache::new(),
            activity: ReadCache::new(),
            skew_ms: AtomicI64::new(0),
        }
    }

    /// Moves the caches' clock forward, so a test can wait one out.
    pub fn advance_clock(&self, by: Duration) {
        self.skew_ms
            .fetch_add(by.as_millis() as i64, Ordering::Relaxed);
    }

    fn now_ms(&self) -> i64 {
        Utc::now().timestamp_millis() + self.skew_ms.load(Ordering::Relaxed)
    }

    /// The details, no older than a detail read may be.
    pub async fn detail(
        &self,
        cwd: &Path,
        key: &PullRequestKey,
    ) -> Result<Observed<PullRequestFacts>, SourceError> {
        self.facts(cwd, key, |facts| detail_ttl(facts.state)).await
    }

    /// The details, no older than checks may be.
    pub async fn checks(
        &self,
        cwd: &Path,
        key: &PullRequestKey,
    ) -> Result<Observed<PullRequestFacts>, SourceError> {
        self.facts(cwd, key, |_| CHECKS_TTL).await
    }

    async fn facts(
        &self,
        cwd: &Path,
        key: &PullRequestKey,
        ttl: impl Fn(&PullRequestFacts) -> Duration,
    ) -> Result<Observed<PullRequestFacts>, SourceError> {
        let (source, cwd, asked) = (self.source.clone(), cwd.to_owned(), key.clone());
        let read = async move {
            source
                .pull_request_facts(&cwd, &asked)
                .await
                .map_err(|error| on_host(error, &asked))
        };
        self.facts.get(key.id(), self.now_ms(), ttl, read).await
    }

    /// The conversation, no older than a detail read may be.
    pub async fn activity(
        &self,
        cwd: &Path,
        key: &PullRequestKey,
    ) -> Result<Observed<ActivityRead>, SourceError> {
        let (source, cwd, asked) = (self.source.clone(), cwd.to_owned(), key.clone());
        let read = async move {
            source
                .pull_request_activity(&cwd, &asked)
                .await
                .map_err(|error| on_host(error, &asked))
        };
        let ttl = |read: &ActivityRead| detail_ttl(read.state);
        self.activity.get(key.id(), self.now_ms(), ttl, read).await
    }

    /// Makes the next read of this pull request ask the host.
    pub fn invalidate(&self, key: &PullRequestKey) {
        self.facts.forget(&key.id());
        self.activity.forget(&key.id());
    }

    /// Makes the next read of every pull request ask the host.
    pub fn invalidate_all(&self) {
        self.facts.forget_all();
        self.activity.forget_all();
    }
}

/// `gh` doesn't always name the host it has no login for; the pull request's is the one.
fn on_host(error: SourceError, key: &PullRequestKey) -> SourceError {
    match error {
        SourceError::NotSignedIn { .. } => SourceError::NotSignedIn {
            host: key.normalized().host,
        },
        other => other,
    }
}
