//! Waking the agent from its pull request watches (`PullRequestWatchReactor.ts`).
//!
//! Every two minutes, and at once for a watch nothing has read yet, each watched pull request is
//! read from the host ([`SourceControl::watch_detail`]) and every watch on it judged by
//! [`kiln_domain::pull_request_watch::evaluate`]. News becomes one wake per thread
//! (`thread.pull-request-watch.sync` with `wake`); a read with no news only records where the
//! watch is. A watch ends when its pull request merges or closes (the agent is told, unless it
//! merged or closed it itself), when its thread settles or is a subagent, after
//! [`READ_FAILURE_LIMIT`] failed reads in a row, or after too many comment-only wakes.
//!
//! Not built (T3 optimisations `gh` cannot serve): host change feeds and fingerprint batching.
//! Without them a quiet pull request is reread when its link's snapshot changes, while checks
//! run or mergeability is being computed, or every 10 minutes (`QUIET_REREAD_MS`), as T3 does
//! when a host gives no fingerprint.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use chrono::{DateTime, Utc};
use futures::StreamExt as _;
use kiln_domain::pull_request_watch::{
    Change, NO_CHECKS_MS, READ_FAILURE_LIMIT, Wake, combine_wakes, end_message, evaluate,
    give_up_message, unusable_host_message, watch_message,
};
use kiln_protocol::ids::{CommandId, MessageId, ProjectId, ThreadId};
use kiln_protocol::orchestration::{
    Command, EventBody, ItemStatus, Mergeability, PullRequestLink, PullRequestState,
    PullRequestWakeSection, PullRequestWatch, PullRequestWatchSyncEntry, PullRequestWatchWake,
    RunStatus, ThreadChange, ThreadRelationship, ThreadShell, TurnItem, TurnItemBody, thread_links,
    visible_links,
};
use kiln_store::NewEvent;
use tokio::sync::{Notify, watch};

use super::created::{Closes, pull_requests_closed_by};
use super::source::{SourceControl, SourceError, WatchDetail};
use super::sync::{is_unsettled, stopped};
use crate::orchestrator::Orchestrator;

/// Checks take minutes; faster sweeps waste the account's shared host quota.
pub const WATCH_SWEEP_INTERVAL: Duration = Duration::from_secs(2 * 60);
/// Group reads in flight at once, inside the host's own request limit.
const GROUP_READS: usize = 4;
/// Without fingerprints, reread quiet pull requests on snapshot changes or this often.
const QUIET_REREAD_MS: i64 = 10 * 60_000;
/// A rate-limited host that named no reset is left alone this long.
const RATE_LIMIT_PAUSE_MS: i64 = 2 * 60_000;

/// One watch on one thread's link.
#[derive(Clone)]
struct Target {
    thread_id: ThreadId,
    project_id: ProjectId,
    link: PullRequestLink,
    watch: PullRequestWatch,
}

impl Target {
    fn watch_key(&self) -> String {
        format!("{} {}", self.thread_id, self.watch.started_at)
    }
}

fn life_key(thread: &ThreadId, link: &PullRequestLink, watch: &PullRequestWatch) -> String {
    format!("{thread} {} {}", link.key().id(), watch.started_at)
}

/// The watches on one pull request in one project (checkout access differs per project, so one
/// project's failures never end another's watches).
struct Group {
    key: String,
    pull_request: String,
    root: String,
    targets: Vec<Target>,
    /// The links' snapshots, to notice that the sync reactor saw the pull request move.
    fingerprint: String,
}

struct LastRead {
    at_ms: i64,
    fingerprint: String,
    /// Checks were running or mergeability was being computed: read again next sweep.
    in_flight: bool,
    remarks_complete: bool,
    watches: HashSet<String>,
}

/// A wake a pass holds back so each thread gets one for everything the pass found.
struct Held {
    group: String,
    target: Target,
    next: Option<PullRequestWatch>,
    ended_watch: Option<PullRequestWatch>,
    wake: Wake,
    includes_remarks: bool,
}

