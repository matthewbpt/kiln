//! Automatic settlement: threads nobody touched for `sidebarAutoSettleAfterDays` days move to
//! Settled by themselves, as T3's `ThreadSettlementService` does. What counts as untouched is
//! [`kiln_domain::auto_settlement_at`]; this module runs it on a timer and dispatches
//! `thread.auto-settle`, which the decider refuses if the thread changed in the meantime.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::{DateTime, Utc};
use kiln_domain::AutoSettleRules;
use kiln_protocol::orchestration::Command;
use serde_json::Value;
use tokio::sync::watch;

use crate::orchestrator::Orchestrator;

/// How often the sweep looks (T3 sweeps every minute).
const SWEEP_INTERVAL: Duration = Duration::from_secs(60);
const MIN_DAYS: u64 = 1;
const MAX_DAYS: u64 = 90;

fn clamp_days(days: &Value) -> Option<u32> {
    days.as_u64()
        .map(|days| days.clamp(MIN_DAYS, MAX_DAYS) as u32)
}

fn read_settings_file(home: &Path) -> Option<Value> {
    std::fs::read_to_string(home.join("settings.json"))
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
}

/// `sidebarAutoSettleAfterDays`: T3's default, unless `<home>/settings.json` says otherwise
/// (a number of days, or `null` for never).
pub fn configured_days(home: &Path) -> Option<u32> {
    SettleSettings::load(home).after_days
}

/// What one project overrides of the settlement settings (`projectSettingsOverrides[id]`); a
/// missing key inherits.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Override {
    after_days: Option<Option<u32>>,
    on_merge: Option<bool>,
    keep_pull_requests: Option<bool>,
}

/// The settings that decide when threads settle by themselves: T3's
/// `sidebarAutoSettleAfterDays`, `sidebarAutoSettleOnMerge` and
/// `sidebarAutoSettleKeepPullRequests`, each overridable per project.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SettleSettings {
    pub after_days: Option<u32>,
    pub on_merge: bool,
    pub keep_pull_requests: bool,
    overrides: HashMap<String, Override>,
}

impl From<Option<u32>> for SettleSettings {
    fn from(after_days: Option<u32>) -> Self {
        SettleSettings {
            after_days,
            ..SettleSettings::defaults()
        }
    }
}

impl SettleSettings {
    fn defaults() -> Self {
        let default = kiln_protocol::server_config::default_server_settings();
        SettleSettings {
            after_days: clamp_days(&default["sidebarAutoSettleAfterDays"]),
            on_merge: default["sidebarAutoSettleOnMerge"]
                .as_bool()
                .unwrap_or(true),
            keep_pull_requests: default["sidebarAutoSettleKeepPullRequests"]
                .as_bool()
                .unwrap_or(false),
            overrides: HashMap::new(),
        }
    }

    /// The defaults, as `<home>/settings.json` changes them.
    pub fn load(home: &Path) -> Self {
        let mut settings = Self::defaults();
        let Some(file) = read_settings_file(home) else {
            return settings;
        };
        if let Some(days) = file.get("sidebarAutoSettleAfterDays") {
            settings.after_days = clamp_days(days);
        }
        if let Some(on_merge) = file
            .get("sidebarAutoSettleOnMerge")
            .and_then(Value::as_bool)
        {
            settings.on_merge = on_merge;
        }
        if let Some(keep) = file
            .get("sidebarAutoSettleKeepPullRequests")
            .and_then(Value::as_bool)
        {
            settings.keep_pull_requests = keep;
        }
        if let Some(overrides) = file
            .get("projectSettingsOverrides")
            .and_then(Value::as_object)
        {
            for (project, entry) in overrides {
                settings.overrides.insert(
                    project.clone(),
                    Override {
                        after_days: entry.get("sidebarAutoSettleAfterDays").map(clamp_days),
                        on_merge: entry
                            .get("sidebarAutoSettleOnMerge")
                            .and_then(Value::as_bool),
                        keep_pull_requests: entry
                            .get("sidebarAutoSettleKeepPullRequests")
                            .and_then(Value::as_bool),
                    },
                );
            }
        }
        settings
    }

    /// The rules for a thread of `project`.
    pub fn rules_for(&self, project: &str) -> AutoSettleRules {
        let over = self.overrides.get(project).copied().unwrap_or_default();
        AutoSettleRules {
            after_days: over.after_days.unwrap_or(self.after_days),
            on_merge: over.on_merge.unwrap_or(self.on_merge),
            keep_pull_requests: over.keep_pull_requests.unwrap_or(self.keep_pull_requests),
        }
    }

    /// Whether anything can settle a thread by itself.
    fn is_on(&self) -> bool {
        self.after_days.is_some()
            || self.on_merge
            || self.overrides.values().any(|o| {
                o.on_merge == Some(true) || o.after_days.is_some_and(|days| days.is_some())
            })
    }
}

/// Settles every thread that its project's rules say should settle at `now`; returns how many.
/// A bare `Option<u32>` is `sidebarAutoSettleAfterDays` with T3's defaults for the rest.
pub async fn settle_idle_threads(
    orchestrator: &Orchestrator,
    now: DateTime<Utc>,
    settings: impl Into<SettleSettings>,
) -> usize {
    let settings = settings.into();
    if !settings.is_on() {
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
        let rules = settings.rules_for(thread.project_id.as_str());
        let Some(settled_at) = kiln_domain::auto_settlement_at(thread, now, rules) else {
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
    home: PathBuf,
    mut shutdown: watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            // Read every time, so a settings change applies without a restart.
            settle_idle_threads(&orchestrator, Utc::now(), SettleSettings::load(&home)).await;
            tokio::select! {
                _ = tokio::time::sleep(SWEEP_INTERVAL) => {}
                _ = shutdown.wait_for(|stop| *stop) => return,
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::{AutoSettleRules, SettleSettings, configured_days};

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

    #[test]
    fn pull_request_settings_default_to_t3s_and_projects_override_them() {
        let home = tempfile::tempdir().unwrap();
        let write = |text: &str| std::fs::write(home.path().join("settings.json"), text).unwrap();
        let defaults = SettleSettings::load(home.path());
        assert!(defaults.on_merge, "settle on merge is on by default");
        assert!(!defaults.keep_pull_requests);
        write(
            r#"{"sidebarAutoSettleOnMerge": false, "sidebarAutoSettleKeepPullRequests": true,
                "projectSettingsOverrides": {
                  "p1": {"sidebarAutoSettleOnMerge": true, "sidebarAutoSettleAfterDays": null},
                  "p2": {"sidebarAutoSettleAfterDays": 2}
                }}"#,
        );
        let settings = SettleSettings::load(home.path());
        let rules = |project: &str| settings.rules_for(project);
        assert_eq!(
            rules("other"),
            AutoSettleRules {
                after_days: Some(7),
                on_merge: false,
                keep_pull_requests: true
            }
        );
        assert_eq!(
            rules("p1"),
            AutoSettleRules {
                after_days: None,
                on_merge: true,
                keep_pull_requests: true
            },
            "null days overrides to never"
        );
        assert_eq!(rules("p2").after_days, Some(2));
        assert!(!rules("p2").on_merge, "unnamed keys inherit");
    }
}
