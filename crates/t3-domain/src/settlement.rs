//! When a thread settles on its own, after T3's `ThreadSettlementService`
//! (`apps/server/src/orchestration-v2/ThreadSettlementService.ts`).
//!
//! A thread nobody touched for `sidebarAutoSettleAfterDays` days settles, dated to its last
//! activity (so the Settled shelf sorts it where it belongs, not at the sweep). Anything that
//! needs a person (a pending question or approval, a waiting guest message), anything still
//! going (a run, awaited background work, a message about to start one), and anything the user
//! pinned, snoozed or opted out is left alone.
//!
//! T3 also settles on a merged or closed pull request. This server does not track pull
//! requests, so only inactivity applies here.

use chrono::{DateTime, Duration, Utc};
use t3_protocol::orchestration::{
    PendingBackgroundTask, PendingBackgroundTaskKind, ShellThreadStatus, ThreadShell,
};
use t3_protocol::time::Timestamp;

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
            t3_protocol::orchestration::RuntimeRequestKind::UserInput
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

/// When `thread` should be settled, dated to its last activity, or `None` when it should stay.
/// `after_days` is `sidebarAutoSettleAfterDays` (`None`: never).
pub fn auto_settlement_at(
    thread: &ThreadShell,
    now: DateTime<Utc>,
    after_days: Option<u32>,
) -> Option<Timestamp> {
    let days = after_days?;
    if !is_auto_settlement_candidate(thread, now) {
        return None;
    }
    // A snooze that ran out counts as the thread coming back, so the week starts there.
    let timer_wake = thread
        .snoozed_until
        .flatten()
        .map(|at| at.as_datetime())
        .filter(|at| *at <= now);
    let inactive_since = [Some(activity_at(thread)), timer_wake]
        .into_iter()
        .flatten()
        .max()?;
    (inactive_since < now - Duration::days(i64::from(days))).then(|| Timestamp::new(inactive_since))
}
