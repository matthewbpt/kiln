//! ORC6: usage-limit recovery, as T3's `UsageLimitRecoveryWorker`. A sweep arms a limited
//! thread's recovery, sends "Continue where you left off." once the reset passes, and only once.

mod support;

use chrono::Duration;
use kiln_domain::{
    LIMIT_RESUME_TEXT, LimitRecoveryPrefs, ProviderInput, Rejection, TurnOutcome,
    limit_recovery_command, limit_recovery_wake_at,
};
use kiln_protocol::orchestration::{Actor, Command, CreationSource, ProviderFailure, RunStatus};
use kiln_protocol::time::Timestamp;
use serde_json::json;
use support::*;

const AUTO: LimitRecoveryPrefs = LimitRecoveryPrefs {
    auto_resume: true,
    snooze: false,
};
const OFF: LimitRecoveryPrefs = LimitRecoveryPrefs {
    auto_resume: false,
    snooze: false,
};
const SNOOZE: LimitRecoveryPrefs = LimitRecoveryPrefs {
    auto_resume: false,
    snooze: true,
};
const BOTH: LimitRecoveryPrefs = LimitRecoveryPrefs {
    auto_resume: true,
    snooze: true,
};

fn limit(reset_at: Option<&str>) -> ProviderFailure {
    serde_json::from_value(json!({
        "class": "usage_limit", "message": "Claude AI usage limit reached.",
        "retryable": true, "resetAt": reset_at,
    }))
    .unwrap()
}

/// A thread whose first run failed on the limit, lifting two hours later.
fn limited_thread() -> (Harness, Timestamp) {
    let mut h = running_thread();
    let reset = Timestamp::new(h.now().as_datetime() + Duration::hours(2));
    h.ingest(turn_ended(
        1,
        TurnOutcome::Failed(limit(Some(&reset.to_string()))),
    ))
    .unwrap();
    (h, reset)
}

fn at(base: Timestamp, offset: Duration) -> Timestamp {
    Timestamp::new(base.as_datetime() + offset)
}

/// What the sweep would dispatch at `now`, dispatched (its time is the harness's).
fn sweep(h: &mut Harness, prefs: LimitRecoveryPrefs, now: Timestamp) -> Option<Command> {
    let command = limit_recovery_command(&h.shell(), prefs, now)?;
    h.dispatch(serde_json::to_value(&command).unwrap())
        .unwrap_or_else(|error| panic!("{} rejected: {error:?}", command.command_type()));
    Some(command)
}

#[test]
fn a_limited_thread_resumes_once_after_its_reset_and_never_before() {
    let (mut h, reset) = limited_thread();
    let now = h.now();

    let arm = sweep(&mut h, AUTO, now).expect("arms");
    assert_eq!(arm.command_type(), "thread.metadata.update");
    let recovery = h
        .projection()
        .thread
        .limit_recovery
        .clone()
        .flatten()
        .unwrap();
    assert_eq!(recovery.run_id, run_id(1));
    assert_eq!(recovery.reset_at, reset.to_string());
    assert!(recovery.auto_resume);
    assert_eq!(recovery.snooze, Some(false));
    assert_eq!(
        recovery.request_id.as_ref().map(|id| id.as_str()),
        Some(arm_id(&arm))
    );
    assert_eq!(h.shell().limit_recovery.flatten(), Some(recovery));
    assert_eq!(limit_recovery_wake_at(&h.shell(), now), Some(reset));

    // Nothing until the reset, however often the sweep looks.
    for offset in [
        Duration::minutes(1),
        Duration::minutes(119),
        Duration::milliseconds(-1),
    ] {
        let when = if offset < Duration::zero() {
            at(reset, offset)
        } else {
            at(now, offset)
        };
        assert_eq!(limit_recovery_command(&h.shell(), AUTO, when), None);
    }

    let resume = sweep(&mut h, AUTO, at(reset, Duration::seconds(5))).expect("resumes");
    let Command::MessageDispatch(message) = &resume else {
        panic!("{resume:?}");
    };
    assert_eq!(message.text, LIMIT_RESUME_TEXT);
    assert_eq!(message.text, "Continue where you left off.");
    assert_eq!(message.created_by, Actor::Agent);
    assert_eq!(message.creation_source, CreationSource::Server);
    assert_eq!(message.usage_limit_continuation_of_run_id, Some(run_id(1)));
    assert_eq!(
        message
            .usage_limit_recovery_request_id
            .as_ref()
            .map(|id| id.as_str()),
        Some(arm_id(&arm))
    );
    assert_eq!(h.run_status(2), RunStatus::Starting);

    // The resumed run is the thread's latest now: nothing more to do, even much later.
    assert_eq!(
        limit_recovery_command(&h.shell(), AUTO, at(reset, Duration::hours(1))),
        None
    );
    // A replay of the same resume (a sweep that raced the commit) starts nothing new.
    h.dispatch(serde_json::to_value(&resume).unwrap()).unwrap();
    assert_eq!(h.projection().runs.len(), 2);
}

