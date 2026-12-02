//! When a thread settles on its own: `auto_settlement_at` against shells built by the harness.

mod support;

use chrono::{DateTime, Duration, Utc};
use kiln_domain::{AutoSettleRules, auto_settlement_at, is_snoozed};
use kiln_protocol::orchestration::{
    LinkSource, PullRequestLink, PullRequestSnapshot, PullRequestState, ThreadShell,
};
use kiln_protocol::time::Timestamp;
use serde_json::json;
use support::*;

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
        &|s| s.settled_override = Some(kiln_protocol::orchestration::SettledOverride::Active)
    ));
    assert!(stays(
        &|s| s.activity_run_status = Some(Some(kiln_protocol::orchestration::RunStatus::Running))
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
    shell.status = kiln_protocol::orchestration::ShellThreadStatus::Failed;
    assert!(
        is_snoozed(&shell, now),
        "it failed before the snooze: still asleep"
    );
    shell.latest_run_completed_at = Some(Some(Timestamp::new(now - Duration::hours(1))));
    assert!(!is_snoozed(&shell, now), "it failed after the snooze: woke");
}

// ---- pull requests ---------------------------------------------------------------------------

fn snapshot(state: PullRequestState, ended: Option<DateTime<Utc>>) -> PullRequestSnapshot {
    let ended = ended.map(|at| at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true));
    PullRequestSnapshot {
        state,
        title: "T".into(),
        head_branch: "feature".into(),
        base_branch: "main".into(),
        is_draft: false,
        updated_at: None,
        synced_at: "2026-01-01T00:00:00.000Z".into(),
        closed_at: Some(ended.clone()),
        merged_at: Some(if state == PullRequestState::Merged {
            ended
        } else {
            None
        }),
        author: None,
        additions: None,
        deletions: None,
        changed_files: None,
        review_decision: None,
        checks_state: None,
        mergeability: None,
        rebase_required: None,
    }
}

/// A link made `linked_days` after the thread, whose pull request is in `state` since `ended_days`.
fn link_at(
    shell: &ThreadShell,
    number: u64,
    state: Option<PullRequestState>,
    linked_days: i64,
    ended_days: i64,
) -> PullRequestLink {
    let base = shell.created_at.as_datetime();
    PullRequestLink {
        host: "github.com".into(),
        repository: "acme/app".into(),
        number,
        url: format!("https://github.com/acme/app/pull/{number}"),
        repository_web_url: None,
        source: LinkSource::Agent,
        linked_at: at(base, linked_days).to_string(),
        snapshot: state.map(|state| {
            let ended =
                (state != PullRequestState::Open).then(|| base + Duration::days(ended_days));
            snapshot(state, ended)
        }),
        stack: None,
        watch: None,
        ended_watch: None,
    }
}

fn rules(after_days: Option<u32>, on_merge: bool, keep: bool) -> AutoSettleRules {
    AutoSettleRules {
        after_days,
        on_merge,
        keep_pull_requests: keep,
    }
}

#[test]
fn a_thread_settles_when_its_pull_request_ends_dated_to_its_last_activity() {
    for state in [PullRequestState::Merged, PullRequestState::Closed] {
        // Idle only a day: the inactivity rule would not settle it.
        let (mut shell, now) = idle_thread(2);
        shell.pull_requests = Some(vec![link_at(&shell, 7, Some(state), 0, 1)]);
        assert_eq!(
            auto_settlement_at(&shell, now, rules(Some(7), true, false)),
            Some(shell.created_at),
            "{state:?}"
        );
        // It does not need the inactivity setting at all.
        assert_eq!(
            auto_settlement_at(&shell, now, rules(None, true, false)),
            Some(shell.created_at)
        );
    }
}

#[test]
fn a_merge_settles_only_with_the_setting_but_a_close_always_does() {
    let (mut shell, now) = idle_thread(2);
    shell.pull_requests = Some(vec![link_at(
        &shell,
        7,
        Some(PullRequestState::Merged),
        0,
        1,
    )]);
    assert_eq!(
        auto_settlement_at(&shell, now, rules(Some(7), false, false)),
        None
    );
    shell.pull_requests = Some(vec![link_at(
        &shell,
        7,
        Some(PullRequestState::Closed),
        0,
        1,
    )]);
    assert!(auto_settlement_at(&shell, now, rules(Some(7), false, false)).is_some());
}

#[test]
fn an_open_or_unread_pull_request_holds_the_thread() {
    let (mut shell, now) = idle_thread(2);
    let merged = link_at(&shell, 7, Some(PullRequestState::Merged), 0, 1);
    // One of two still open: the merge of the other settles nothing.
    shell.pull_requests = Some(vec![
        merged.clone(),
        link_at(&shell, 8, Some(PullRequestState::Open), 0, 0),
    ]);
    assert_eq!(
        auto_settlement_at(&shell, now, rules(Some(7), true, false)),
        None
    );
    // Unread (no snapshot yet): wait for the answer, whatever else is true.
    shell.pull_requests = Some(vec![merged, link_at(&shell, 9, None, 0, 0)]);
    assert_eq!(
        auto_settlement_at(&shell, now, rules(Some(7), true, false)),
        None
    );
    let (mut idle_long, now) = idle_thread(400);
    idle_long.pull_requests = Some(vec![link_at(&idle_long, 9, None, 0, 0)]);
    assert_eq!(
        auto_settlement_at(&idle_long, now, rules(Some(7), true, false)),
        None
    );
    // Only inactivity settles a thread whose pull request is open.
    idle_long.pull_requests = Some(vec![link_at(
        &idle_long,
        9,
        Some(PullRequestState::Open),
        0,
        0,
    )]);
    assert!(auto_settlement_at(&idle_long, now, rules(Some(7), true, false)).is_some());
}

