mod support;

use chrono::{DateTime, Duration, TimeZone, Utc};
use kiln_domain::TurnOutcome;
use kiln_domain::alerts::{
    Alert, PendingRequest, Reason, RequestKind, Target, ThreadState, WAKE_GRACE, Watcher,
};
use kiln_protocol::ids::ThreadId;
use serde_json::json;

/// Minutes after a fixed epoch; the watcher's clock in these tests.
fn t(min: i64) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap() + Duration::minutes(min)
}

fn tid(id: &str) -> ThreadId {
    ThreadId::new(id)
}

/// An idle thread whose first run finished at `t(5)`.
fn done(id: &str) -> ThreadState {
    ThreadState {
        id: tid(id),
        title: format!("Title of {id}"),
        target: Target::Thread,
        archived: false,
        snoozed_at: None,
        snoozed_until: None,
        pending_request: None,
        pending_guest_messages: 0,
        latest_run_id: Some("run-1".into()),
        working: false,
        failed: false,
        usage_limited: false,
        latest_run_ok: true,
        completed_at: Some(t(5)),
        stop_requested: false,
        background_wake: false,
        background_hold: false,
        monitor_holds_wake: false,
    }
}

fn working(id: &str) -> ThreadState {
    ThreadState {
        working: true,
        latest_run_ok: false,
        completed_at: None,
        ..done(id)
    }
}

fn asking(id: &str, request: &str, question: bool) -> ThreadState {
    ThreadState {
        pending_request: Some(PendingRequest {
            kind: if question {
                RequestKind::Input
            } else {
                RequestKind::Approval
            },
            id: Some(request.into()),
        }),
        ..working(id)
    }
}

fn failed(id: &str, run: &str) -> ThreadState {
    ThreadState {
        failed: true,
        latest_run_id: Some(run.into()),
        latest_run_ok: false,
        ..done(id)
    }
}

/// Completed at `at`.
fn completed(id: &str, at: i64) -> ThreadState {
    ThreadState {
        completed_at: Some(t(at)),
        ..done(id)
    }
}

fn observe<const N: usize>(
    watcher: &mut Watcher,
    threads: [&ThreadState; N],
    now: DateTime<Utc>,
) -> Vec<Alert> {
    watcher.observe(&threads.map(Clone::clone), now)
}

/// Feeds one thread and returns the reasons alerted.
fn feed(w: &mut Watcher, shell: &ThreadState, now: i64) -> Vec<Reason> {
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
    limited.usage_limited = true;
    assert_eq!(feed(&mut w, &limited, 6), [Reason::Limited]);
}

#[test]
fn a_guest_waiting_alerts() {
    let mut w = Watcher::default();
    feed(&mut w, &done("a"), 0);
    let mut guest = done("a");
    guest.pending_guest_messages = 1;
    assert_eq!(feed(&mut w, &guest, 1), [Reason::GuestRequest]);
    assert!(feed(&mut w, &guest, 2).is_empty());
}

#[test]
fn a_guest_message_waiting_in_a_thread_projection_alerts() {
    let thread = support::Harness::with_thread();
    let mut watcher = Watcher::default();
    let now = thread.now().as_datetime();
    let mut projection = thread.projection().clone();
    projection.thread.guest_share = Some(Some(json!({
        "messages": [{"status": "sent"}, {"status": "dismissed"}]
    })));
    assert!(
        watcher
            .observe(&[ThreadState::from(&projection)], now)
            .is_empty()
    );

    projection
        .thread
        .guest_share
        .as_mut()
        .unwrap()
        .as_mut()
        .unwrap()["messages"]
        .as_array_mut()
        .unwrap()
        .push(json!({"status": "pending"}));
    let alerts = watcher.observe(&[ThreadState::from(&projection)], now);
    assert_eq!(alerts.len(), 1);
    assert_eq!(alerts[0].reason, Reason::GuestRequest);
}

#[test]
fn a_request_beats_a_failure_and_a_working_thread_is_not_failed() {
    let mut w = Watcher::default();
    feed(&mut w, &done("a"), 0);
    // Failed status but a run going again (a retry): working, not failed.
    let mut retrying = failed("a", "run-2");
    retrying.working = true;
    assert!(feed(&mut w, &retrying, 1).is_empty());
}

#[test]
fn a_failure_is_not_hidden_by_background_work_but_a_completion_is_held() {
    let mut w = Watcher::default();
    feed(&mut w, &working("a"), 0);
    let mut held = failed("a", "run-2");
    held.background_hold = true;
    assert_eq!(feed(&mut w, &held, 1), [Reason::Failed]);
}

