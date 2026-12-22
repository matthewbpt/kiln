use std::collections::HashMap;

use chrono::TimeZone;

use super::*;
use crate::model::{ModelSelection, PendingRequest, ProjectId, ProviderKind, RuntimeMode};
use crate::model::{ThreadActivity, ThreadShell};

/// Minutes after a fixed epoch; the watcher's clock in these tests.
fn t(min: i64) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap() + Duration::minutes(min)
}

fn tid(id: &str) -> ThreadId {
    ThreadId::new(id)
}

/// An idle thread whose first run finished at `t(5)`.
fn done(id: &str) -> ThreadShell {
    ThreadShell {
        id: tid(id),
        project_id: ProjectId::new("p"),
        title: format!("Title of {id}"),
        session: Some(SessionStatus::Ready),
        has_pending_approval: false,
        last_error: None,
        created_at: t(0),
        updated_at: t(0),
        branch: None,
        worktree_path: None,
        model: ModelSelection::new(ProviderKind::Codex, "gpt-5.5-codex"),
        runtime_mode: RuntimeMode::FullAccess,
        archived: false,
        activity: ThreadActivity {
            latest_run_id: Some("run-1".into()),
            latest_run_ok: true,
            run_completed_at: Some(t(5)),
            ..ThreadActivity::default()
        },
        pull_requests: Default::default(),
        issues: Default::default(),
        lineage: Default::default(),
    }
}

fn working(id: &str) -> ThreadShell {
    let mut s = done(id);
    s.session = Some(SessionStatus::Running);
    s.activity.run_active = true;
    s.activity.latest_run_ok = false;
    s.activity.run_completed_at = None;
    s
}

fn asking(id: &str, request: &str, question: bool) -> ThreadShell {
    let mut s = working(id);
    s.activity.pending_request = Some(PendingRequest {
        is_question: question,
        created_at: t(1),
    });
    s.activity.pending_request_id = Some(request.into());
    s
}

fn failed(id: &str, run: &str) -> ThreadShell {
    let mut s = done(id);
    s.session = Some(SessionStatus::Error);
    s.activity.latest_run_id = Some(run.into());
    s.activity.latest_run_ok = false;
    s
}

/// Completed at `at`.
fn completed(id: &str, at: i64) -> ThreadShell {
    let mut s = done(id);
    s.activity.run_completed_at = Some(t(at));
    s
}

fn observe<'a>(
    w: &mut Watcher,
    threads: impl IntoIterator<Item = &'a ThreadShell>,
    now: DateTime<Utc>,
) -> Vec<Alert> {
    w.observe(threads, &HashMap::new(), now)
}

/// Feeds one thread and returns the reasons alerted.
fn feed(w: &mut Watcher, shell: &ThreadShell, now: i64) -> Vec<Reason> {
    observe(w, [shell], t(now))
        .into_iter()
        .map(|a| a.reason)
        .collect()
}

#[test]
fn a_first_sighting_is_a_silent_baseline_whatever_state_it_is_in() {
    let mut w = Watcher::default();
    assert!(feed(&mut w, &done("a"), 10).is_empty());
    assert!(feed(&mut w, &asking("b", "r1", false), 10).is_empty());
    assert!(feed(&mut w, &failed("c", "run-1"), 10).is_empty());
    // And it stays quiet while nothing changes.
    assert!(feed(&mut w, &done("a"), 11).is_empty());
    assert!(feed(&mut w, &asking("b", "r1", false), 11).is_empty());
}

#[test]
fn a_completion_alerts_once_with_the_thread_title() {
    let mut w = Watcher::default();
    feed(&mut w, &working("a"), 0);
    let alerts = observe(&mut w, [&completed("a", 5)], t(6));
    assert_eq!(
        alerts,
        vec![Alert {
            thread: tid("a"),
            reason: Reason::Completion,
            body: "Title of a".into(),
        }]
    );
    // The same completion again, an older one, and a rerun back to it are not news.
    assert!(feed(&mut w, &completed("a", 5), 7).is_empty());
    assert!(feed(&mut w, &working("a"), 8).is_empty());
    assert!(feed(&mut w, &completed("a", 5), 9).is_empty());
    assert!(feed(&mut w, &completed("a", 4), 9).is_empty());
    // A newer one is.
    feed(&mut w, &working("a"), 10);
    assert_eq!(feed(&mut w, &completed("a", 11), 12), [Reason::Completion]);
}

