//! One method's reads of one pull request: the last good answer, why the last read failed, and
//! when the next is due. The two are kept apart, so a failure never replaces results.

use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};

/// How often an open pull request's detail is read again.
pub(super) const DETAIL_INTERVAL: Duration = Duration::from_secs(10 * 60);
/// How soon a failed read is tried again.
const RETRY_AFTER: Duration = Duration::from_secs(60);
/// The same when the server could not be reached, which costs nobody a request.
const RECONNECT_AFTER: Duration = Duration::from_secs(10);

/// Why a pull request could not be read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReadFailure {
    /// The server doesn't know the method.
    Unsupported,
    /// The server can't use `gh`: what it needs, in its own words.
    Setup(String),
    NotConnected,
    Other(String),
}

#[derive(Debug)]
pub(super) struct Good<T> {
    pub value: T,
    pub read_at: DateTime<Utc>,
    /// Counts answers: a higher one arrived later.
    pub answer: u64,
}

#[derive(Debug)]
pub(super) struct Slot<T> {
    good: Option<Good<T>>,
    failure: Option<(ReadFailure, u64)>,
    /// The last request and when it was made.
    asked: Option<(u64, Instant)>,
    pending: bool,
}

impl<T> Default for Slot<T> {
    fn default() -> Self {
        Slot {
            good: None,
            failure: None,
            asked: None,
            pending: false,
        }
    }
}

impl<T> Slot<T> {
    pub fn good(&self) -> Option<&Good<T>> {
        self.good.as_ref()
    }

    /// Why the last answer was a failure, and its number.
    pub fn failure(&self) -> Option<(&ReadFailure, u64)> {
        self.failure
            .as_ref()
            .map(|(failure, answer)| (failure, *answer))
    }

    /// The request whose answer is still to come.
    pub fn waits_for(&self) -> Option<u64> {
        self.asked
            .filter(|_| self.pending)
            .map(|(request, _)| request)
    }

    pub fn asked(&self) -> bool {
        self.asked.is_some()
    }

    pub fn ask(&mut self, request: u64, now: Instant) {
        self.asked = Some((request, now));
        self.pending = true;
    }

    /// When to read again, given how often a good answer is renewed (`None`: never). A slot
    /// never read is due by its caller's rules, not by the clock.
    pub fn due_at(&self, every: Option<Duration>) -> Option<Instant> {
        let (_, at) = self.asked.filter(|_| !self.pending)?;
        let wait = match &self.failure {
            Some((ReadFailure::Unsupported, _)) => return None,
            Some((ReadFailure::NotConnected, _)) => RECONNECT_AFTER,
            Some(_) => RETRY_AFTER,
            None => every?,
        };
        Some(at + wait)
    }

    pub fn is_due(&self, every: Option<Duration>, now: Instant) -> bool {
        self.asked.is_none() || self.due_at(every).is_some_and(|at| now >= at)
    }

    /// Takes the answer to `request`, unless a later one has been made.
    pub fn finish(
        &mut self,
        request: u64,
        result: Result<T, ReadFailure>,
        answer: u64,
        now: DateTime<Utc>,
    ) where
        T: Observed,
    {
        if !self.pending || self.asked.is_none_or(|(asked, _)| asked != request) {
            return;
        }
        self.pending = false;
        match result {
            Ok(value) => {
                // The server may answer from its cache; its clock is not trusted to be ahead.
                let read_at = value
                    .observed_at()
                    .and_then(DateTime::from_timestamp_millis)
                    .map_or(now, |at| at.min(now));
                self.failure = None;
                self.good = Some(Good {
                    value,
                    read_at,
                    answer,
                });
            }
            Err(failure) => self.failure = Some((failure, answer)),
        }
    }
}

/// An answer that says when the server read the host, in epoch milliseconds.
pub(super) trait Observed {
    fn observed_at(&self) -> Option<i64>;
}

impl Observed for std::sync::Arc<kiln_protocol::pull_request::PullRequestDetail> {
    fn observed_at(&self) -> Option<i64> {
        self.observed_at
    }
}

/// `PullRequestActivity` doesn't say, so its answer counts as read when it arrives.
impl Observed for std::sync::Arc<super::CommentSummary> {
    fn observed_at(&self) -> Option<i64> {
        None
    }
}

impl Observed for Option<kiln_protocol::pull_request::PullRequestChecks> {
    fn observed_at(&self) -> Option<i64> {
        self.as_ref()?.observed_at
    }
}
