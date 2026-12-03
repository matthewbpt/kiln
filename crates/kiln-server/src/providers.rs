//! Provider instances: which agents this server can run, their models, and how they appear in
//! the server config snapshot (`providers`).
//!
//! `ProviderSetup::Detect` enables Claude, Codex and Antigravity when their binaries are on
//! `PATH` (or named in `<home>/settings.json` under `providers.<driver>.binaryPath`, and
//! switched off with `providers.<driver>.enabled: false`). Tests pass `Explicit` specs.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use kiln_providers::models::{
    ProviderModel, ProviderProbe, ProviderSkill, ProviderSlashCommand, UsageProbe,
    UsageUnavailableReason,
};
use kiln_providers::provider::{InstanceConfig, ProviderDriver, ProviderInstance, driver_kind};
use serde_json::{Value, json};

/// One configured provider instance.
#[derive(Clone)]
pub struct ProviderInstanceSpec {
    pub instance_id: String,
    pub driver: String,
    pub display_name: String,
    pub instance: Arc<dyn ProviderInstance>,
    /// Shown until (or instead of) the provider's own model list.
    pub models: Vec<ProviderModel>,
    pub version: Option<String>,
}

impl std::fmt::Debug for ProviderInstanceSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProviderInstanceSpec")
            .field("instance_id", &self.instance_id)
            .field("driver", &self.driver)
            .finish()
    }
}

#[derive(Clone, Debug, Default)]
pub enum ProviderSetup {
    /// Look for the known binaries.
    #[default]
    Detect,
    Explicit(Vec<ProviderInstanceSpec>),
}

/// What an instance's composer completes: its slash commands and skills.
type ComposerCatalog = (Vec<ProviderSlashCommand>, Vec<ProviderSkill>);

/// `ServerProviderUsageLimits`: windows kept as wire values, in `makeUsageLimits` order.
#[derive(Clone, Debug, Default, PartialEq)]
struct UsageLimits {
    checked_at: String,
    windows: Vec<Value>,
    zero_spend_cap: bool,
    /// `{reason, message?}` when the account has no windows to show.
    unavailable: Option<Value>,
}

impl UsageLimits {
    fn to_value(&self) -> Value {
        let mut wire = json!({"checkedAt": self.checked_at, "windows": self.windows});
        if self.zero_spend_cap {
            wire["zeroSpendCap"] = json!(true);
        }
        if let Some(unavailable) = &self.unavailable {
            wire["unavailable"] = unavailable.clone();
        }
        wire
    }

    /// `makeUsageLimits`: session, weekly, monthly, other; then by id.
    fn sort(&mut self) {
        let order = |window: &Value| match window["kind"].as_str() {
            Some("session") => 0,
            Some("weekly") => 1,
            Some("monthly") => 2,
            _ => 3,
        };
        self.windows.sort_by(|a, b| {
            order(a)
                .cmp(&order(b))
                .then_with(|| a["id"].as_str().cmp(&b["id"].as_str()))
        });
    }
}

pub(crate) struct ProviderRegistry {
    specs: Vec<ProviderInstanceSpec>,
    models: RwLock<HashMap<String, Vec<ProviderModel>>>,
    /// What each instance's composer completes, from its last probe: slash commands and skills.
    composer: RwLock<HashMap<String, ComposerCatalog>>,
    /// What each instance's account allowance looks like (`ServerProvider.usageLimits`).
    usage: RwLock<HashMap<String, UsageLimits>>,
    /// Bumped whenever what `server_providers` reports changes.
    changes: tokio::sync::watch::Sender<u64>,
}

impl ProviderRegistry {
    pub fn new(setup: &ProviderSetup, home: &Path) -> Self {
        let specs = match setup {
            ProviderSetup::Explicit(specs) => specs.clone(),
            ProviderSetup::Detect => detect(home),
        };
        let models = specs
            .iter()
            .map(|spec| (spec.instance_id.clone(), spec.models.clone()))
            .collect();
        ProviderRegistry {
            specs,
            models: RwLock::new(models),
            composer: RwLock::new(HashMap::new()),
            usage: RwLock::new(HashMap::new()),
            changes: tokio::sync::watch::channel(0).0,
        }
    }

