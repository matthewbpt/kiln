//! When a thread settles on its own, after T3's `ThreadSettlementService`
//! (`apps/server/src/orchestration-v2/ThreadSettlementService.ts`).
//!
//! A thread nobody touched for `sidebarAutoSettleAfterDays` days settles, dated to its last
//! activity (so the Settled shelf sorts it where it belongs, not at the sweep). Anything that
//! needs a person (a pending question or approval, a waiting guest message), anything still
//! going (a run, awaited background work, a message about to start one), and anything the user
//! pinned, snoozed or opted out is left alone.
//!
//! A thread whose pull request finished settles too (`resolveAutoSettlementAt`): when its linked
//! pull request closes, or merges with `sidebarAutoSettleOnMerge`, as long as that happened after
//! the thread began or the user last wrote to it. One that is still open, or not read yet, holds
//! the thread (only inactivity can settle it then), and `sidebarAutoSettleKeepPullRequests` keeps
//! any thread with a pull request off the inactivity rule. See `fa800c2:docs/reference/pull-requests.md`.

use chrono::{DateTime, Duration, Utc};
use kiln_protocol::orchestration::{
    PendingBackgroundTask, PendingBackgroundTaskKind, PullRequestLink, PullRequestState,
    ShellThreadStatus, ThreadShell, thread_links, visible_links,
};
use kiln_protocol::time::Timestamp;

/// How long after its message a thread counts as about to start a run (T3's
/// `QUEUED_TURN_START_GRACE_MS`). Bounded both ways so a skewed clock cannot hold it forever.
const QUEUED_TURN_START_GRACE: Duration = Duration::minutes(2);

fn latest(times: impl IntoIterator<Item = Option<Timestamp>>) -> Option<DateTime<Utc>> {
    times.into_iter().flatten().map(|t| t.as_datetime()).max()
}

/// The last time anything happened on the thread.
fn activity_at(thread: &ThreadShell) -> DateTime<Utc> {
    latest([
        thread.latest_user_message_at,
        thread.latest_run_requested_at.flatten(),
        thread.latest_run_started_at.flatten(),
        thread.latest_run_completed_at.flatten(),
    ])
    .unwrap_or_else(|| thread.created_at.as_datetime())
}

/// T3's `backgroundWorkHoldsCompletion`: subagents and background tasks hold; commands and
/// monitors only when the agent marked them awaited (they are as often a dev server).
fn background_work_holds(tasks: &[PendingBackgroundTask]) -> bool {
    tasks.iter().any(|task| {
        task.awaited == Some(true)
            || matches!(
                task.kind,
                PendingBackgroundTaskKind::Subagent | PendingBackgroundTaskKind::BackgroundTask
            )
    })
}

/// A message that was just sent and has not started its run yet.
fn has_queued_turn_start(thread: &ThreadShell, now: DateTime<Utc>) -> bool {
    let Some(message_at) = thread.latest_user_message_at else {
        return false;
    };
    if thread.status == ShellThreadStatus::Failed {
        return false;
    }
    let age = now - message_at.as_datetime();
    if age.abs() > QUEUED_TURN_START_GRACE {
        return false;
    }
    if thread.latest_run_id.is_none() {
        return true;
    }
    [
        thread.latest_run_requested_at.flatten(),
        thread.latest_run_started_at.flatten(),
        thread.latest_run_completed_at.flatten(),
    ]
    .into_iter()
    .flatten()
    .all(|at| at < message_at)
}

/// Whether the snooze still hides the thread (T3's `isSnoozed`): it ends at its wake time, and
/// early when the thread needs the user (a new question, an approval, a waiting guest message)
/// or failed since.
pub fn is_snoozed(thread: &ThreadShell, now: DateTime<Utc>) -> bool {
    let Some(until) = thread.snoozed_until.flatten() else {
        return false;
    };
    if until.as_datetime() <= now {
        return false;
    }
    if thread.pending_guest_message_count.unwrap_or(0) > 0 {
        return false;
    }
    let snoozed_at = thread.snoozed_at.flatten();
    if let Some(request) = &thread.pending_runtime_request {
        let is_question = matches!(
            request.kind,
            kiln_protocol::orchestration::RuntimeRequestKind::UserInput
        );
        if !is_question || snoozed_at.is_none_or(|at| request.created_at > at) {
            return false;
        }
    }
    let completed = thread.latest_run_completed_at.flatten();
    let woke_on_error = thread.status == ShellThreadStatus::Failed
        && (snoozed_at.is_none() || completed.zip(snoozed_at).is_some_and(|(c, s)| c > s));
    !woke_on_error
}

/// T3's `isAutoSettlementCandidate`: nothing stops this thread from settling by itself.
pub fn is_auto_settlement_candidate(thread: &ThreadShell, now: DateTime<Utc>) -> bool {
    if thread.archived_at.is_some()
        || thread.deleted_at.is_some()
        || thread.settled_override.is_some()
        || thread.pinned_at.flatten().is_some()
        || thread.auto_settle_disabled_at.flatten().is_some()
        || thread.pending_runtime_request.is_some()
        || thread.pending_guest_message_count.unwrap_or(0) > 0
        || thread.activity_run_status.flatten().is_some()
    {
        return false;
    }
    if background_work_holds(thread.pending_background_tasks.as_deref().unwrap_or(&[])) {
        return false;
    }
    !has_queued_turn_start(thread, now) && !is_snoozed(thread, now)
}