#[test]
fn an_approval_and_a_question_alert_once_for_each_request() {
    let mut w = Watcher::default();
    feed(&mut w, &working("a"), 0);
    assert_eq!(
        feed(&mut w, &asking("a", "r1", false), 1),
        [Reason::Approval]
    );
    assert!(feed(&mut w, &asking("a", "r1", false), 2).is_empty());
    // A different request while the thread still waits is new; going back to the old is not.
    assert_eq!(feed(&mut w, &asking("a", "r2", true), 3), [Reason::Input]);
    assert!(feed(&mut w, &asking("a", "r1", false), 4).is_empty());
    // Answered, then asked the same again: the thread stopped needing the user in between.
    feed(&mut w, &working("a"), 5);
    assert_eq!(
        feed(&mut w, &asking("a", "r1", false), 6),
        [Reason::Approval]
    );
}

#[test]
fn a_completion_after_a_request_still_alerts() {
    let mut w = Watcher::default();
    feed(&mut w, &working("a"), 0);
    feed(&mut w, &asking("a", "r1", false), 1);
    feed(&mut w, &working("a"), 2);
    assert_eq!(feed(&mut w, &completed("a", 5), 6), [Reason::Completion]);
}

#[test]
fn a_failure_alerts_once_per_run_and_a_usage_limit_says_so() {
    let mut w = Watcher::default();
    feed(&mut w, &working("a"), 0);
    assert_eq!(feed(&mut w, &failed("a", "run-2"), 1), [Reason::Failed]);
    assert!(feed(&mut w, &failed("a", "run-2"), 2).is_empty());
    feed(&mut w, &working("a"), 3);
    assert_eq!(feed(&mut w, &failed("a", "run-3"), 4), [Reason::Failed]);

    feed(&mut w, &working("a"), 5);
    let mut limited = failed("a", "run-4");
    limited.activity.usage_limited = true;
    assert_eq!(feed(&mut w, &limited, 6), [Reason::Limited]);
}

#[test]
fn a_guest_waiting_alerts() {
    let mut w = Watcher::default();
    feed(&mut w, &done("a"), 0);
    let mut guest = done("a");
    guest.activity.pending_guest_messages = 1;
    assert_eq!(feed(&mut w, &guest, 1), [Reason::GuestRequest]);
    assert!(feed(&mut w, &guest, 2).is_empty());
}

#[test]
fn a_request_beats_a_failure_and_a_working_thread_is_not_failed() {
    let mut w = Watcher::default();
    feed(&mut w, &done("a"), 0);
    // Failed status but a run going again (a retry): working, not failed.
    let mut retrying = failed("a", "run-2");
    retrying.activity.run_active = true;
    assert!(feed(&mut w, &retrying, 1).is_empty());
}

#[test]
fn a_failure_is_not_hidden_by_background_work_but_a_completion_is_held() {
    let mut w = Watcher::default();
    feed(&mut w, &working("a"), 0);
    let mut held = failed("a", "run-2");
    held.activity.background_hold = true;
    assert_eq!(feed(&mut w, &held, 1), [Reason::Failed]);
}

#[test]
fn an_idle_thread_is_waiting_not_completed() {
    // The shell mapper only sets `latest_run_ok` for a completed run; an idle thread after a run
    // reads as waiting in T3 and never alerts a completion.
    let mut w = Watcher::default();
    feed(&mut w, &working("a"), 0);
    let mut idle = completed("a", 5);
    idle.activity.latest_run_ok = false;
    assert!(feed(&mut w, &idle, 6).is_empty());
}

#[test]
fn archived_threads_never_alert_and_do_not_replay_when_unarchived() {
    let mut w = Watcher::default();
    feed(&mut w, &working("a"), 0);
    let mut archived = completed("a", 5);
    archived.archived = true;
    assert!(feed(&mut w, &archived, 6).is_empty());
    assert!(feed(&mut w, &completed("a", 5), 7).is_empty(), "unarchived");
    let mut archived_ask = asking("a", "r1", false);
    archived_ask.archived = true;
    feed(&mut w, &working("a"), 8);
    assert!(feed(&mut w, &archived_ask, 9).is_empty());
}