    /// Fires when provider statuses (models, usage limits) change.
    pub fn changes(&self) -> tokio::sync::watch::Receiver<u64> {
        self.changes.subscribe()
    }

    /// Merges a provider's streamed usage windows (by id) into what clients see for the
    /// instance (`applyUsageLimitsUpdate`). Repeats of what is already shown change nothing, and
    /// an account known to have no windows stays that way.
    pub fn record_usage(
        &self,
        instance_id: &str,
        windows: &[kiln_providers::events::UsageWindow],
        checked_at: &str,
    ) {
        if windows.is_empty() {
            return;
        }
        {
            let mut usage = self.usage.write().unwrap();
            let previous = usage.get(instance_id);
            if previous.is_some_and(|p| {
                p.unavailable.as_ref().map(|u| &u["reason"]) == Some(&json!("unsupported"))
            }) {
                return;
            }
            let mut next = previous.cloned().unwrap_or_else(|| UsageLimits {
                // A stream that beats the first probe has no baseline to merge into.
                unavailable: Some(json!({"reason": "probeFailed"})),
                ..UsageLimits::default()
            });
            let mut changed = false;
            for window in windows {
                let mut wire = usage_window_json(window);
                let existing = next.windows.iter().position(|w| w["id"] == wire["id"]);
                if let Some(index) = existing {
                    for key in ["resetsAt", "windowDurationMins"] {
                        if wire.get(key).is_none()
                            && let Some(kept) = next.windows[index].get(key)
                        {
                            wire[key] = kept.clone();
                        }
                    }
                    if next.windows[index] == wire {
                        continue;
                    }
                    next.windows[index] = wire;
                } else {
                    next.windows.push(wire);
                }
                changed = true;
            }
            if !changed && previous.is_some() {
                return;
            }
            next.checked_at = checked_at.to_owned();
            next.sort();
            usage.insert(instance_id.to_owned(), next);
        }
        self.changes.send_modify(|revision| *revision += 1);
    }

    /// Takes what a probe read of the account's allowance (`resolveUsageLimitsAfterProbe`): a
    /// reading replaces the windows, an account without windows clears them, and a probe that
    /// failed keeps the last good reading.
    fn apply_usage_probe(&self, instance_id: &str, probe: &UsageProbe, checked_at: &str) {
        let probed = match probe {
            UsageProbe::Windows {
                windows,
                zero_spend_cap,
            } => UsageLimits {
                checked_at: checked_at.to_owned(),
                windows: windows.iter().map(usage_window_json).collect(),
                zero_spend_cap: *zero_spend_cap,
                unavailable: None,
            },
            UsageProbe::Unavailable { reason, message } => {
                let mut unavailable = json!({"reason": match reason {
                    UsageUnavailableReason::Unsupported => "unsupported",
                    UsageUnavailableReason::ProbeFailed => "probeFailed",
                }});
                if let Some(message) = message {
                    unavailable["message"] = json!(message);
                }
                UsageLimits {
                    checked_at: checked_at.to_owned(),
                    unavailable: Some(unavailable),
                    ..UsageLimits::default()
                }
            }
        };
        let mut probed = probed;
        probed.sort();
        let mut usage = self.usage.write().unwrap();
        let keep = usage.get(instance_id).is_some_and(|published| {
            published.unavailable.is_none()
                && probed.unavailable.as_ref().map(|u| &u["reason"]) == Some(&json!("probeFailed"))
        });
        if keep || usage.get(instance_id) == Some(&probed) {
            return;
        }
        usage.insert(instance_id.to_owned(), probed);
        drop(usage);
        self.changes.send_modify(|revision| *revision += 1);
    }

