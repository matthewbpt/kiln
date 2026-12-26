//! Usage-limit recovery (T3's `UsageLimitRecoveryWorker`): with `autoResumeLimitedThreads` on, a
//! thread a usage limit stopped carries on by itself once the limit resets; with
//! `snoozeLimitedThreads` on it is snoozed until then. What to do for each thread is
//! [`kiln_domain::limit_recovery_command`]; this module sweeps the threads with it and dispatches
//! the result, at startup (so recoveries pending across a restart still happen), when a thread
//! or the settings change, and when the earliest armed reset comes due.

use std::time::Duration;

use chrono::{DateTime, Utc};
use kiln_domain::{LimitRecoveryPrefs, limit_recovery_command, limit_recovery_wake_at};
use kiln_protocol::orchestration::{EventBody, TurnItemBody};
use kiln_protocol::time::Timestamp;
use kiln_store::NewEvent;
use serde_json::Value;
use tokio::sync::{broadcast, watch};
use tokio::time::Instant;

use crate::orchestrator::Orchestrator;

/// The longest the worker sleeps with nothing due, as a safety net.
const IDLE: Duration = Duration::from_secs(60);
/// A sweep that acted (or failed to) looks again this soon (T3's next scheduler tick).
const RECHECK: Duration = Duration::from_secs(5);
/// Relevant events in a burst share one sweep.
const SETTLE: Duration = Duration::from_millis(500);

/// The recovery settings in a server-settings document.
pub fn prefs(settings: &Value) -> LimitRecoveryPrefs {
    let flag = |key: &str| settings.get(key).and_then(Value::as_bool).unwrap_or(false);
    LimitRecoveryPrefs {
        auto_resume: flag("autoResumeLimitedThreads"),
        snooze: flag("snoozeLimitedThreads"),
    }
}

/// What one sweep did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Swept {
    /// Commands dispatched (armed or resumed), whether or not the server took them.
    pub acted: usize,
    /// When an armed resume next comes due, if nothing changes before then.
    pub wake_at: Option<DateTime<Utc>>,
}

/// Arms and resumes every limited thread as `prefs` say at `now`.
pub async fn recover_limited_threads(
    orchestrator: &Orchestrator,
    now: DateTime<Utc>,
    prefs: LimitRecoveryPrefs,
) -> Swept {
    let read = orchestrator.blocking(|store| Ok((store.shell_snapshot()?, store.terminal_ids()?)));
    let (snapshot, terminal) = match read.await {
        Ok(read) => read,
        Err(error) => {
            tracing::warn!(%error, "usage-limit recovery could not read the threads");
            return Swept::default();
        }
    };
    let now = Timestamp::new(now);
    let mut swept = Swept::default();
    for thread in &snapshot.threads {
        // Kiln can send nothing to a Terminal thread; snoozing it until the reset still helps.
        let prefs = LimitRecoveryPrefs {
            auto_resume: prefs.auto_resume && !terminal.contains(&thread.id),
            ..prefs
        };
        let Some(command) = limit_recovery_command(thread, prefs, now) else {
            continue;
        };
        swept.acted += 1;
        if let Err(error) = orchestrator.dispatch(command).await {
            // The thread changed since the sweep read it: the next sweep decides again.
            tracing::debug!(thread = %thread.id, %error, "usage-limit recovery dispatch refused");
        }
    }
    if swept.acted == 0 {
        swept.wake_at = snapshot
            .threads
            .iter()
            .filter_map(|thread| limit_recovery_wake_at(thread, now))
            .map(|at| at.as_datetime())
            .min();
    }
    swept
}

/// Events that can make a thread a candidate or change its command; streaming items cannot.
fn affects_recovery(event: &NewEvent) -> bool {
    let NewEvent::Thread(event) = event else {
        return false;
    };
    match &event.body {
        EventBody::ThreadCreated(_)
        | EventBody::ThreadChanged(..)
        | EventBody::RunCreated(_)
        | EventBody::RunUpdated(_)
        | EventBody::RuntimeRequestUpdated(_)
        | EventBody::ProviderSessionAttached(_)
        | EventBody::ProviderSessionUpdated(_)
        | EventBody::ProviderSessionDetached(_) => true,
        EventBody::TurnItemUpdated(item) => item
            .known()
            .is_some_and(|item| matches!(item.body, TurnItemBody::Error(_))),
        _ => false,
    }
}

/// Sweeps at startup, then whenever something relevant changes or a resume comes due, until
/// the server stops. `settings` follows `server.updateSettings`.
pub fn spawn(
    orchestrator: Orchestrator,
    mut settings: watch::Receiver<Value>,
    mut shutdown: watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    let mut events = orchestrator.subscribe();
    tokio::spawn(async move {
        loop {
            let prefs = prefs(&settings.borrow_and_update());
            let now = Utc::now();
            let swept = recover_limited_threads(&orchestrator, now, prefs).await;
            let wait = if swept.acted > 0 {
                RECHECK
            } else {
                swept
                    .wake_at
                    .and_then(|at| (at - now).to_std().ok())
                    .map_or(IDLE, |until| until.min(IDLE))
            };
            let mut deadline = Instant::now() + wait;
            loop {
                tokio::select! {
                    _ = tokio::time::sleep_until(deadline) => break,
                    received = events.recv() => match received {
                        Ok(batch) => {
                            if batch.iter().any(|logged| affects_recovery(&logged.event)) {
                                deadline = deadline.min(Instant::now() + SETTLE);
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => {
                            deadline = deadline.min(Instant::now() + SETTLE);
                        }
                        Err(broadcast::error::RecvError::Closed) => return,
                    },
                    changed = settings.changed() => {
                        if changed.is_err() {
                            return;
                        }
                        break;
                    }
                    _ = shutdown.wait_for(|stop| *stop) => return,
                }
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::prefs;
    use serde_json::json;

    #[test]
    fn the_settings_default_to_off_and_follow_the_document() {
        let defaults = prefs(&kiln_protocol::server_config::default_server_settings());
        assert!(!defaults.auto_resume && !defaults.snooze);
        let on = prefs(&json!({"autoResumeLimitedThreads": true, "snoozeLimitedThreads": true}));
        assert!(on.auto_resume && on.snooze);
    }
}