#[test]
fn a_run_the_user_stopped_does_not_alert() {
    let mut w = Watcher::default();
    feed(&mut w, &working("a"), 0);
    let mut stopped = completed("a", 5);
    stopped.activity.stop_requested = true;
    assert!(feed(&mut w, &stopped, 6).is_empty());
    assert!(feed(&mut w, &completed("a", 5), 7).is_empty());
}

#[test]
fn a_completion_during_a_snooze_stays_silent_after_the_wake() {
    let mut w = Watcher::default();
    feed(&mut w, &working("a"), 0);
    let mut snoozed = completed("a", 5);
    snoozed.activity.snoozed_at = Some(t(1));
    snoozed.activity.snoozed_until = Some(t(60));
    assert!(feed(&mut w, &snoozed, 6).is_empty());
    // Processed after the wake: the completion landed during the snooze, so still silent.
    assert!(feed(&mut w, &snoozed, 61).is_empty());

    // A request still alerts through a snooze (it wakes the thread).
    feed(&mut w, &working("a"), 62);
    let mut ask = asking("a", "r1", false);
    ask.activity.snoozed_at = Some(t(62));
    ask.activity.snoozed_until = Some(t(500));
    assert_eq!(feed(&mut w, &ask, 63), [Reason::Approval]);
}

#[test]
fn a_background_wake_completion_waits_out_the_grace() {
    let mut w = Watcher::default();
    feed(&mut w, &working("a"), 0);
    let mut woke = completed("a", 5);
    woke.activity.background_wake = true;
    let now = t(6);
    assert!(observe(&mut w, [&woke], now).is_empty());
    assert_eq!(w.next_wake(), Some(now + WAKE_GRACE));
    assert!(
        w.poll(now + WAKE_GRACE - Duration::milliseconds(1))
            .is_empty()
    );
    // The same wake seen again does not restart the wait.
    assert!(observe(&mut w, [&woke], now + Duration::seconds(2)).is_empty());
    assert_eq!(w.next_wake(), Some(now + WAKE_GRACE));
    let alerts = w.poll(now + WAKE_GRACE);
    assert_eq!(alerts.len(), 1);
    assert_eq!(alerts[0].reason, Reason::Completion);
    assert_eq!(w.next_wake(), None);
    assert!(w.poll(now + Duration::seconds(60)).is_empty());
}

#[test]
fn a_follow_up_wake_run_cancels_the_waiting_completion() {
    let mut w = Watcher::default();
    feed(&mut w, &working("a"), 0);
    let mut woke = completed("a", 5);
    woke.activity.background_wake = true;
    observe(&mut w, [&woke], t(6));
    // The final wake starts within the grace.
    let mut next = working("a");
    next.activity.background_wake = true;
    observe(&mut w, [&next], t(6) + Duration::seconds(1));
    assert_eq!(w.next_wake(), None);
    assert!(w.poll(t(7)).is_empty());
}

#[test]
fn a_monitor_holding_a_wake_run_open_is_not_a_completion() {
    let mut w = Watcher::default();
    feed(&mut w, &working("a"), 0);
    let mut woke = completed("a", 5);
    woke.activity.background_wake = true;
    woke.activity.monitor_holds_wake = true;
    assert!(feed(&mut w, &woke, 6).is_empty());
    assert_eq!(w.next_wake(), None);
    // The monitor ends: now it is a completion (after the wake grace).
    woke.activity.monitor_holds_wake = false;
    observe(&mut w, [&woke], t(7));
    assert_eq!(w.poll(t(7) + WAKE_GRACE).len(), 1);
}

#[test]
fn background_work_holding_a_thread_defers_its_completion() {
    let mut w = Watcher::default();
    feed(&mut w, &working("a"), 0);
    let mut held = completed("a", 5);
    held.activity.background_hold = true;
    assert!(feed(&mut w, &held, 6).is_empty());
    assert_eq!(feed(&mut w, &completed("a", 5), 7), [Reason::Completion]);
}

