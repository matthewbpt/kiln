//! Keeping linked pull requests' snapshots fresh (`PullRequestSyncReactor.ts`).
//!
//! Every minute, and whenever something asks, every visible link of every thread is grouped by
//! `(project, pull request)` and each due group is read once. A changed answer becomes one
//! `thread.pull-request-link.sync` per thread that links it. How often a group is read depends
//! on how alive the pull request is (see [`PullRequestSync::sweep`]); a failing group backs off,
//! and a rate-limited host is left alone until its pause ends.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use chrono::{DateTime, Utc};
use futures::StreamExt as _;
use kiln_protocol::ids::{CommandId, ProjectId, ThreadId};
use kiln_protocol::orchestration::{
    Command, Mergeability, PullRequestKey, PullRequestLink, PullRequestState, SettledOverride,
    ThreadShell, thread_links, visible_links,
};
use kiln_protocol::time::Timestamp;
use tokio::sync::{Notify, watch};

use super::reads::PullRequestReads;
use super::source::{PullRequestSummary, SourceControl, SourceError};
use crate::orchestrator::Orchestrator;

/// A pull request nobody has touched for this long is read on the quiet cadence.
pub const QUIET_AFTER: Duration = Duration::from_secs(30 * 60);
pub const QUIET_SYNC_INTERVAL: Duration = Duration::from_secs(5 * 60);
/// A closed pull request is rarely reopened, so after this the sweep stops reading it.
const CLOSED_FINAL_AFTER: Duration = Duration::from_secs(24 * 60 * 60);
/// Pull requests the host could not find, and settled-but-unfinished ones, are read this often.
pub const SLOW_SYNC_INTERVAL: Duration = Duration::from_secs(15 * 60);
/// A failing read waits this long, then twice as long after each further failure, up to
/// [`SLOW_SYNC_INTERVAL`].
const FAILED_READ_BACKOFF: Duration = Duration::from_secs(60);
/// A rate-limited host pauses this long (doubling per consecutive limit) when it names no reset.
const RATE_LIMIT_COOLDOWN: Duration = Duration::from_secs(30);
const MAX_RATE_LIMIT_COOLDOWN: Duration = Duration::from_secs(15 * 60);
const SWEEP_INTERVAL: Duration = Duration::from_secs(60);
const READ_CONCURRENCY: usize = 8;

type Group = (ProjectId, String);

#[derive(Default)]
struct State {
    last_synced: HashMap<Group, i64>,
    /// Groups to read at once, whatever their cadence.
    requested: HashSet<Group>,
    /// Pull request ids (`host/repository#number`) asked for since the last sweep, any project.
    pending: HashSet<String>,
    refresh_everything: bool,
    failed: HashMap<Group, Failure>,
    /// Groups the host answered not-found for, or this server cannot read: slow cadence.
    missing: HashSet<Group>,
    paused: HashMap<(ProjectId, String), Pause>,
}

#[derive(Clone, Copy)]
struct Failure {
    retry_at_ms: i64,
    backoff_ms: i64,
}

#[derive(Clone, Copy, Default)]
struct Pause {
    until_ms: i64,
    attempts: u32,
}

pub(super) struct Inner {
    pub(super) orchestrator: Orchestrator,
    pub(super) source: Arc<dyn SourceControl>,
    reads: PullRequestReads,
    state: Mutex<State>,
    pub(super) wake: Notify,
}

/// The pull request tracking service. Cheap to clone.
#[derive(Clone)]
pub struct PullRequestSync {
    pub(super) inner: Arc<Inner>,
}

/// How much of the work a sweep covers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    /// Every link whose cadence says it is due.
    All,
    /// Only what was asked for since the last sweep.
    Requested,
}

/// What a sweep did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SweepReport {
    /// Groups read from the host.
    pub read: usize,
    /// Links whose snapshot changed.
    pub updated: usize,
}

struct Entry {
    thread_id: ThreadId,
    unsettled: bool,
    link: PullRequestLink,
}

pub(super) fn is_unsettled(thread: &ThreadShell) -> bool {
    thread.settled_override != Some(SettledOverride::Settled) && thread.settled_at.is_none()
}