    pub fn get(&self, instance_id: &str) -> Option<&ProviderInstanceSpec> {
        self.specs.iter().find(|s| s.instance_id == instance_id)
    }

    pub fn specs(&self) -> &[ProviderInstanceSpec] {
        &self.specs
    }

    pub fn models(&self, instance_id: &str) -> Vec<ProviderModel> {
        self.models
            .read()
            .unwrap()
            .get(instance_id)
            .cloned()
            .unwrap_or_default()
    }

    /// The provider's first model, when a client names none.
    pub fn default_model(&self, instance_id: &str) -> Option<String> {
        let models = self.models(instance_id);
        models
            .iter()
            .find(|m| m.is_default == Some(true))
            .or(models.first())
            .map(|m| m.slug.clone())
    }

    /// Asks each provider what it offers (models, slash commands, skills) and keeps what answers.
    pub async fn probe_models(&self, cwd: PathBuf) {
        let mut changed = false;
        for spec in &self.specs {
            match spec.instance.probe(cwd.clone()).await {
                Ok(probe) => {
                    if !probe.models.is_empty() {
                        let mut models = self.models.write().unwrap();
                        if models.get(&spec.instance_id) != Some(&probe.models) {
                            models.insert(spec.instance_id.clone(), probe.models);
                            changed = true;
                        }
                    }
                    if let Some(usage) = &probe.usage {
                        self.apply_usage_probe(
                            &spec.instance_id,
                            usage,
                            &kiln_protocol::time::Timestamp::from(chrono::Utc::now()).to_string(),
                        );
                    }
                    let found = (probe.slash_commands, probe.skills);
                    let mut composer = self.composer.write().unwrap();
                    if composer.get(&spec.instance_id) != Some(&found) {
                        composer.insert(spec.instance_id.clone(), found);
                        changed = true;
                    }
                }
                Err(error) => {
                    tracing::warn!(instance = %spec.instance_id, %error, "provider probe failed")
                }
            }
        }
        if changed {
            self.changes.send_modify(|revision| *revision += 1);
        }
    }

    /// Re-reads each account's allowance and nothing else (`refreshProviders` with `limitsOnly`).
    pub async fn probe_usage(&self, cwd: PathBuf) {
        for spec in &self.specs {
            match spec.instance.probe(cwd.clone()).await {
                Ok(ProviderProbe {
                    usage: Some(usage), ..
                }) => self.apply_usage_probe(
                    &spec.instance_id,
                    &usage,
                    &kiln_protocol::time::Timestamp::from(chrono::Utc::now()).to_string(),
                ),
                Ok(_) => {}
                Err(error) => {
                    tracing::warn!(instance = %spec.instance_id, %error, "usage probe failed")
                }
            }
        }
    }

    /// `ServerProvider` entries for the config snapshot.
    pub fn server_providers(&self, home: &Path, checked_at: &str) -> Vec<Value> {
        self.specs
            .iter()
            .map(|spec| {
                let capabilities = spec.instance.adapter().capabilities().clone();
                let (slash_commands, skills) = self
                    .composer
                    .read()
                    .unwrap()
                    .get(&spec.instance_id)
                    .map(|(commands, skills)| (json!(commands), json!(skills)))
                    .unwrap_or_else(|| (json!([]), json!([])));
                let mut provider = json!({
                    "instanceId": spec.instance_id,
                    "driver": spec.driver,
                    "displayName": spec.display_name,
                    "enabled": true,
                    "installed": true,
                    "version": spec.version,
                    "status": "ready",
                    "auth": {"status": "unknown"},
                    "checkedAt": checked_at,
                    "supportedRuntimeModes": ["approval-required", "auto-accept-edits", "auto", "full-access"],
                    "showInteractionModeToggle": true,
                    "supportsConversationRollback": capabilities.threads.can_rollback_thread,
                    "runtimePaths": {"homePath": home.display().to_string(), "shadowHomePath": null},
                    "models": self.models(&spec.instance_id).iter()
                        .map(|m| serde_json::to_value(m).unwrap_or(Value::Null))
                        .collect::<Vec<_>>(),
                    "slashCommands": slash_commands,
                    "skills": skills,
                });
                if let Some(usage) = self.usage.read().unwrap().get(&spec.instance_id) {
                    provider["usageLimits"] = usage.to_value();
                }
                provider
            })
            .collect()
    }
}