#[test]
fn threads_that_leave_the_list_are_forgotten_and_return_as_baselines() {
    let mut w = Watcher::default();
    feed(&mut w, &completed("a", 5), 0);
    assert!(observe(&mut w, [], t(1)).is_empty());
    // Back with a completion it has not been told of: a first sighting again, silent.
    assert!(feed(&mut w, &completed("a", 9), 2).is_empty());
    feed(&mut w, &working("a"), 3);
    assert_eq!(feed(&mut w, &completed("a", 10), 4), [Reason::Completion]);

    w.clear();
    assert!(
        feed(&mut w, &completed("a", 12), 5).is_empty(),
        "after clear"
    );
}

#[test]
fn several_threads_alert_independently_in_one_pass() {
    let mut w = Watcher::default();
    observe(&mut w, [&working("a"), &working("b"), &working("c")], t(0));
    let alerts = observe(
        &mut w,
        [&completed("a", 5), &asking("b", "r", false), &working("c")],
        t(6),
    );
    let got: Vec<_> = alerts
        .iter()
        .map(|a| (a.thread.clone(), a.reason))
        .collect();
    assert_eq!(
        got,
        [(tid("a"), Reason::Completion), (tid("b"), Reason::Approval)]
    );
}

#[test]
fn a_title_change_alone_alerts_nothing_but_the_alert_carries_the_new_title() {
    let mut w = Watcher::default();
    feed(&mut w, &working("a"), 0);
    let mut renamed = working("a");
    renamed.title = "Renamed".into();
    assert!(feed(&mut w, &renamed, 1).is_empty());
    let mut done = completed("a", 5);
    done.title = "Renamed".into();
    assert_eq!(observe(&mut w, [&done], t(6))[0].body, "Renamed");
}

fn settings(mode: NotificationMode, in_app: bool) -> NotificationSettings {
    NotificationSettings { mode, in_app }
}

fn alert(thread: &str, reason: Reason) -> Alert {
    Alert {
        thread: tid(thread),
        reason,
        body: String::new(),
    }
}

#[test]
fn presentation_follows_t3s_rules_for_focus_and_the_open_thread() {
    let open = tid("open");
    let ctx = |focused: bool| Viewer {
        window_focused: focused,
        open_thread: Some(&open),
    };
    let other = alert("other", Reason::Approval);
    let seen = alert("open", Reason::Approval);
    let both = settings(NotificationMode::NotificationsAndSound, true);
    let desktop = settings(NotificationMode::Notifications, false);

    // Window in front on another thread: a toast, no system notification.
    let p = present(&other, both, ctx(true));
    assert_eq!(
        p,
        Presentation {
            sound: Some(Sound::Input),
            toast: true,
            desktop: false
        }
    );
    // Window in front on the very thread: nothing to show (the sound still plays).
    let p = present(&seen, both, ctx(true));
    assert!(!p.toast && !p.desktop);
    assert_eq!(p.sound, Some(Sound::Input));
    // Window behind: a system notification, never a toast.
    let p = present(&other, both, ctx(false));
    assert!(!p.toast && p.desktop);
    let p = present(&seen, both, ctx(false));
    assert!(!p.toast && p.desktop, "behind, even the open thread alerts");
    // Window in front, in-app off: nothing at all with notifications only.
    assert_eq!(
        present(&other, desktop, ctx(true)),
        Presentation {
            sound: None,
            toast: false,
            desktop: false
        }
    );
    // No open thread (new-thread page): every thread is "another".
    let none = Viewer {
        window_focused: true,
        open_thread: None,
    };
    assert!(present(&seen, both, none).toast);
    // Sound only: the sound, nothing else; completion has its own sound.
    let p = present(
        &alert("x", Reason::Completion),
        settings(NotificationMode::Sound, false),
        ctx(false),
    );
    assert_eq!(
        p,
        Presentation {
            sound: Some(Sound::Completion),
            toast: false,
            desktop: false
        }
    );
}