/// Resolves when the server is stopping.
pub(super) async fn stopped(shutdown: &mut watch::Receiver<bool>) {
    let _ = shutdown.wait_for(|stop| *stop).await;
}

fn ms(duration: Duration) -> i64 {
    duration.as_millis() as i64
}

fn parse_ms(at: &str) -> Option<i64> {
    DateTime::parse_from_rfc3339(at)
        .ok()
        .map(|at| at.timestamp_millis())
}

impl PullRequestSync {
    pub fn new(orchestrator: Orchestrator, source: Arc<dyn SourceControl>) -> Self {
        PullRequestSync {
            inner: Arc::new(Inner {
                orchestrator,
                reads: PullRequestReads::new(source.clone()),
                source,
                state: Mutex::new(State::default()),
                wake: Notify::new(),
            }),
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.inner
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Reads this pull request at the next sweep, wherever it is linked, whatever its cadence
    /// (`requestSync`). Cheap: the sweep itself runs shortly after.
    pub fn request_sync(&self, key: &PullRequestKey) {
        self.state().pending.insert(key.id());
        self.inner.wake.notify_one();
    }

    /// Reads every linked pull request at the next sweep (`pullRequests.invalidate` with no
    /// reference).
    pub fn request_all(&self) {
        self.state().refresh_everything = true;
        self.inner.wake.notify_one();
    }

    /// The source this service reads through.
    pub fn source(&self) -> &Arc<dyn SourceControl> {
        &self.inner.source
    }

    /// What clients read of single pull requests, cached.
    pub fn reads(&self) -> &PullRequestReads {
        &self.inner.reads
    }

    fn is_due(state: &State, group: &Group, entries: &[Entry], now_ms: i64) -> bool {
        if state
            .failed
            .get(group)
            .is_some_and(|failure| failure.retry_at_ms > now_ms)
        {
            return false;
        }
        if state.requested.contains(group) {
            return true;
        }
        let active: Vec<&Entry> = entries.iter().filter(|entry| entry.unsettled).collect();
        if active.is_empty() {
            return false;
        }
        let since = state
            .last_synced
            .get(group)
            .map_or(i64::MAX, |last| now_ms - last);
        if state.missing.contains(group) {
            return since >= ms(SLOW_SYNC_INTERVAL);
        }
        if active.iter().any(|entry| entry.link.snapshot.is_none()) {
            return true;
        }
        // Merged snapshots without a merge time cannot settle threads; reread slowly until the
        // host supplies one.
        let is_final = |entry: &&Entry| {
            entry.link.snapshot.as_ref().is_some_and(|s| match s.state {
                PullRequestState::Merged => s.merged_at.as_ref().is_some_and(|at| at.is_some()),
                PullRequestState::Closed => s
                    .closed_at
                    .as_ref()
                    .and_then(|at| at.as_deref())
                    .and_then(parse_ms)
                    .is_some_and(|at| now_ms - at >= ms(CLOSED_FINAL_AFTER)),
                PullRequestState::Open => false,
            })
        };
        if active.iter().all(is_final) {
            return false;
        }
        let open: Vec<&&Entry> = active
            .iter()
            .filter(|entry| entry.link.state() == Some(PullRequestState::Open))
            .collect();
        if !open.is_empty() {
            let quiet = open.iter().all(|entry| {
                entry
                    .link
                    .snapshot
                    .as_ref()
                    .and_then(|s| s.updated_at.as_deref())
                    .and_then(parse_ms)
                    .is_some_and(|at| now_ms - at >= ms(QUIET_AFTER))
            });
            return !quiet || since >= ms(QUIET_SYNC_INTERVAL);
        }
        since >= ms(SLOW_SYNC_INTERVAL)
    }

    /// One pass over the threads' links at `now`: reads what is due and syncs what changed.
    ///
    /// Only unsettled threads' links are read on a schedule, and one nobody has touched for 30
    /// minutes only every 5. A closed pull request stops being read a day after it closed, a
    /// merged one as soon as its merge time is known. Anything asked for (`request_sync`,
    /// `request_all`, a link with no snapshot yet) is read at once.
    pub async fn sweep(&self, scope: Scope, now: DateTime<Utc>) -> SweepReport {
        let snapshot = match self
            .inner
            .orchestrator
            .blocking(|s| s.shell_snapshot())
            .await
        {
            Ok(snapshot) => snapshot,
            Err(error) => {
                tracing::warn!(%error, "pull request sweep could not read the threads");
                return SweepReport::default();
            }
        };
        let now_ms = now.timestamp_millis();
        let roots: HashMap<ProjectId, String> = snapshot
            .projects
            .iter()
            .map(|p| (p.id.clone(), p.workspace_root.clone()))
            .collect();

        let mut groups: HashMap<Group, Vec<Entry>> = HashMap::new();
        for thread in snapshot.threads.iter().filter(|t| t.deleted_at.is_none()) {
            let links = thread_links(
                thread.pull_requests.as_deref(),
                thread.linked_pull_request.as_ref().and_then(|l| l.as_ref()),
            );
            for link in visible_links(&links) {
                groups
                    .entry((thread.project_id.clone(), link.key().id()))
                    .or_default()
                    .push(Entry {
                        thread_id: thread.id.clone(),
                        unsettled: is_unsettled(thread),
                        link: link.clone(),
                    });
            }
        }

        // What to read, and from where, decided under one lock.
        let due: Vec<(Group, Vec<Entry>, String)> = {
            let mut state = self.state();
            let everything = std::mem::take(&mut state.refresh_everything);
            let pending = std::mem::take(&mut state.pending);
            for group in groups.keys() {
                if everything || pending.contains(&group.1) {
                    state.requested.insert(group.clone());
                    // A new request reads at once; a failure after it backs off further.
                    if let Some(failure) = state.failed.get_mut(group) {
                        failure.retry_at_ms = now_ms;
                    }
                }
            }
            state.last_synced.retain(|g, _| groups.contains_key(g));
            state.failed.retain(|g, _| groups.contains_key(g));
            state.missing.retain(|g| groups.contains_key(g));
            state.requested.retain(|g| groups.contains_key(g));
            let mut due = vec![];
            for (group, entries) in groups {
                if scope == Scope::Requested && !state.requested.contains(&group) {
                    continue;
                }
                let host = entries[0].link.key().normalized().host;
                let paused = state
                    .paused
                    .get(&(group.0.clone(), host))
                    .is_some_and(|pause| pause.until_ms > now_ms);
                if paused || !Self::is_due(&state, &group, &entries, now_ms) {
                    continue;
                }
                let Some(root) = roots.get(&group.0) else {
                    continue;
                };
                due.push((group, entries, root.clone()));
            }
            due
        };

        let reads = futures::stream::iter(due)
            .map(|(group, entries, root)| async move {
                let updated = self.read_group(&group, &entries, &root, now).await;
                (group, updated)
            })
            .buffer_unordered(READ_CONCURRENCY);
        let results: Vec<(Group, Option<usize>)> = reads.collect().await;
        SweepReport {
            read: results.iter().filter(|(_, r)| r.is_some()).count(),
            updated: results.iter().filter_map(|(_, r)| *r).sum(),
        }
    }

    /// Reads one group and syncs its links. `None` when the read failed.
    async fn read_group(
        &self,
        group: &Group,
        entries: &[Entry],
        root: &str,
        now: DateTime<Utc>,
    ) -> Option<usize> {
        let now_ms = now.timestamp_millis();
        let first = &entries[0].link;
        let key = first.key();
        let host = key.normalized().host;
        // A project folder may be written with `~`.
        let cwd = crate::workspace::expand_home(root);
        let summary = match self.inner.source.summary(&cwd, &key, &first.url).await {
            Ok(summary) => summary,
            Err(error) => {
                self.record_failure(group, &host, &error, now);
                return None;
            }
        };
        {
            let mut state = self.state();
            state.missing.remove(group);
            state.last_synced.insert(group.clone(), now_ms);
            state.failed.remove(group);
            state.requested.remove(group);
            // A pause another read set on this host stays until it ends; a success after it
            // ended starts the cool-down over.
            if let Some(pause) = state.paused.get(&(group.0.clone(), host.clone()))
                && pause.until_ms <= now_ms
            {
                state.paused.remove(&(group.0.clone(), host));
            }
        }
        let mut updated = 0;
        for entry in entries {
            match self.sync_entry(entry, &summary, now).await {
                Ok(true) => updated += 1,
                Ok(false) => {}
                Err(error) => {
                    tracing::warn!(thread = %entry.thread_id, %error, "pull request sync skipped")
                }
            }
        }
        Some(updated)
    }

    fn record_failure(&self, group: &Group, host: &str, error: &SourceError, now: DateTime<Utc>) {
        let now_ms = now.timestamp_millis();
        let mut state = self.state();
        match error {
            SourceError::RateLimited { retry_at } => {
                let pause = state
                    .paused
                    .entry((group.0.clone(), host.to_owned()))
                    .or_default();
                pause.attempts += 1;
                let cooldown = RATE_LIMIT_COOLDOWN
                    .saturating_mul(1 << (pause.attempts - 1).min(10))
                    .min(MAX_RATE_LIMIT_COOLDOWN);
                let fallback = now_ms + ms(cooldown);
                pause.until_ms = retry_at
                    .map(|at| at.timestamp_millis())
                    .unwrap_or(fallback)
                    .max(pause.until_ms);
            }
            error if error.is_unavailable() => {
                // Asking again will not change the answer: slow cadence, and the request is spent.
                state.missing.insert(group.clone());
                state.last_synced.insert(group.clone(), now_ms);
                state.requested.remove(group);
            }
            _ => {
                let backoff_ms = match state.failed.get(group) {
                    None => ms(FAILED_READ_BACKOFF),
                    Some(previous) => (previous.backoff_ms * 2).min(ms(SLOW_SYNC_INTERVAL)),
                };
                state.failed.insert(
                    group.clone(),
                    Failure {
                        retry_at_ms: now_ms + backoff_ms,
                        backoff_ms,
                    },
                );
            }
        }
        tracing::debug!(%error, pull_request = %group.1, "pull request read failed");
    }

    /// Dispatches the sync for one link when the host's answer differs from its snapshot.
    async fn sync_entry(
        &self,
        entry: &Entry,
        summary: &PullRequestSummary,
        now: DateTime<Utc>,
    ) -> Result<bool, crate::orchestrator::DispatchError> {
        let synced_at = Timestamp::new(now).to_string();
        let mut fields = summary.snapshot(&synced_at);
        if let Some(previous) = &entry.link.snapshot {
            // GitHub briefly answers `unknown` after base pushes; keep what was known.
            if fields.state == PullRequestState::Open
                && fields.mergeability == Some(Mergeability::Unknown)
                && previous.state == PullRequestState::Open
                && previous.updated_at == fields.updated_at
                && previous
                    .mergeability
                    .is_some_and(|m| m != Mergeability::Unknown)
            {
                fields.mergeability = previous.mergeability;
            }
            if previous.same_as_read(&fields) {
                return Ok(false);
            }
        }
        let key = entry.link.key();
        // Clients that see the new snapshot read the pull request again.
        self.inner.reads.invalidate(&key);
        self.inner
            .orchestrator
            .dispatch(Command::ThreadPullRequestLinkSync {
                command_id: CommandId::new(format!(
                    "server:pr-sync:{}:{}",
                    entry.thread_id,
                    uuid::Uuid::new_v4()
                )),
                thread_id: entry.thread_id.clone(),
                host: key.host,
                repository: key.repository,
                number: key.number,
                snapshot: fields,
                stack: entry.link.stack.clone(),
            })
            .await?;
        Ok(true)
    }

    /// Runs the sweep every minute, and sooner when something asks, until `shutdown`.
    pub fn spawn(self, mut shutdown: watch::Receiver<bool>) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            let mut next_full = tokio::time::Instant::now();
            loop {
                let now = self.inner.orchestrator.now().as_datetime();
                if tokio::time::Instant::now() >= next_full {
                    self.sweep(Scope::All, now).await;
                    next_full = tokio::time::Instant::now() + SWEEP_INTERVAL;
                } else {
                    self.sweep(Scope::Requested, now).await;
                }
                tokio::select! {
                    _ = tokio::time::sleep_until(next_full) => {}
                    // A request settles for a moment so a burst of links shares one sweep.
                    _ = self.inner.wake.notified() => {
                        tokio::time::sleep(Duration::from_millis(200)).await;
                    }
                    _ = stopped(&mut shutdown) => return,
                }
            }
        })
    }
}