/// `/usage-limits` (`USAGE_LIMITS_COMMAND`): offered, for clients that opt in, by each available
/// provider that has limits to show (`withUsageLimitsCommands`).
pub(crate) fn with_usage_limits_command(providers: &mut [Value]) {
    let command =
        json!({"name": "usage-limits", "description": "Show this provider's usage limits"});
    let has_limits = |provider: &Value| {
        provider["enabled"] == true
            && provider["installed"] == true
            && provider["status"] == "ready"
            && !provider["usageLimits"].is_null()
    };
    let drivers: Vec<Value> = providers
        .iter()
        .filter(|provider| has_limits(provider))
        .map(|provider| provider["driver"].clone())
        .collect();
    for provider in providers {
        if !drivers.contains(&provider["driver"]) {
            continue;
        }
        let mut commands: Vec<Value> = provider["slashCommands"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter(|existing| existing["name"] != "usage-limits")
            .collect();
        commands.push(command.clone());
        provider["slashCommands"] = Value::Array(commands);
    }
}

/// `ServerProviderUsageWindow`: the reset as an ISO time.
fn usage_window_json(window: &kiln_providers::events::UsageWindow) -> Value {
    use kiln_providers::events::UsageWindowKind;
    let mut wire = json!({
        "id": window.id,
        "kind": match window.kind {
            UsageWindowKind::Session => "session",
            UsageWindowKind::Weekly => "weekly",
            UsageWindowKind::Monthly => "monthly",
            UsageWindowKind::Other => "other",
        },
        "label": window.label,
        "usedPercent": window.used_percent,
    });
    if let Some(reset) = window
        .resets_at_epoch_secs
        .and_then(|secs| chrono::DateTime::from_timestamp(secs, 0))
    {
        wire["resetsAt"] = json!(kiln_protocol::time::Timestamp::from(reset).to_string());
    }
    if let Some(minutes) = window.window_duration_mins {
        wire["windowDurationMins"] = json!(minutes);
    }
    wire
}

fn model(slug: &str, name: &str, default: bool) -> ProviderModel {
    ProviderModel {
        slug: slug.into(),
        name: name.into(),
        short_name: None,
        is_custom: false,
        is_default: default.then_some(true),
        capabilities: None,
    }
}

fn which(binary: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(binary))
        .find(|candidate| candidate.is_file())
}

struct Known {
    driver: &'static str,
    binary: &'static str,
    display_name: &'static str,
    models: Vec<ProviderModel>,
}

fn known() -> Vec<Known> {
    vec![
        Known {
            driver: driver_kind::CLAUDE_AGENT,
            binary: "claude",
            display_name: "Claude",
            models: vec![
                model("claude-sonnet-5-5", "Claude Sonnet 5.5", true),
                model("claude-opus-5-5", "Claude Opus 5.5", false),
                model("claude-haiku-5-5", "Claude Haiku 5.5", false),
            ],
        },
        Known {
            driver: driver_kind::CODEX,
            binary: "codex",
            display_name: "Codex",
            models: vec![model("gpt-5.4", "GPT-5.4", true)],
        },
        Known {
            driver: driver_kind::ANTIGRAVITY,
            binary: "agy",
            display_name: "Antigravity",
            models: Vec::new(),
        },
    ]
}