#[derive(Default)]
struct State {
    read_failures: HashMap<String, u32>,
    last_reads: HashMap<String, LastRead>,
    /// `(project, host)` → paused until (ms).
    paused: HashMap<(ProjectId, String), i64>,
    /// Watches a pass has seen (`thread pr startedAt`); one not in here is new and read at once.
    lives: HashSet<String>,
    /// Pull requests (`host/repository#number`) to read at once, whatever the cadence.
    requested: HashSet<String>,
    /// Threads whose watches to read at once (after the agent merged or closed something).
    requested_threads: HashSet<ThreadId>,
    /// Each thread's merge and close commands, by turn item: what they end, and whether they
    /// finished (then they count until the read after them is done).
    agent_ends: HashMap<ThreadId, HashMap<String, (Closes, bool)>>,
}

struct Inner {
    orchestrator: Orchestrator,
    source: Arc<dyn SourceControl>,
    state: Mutex<State>,
    /// A pass reads watches and records them, so passes must not overlap.
    passes: tokio::sync::Mutex<()>,
    wake: Notify,
}

/// What a pass did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WatchPassReport {
    /// Pull requests read from the host.
    pub read: usize,
    /// Wakes delivered (a wake covering several pull requests counts once).
    pub woke: usize,
    /// Watches ended.
    pub ended: usize,
}

/// The pull request watch reactor. Cheap to clone.
#[derive(Clone)]
pub struct PullRequestWatcher {
    inner: Arc<Inner>,
}

fn snapshot_fingerprint(link: &PullRequestLink) -> String {
    link.snapshot.as_ref().map_or(String::new(), |s| {
        format!(
            "{:?} {:?} {:?} {:?} {:?} {:?} {}",
            s.state,
            s.updated_at,
            s.checks_state,
            s.mergeability,
            s.rebase_required,
            s.review_decision,
            s.is_draft
        )
    })
}