#[test]
fn an_idle_thread_is_waiting_not_completed() {
    // The shell mapper only sets `latest_run_ok` for a completed run; an idle thread after a run
    // reads as waiting in T3 and never alerts a completion.
    let mut w = Watcher::default();
    feed(&mut w, &working("a"), 0);
    let mut idle = completed("a", 5);
    idle.latest_run_ok = false;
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
    stopped.stop_requested = true;
    assert!(feed(&mut w, &stopped, 6).is_empty());
    assert!(feed(&mut w, &completed("a", 5), 7).is_empty());
}

#[test]
fn a_completion_during_a_snooze_stays_silent_after_the_wake() {
    let mut w = Watcher::default();
    feed(&mut w, &working("a"), 0);
    let mut snoozed = completed("a", 5);
    snoozed.snoozed_at = Some(t(1));
    snoozed.snoozed_until = Some(t(60));
    assert!(feed(&mut w, &snoozed, 6).is_empty());
    // Processed after the wake: the completion landed during the snooze, so still silent.
    assert!(feed(&mut w, &snoozed, 61).is_empty());

    // A request still alerts through a snooze (it wakes the thread).
    feed(&mut w, &working("a"), 62);
    let mut ask = asking("a", "r1", false);
    ask.snoozed_at = Some(t(62));
    ask.snoozed_until = Some(t(500));
    assert_eq!(feed(&mut w, &ask, 63), [Reason::Approval]);
}

#[test]
fn a_background_wake_completion_waits_out_the_grace() {
    let mut w = Watcher::default();
    feed(&mut w, &working("a"), 0);
    let mut woke = completed("a", 5);
    woke.background_wake = true;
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
fn a_progress_wake_from_a_thread_projection_waits_out_the_grace() {
    let mut thread = support::Harness::with_thread();
    let mut watcher = Watcher::default();
    let mut message = support::dispatch_message(
        "wake",
        "Monitor update",
        json!({
            "type": "start_immediately"
        }),
    );
    message["createdBy"] = json!("agent");
    message["creationSource"] = json!("provider");
    message["notification"] = json!({
        "source": {"kind": "monitor"}, "outcome": "updated", "summary": "Monitor update"
    });
    thread.dispatch(message).unwrap();
    thread.ingest(support::turn_started(1)).unwrap();
    watcher.observe(
        &[ThreadState::from(thread.projection())],
        thread.now().as_datetime(),
    );

    thread
        .ingest(support::turn_ended(1, TurnOutcome::Completed))
        .unwrap();
    let now = thread.now().as_datetime();
    assert!(
        watcher
            .observe(&[ThreadState::from(thread.projection())], now)
            .is_empty()
    );
    assert_eq!(watcher.next_wake(), Some(now + WAKE_GRACE));
    assert_eq!(watcher.poll(now + WAKE_GRACE)[0].reason, Reason::Completion);
}

#[test]
fn a_follow_up_wake_run_cancels_the_waiting_completion() {
    let mut w = Watcher::default();
    feed(&mut w, &working("a"), 0);
    let mut woke = completed("a", 5);
    woke.background_wake = true;
    observe(&mut w, [&woke], t(6));
    // The final wake starts within the grace.
    let mut next = working("a");
    next.background_wake = true;
    observe(&mut w, [&next], t(6) + Duration::seconds(1));
    assert_eq!(w.next_wake(), None);
    assert!(w.poll(t(7)).is_empty());
}

#[test]
fn a_monitor_holding_a_wake_run_open_is_not_a_completion() {
    let mut w = Watcher::default();
    feed(&mut w, &working("a"), 0);
    let mut woke = completed("a", 5);
    woke.background_wake = true;
    woke.monitor_holds_wake = true;
    assert!(feed(&mut w, &woke, 6).is_empty());
    assert_eq!(w.next_wake(), None);
    // The monitor ends: now it is a completion (after the wake grace).
    woke.monitor_holds_wake = false;
    observe(&mut w, [&woke], t(7));
    assert_eq!(w.poll(t(7) + WAKE_GRACE).len(), 1);
}

#[test]
fn background_work_holding_a_thread_defers_its_completion() {
    let mut w = Watcher::default();
    feed(&mut w, &working("a"), 0);
    let mut held = completed("a", 5);
    held.background_hold = true;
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
