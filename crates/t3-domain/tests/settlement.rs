//! When a thread settles on its own: `auto_settlement_at` against shells built by the harness.

mod support;

use chrono::{DateTime, Duration, Utc};
use serde_json::json;
use support::*;
use t3_domain::{auto_settlement_at, is_snoozed};
use t3_protocol::orchestration::ThreadShell;
use t3_protocol::time::Timestamp;

fn at(base: DateTime<Utc>, days: i64) -> Timestamp {
    Timestamp::new(base + Duration::days(days))
}

/// A thread created `age_days` before `now`, with no activity since.
fn idle_thread(age_days: i64) -> (ThreadShell, DateTime<Utc>) {
    let h = Harness::with_thread();
    let mut shell = h.shell();
    let now = shell.created_at.as_datetime() + Duration::days(age_days);
    shell.latest_user_message_at = None;
    (shell, now)
}

#[test]
fn a_thread_untouched_for_the_configured_days_settles_dated_to_its_last_activity() {
    let (shell, now) = idle_thread(8);
    assert_eq!(
        auto_settlement_at(&shell, now, Some(7)),
        Some(shell.created_at),
        "dated to when it was last touched, not to the sweep"
    );
    // Not long enough yet.
    let (shell, now) = idle_thread(6);
    assert_eq!(auto_settlement_at(&shell, now, Some(7)), None);
    // The setting off means never.
    let (shell, now) = idle_thread(400);
    assert_eq!(auto_settlement_at(&shell, now, None), None);
}

#[test]
fn any_activity_restarts_the_clock() {
    let (mut shell, now) = idle_thread(10);
    shell.latest_run_completed_at = Some(Some(at(shell.created_at.as_datetime(), 5)));
    assert_eq!(
        auto_settlement_at(&shell, now, Some(7)),
        None,
        "the run finished five days ago"
    );
    shell.latest_run_completed_at = Some(Some(at(shell.created_at.as_datetime(), 1)));
    assert_eq!(
        auto_settlement_at(&shell, now, Some(7)),
        Some(at(shell.created_at.as_datetime(), 1))
    );
}

#[test]
fn threads_that_need_someone_or_are_still_going_stay_put() {
    let stays = |edit: &dyn Fn(&mut ThreadShell)| {
        let (mut shell, now) = idle_thread(30);
        assert!(auto_settlement_at(&shell, now, Some(7)).is_some());
        edit(&mut shell);
        auto_settlement_at(&shell, now, Some(7)).is_none()
    };
    assert!(stays(&|s| s.archived_at = Some(s.created_at)));
    assert!(stays(&|s| s.pinned_at = Some(Some(s.created_at))));
    assert!(stays(
        &|s| s.auto_settle_disabled_at = Some(Some(s.created_at))
    ));
    assert!(stays(
        &|s| s.settled_override = Some(t3_protocol::orchestration::SettledOverride::Active)
    ));
    assert!(stays(
        &|s| s.activity_run_status = Some(Some(t3_protocol::orchestration::RunStatus::Running))
    ));
    assert!(stays(&|s| s.pending_guest_message_count = Some(1)));
    assert!(stays(&|s| s.pending_background_tasks = Some(vec![
        serde_json::from_value(json!({"kind": "subagent", "taskId": "t1"})).unwrap()
    ])));
}

#[test]
fn a_command_or_monitor_holds_only_when_the_agent_awaits_it() {
    let (mut shell, now) = idle_thread(30);
    let task = |awaited: bool| {
        let mut task = json!({"kind": "monitor", "taskId": "t1"});
        if awaited {
            task["awaited"] = json!(true);
        }
        serde_json::from_value(task).unwrap()
    };
    shell.pending_background_tasks = Some(vec![task(false)]);
    assert!(auto_settlement_at(&shell, now, Some(7)).is_some());
    shell.pending_background_tasks = Some(vec![task(true)]);
    assert!(auto_settlement_at(&shell, now, Some(7)).is_none());
}

#[test]
fn a_message_just_sent_is_about_to_start_a_run() {
    let (mut shell, now) = idle_thread(30);
    shell.latest_user_message_at = Some(Timestamp::new(now - Duration::seconds(30)));
    assert_eq!(auto_settlement_at(&shell, now, Some(7)), None);
    // Older than the grace: a stale message does not hold it for ever.
    shell.latest_user_message_at = Some(Timestamp::new(now - Duration::minutes(10)));
    assert_eq!(
        auto_settlement_at(&shell, now, Some(7)),
        None,
        "but it is fresh activity"
    );
    shell.latest_user_message_at = Some(Timestamp::new(now - Duration::days(20)));
    assert!(auto_settlement_at(&shell, now, Some(7)).is_some());
}

#[test]
fn a_snooze_protects_until_it_wakes_and_then_restarts_the_clock() {
    let (mut shell, now) = idle_thread(30);
    shell.snoozed_at = Some(Some(Timestamp::new(now - Duration::days(1))));
    shell.snoozed_until = Some(Some(Timestamp::new(now + Duration::days(1))));
    assert!(is_snoozed(&shell, now));
    assert_eq!(auto_settlement_at(&shell, now, Some(7)), None);
    // It woke three days ago: the week counts from there.
    shell.snoozed_until = Some(Some(Timestamp::new(now - Duration::days(3))));
    assert!(!is_snoozed(&shell, now));
    assert_eq!(auto_settlement_at(&shell, now, Some(7)), None);
    shell.snoozed_until = Some(Some(Timestamp::new(now - Duration::days(9))));
    assert_eq!(
        auto_settlement_at(&shell, now, Some(7)),
        Some(Timestamp::new(now - Duration::days(9)))
    );
}

#[test]
fn a_snooze_ends_early_when_the_thread_needs_the_user() {
    let (mut shell, now) = idle_thread(30);
    shell.snoozed_at = Some(Some(Timestamp::new(now - Duration::days(1))));
    shell.snoozed_until = Some(Some(Timestamp::new(now + Duration::days(1))));
    shell.pending_guest_message_count = Some(2);
    assert!(!is_snoozed(&shell, now));
    shell.pending_guest_message_count = None;
    shell.status = t3_protocol::orchestration::ShellThreadStatus::Failed;
    assert!(
        is_snoozed(&shell, now),
        "it failed before the snooze: still asleep"
    );
    shell.latest_run_completed_at = Some(Some(Timestamp::new(now - Duration::hours(1))));
    assert!(!is_snoozed(&shell, now), "it failed after the snooze: woke");
}