/// The settings that decide when a thread settles by itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AutoSettleRules {
    /// `sidebarAutoSettleAfterDays`: idle days before a thread settles (`None`: never).
    pub after_days: Option<u32>,
    /// `sidebarAutoSettleOnMerge`: a merged pull request settles its thread (a closed one always
    /// does).
    pub on_merge: bool,
    /// `sidebarAutoSettleKeepPullRequests`: a thread with a pull request is not settled for
    /// inactivity.
    pub keep_pull_requests: bool,
}

impl Default for AutoSettleRules {
    /// T3's defaults, except the day count, which is `None` here so each caller names it.
    fn default() -> Self {
        AutoSettleRules {
            after_days: None,
            on_merge: true,
            keep_pull_requests: false,
        }
    }
}

impl From<Option<u32>> for AutoSettleRules {
    fn from(after_days: Option<u32>) -> Self {
        AutoSettleRules {
            after_days,
            ..AutoSettleRules::default()
        }
    }
}

fn parse_at(at: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(at)
        .ok()
        .map(|at| at.with_timezone(&Utc))
}

/// When a link's pull request ended, if it did and said when.
fn terminal_at(link: &PullRequestLink) -> Option<DateTime<Utc>> {
    link.snapshot
        .as_ref()
        .and_then(|snapshot| snapshot.terminal_at())
        .and_then(parse_at)
}

/// What the pull requests a thread links say about settling.
enum Links {
    /// None linked.
    None,
    /// One has not been read yet: wait.
    Unread,
    /// One is still open: only inactivity can settle the thread.
    Open,
    /// All ended; this is the one that ended last.
    Ended(PullRequestState, Option<DateTime<Utc>>),
}

/// `settlementPullRequestLinks` and the rules over them. Links added after their pull request
/// ended record finished work rather than an outcome the thread awaits, so they are left out.
fn links_of(thread: &ThreadShell) -> Links {
    let all = thread_links(
        thread.pull_requests.as_deref(),
        thread.linked_pull_request.as_ref().and_then(|l| l.as_ref()),
    );
    let links: Vec<&PullRequestLink> = visible_links(&all)
        .filter(|link| match link.state() {
            None | Some(PullRequestState::Open) => true,
            Some(_) => match (parse_at(&link.linked_at), terminal_at(link)) {
                (Some(linked), Some(ended)) => ended >= linked,
                // Unreadable times cannot prove the link came late.
                (Some(_), None) => false,
                (None, _) => true,
            },
        })
        .collect();
    if links.is_empty() {
        return Links::None;
    }
    if links.iter().any(|link| link.snapshot.is_none()) {
        return Links::Unread;
    }
    if links
        .iter()
        .any(|link| link.state() == Some(PullRequestState::Open))
    {
        return Links::Open;
    }
    // The link that ended last decides; a missing time sorts first.
    // The first of equally late links wins, as T3's strict `>` scan does.
    let mut latest = links[0];
    for link in &links[1..] {
        if terminal_at(link) > terminal_at(latest) {
            latest = link;
        }
    }
    match latest.state() {
        Some(state) => Links::Ended(state, terminal_at(latest)),
        None => Links::Unread,
    }
}

/// When `thread` should be settled, dated to its last activity, or `None` when it should stay.
/// `rules` are the settings (a bare `Option<u32>` is `sidebarAutoSettleAfterDays` alone).
pub fn auto_settlement_at(
    thread: &ThreadShell,
    now: DateTime<Utc>,
    rules: impl Into<AutoSettleRules>,
) -> Option<Timestamp> {
    let rules = rules.into();
    let links = links_of(thread);
    if matches!(links, Links::Unread) || !is_auto_settlement_candidate(thread, now) {
        return None;
    }
    let activity = activity_at(thread);
    if let Links::Ended(state, ended_at) = &links {
        let settles = *state == PullRequestState::Closed
            || (*state == PullRequestState::Merged && rules.on_merge);
        // It settles only if it ended after the thread began or the user last wrote to it, so a
        // thread the user resumed after the merge stays open.
        let anchor = [
            Some(thread.created_at.as_datetime()),
            thread
                .latest_user_authored_message_at
                .flatten()
                .map(|at| at.as_datetime()),
        ]
        .into_iter()
        .flatten()
        .max()?;
        if settles && ended_at.is_some_and(|ended| ended >= anchor) {
            return Some(Timestamp::new(activity));
        }
    }
    let has_pull_request = !matches!(links, Links::None)
        || thread
            .linked_pull_request
            .as_ref()
            .is_some_and(|l| l.is_some())
        || thread
            .branch_pull_request
            .as_ref()
            .is_some_and(|b| b.is_some());
    if rules.keep_pull_requests && has_pull_request {
        return None;
    }
    let days = rules.after_days?;
    // A snooze that ran out counts as the thread coming back, so the week starts there.
    let timer_wake = thread
        .snoozed_until
        .flatten()
        .map(|at| at.as_datetime())
        .filter(|at| *at <= now);
    let inactive_since = [Some(activity), timer_wake].into_iter().flatten().max()?;
    (inactive_since < now - Duration::days(i64::from(days))).then(|| Timestamp::new(inactive_since))
}