#[test]
fn modes_use_t3s_wire_values_labels_and_titles() {
    for (wire, label) in [
        ("off", "Off"),
        ("notifications", "Notifications only"),
        ("sound", "Sound only"),
        ("notifications-and-sound", "Notifications with sound"),
    ] {
        let mode = NotificationMode::parse(wire).unwrap();
        assert_eq!((mode.wire(), mode.label()), (wire, label));
    }
    assert_eq!(NotificationMode::parse("loud"), None);
    assert!(!settings(NotificationMode::Off, false).enabled());
    assert!(settings(NotificationMode::Off, true).enabled());
    assert!(settings(NotificationMode::Sound, false).enabled());
    let titles: Vec<_> = [
        Reason::Completion,
        Reason::Approval,
        Reason::Input,
        Reason::Failed,
        Reason::Limited,
        Reason::GuestRequest,
    ]
    .map(Reason::title)
    .into();
    assert_eq!(
        titles,
        [
            "Thread completed",
            "Approval needed",
            "Input needed",
            "Thread failed",
            "Usage limit reached",
            "Guest request"
        ]
    );
}

#[test]
fn toasts_are_capped_dismissed_and_closed_by_opening_their_thread() {
    let mut toasts = Toasts::default();
    for i in 0..6 {
        toasts.push(alert(&format!("t{i}"), Reason::Completion));
    }
    assert_eq!(toasts.items().len(), MAX_TOASTS);
    assert_eq!(toasts.items()[0].alert.thread, tid("t2"));
    let id = toasts.items()[0].id;
    toasts.dismiss(id);
    assert_eq!(toasts.items().len(), MAX_TOASTS - 1);
    toasts.push(alert("t5", Reason::Approval));
    toasts.close_thread(&tid("t5"));
    assert!(toasts.items().iter().all(|t| t.alert.thread != tid("t5")));
    toasts.retain_threads(|id| id == &tid("t3"));
    assert_eq!(toasts.items().len(), 1);
    toasts.clear();
    assert!(toasts.items().is_empty());
}

// ---- through the app state ---------------------------------------------------------------

use crate::model::{Environment, EnvironmentId, EnvironmentKind, Project, Snapshot, Update};

fn world(threads: Vec<ThreadShell>) -> AppState {
    let mut s = AppState::default();
    s.apply(Update::Snapshot(Snapshot {
        environments: vec![Environment {
            id: EnvironmentId::new("mac"),
            label: "mac".into(),
            kind: EnvironmentKind::Local,
            connection: crate::model::ConnectionState::Connected,
            scratch_root: None,
            pull_request_watch: false,
            telegram: false,
        }],
        projects: vec![Project {
            id: ProjectId::new("p"),
            environment_id: EnvironmentId::new("mac"),
            name: "p".into(),
            workspace_root: "/p".into(),
            archived: false,
            repository_key: None,
            repository_name: None,
            repository_at_root: false,
            default_workspace: None,
            pinned: false,
            settings: Default::default(),
        }],
        threads,
        ..Default::default()
    }));
    s
}

#[test]
fn nothing_is_watched_until_a_mode_is_on_and_enabling_starts_from_a_baseline() {
    let mut s = world(vec![working("a")]);
    assert!(s.take_alerts(t(1)).is_empty());
    s.apply(Update::ThreadUpserted(completed("a", 5)));
    assert!(s.take_alerts(t(6)).is_empty(), "off: no alerts");

    s.set_notification_settings(settings(NotificationMode::Notifications, false));
    // The completion above predates watching: a baseline, not news.
    assert!(s.take_alerts(t(7)).is_empty());
    s.apply(Update::ThreadUpserted(working("a")));
    s.take_alerts(t(8));
    s.apply(Update::ThreadUpserted(completed("a", 9)));
    let alerts = s.take_alerts(t(10));
    assert_eq!(alerts.len(), 1);
    assert_eq!(alerts[0].reason, Reason::Completion);

    // Off again forgets everything.
    s.set_notification_settings(NotificationSettings::default());
    s.set_notification_settings(settings(NotificationMode::Sound, false));
    s.apply(Update::ThreadUpserted(completed("a", 12)));
    assert!(s.take_alerts(t(13)).is_empty());
}