fn detect(home: &Path) -> Vec<ProviderInstanceSpec> {
    let settings: Value = std::fs::read(home.join("settings.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or(Value::Null);
    let mut specs = Vec::new();
    for known in known() {
        let configured = &settings["providers"][known.driver];
        if configured["enabled"] == json!(false) {
            continue;
        }
        let binary = configured["binaryPath"]
            .as_str()
            .map(PathBuf::from)
            .or_else(|| which(known.binary));
        let Some(binary) = binary else {
            tracing::info!(
                driver = known.driver,
                "provider not found: no {} on PATH",
                known.binary
            );
            continue;
        };
        tracing::info!(driver = known.driver, binary = %binary.display(), "provider found");
        let driver: Arc<dyn ProviderDriver> = match known.driver {
            driver_kind::CLAUDE_AGENT => Arc::new(kiln_providers::claude::ClaudeDriver),
            driver_kind::CODEX => Arc::new(kiln_providers::codex::CodexDriver),
            _ => Arc::new(kiln_providers::antigravity::AntigravityDriver),
        };
        let config = InstanceConfig {
            instance_id: known.driver.to_owned(),
            binary_path: Some(binary),
            env: Vec::new(),
        };
        // Creating an instance only builds its adapter; nothing is spawned.
        let Ok(instance) = futures::executor::block_on(driver.create(config)) else {
            continue;
        };
        specs.push(ProviderInstanceSpec {
            instance_id: known.driver.to_owned(),
            driver: known.driver.to_owned(),
            display_name: known.display_name.to_owned(),
            instance,
            models: known.models,
            version: None,
        });
    }
    specs
}

#[cfg(test)]
mod tests {
    use super::*;
    use kiln_providers::events::{UsageWindow, UsageWindowKind};

    fn window(id: &str, kind: UsageWindowKind, used: f64, reset: Option<i64>) -> UsageWindow {
        UsageWindow {
            id: id.into(),
            kind,
            label: id.into(),
            used_percent: used,
            resets_at_epoch_secs: reset,
            window_duration_mins: reset.map(|_| 300),
        }
    }

    fn registry() -> ProviderRegistry {
        ProviderRegistry::new(&ProviderSetup::Explicit(Vec::new()), Path::new("/home"))
    }

    fn limits(registry: &ProviderRegistry) -> Value {
        registry.usage.read().unwrap()["i"].to_value()
    }

    #[test]
    fn a_probe_replaces_the_windows_and_sorts_them_by_kind_then_id() {
        let registry = registry();
        registry.apply_usage_probe(
            "i",
            &UsageProbe::Windows {
                windows: vec![
                    window("monthly_spend", UsageWindowKind::Monthly, 3.0, None),
                    window(
                        "seven_day",
                        UsageWindowKind::Weekly,
                        10.0,
                        Some(1_796_799_600),
                    ),
                    window(
                        "five_hour",
                        UsageWindowKind::Session,
                        71.0,
                        Some(1_796_212_800),
                    ),
                ],
                zero_spend_cap: false,
            },
            "2026-12-02T08:00:00.000Z",
        );
        let ids: Vec<_> = limits(&registry)["windows"]
            .as_array()
            .unwrap()
            .iter()
            .map(|w| w["id"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(ids, ["five_hour", "seven_day", "monthly_spend"]);
        assert_eq!(
            limits(&registry)["windows"][0]["resetsAt"],
            "2026-12-02T12:00:00.000Z"
        );
        assert_eq!(limits(&registry)["checkedAt"], "2026-12-02T08:00:00.000Z");
    }

    #[test]
    fn a_stream_update_merges_by_id_and_keeps_the_reset_it_does_not_repeat() {
        let registry = registry();
        registry.apply_usage_probe(
            "i",
            &UsageProbe::Windows {
                windows: vec![window(
                    "five_hour",
                    UsageWindowKind::Session,
                    71.0,
                    Some(1_796_212_800),
                )],
                zero_spend_cap: false,
            },
            "2026-12-02T08:00:00.000Z",
        );
        registry.record_usage(
            "i",
            &[window("five_hour", UsageWindowKind::Session, 80.0, None)],
            "2026-12-02T09:00:00.000Z",
        );
        let shown = limits(&registry);
        assert_eq!(shown["windows"][0]["usedPercent"], 80.0);
        assert_eq!(shown["windows"][0]["resetsAt"], "2026-12-02T12:00:00.000Z");
        assert_eq!(shown["checkedAt"], "2026-12-02T09:00:00.000Z");
        // The same reading again is not news: the revision and the time stay.
        let before = *registry.changes().borrow();
        registry.record_usage(
            "i",
            &[window("five_hour", UsageWindowKind::Session, 80.0, None)],
            "2026-12-02T10:00:00.000Z",
        );
        assert_eq!(*registry.changes().borrow(), before);
        assert_eq!(limits(&registry)["checkedAt"], "2026-12-02T09:00:00.000Z");
    }

    #[test]
    fn an_account_without_windows_ignores_streamed_ones() {
        let registry = registry();
        registry.apply_usage_probe(
            "i",
            &UsageProbe::Unavailable {
                reason: UsageUnavailableReason::Unsupported,
                message: None,
            },
            "2026-12-02T08:00:00.000Z",
        );
        registry.record_usage(
            "i",
            &[window("five_hour", UsageWindowKind::Session, 80.0, None)],
            "2026-12-02T09:00:00.000Z",
        );
        assert_eq!(
            limits(&registry),
            json!({"checkedAt": "2026-12-02T08:00:00.000Z", "windows": [],
                   "unavailable": {"reason": "unsupported"}})
        );
    }

    #[test]
    fn a_failed_probe_keeps_the_last_good_reading() {
        let registry = registry();
        registry.apply_usage_probe(
            "i",
            &UsageProbe::Windows {
                windows: vec![window("five_hour", UsageWindowKind::Session, 71.0, None)],
                zero_spend_cap: false,
            },
            "2026-12-02T08:00:00.000Z",
        );
        registry.apply_usage_probe(
            "i",
            &UsageProbe::Unavailable {
                reason: UsageUnavailableReason::ProbeFailed,
                message: Some("timed out".into()),
            },
            "2026-12-02T09:00:00.000Z",
        );
        assert_eq!(limits(&registry)["windows"][0]["usedPercent"], 71.0);
        assert_eq!(limits(&registry)["checkedAt"], "2026-12-02T08:00:00.000Z");
    }

    #[test]
    fn a_stream_before_any_probe_is_flagged_as_unprobed() {
        let registry = registry();
        registry.record_usage(
            "i",
            &[window("five_hour", UsageWindowKind::Session, 80.0, None)],
            "2026-12-02T09:00:00.000Z",
        );
        assert_eq!(
            limits(&registry)["unavailable"],
            json!({"reason": "probeFailed"})
        );
        assert_eq!(limits(&registry)["windows"][0]["id"], "five_hour");
    }

    #[test]
    fn the_usage_limits_command_goes_to_providers_of_a_driver_that_shows_limits() {
        let provider = |id: &str, driver: &str, limits: Value| {
            json!({"instanceId": id, "driver": driver, "enabled": true, "installed": true,
                   "status": "ready", "usageLimits": limits,
                   "slashCommands": [{"name": "compact"}]})
        };
        let mut providers = vec![
            provider(
                "claudeAgent",
                "claudeAgent",
                json!({"checkedAt": "t", "windows": []}),
            ),
            provider("codex", "codex", Value::Null),
        ];
        with_usage_limits_command(&mut providers);
        assert_eq!(
            providers[0]["slashCommands"],
            json!([{"name": "compact"},
                   {"name": "usage-limits", "description": "Show this provider's usage limits"}])
        );
        assert_eq!(providers[1]["slashCommands"], json!([{"name": "compact"}]));
    }
}