#[test]
fn the_pull_request_that_ended_last_decides() {
    let (mut shell, now) = idle_thread(5);
    shell.pull_requests = Some(vec![
        link_at(&shell, 1, Some(PullRequestState::Merged), 0, 1),
        link_at(&shell, 2, Some(PullRequestState::Closed), 0, 3),
    ]);
    // The closed one ended last, and a close settles even with the merge setting off.
    assert!(auto_settlement_at(&shell, now, rules(None, false, false)).is_some());
    shell.pull_requests = Some(vec![
        link_at(&shell, 1, Some(PullRequestState::Closed), 0, 1),
        link_at(&shell, 2, Some(PullRequestState::Merged), 0, 3),
    ]);
    assert_eq!(
        auto_settlement_at(&shell, now, rules(None, false, false)),
        None
    );
}

#[test]
fn a_thread_the_user_resumed_after_the_pull_request_ended_stays() {
    let (mut shell, now) = idle_thread(5);
    shell.pull_requests = Some(vec![link_at(
        &shell,
        7,
        Some(PullRequestState::Merged),
        0,
        1,
    )]);
    shell.latest_user_authored_message_at = Some(Some(at(shell.created_at.as_datetime(), 2)));
    assert_eq!(
        auto_settlement_at(&shell, now, rules(Some(7), true, false)),
        None
    );
    // A message from before it ended changes nothing.
    shell.latest_user_authored_message_at = Some(Some(at(shell.created_at.as_datetime(), 0)));
    assert!(auto_settlement_at(&shell, now, rules(Some(7), true, false)).is_some());
}

#[test]
fn a_link_added_after_its_pull_request_ended_records_finished_work() {
    // Linked on day 3, merged on day 1: it is history, not an outcome the thread awaits.
    let (mut shell, now) = idle_thread(5);
    shell.pull_requests = Some(vec![link_at(
        &shell,
        7,
        Some(PullRequestState::Merged),
        3,
        1,
    )]);
    assert_eq!(
        auto_settlement_at(&shell, now, rules(Some(7), true, false)),
        None
    );
    let (mut shell, now) = idle_thread(10);
    shell.pull_requests = Some(vec![link_at(
        &shell,
        7,
        Some(PullRequestState::Merged),
        3,
        1,
    )]);
    assert!(
        auto_settlement_at(&shell, now, rules(Some(7), true, false)).is_some(),
        "inactivity still applies"
    );
}

#[test]
fn keeping_pull_request_threads_turns_off_the_inactivity_rule_for_them() {
    let (mut shell, now) = idle_thread(30);
    assert!(
        auto_settlement_at(&shell, now, rules(Some(7), true, true)).is_some(),
        "no pull request"
    );
    shell.pull_requests = Some(vec![link_at(&shell, 7, Some(PullRequestState::Open), 0, 0)]);
    assert_eq!(
        auto_settlement_at(&shell, now, rules(Some(7), true, true)),
        None
    );
    assert!(auto_settlement_at(&shell, now, rules(Some(7), true, false)).is_some());
    // The branch's pull request counts too.
    shell.pull_requests = Some(vec![]);
    shell.branch_pull_request = Some(Some(kiln_protocol::orchestration::LinkedPullRequest {
        project_id: "project-1".into(),
        repository: "acme/app".into(),
        number: 9,
        url: "https://github.com/acme/app/pull/9".into(),
    }));
    assert_eq!(
        auto_settlement_at(&shell, now, rules(Some(7), true, true)),
        None
    );
    // A merged one still settles it: keeping is about inactivity.
    shell.pull_requests = Some(vec![link_at(
        &shell,
        7,
        Some(PullRequestState::Merged),
        0,
        1,
    )]);
    assert!(auto_settlement_at(&shell, now, rules(Some(7), true, true)).is_some());
}

#[test]
fn a_dismissed_stack_member_is_not_a_pull_request() {
    let (mut shell, now) = idle_thread(30);
    let mut dismissed = link_at(&shell, 7, Some(PullRequestState::Open), 0, 0);
    dismissed.source = LinkSource::StackDismissed;
    shell.pull_requests = Some(vec![dismissed]);
    assert!(auto_settlement_at(&shell, now, rules(Some(7), true, true)).is_some());
}

#[test]
fn links_that_ended_together_are_decided_by_the_first() {
    let (mut shell, now) = idle_thread(5);
    let base = shell.created_at.as_datetime();
    let mut merged = link_at(&shell, 1, Some(PullRequestState::Merged), 0, 1);
    let mut closed = link_at(&shell, 2, Some(PullRequestState::Closed), 0, 1);
    // Same end time.
    let ended = (base + Duration::days(1)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    for link in [&mut merged, &mut closed] {
        let s = link.snapshot.as_mut().unwrap();
        s.closed_at = Some(Some(ended.clone()));
        s.merged_at = Some((s.state == PullRequestState::Merged).then(|| ended.clone()));
    }
    shell.pull_requests = Some(vec![merged, closed]);
    // The merged one is first: with settle-on-merge off it does not settle.
    assert_eq!(
        auto_settlement_at(&shell, now, rules(None, false, false)),
        None
    );
}