#[test]
fn subagents_and_other_unlisted_threads_never_alert() {
    let mut s = world(vec![working("parent"), working("child")]);
    s.apply(Update::ThreadUpserted({
        let mut child = working("child");
        child.lineage.subagent = true;
        child.lineage.parent = Some(tid("parent"));
        child
    }));
    s.set_notification_settings(settings(NotificationMode::Notifications, false));
    s.take_alerts(t(1));
    let mut child = asking("child", "r1", false);
    child.lineage.subagent = true;
    child.lineage.parent = Some(tid("parent"));
    s.apply(Update::ThreadUpserted(child));
    let mut done_child = completed("child", 9);
    done_child.lineage.subagent = true;
    s.apply(Update::ThreadUpserted(done_child));
    assert!(s.take_alerts(t(10)).is_empty());
    // The parent still does.
    s.apply(Update::ThreadUpserted(asking("parent", "r2", false)));
    assert_eq!(s.take_alerts(t(11))[0].thread, tid("parent"));
}

#[test]
fn a_wake_completion_is_due_through_the_apps_clock() {
    let mut s = world(vec![working("a")]);
    s.set_notification_settings(settings(NotificationMode::Notifications, false));
    s.take_alerts(t(0));
    let mut woke = completed("a", 5);
    woke.activity.background_wake = true;
    s.apply(Update::ThreadUpserted(woke));
    assert!(s.take_alerts(t(6)).is_empty());
    let due = s.next_wake(t(6)).expect("the grace is a wake time");
    assert_eq!(due, t(6) + WAKE_GRACE);
    assert_eq!(s.take_alerts(due)[0].reason, Reason::Completion);
}

#[test]
fn turning_the_in_app_toasts_off_clears_them_and_a_removed_thread_loses_its_toasts() {
    let mut s = world(vec![working("a")]);
    s.set_notification_settings(settings(NotificationMode::Off, true));
    s.push_toast(alert("a", Reason::Approval));
    s.push_toast(alert("gone", Reason::Approval));
    assert_eq!(s.toasts().len(), 2);
    s.take_alerts(t(0));
    assert_eq!(s.toasts().len(), 1, "toasts of unknown threads go");
    s.close_toasts_of(&tid("a"));
    assert!(s.toasts().is_empty());
    s.push_toast(alert("a", Reason::Approval));
    s.set_notification_settings(settings(NotificationMode::Notifications, false));
    assert!(s.toasts().is_empty());
}

#[test]
fn a_parent_hears_what_its_subagent_asks_once_per_stretch() {
    let mut s = world(vec![working("parent"), working("child")]);
    let child_of = |mut child: ThreadShell| {
        child.lineage.subagent = true;
        child.lineage.parent = Some(tid("parent"));
        child
    };
    s.apply(Update::ThreadUpserted(child_of(working("child"))));
    s.set_notification_settings(settings(NotificationMode::Notifications, false));
    s.take_alerts(t(1));

    // The child asks for an approval: the parent alerts (the child has no row of its own).
    s.apply(Update::ThreadUpserted(child_of(asking(
        "child", "r1", false,
    ))));
    let alerts = s.take_alerts(t(2));
    assert_eq!(
        alerts
            .iter()
            .map(|a| (a.thread.clone(), a.reason))
            .collect::<Vec<_>>(),
        [(tid("parent"), Reason::Approval)]
    );
    assert!(s.take_alerts(t(3)).is_empty(), "not again");
    // A second request from the same child is told apart only by kind (no id): same kind, quiet;
    // a question after the approval is news.
    s.apply(Update::ThreadUpserted(child_of(asking(
        "child", "r2", true,
    ))));
    assert_eq!(s.take_alerts(t(4))[0].reason, Reason::Input);
    // The child's own requests never alert under the child's name.
    assert!(s.take_alerts(t(5)).is_empty());
    // Answered; asking again later is news again.
    s.apply(Update::ThreadUpserted(child_of(working("child"))));
    s.take_alerts(t(6));
    s.apply(Update::ThreadUpserted(child_of(asking(
        "child", "r3", false,
    ))));
    assert_eq!(s.take_alerts(t(7))[0].reason, Reason::Approval);
}
