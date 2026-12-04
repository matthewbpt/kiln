//! Usage-limit recovery (T3's `UsageLimitRecoveryWorker.limitRecoveryCommand`): what a sweep
//! does for a thread a usage limit stopped. With `autoResumeLimitedThreads` (or
//! `snoozeLimitedThreads`) on, the sweep first arms the thread's [`LimitRecovery`] for that run
//! and reset (`thread.metadata.update`); once an armed auto-resume's reset passes it sends
//! "Continue where you left off." as a usage-limit continuation of the limited run. Its ids
//! derive from the run, the reset and the arming command, so a repeated sweep replays instead
//! of resuming twice. A failure with no known reset is never resumed on its own.

use chrono::Duration;
use kiln_protocol::orchestration::{
    Command, LimitRecovery, ProviderFailureClass, SettledOverride, ShellThreadStatus, ThreadShell,
};
use kiln_protocol::time::Timestamp;
use serde_json::json;

/// The message an automatic resume sends.
pub const LIMIT_RESUME_TEXT: &str = "Continue where you left off.";

/// A reset that passed longer ago than this (say, while the server was off for days) is not
/// armed any more: the user has moved on.
pub const MAX_OVERDUE_ARM: Duration = Duration::hours(24);

/// The server settings that drive recovery.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LimitRecoveryPrefs {
    /// `autoResumeLimitedThreads`.
    pub auto_resume: bool,
    /// `snoozeLimitedThreads`.
    pub snooze: bool,
}

/// The limited run and its reset, when `shell` is a thread recovery may act on.
fn limited(shell: &ThreadShell) -> Option<(&kiln_protocol::ids::RunId, &str, Timestamp)> {
    if shell.status != ShellThreadStatus::Failed
        || shell.last_error_class.clone().flatten() != Some(ProviderFailureClass::UsageLimit)
        || shell.archived_at.is_some()
        || shell.deleted_at.is_some()
        || shell.settled_override == Some(SettledOverride::Settled)
        || shell.pending_runtime_request.is_some()
    {
        return None;
    }
    let run_id = shell.latest_run_id.as_ref()?;
    let reset_text = shell.usage_limit_reset_at.as_ref()?.as_deref()?;
    let reset = reset_text.parse::<Timestamp>().ok()?;
    // An already-expired window reported with a fresh failure cannot start a retry loop.
    let failed_at = shell
        .latest_run_completed_at
        .flatten()
        .unwrap_or(shell.updated_at);
    if reset.as_datetime() <= failed_at.as_datetime() {
        return None;
    }
    Some((run_id, reset_text, reset))
}

/// The recovery `shell` holds for its current limit, if any.
fn current_recovery<'a>(
    shell: &'a ThreadShell,
    run_id: &str,
    reset: &str,
) -> Option<&'a LimitRecovery> {
    shell
        .limit_recovery
        .as_ref()?
        .as_ref()
        .filter(|recovery| recovery.run_id.as_str() == run_id && recovery.reset_at == reset)
}

fn snoozed_past(shell: &ThreadShell, now: Timestamp) -> bool {
    shell
        .snoozed_until
        .flatten()
        .is_some_and(|until| until.as_datetime() > now.as_datetime())
}

/// What the recovery sweep dispatches for `shell` at `now`: the arming `thread.metadata.update`,
/// the resume `message.dispatch`, or nothing.
pub fn limit_recovery_command(
    shell: &ThreadShell,
    prefs: LimitRecoveryPrefs,
    now: Timestamp,
) -> Option<Command> {
    let (run_id, reset_text, reset) = limited(shell)?;
    let reset_ms = reset.as_datetime().timestamp_millis();
    let identity = format!("{}:{run_id}:{reset_ms}", shell.id);
    let reset_passed = reset.as_datetime() <= now.as_datetime();
    let Some(recovery) = current_recovery(shell, run_id.as_str(), reset_text) else {
        if now.as_datetime() - reset.as_datetime() > MAX_OVERDUE_ARM {
            return None;
        }
        if !prefs.auto_resume && (!prefs.snooze || reset_passed) {
            return None;
        }
        // A Stop that reached the run before its limit failure landed had nothing to disarm.
        let stopped = shell.latest_run_stop_requested == Some(true);
        let command = json!({
            "type": "thread.metadata.update",
            "commandId": format!("limit-arm:{identity}"),
            "threadId": shell.id,
            "limitRecovery": {
                "runId": run_id,
                "resetAt": reset_text,
                "autoResume": prefs.auto_resume && !stopped,
                "snooze": prefs.snooze && !reset_passed && !stopped,
            },
        });
        return Some(serde_json::from_value(command).expect("a valid thread.metadata.update"));
    };
    if !recovery.auto_resume || !reset_passed || snoozed_past(shell, now) {
        return None;
    }
    let request = recovery
        .request_id
        .as_ref()
        .map_or("legacy", |id| id.as_str());
    let delivery = format!("{identity}:{request}");
    let mut command = json!({
        "type": "message.dispatch",
        "commandId": format!("limit-resume:{delivery}"),
        "messageId": format!("limit-resume:{delivery}"),
        "threadId": shell.id,
        "usageLimitContinuationOfRunId": run_id,
        "text": LIMIT_RESUME_TEXT,
        "attachments": [],
        "dispatchMode": {"type": "start_immediately"},
        "createdBy": "agent",
        "creationSource": "server",
    });
    if let Some(request_id) = &recovery.request_id {
        command["usageLimitRecoveryRequestId"] = json!(request_id);
    }
    Some(serde_json::from_value(command).expect("a valid message.dispatch"))
}

/// When the sweep next has something to do for `shell` after `now` without anything changing
/// (`getLimitRecoveryWakeAt`): an armed auto-resume's reset, or the snooze that holds it back.
pub fn limit_recovery_wake_at(shell: &ThreadShell, now: Timestamp) -> Option<Timestamp> {
    if shell.deleted_at.is_some() {
        return None;
    }
    let recovery = shell.limit_recovery.as_ref()?.as_ref()?;
    if !recovery.auto_resume {
        return None;
    }
    let reset = recovery.reset_at.parse::<Timestamp>().ok();
    [reset, shell.snoozed_until.flatten()]
        .into_iter()
        .flatten()
        .filter(|at| at.as_datetime() > now.as_datetime())
        .min_by_key(|at| at.as_datetime())
}