impl PullRequestWatcher {
    pub fn new(orchestrator: Orchestrator, source: Arc<dyn SourceControl>) -> Self {
        PullRequestWatcher {
            inner: Arc::new(Inner {
                orchestrator,
                source,
                state: Mutex::new(State::default()),
                passes: tokio::sync::Mutex::new(()),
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

    /// Reads this pull request's watches at once (`readOnChange`).
    pub fn request_read(&self, pull_request: &str) {
        self.state().requested.insert(pull_request.to_owned());
        self.inner.wake.notify_one();
    }

    /// Every watch, as the two-minute sweep reads them.
    pub async fn sweep(&self, now: DateTime<Utc>) -> WatchPassReport {
        self.pass(false, now).await
    }

    /// Only what was asked for since the last pass: new watches, and a thread's watches after
    /// its agent merged or closed a pull request.
    pub async fn read_requested(&self, now: DateTime<Utc>) -> WatchPassReport {
        self.pass(true, now).await
    }

    async fn pass(&self, requested_only: bool, now: DateTime<Utc>) -> WatchPassReport {
        let _pass = self.inner.passes.lock().await;
        let now_ms = now.timestamp_millis();
        let mut report = WatchPassReport::default();
        let snapshot = match self
            .inner
            .orchestrator
            .blocking(|s| s.shell_snapshot())
            .await
        {
            Ok(snapshot) => snapshot,
            Err(error) => {
                tracing::warn!(%error, "pull request watch sweep could not read the threads");
                return report;
            }
        };
        let roots: HashMap<ProjectId, String> = snapshot
            .projects
            .iter()
            .map(|p| (p.id.clone(), p.workspace_root.clone()))
            .collect();

        let (requested, requested_threads, released) = {
            let mut state = self.state();
            let released: Vec<(ThreadId, String)> = state
                .agent_ends
                .iter()
                .flat_map(|(thread, items)| {
                    items
                        .iter()
                        .filter(|(_, (_, finished))| *finished)
                        .map(|(item, _)| (thread.clone(), item.clone()))
                })
                .collect();
            (
                std::mem::take(&mut state.requested),
                std::mem::take(&mut state.requested_threads),
                released,
            )
        };
        let wanted = |thread: &ThreadShell, link: &PullRequestLink| {
            !requested_only
                || requested.contains(&link.key().id())
                || requested_threads.contains(&thread.id)
        };

        let mut targets: Vec<(Target, &ThreadShell)> = vec![];
        let mut present: HashSet<String> = HashSet::new();
        for thread in snapshot.threads.iter().filter(|t| t.deleted_at.is_none()) {
            let links = thread_links(
                thread.pull_requests.as_deref(),
                thread.linked_pull_request.as_ref().and_then(|l| l.as_ref()),
            );
            for link in visible_links(&links) {
                let Some(watch) = &link.watch else { continue };
                present.insert(life_key(&thread.id, link, watch));
                if wanted(thread, link) {
                    targets.push((
                        Target {
                            thread_id: thread.id.clone(),
                            project_id: thread.project_id.clone(),
                            link: link.clone(),
                            watch: watch.clone(),
                        },
                        thread,
                    ));
                }
            }
        }

        let mut groups: Vec<Group> = vec![];
        let mut ending: Vec<Target> = vec![];
        {
            let mut state = self.state();
            if !requested_only {
                state.lives.retain(|life| present.contains(life));
            }
            for (target, thread) in &targets {
                state
                    .lives
                    .insert(life_key(&target.thread_id, &target.link, &target.watch));
                // A settled thread or a subagent's watch ends without a read.
                if !is_unsettled(thread)
                    || thread.lineage.relationship_to_parent == Some(ThreadRelationship::Subagent)
                {
                    ending.push(target.clone());
                    continue;
                }
                let Some(root) = roots.get(&target.project_id) else {
                    continue;
                };
                let pull_request = target.link.key().id();
                let key = format!("{} {pull_request}", target.project_id);
                match groups.iter_mut().find(|g| g.key == key) {
                    Some(group) => group.targets.push(target.clone()),
                    None => groups.push(Group {
                        key,
                        pull_request,
                        root: root.clone(),
                        targets: vec![target.clone()],
                        fingerprint: String::new(),
                    }),
                }
            }
            for group in &mut groups {
                let mut prints: Vec<String> = group
                    .targets
                    .iter()
                    .map(|t| snapshot_fingerprint(&t.link))
                    .collect();
                prints.sort();
                prints.dedup();
                group.fingerprint = prints.join("\n");
                // Asked for: read now, whatever the last read said.
                if requested.contains(&group.pull_request)
                    || group
                        .targets
                        .iter()
                        .any(|t| requested_threads.contains(&t.thread_id))
                {
                    state.last_reads.remove(&group.key);
                }
            }
            if !requested_only {
                let keys: HashSet<&String> = groups.iter().map(|g| &g.key).collect();
                state.read_failures.retain(|k, _| keys.contains(k));
                state.last_reads.retain(|k, _| keys.contains(k));
            }
        }

        for target in &ending {
            if self.record(target, None, None, None).await {
                report.ended += 1;
            }
        }

        let results: Vec<(Vec<ThreadId>, usize, Vec<Held>)> = futures::stream::iter(groups)
            .map(|group| async move {
                let threads = group.targets.iter().map(|t| t.thread_id.clone()).collect();
                let (read, held) = self.read_group(&group, now_ms).await;
                (threads, read, held)
            })
            .buffer_unordered(GROUP_READS)
            .collect()
            .await;
        let mut held: Vec<Held> = vec![];
        // Threads with a watch the host did not answer for (paused, failed, not due).
        let mut unread: HashSet<ThreadId> = HashSet::new();
        for (threads, read, mut wakes) in results {
            report.read += read;
            held.append(&mut wakes);
            if read == 0 {
                unread.extend(threads);
            }
        }
        let (woke, ended) = self.send_held(held).await;
        report.woke += woke;
        report.ended += ended;

        // A finished merge or close counts until a read after it is done.
        let mut state = self.state();
        for (thread, item) in released.into_iter().filter(|(t, _)| !unread.contains(t)) {
            if let Some(items) = state.agent_ends.get_mut(&thread) {
                items.remove(&item);
                if items.is_empty() {
                    state.agent_ends.remove(&thread);
                }
            }
        }
        report
    }

    /// The agent needs no wake for a merge or close it made itself. Anything ending later, as an
    /// `--auto` merge does, is news.
    fn ended_by_agent(&self, target: &Target) -> bool {
        self.state()
            .agent_ends
            .get(&target.thread_id)
            .is_some_and(|items| {
                items
                    .values()
                    .any(|(closes, _)| closes.covers(target.link.number))
            })
    }

    /// Reads one group. Returns how many reads reached the host and the wakes to send.
    async fn read_group(&self, group: &Group, now_ms: i64) -> (usize, Vec<Held>) {
        let host = group.targets[0].link.key().normalized().host;
        let pause_key = (group.targets[0].project_id.clone(), host);
        let paused = self
            .state()
            .paused
            .get(&pause_key)
            .is_some_and(|until| *until > now_ms);
        if paused {
            return (0, self.end_merged_snapshots(group).await);
        }
        let due = {
            let state = self.state();
            let checks_due = group.targets.iter().any(|t| {
                t.watch.checks_pending.is_none()
                    || t.watch
                        .checks_awaited_since
                        .clone()
                        .flatten()
                        .and_then(|since| kiln_domain::pull_request_watch::parse_ms(&since))
                        .is_some_and(|since| now_ms - since >= NO_CHECKS_MS)
            });
            match state.last_reads.get(&group.key) {
                None => true,
                Some(last) => {
                    group
                        .targets
                        .iter()
                        .any(|t| !last.watches.contains(&t.watch_key()))
                        || last.in_flight
                        || !last.remarks_complete
                        || last.fingerprint != group.fingerprint
                        || now_ms - last.at_ms >= QUIET_REREAD_MS
                        || checks_due
                }
            }
        };
        if !due {
            return (0, vec![]);
        }
        let first = &group.targets[0];
        let cwd = crate::workspace::expand_home(&group.root);
        let read = self
            .inner
            .source
            .watch_detail(&cwd, &first.link.key(), &first.link.url)
            .await;
        let detail = match read {
            Ok(detail) => detail,
            Err(error) => return (0, self.read_failed(group, &pause_key, error, now_ms).await),
        };
        self.state().read_failures.remove(&group.key);
        if detail.state != PullRequestState::Open {
            self.state().last_reads.remove(&group.key);
            let mut held = vec![];
            for target in &group.targets {
                if let Some(wake) = self.finished(group, target, &detail).await {
                    held.push(wake);
                }
            }
            return (1, held);
        }
        self.state().last_reads.insert(
            group.key.clone(),
            LastRead {
                at_ms: now_ms,
                fingerprint: group.fingerprint.clone(),
                in_flight: detail.read.mergeability == Mergeability::Unknown
                    || detail
                        .read
                        .checks
                        .iter()
                        .any(|c| c.status == kiln_domain::pull_request_watch::CheckStatus::Pending),
                remarks_complete: detail.remarks.is_some(),
                watches: group.targets.iter().map(Target::watch_key).collect(),
            },
        );
        let mut held = vec![];
        for target in &group.targets {
            let report = evaluate(
                &target.watch,
                &detail.read,
                detail.remarks.as_deref(),
                now_ms,
            );
            if report.changes.is_empty() {
                if report.next != target.watch
                    && !self.record(target, Some(report.next), None, None).await
                {
                    self.state().last_reads.remove(&group.key);
                }
                continue;
            }
            let wake = watch_message(
                target.link.number,
                &target.link.url,
                &detail.base_branch,
                report.next.head_sha.as_deref(),
                &report,
            );
            let includes_remarks = report
                .changes
                .iter()
                .any(|c| matches!(c, Change::Remarks(_)));
            // An ending watch keeps what this pass saw, so watching again starts from it.
            let (next, ended_watch) = if report.exhausted {
                (None, Some(report.next))
            } else {
                (Some(report.next), None)
            };
            held.push(Held {
                group: group.key.clone(),
                target: target.clone(),
                next,
                ended_watch,
                wake,
                includes_remarks,
            });
        }
        (1, held)
    }

    async fn read_failed(
        &self,
        group: &Group,
        pause_key: &(ProjectId, String),
        error: SourceError,
        now_ms: i64,
    ) -> Vec<Held> {
        self.state().last_reads.remove(&group.key);
        let mut held = self.end_merged_snapshots(group).await;
        let unended: Vec<&Target> = group
            .targets
            .iter()
            .filter(|t| t.link.state() != Some(PullRequestState::Merged))
            .collect();
        if unended.is_empty() {
            self.state().read_failures.remove(&group.key);
            return held;
        }
        let failures = {
            let mut state = self.state();
            match &error {
                SourceError::RateLimited { retry_at } => {
                    let until = retry_at
                        .map(|at| at.timestamp_millis())
                        .unwrap_or(now_ms + RATE_LIMIT_PAUSE_MS);
                    state.paused.insert(pause_key.clone(), until);
                    tracing::debug!(pull_request = %group.pull_request, "pull request watch paused: rate limited");
                    return held;
                }
                // Transport and host failures can outlast the limit; keep the watch to recover.
                SourceError::Failed(message) => {
                    state.read_failures.remove(&group.key);
                    tracing::debug!(pull_request = %group.pull_request, %message, "pull request watch read failed");
                    return held;
                }
                _ => {}
            }
            let failures = state.read_failures.entry(group.key.clone()).or_default();
            *failures += 1;
            *failures
        };
        tracing::debug!(pull_request = %group.pull_request, %error, failures, "pull request watch read failed");
        if failures < READ_FAILURE_LIMIT {
            return held;
        }
        self.state().read_failures.remove(&group.key);
        for target in unended {
            // The message is the host's own setup instruction, never a subprocess's output.
            let wake = match &error {
                SourceError::CliMissing | SourceError::NotSignedIn { .. } => {
                    unusable_host_message(target.link.number, &target.link.url, &error.to_string())
                }
                _ => give_up_message(target.link.number, &target.link.url),
            };
            held.push(Held {
                group: group.key.clone(),
                target: target.clone(),
                next: None,
                ended_watch: None,
                wake,
                includes_remarks: false,
            });
        }
        held
    }

    /// A merged link's watch holds its thread from settling, so it must not wait out the host.
    /// The agent's own merge ends quietly, as a read would (`finished`).
    async fn end_merged_snapshots(&self, group: &Group) -> Vec<Held> {
        let mut held = Vec::new();
        for target in &group.targets {
            let Some(snapshot) = target
                .link
                .snapshot
                .as_ref()
                .filter(|s| s.state == PullRequestState::Merged)
            else {
                continue;
            };
            if self.ended_by_agent(target) {
                self.record(target, None, None, None).await;
                continue;
            }
            held.push(Held {
                group: group.key.clone(),
                target: target.clone(),
                next: None,
                ended_watch: None,
                wake: end_message(
                    target.link.number,
                    &target.link.url,
                    true,
                    &snapshot.base_branch,
                    None,
                    None,
                ),
                includes_remarks: false,
            });
        }
        held
    }

    /// The pull request merged or closed: the watch ends, with a wake unless the agent did it.
    async fn finished(&self, group: &Group, target: &Target, detail: &WatchDetail) -> Option<Held> {
        if self.ended_by_agent(target) {
            self.record(target, None, None, None).await;
            return None;
        }
        Some(Held {
            group: group.key.clone(),
            target: target.clone(),
            next: None,
            ended_watch: None,
            wake: end_message(
                target.link.number,
                &target.link.url,
                detail.state == PullRequestState::Merged,
                &detail.base_branch,
                detail.merge_commit_sha.as_deref(),
                detail.merged_by.as_deref(),
            ),
            includes_remarks: false,
        })
    }

    fn entry(target: &Target, next: Option<PullRequestWatch>) -> PullRequestWatchSyncEntry {
        let key = target.link.key();
        PullRequestWatchSyncEntry {
            host: key.normalized().host,
            repository: key.repository,
            number: key.number,
            started_at: target.watch.started_at.clone(),
            watch: next,
            checks_pending_before: target.watch.checks_pending,
            ended_watch: None,
            includes_remarks: None,
        }
    }

    /// Dispatches one watch's read. The orchestrator applies it only while the same watch is on,
    /// so a stop or restart that lands during the host read wins. Whether it landed.
    async fn record(
        &self,
        target: &Target,
        next: Option<PullRequestWatch>,
        wake: Option<(&Wake, bool)>,
        ended_watch: Option<PullRequestWatch>,
    ) -> bool {
        let uuid = uuid::Uuid::new_v4();
        let entry = Self::entry(target, next);
        let command = Command::ThreadPullRequestWatchSync {
            command_id: CommandId::new(format!("server:pr-watch:{}:{uuid}", target.thread_id)),
            thread_id: target.thread_id.clone(),
            host: entry.host,
            repository: entry.repository,
            number: entry.number,
            started_at: entry.started_at,
            watch: entry.watch,
            checks_pending_before: entry.checks_pending_before,
            ended_watch,
            others: None,
            wake: wake.map(|(wake, includes_remarks)| PullRequestWatchWake {
                message_id: MessageId::new(format!("message:pr-watch:{uuid}")),
                text: wake.text.clone(),
                notification: wake.notification.clone(),
                includes_remarks: includes_remarks.then_some(true),
                sections: None,
            }),
        };
        match self.inner.orchestrator.dispatch(command).await {
            Ok(_) => true,
            Err(error) => {
                tracing::debug!(thread = %target.thread_id, %error, "pull request watch update skipped");
                false
            }
        }
    }

    async fn send_one(&self, item: &Held) -> bool {
        let landed = self
            .record(
                &item.target,
                item.next.clone(),
                Some((&item.wake, item.includes_remarks)),
                item.ended_watch.clone(),
            )
            .await;
        if !landed {
            self.state().last_reads.remove(&item.group);
        }
        landed
    }

    /// Sends what a pass held: one wake per thread for everything it found.
    async fn send_held(&self, held: Vec<Held>) -> (usize, usize) {
        let mut by_thread: Vec<(ThreadId, Vec<Held>)> = vec![];
        for item in held {
            match by_thread
                .iter_mut()
                .find(|(t, _)| *t == item.target.thread_id)
            {
                Some((_, items)) => items.push(item),
                None => by_thread.push((item.target.thread_id.clone(), vec![item])),
            }
        }
        let (mut woke, mut ended) = (0, 0);
        let ends = |items: &[Held]| items.iter().filter(|i| i.next.is_none()).count();
        for (_, items) in by_thread {
            if let [only] = items.as_slice() {
                if self.send_one(only).await {
                    woke += 1;
                    ended += ends(&items);
                }
                continue;
            }
            if self.send_together(&items).await {
                woke += 1;
                ended += ends(&items);
                continue;
            }
            // A watch that ended or moved during the pass fails the whole command; each then goes
            // on its own, as the orchestrator decides for it alone.
            for item in &items {
                if self.send_one(item).await {
                    woke += 1;
                    ended += usize::from(item.next.is_none());
                }
            }
        }
        (woke, ended)
    }

    async fn send_together(&self, items: &[Held]) -> bool {
        let (first, rest) = items.split_first().expect("several items");
        let uuid = uuid::Uuid::new_v4();
        let primary = Self::entry(&first.target, first.next.clone());
        let wakes: Vec<Wake> = items.iter().map(|i| i.wake.clone()).collect();
        let combined = combine_wakes(&wakes);
        let command = Command::ThreadPullRequestWatchSync {
            command_id: CommandId::new(format!(
                "server:pr-watch:{}:{uuid}",
                first.target.thread_id
            )),
            thread_id: first.target.thread_id.clone(),
            host: primary.host,
            repository: primary.repository,
            number: primary.number,
            started_at: primary.started_at,
            watch: primary.watch,
            checks_pending_before: primary.checks_pending_before,
            ended_watch: first.ended_watch.clone(),
            others: Some(
                rest.iter()
                    .map(|item| PullRequestWatchSyncEntry {
                        ended_watch: item.ended_watch.clone(),
                        includes_remarks: item.includes_remarks.then_some(true),
                        ..Self::entry(&item.target, item.next.clone())
                    })
                    .collect(),
            ),
            wake: Some(PullRequestWatchWake {
                message_id: MessageId::new(format!("message:pr-watch:{uuid}")),
                text: combined.text,
                notification: combined.notification,
                includes_remarks: first.includes_remarks.then_some(true),
                sections: Some(
                    items
                        .iter()
                        .map(|item| PullRequestWakeSection {
                            text: item.wake.text.clone(),
                            outcome: item.wake.notification.outcome,
                            summary: item.wake.notification.summary.clone(),
                        })
                        .collect(),
                ),
            }),
        };
        match self.inner.orchestrator.dispatch(command).await {
            Ok(_) => true,
            Err(error) => {
                tracing::debug!(thread = %first.target.thread_id, %error, "combined pull request wake refused");
                false
            }
        }
    }

    /// Follows thread events until `shutdown`: a new watch is read at once (its first read is
    /// its baseline, so CI finishing before the next sweep is not taken for old news), and an
    /// agent's own `gh pr merge` / `gh pr close` is noted so its watch ends quietly.
    pub fn watch_events(self, mut shutdown: watch::Receiver<bool>) -> tokio::task::JoinHandle<()> {
        let mut events = self.inner.orchestrator.subscribe();
        tokio::spawn(async move {
            loop {
                let batch = tokio::select! {
                    received = events.recv() => match received {
                        Ok(batch) => batch,
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(_) => return,
                    },
                    _ = stopped(&mut shutdown) => return,
                };
                for logged in batch.iter() {
                    if let NewEvent::Thread(event) = &logged.event {
                        self.on_event(event);
                    }
                }
            }
        })
    }

    fn on_event(&self, event: &kiln_protocol::orchestration::DomainEvent) {
        match &event.body {
            EventBody::ThreadChanged(ThreadChange::PullRequestSynced, thread) => {
                let links = thread.links();
                let unread: Vec<String> = {
                    let state = self.state();
                    visible_links(&links)
                        .filter(|link| {
                            link.watch.as_ref().is_some_and(|watch| {
                                !state.lives.contains(&life_key(&thread.id, link, watch))
                            })
                        })
                        .map(|link| link.key().id())
                        .collect()
                };
                for pull_request in unread {
                    self.request_read(&pull_request);
                }
            }
            EventBody::RunUpdated(run)
                if matches!(
                    run.status,
                    RunStatus::Completed
                        | RunStatus::Failed
                        | RunStatus::Cancelled
                        | RunStatus::Interrupted
                ) =>
            {
                // A run can stop before its command reports that it ended.
                let mut state = self.state();
                if let Some(items) = state.agent_ends.get_mut(&event.thread_id) {
                    items.retain(|_, (_, finished)| *finished);
                    if items.is_empty() {
                        state.agent_ends.remove(&event.thread_id);
                    }
                }
            }
            EventBody::TurnItemUpdated(TurnItem::Known(item)) => {
                let TurnItemBody::CommandExecution(command) = &item.body else {
                    return;
                };
                let Some(closes) = pull_requests_closed_by(&command.input) else {
                    return;
                };
                let id = item.id.to_string();
                let active = matches!(
                    item.status,
                    ItemStatus::Idle
                        | ItemStatus::Pending
                        | ItemStatus::Running
                        | ItemStatus::Waiting
                );
                // Some providers report a command that failed as completed.
                let succeeded = item.status == ItemStatus::Completed
                    && command.exit_code.is_none_or(|code| code == 0)
                    && command.output_indicates_failure != Some(true);
                let mut state = self.state();
                let items = state.agent_ends.entry(event.thread_id.clone()).or_default();
                if active {
                    items.insert(id, (closes, false));
                } else if succeeded {
                    // Counts until the read after it, which reads this thread's watches now.
                    items.insert(id, (closes, true));
                    state.requested_threads.insert(event.thread_id.clone());
                    drop(state);
                    self.inner.wake.notify_one();
                } else {
                    items.remove(&id);
                    if items.is_empty() {
                        state.agent_ends.remove(&event.thread_id);
                    }
                }
            }
            _ => {}
        }
    }

    /// Sweeps every two minutes, and reads what is asked for in between, until `shutdown`.
    pub fn spawn(self, mut shutdown: watch::Receiver<bool>) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            let mut next_full = tokio::time::Instant::now();
            loop {
                let now = self.inner.orchestrator.now().as_datetime();
                if tokio::time::Instant::now() >= next_full {
                    self.sweep(now).await;
                    next_full = tokio::time::Instant::now() + WATCH_SWEEP_INTERVAL;
                } else {
                    self.read_requested(now).await;
                }
                tokio::select! {
                    _ = tokio::time::sleep_until(next_full) => {}
                    // A request settles for a moment so a burst shares one pass.
                    _ = self.inner.wake.notified() => {
                        tokio::time::sleep(Duration::from_millis(200)).await;
                    }
                    _ = stopped(&mut shutdown) => return,
                }
            }
        })
    }
}