fn arm_id(command: &Command) -> &str {
    match command {
        Command::ThreadMetadataUpdate { command_id, .. } => command_id.as_str(),
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_limit_with_no_known_reset_is_left_for_the_user() {
    let mut h = running_thread();
    h.ingest(turn_ended(1, TurnOutcome::Failed(limit(None))))
        .unwrap();
    for later in [Duration::zero(), Duration::hours(5), Duration::days(2)] {
        assert_eq!(
            limit_recovery_command(&h.shell(), BOTH, at(h.now(), later)),
            None
        );
    }
}

#[test]
fn with_both_settings_off_nothing_is_armed_or_resumed() {
    let (h, reset) = limited_thread();
    assert_eq!(limit_recovery_command(&h.shell(), OFF, h.now()), None);
    assert_eq!(
        limit_recovery_command(&h.shell(), OFF, at(reset, Duration::minutes(1))),
        None
    );
}

#[test]
fn a_reset_already_past_at_the_failure_or_long_overdue_is_not_armed() {
    // A reset the failure itself reports as past cannot start a retry loop.
    let mut h = running_thread();
    let past = at(h.now(), Duration::minutes(-5)).to_string();
    h.ingest(turn_ended(1, TurnOutcome::Failed(limit(Some(&past)))))
        .unwrap();
    assert_eq!(limit_recovery_command(&h.shell(), AUTO, h.now()), None);

    // A reset more than a day overdue (the server was off) is not armed; up to a day it is.
    let (h, reset) = limited_thread();
    let overdue = |by| limit_recovery_command(&h.shell(), AUTO, at(reset, by));
    assert!(overdue(Duration::hours(24)).is_some());
    assert_eq!(
        overdue(Duration::hours(24) + Duration::milliseconds(1)),
        None
    );
}

#[test]
fn snoozing_only_hides_the_thread_until_the_reset_and_never_resumes_it() {
    let (mut h, reset) = limited_thread();
    {
        let now = h.now();
        sweep(&mut h, SNOOZE, now)
    }
    .expect("arms the snooze");
    let thread = &h.projection().thread;
    assert_eq!(thread.snoozed_until.flatten(), Some(reset));
    let recovery = thread.limit_recovery.clone().flatten().unwrap();
    assert!(!recovery.auto_resume);
    assert_eq!(recovery.snooze, Some(true));
    assert_eq!(limit_recovery_wake_at(&h.shell(), h.now()), None);
    assert_eq!(
        limit_recovery_command(&h.shell(), SNOOZE, at(reset, Duration::minutes(1))),
        None
    );
    // Turning auto-resume on later does not re-arm a limit the user already has a choice for.
    assert_eq!(
        limit_recovery_command(&h.shell(), BOTH, at(reset, Duration::minutes(1))),
        None
    );
}

#[test]
fn a_snooze_without_auto_resume_is_not_armed_once_the_reset_passed() {
    let (h, reset) = limited_thread();
    assert_eq!(
        limit_recovery_command(&h.shell(), SNOOZE, at(reset, Duration::seconds(1))),
        None
    );
}

#[test]
fn snoozing_and_resuming_wakes_the_thread_with_the_resume() {
    let (mut h, reset) = limited_thread();
    {
        let now = h.now();
        sweep(&mut h, BOTH, now)
    }
    .expect("arms");
    assert_eq!(h.projection().thread.snoozed_until.flatten(), Some(reset));
    sweep(&mut h, BOTH, at(reset, Duration::seconds(1))).expect("resumes");
    assert_eq!(h.run_status(2), RunStatus::Starting);
    assert_eq!(h.projection().thread.snoozed_until.flatten(), None);
}

#[test]
fn a_user_snooze_past_the_reset_holds_the_resume_until_it_ends() {
    let (mut h, reset) = limited_thread();
    {
        let now = h.now();
        sweep(&mut h, AUTO, now)
    }
    .expect("arms");
    let until = at(reset, Duration::hours(3));
    h.dispatch(
        json!({"type": "thread.snooze", "commandId": "snooze", "threadId": THREAD,
                      "snoozedUntil": until.to_string()}),
    )
    .unwrap();
    assert_eq!(
        limit_recovery_wake_at(&h.shell(), at(reset, Duration::seconds(1))),
        Some(until)
    );
    assert_eq!(
        limit_recovery_command(&h.shell(), AUTO, at(reset, Duration::hours(1))),
        None
    );
    assert!(limit_recovery_command(&h.shell(), AUTO, until).is_some());
}

#[test]
fn stopping_or_settling_a_limited_thread_cancels_its_auto_resume() {
    for disarm in [
        json!({"type": "thread.stop", "commandId": "stop", "threadId": THREAD}),
        json!({"type": "thread.settle", "commandId": "settle", "threadId": THREAD}),
    ] {
        let (mut h, reset) = limited_thread();
        {
            let now = h.now();
            sweep(&mut h, AUTO, now)
        }
        .expect("arms");
        h.dispatch(disarm.clone()).unwrap();
        let recovery = h
            .projection()
            .thread
            .limit_recovery
            .clone()
            .flatten()
            .unwrap();
        assert!(!recovery.auto_resume, "{disarm}");
        assert_eq!(
            limit_recovery_command(&h.shell(), AUTO, at(reset, Duration::minutes(1))),
            None,
            "{disarm}"
        );
    }
    // A stop that reached the run before its limit failure landed: armed, but disarmed.
    let mut h = running_thread();
    h.dispatch(json!({"type": "thread.stop", "commandId": "stop", "threadId": THREAD}))
        .unwrap();
    let reset = at(h.now(), Duration::hours(1));
    h.ingest(turn_ended(
        1,
        TurnOutcome::Failed(limit(Some(&reset.to_string()))),
    ))
    .unwrap();
    {
        let now = h.now();
        sweep(&mut h, AUTO, now).expect("records the limit");
    }
    assert!(
        !h.projection()
            .thread
            .limit_recovery
            .clone()
            .flatten()
            .unwrap()
            .auto_resume
    );
    assert_eq!(
        limit_recovery_command(&h.shell(), AUTO, at(reset, Duration::minutes(1))),
        None
    );

    // A stop before the sweep ever armed it still keeps the sweep from arming it later.
    let (mut h, reset) = limited_thread();
    h.dispatch(json!({"type": "thread.stop", "commandId": "stop", "threadId": THREAD}))
        .unwrap();
    assert_eq!(limit_recovery_command(&h.shell(), AUTO, h.now()), None);
    assert_eq!(
        limit_recovery_command(&h.shell(), AUTO, at(reset, Duration::minutes(1))),
        None
    );
}

#[test]
fn the_user_can_cancel_and_re_arm_one_threads_resume() {
    let (mut h, reset) = limited_thread();
    {
        let now = h.now();
        sweep(&mut h, AUTO, now)
    }
    .expect("arms");
    let update = |auto: bool, id: &str| {
        json!({"type": "thread.metadata.update", "commandId": id, "threadId": THREAD,
               "limitRecovery": {"runId": run_id(1), "resetAt": reset.to_string(),
                                 "autoResume": auto}})
    };
    h.dispatch(update(false, "cancel")).unwrap();
    assert_eq!(
        limit_recovery_command(&h.shell(), AUTO, at(reset, Duration::minutes(1))),
        None
    );
    h.dispatch(update(true, "again")).unwrap();
    let Some(Command::MessageDispatch(resume)) =
        limit_recovery_command(&h.shell(), AUTO, at(reset, Duration::minutes(1)))
    else {
        panic!("re-armed");
    };
    assert_eq!(
        resume.usage_limit_recovery_request_id.unwrap().as_str(),
        "again"
    );
}

#[test]
fn recovery_updates_that_no_longer_match_the_limit_are_refused() {
    let (mut h, reset) = limited_thread();
    let refused = |h: &mut Harness, recovery: serde_json::Value| {
        h.dispatch(
            json!({"type": "thread.metadata.update", "commandId": "u", "threadId": THREAD,
                          "limitRecovery": recovery}),
        )
        .unwrap_err()
    };
    let error = refused(
        &mut h,
        json!({"runId": run_id(1), "resetAt": "2026-01-01T00:00:00.000Z", "autoResume": true}),
    );
    assert!(
        matches!(&error, Rejection::Invalid(m) if m == "The provider limit changed before recovery could be configured."),
        "{error:?}"
    );
    let error = refused(
        &mut h,
        json!({"runId": run_id(1), "resetAt": reset.to_string()}),
    );
    assert!(
        matches!(&error, Rejection::Invalid(m) if m == "A recovery update must include autoResume or snooze."),
        "{error:?}"
    );
    h.clock_ms = reset.as_datetime().timestamp_millis();
    let error = refused(
        &mut h,
        json!({"runId": run_id(1), "resetAt": reset.to_string(), "snooze": true}),
    );
    assert!(
        matches!(&error, Rejection::Invalid(m) if m == "The reset time has passed. Retry the thread manually."),
        "{error:?}"
    );
}

#[test]
fn a_continuation_the_thread_no_longer_owes_starts_nothing() {
    // The user carried on before the reset: a late resume for the old run is a no-op.
    let (mut h, reset) = limited_thread();
    let arm = {
        let now = h.now();
        sweep(&mut h, AUTO, now)
    }
    .expect("arms");
    let resume =
        limit_recovery_command(&h.shell(), AUTO, at(reset, Duration::seconds(1))).expect("due");
    h.dispatch(dispatch_message(
        "m2",
        "carry on",
        json!({"type": "start_immediately"}),
    ))
    .unwrap();
    h.dispatch(serde_json::to_value(&resume).unwrap()).unwrap();
    assert_eq!(h.projection().runs.len(), 2);
    let _ = arm;
}

/// The resume goes ahead of the messages the failure held. As in T3 it is not the user's own
/// message, so they stay held for the user, whose Resume the limit no longer refuses.
#[test]
fn the_resume_goes_ahead_of_the_held_queue_and_leaves_it_to_the_user() {
    let mut h = running_thread();
    h.caps.turns = queue_only_caps();
    h.dispatch(dispatch_message(
        "m2",
        "next",
        json!({"type": "queue_after_active"}),
    ))
    .unwrap();
    let reset = at(h.now(), Duration::hours(1));
    h.ingest(turn_ended(
        1,
        TurnOutcome::Failed(limit(Some(&reset.to_string()))),
    ))
    .unwrap();
    assert_eq!(h.run_status(2), RunStatus::Queued);
    {
        let now = h.now();
        sweep(&mut h, AUTO, now).expect("arms");
    }
    sweep(&mut h, AUTO, at(reset, Duration::seconds(1))).expect("resumes");
    assert_eq!(h.run_status(3), RunStatus::Starting);
    assert_eq!(h.run_status(2), RunStatus::Queued);
    h.ingest(turn_started(3)).unwrap();
    h.ingest(turn_ended(3, TurnOutcome::Completed)).unwrap();
    h.ingest(capture_landed(3)).unwrap();
    assert_eq!(h.run_status(2), RunStatus::Queued);
    assert_eq!(h.run(2).queue_held, Some(true));
    h.dispatch(json!({"type": "queue.resume", "commandId": "resume-queue", "threadId": THREAD}))
        .unwrap();
    let queued = h
        .projection()
        .runs
        .iter()
        .find(|run| run.id == run_id(2))
        .unwrap();
    assert_eq!(queued.status, RunStatus::Starting);
}

/// A usage limit as Codex's adapter reports it (`failure_from_error`): its own code, no `retryable`.
fn codex_limit(reset_at: Option<&str>) -> ProviderFailure {
    serde_json::from_value(json!({
        "class": "usage_limit", "message": "You've hit your usage limit.",
        "code": "usageLimitExceeded", "retryable": null, "resetAt": reset_at,
    }))
    .unwrap()
}

#[test]
fn a_codex_usage_limit_with_a_reset_arms_and_resumes() {
    let mut h = running_thread();
    let reset = Timestamp::new(h.now().as_datetime() + Duration::hours(3));
    h.ingest(turn_ended(
        1,
        TurnOutcome::Failed(codex_limit(Some(&reset.to_string()))),
    ))
    .unwrap();
    assert_eq!(
        h.shell().usage_limit_reset_at.flatten(),
        Some(reset.to_string())
    );
    let now = h.now();
    let arm = sweep(&mut h, AUTO, now).expect("arms");
    assert_eq!(arm.command_type(), "thread.metadata.update");
    let resume = sweep(&mut h, AUTO, at(reset, Duration::seconds(5))).expect("resumes");
    assert_eq!(resume.command_type(), "message.dispatch");
}

#[test]
fn a_reset_that_arrives_after_the_run_ended_arms_recovery() {
    let mut h = running_thread();
    h.ingest(turn_ended(1, TurnOutcome::Failed(codex_limit(None))))
        .unwrap();
    let now = h.now();
    assert_eq!(limit_recovery_command(&h.shell(), AUTO, now), None);
    assert_eq!(h.shell().usage_limit_reset_at.flatten(), None);

    let reset = Timestamp::new(now.as_datetime() + Duration::hours(3));
    h.ingest(ProviderInput::FailureResetKnown {
        run_id: run_id(1),
        reset_at: reset.to_string(),
    })
    .unwrap();
    assert_eq!(
        h.shell().usage_limit_reset_at.flatten(),
        Some(reset.to_string())
    );
    let now = h.now();
    let arm = sweep(&mut h, AUTO, now).expect("arms once the reset is known");
    assert_eq!(arm.command_type(), "thread.metadata.update");
    assert_eq!(
        h.projection()
            .thread
            .limit_recovery
            .clone()
            .flatten()
            .map(|r| r.reset_at),
        Some(reset.to_string())
    );

    // A reset already known is not replaced by a later one.
    let later = Timestamp::new(reset.as_datetime() + Duration::hours(1));
    h.ingest(ProviderInput::FailureResetKnown {
        run_id: run_id(1),
        reset_at: later.to_string(),
    })
    .unwrap();
    assert_eq!(
        h.shell().usage_limit_reset_at.flatten(),
        Some(reset.to_string())
    );
}

#[test]
fn a_late_reset_changes_nothing_for_a_failure_that_is_not_a_usage_limit() {
    let mut h = running_thread();
    let failure = serde_json::from_value(json!({
        "class": "provider_error", "message": "boom", "retryable": null,
    }))
    .unwrap();
    h.ingest(turn_ended(1, TurnOutcome::Failed(failure)))
        .unwrap();
    let reset = Timestamp::new(h.now().as_datetime() + Duration::hours(3));
    let plan = h
        .ingest(ProviderInput::FailureResetKnown {
            run_id: run_id(1),
            reset_at: reset.to_string(),
        })
        .unwrap();
    assert!(plan.events.is_empty());
    assert_eq!(h.shell().usage_limit_reset_at.flatten(), None);
}

/// Kiln can send nothing to a Terminal thread, so no resume is armed. Snoozing it still works.
#[test]
fn a_terminal_thread_is_snoozed_until_the_reset_but_never_set_to_resume() {
    let (mut h, reset) = limited_thread();
    h.caps.terminal = true;
    let mut recovery = |flag: &str| {
        let run_id = h.projection().runs[0].id.clone();
        h.dispatch(json!({
            "type": "thread.metadata.update", "commandId": format!("recover-{flag}"),
            "threadId": THREAD,
            "limitRecovery": {"runId": run_id, "resetAt": reset.to_string(), flag: true},
        }))
        .map(|_| ())
        .map_err(|refused| refused.to_string())
    };
    assert_eq!(
        recovery("autoResume").unwrap_err(),
        "This thread runs in the terminal. Open its terminal to continue after the limit resets."
    );
    recovery("snooze").unwrap();
    assert!(!h.shell().limit_recovery.flatten().unwrap().auto_resume);
    assert!(h.shell().snoozed_until.flatten().is_some());
}
