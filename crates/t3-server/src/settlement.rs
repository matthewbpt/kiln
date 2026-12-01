//! Automatic settlement: threads nobody touched for `sidebarAutoSettleAfterDays` days move to
//! Settled by themselves, as T3's `ThreadSettlementService` does. What counts as untouched is
//! [`t3_domain::auto_settlement_at`]; this module runs it on a timer and dispatches
//! `thread.auto-settle`, which the decider refuses if the thread changed in the meantime.

use std::path::Path;
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde_json::Value;
use t3_protocol::orchestration::Command;
use tokio::sync::watch;

use crate::orchestrator::Orchestrator;

/// How often the sweep looks (T3 sweeps every minute).
const SWEEP_INTERVAL: Duration = Duration::from_secs(60);
const MIN_DAYS: u64 = 1;
const MAX_DAYS: u64 = 90;

/// `sidebarAutoSettleAfterDays`: T3's default, unless `<home>/settings.json` says otherwise
/// (a number of days, or `null` for never).
pub fn configured_days(home: &Path) -> Option<u32> {
    let default = t3_protocol::server_config::default_server_settings();
    let mut days = default["sidebarAutoSettleAfterDays"].clone();
    if let Some(value) = std::fs::read_to_string(home.join("settings.json"))
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|settings| settings.get("sidebarAutoSettleAfterDays").cloned())
    {
        days = value;
    }
    days.as_u64()
        .map(|days| days.clamp(MIN_DAYS, MAX_DAYS) as u32)
}

/// Settles every thread that has been idle for `after_days` days at `now`; returns how many.
pub async fn settle_idle_threads(
    orchestrator: &Orchestrator,
    now: DateTime<Utc>,
    after_days: Option<u32>,
) -> usize {
    if after_days.is_none() {
        return 0;
    }
    let snapshot = match orchestrator.blocking(|store| store.shell_snapshot()).await {
        Ok(snapshot) => snapshot,
        Err(error) => {
            tracing::warn!(%error, "automatic settlement could not read the threads");
            return 0;
        }
    };
    let mut settled = 0;
    for thread in &snapshot.threads {
        let Some(settled_at) = t3_domain::auto_settlement_at(thread, now, after_days) else {
            continue;
        };
        let command = Command::ThreadAutoSettle {
            command_id: format!("server:auto-settle:{}:{}", thread.id, uuid::Uuid::new_v4()).into(),
            thread_id: thread.id.clone(),
            snapshot_at: thread.updated_at,
            settled_at: Some(settled_at),
        };
        match orchestrator.dispatch(command).await {
            Ok(_) => settled += 1,
            // The thread changed or is busy since the sweep read it: a later sweep decides again.
            Err(error) => {
                tracing::debug!(thread = %thread.id, %error, "automatic settlement skipped")
            }
        }
    }
    settled
}

/// Sweeps once at startup and then every minute, until the server stops.
pub fn spawn(
    orchestrator: Orchestrator,
    after_days: Option<u32>,
    mut shutdown: watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            settle_idle_threads(&orchestrator, Utc::now(), after_days).await;
            tokio::select! {
                _ = tokio::time::sleep(SWEEP_INTERVAL) => {}
                _ = shutdown.wait_for(|stop| *stop) => return,
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::configured_days;

    #[test]
    fn the_setting_defaults_to_a_week_and_follows_the_settings_file() {
        let home = tempfile::tempdir().unwrap();
        assert_eq!(configured_days(home.path()), Some(7));
        let write = |text: &str| std::fs::write(home.path().join("settings.json"), text).unwrap();
        write(r#"{"sidebarAutoSettleAfterDays": 3}"#);
        assert_eq!(configured_days(home.path()), Some(3));
        write(r#"{"sidebarAutoSettleAfterDays": null}"#);
        assert_eq!(configured_days(home.path()), None, "null turns it off");
        write(r#"{"sidebarAutoSettleAfterDays": 500}"#);
        assert_eq!(
            configured_days(home.path()),
            Some(90),
            "kept within T3's bounds"
        );
        write("{not json");
        assert_eq!(configured_days(home.path()), Some(7));
    }
}
