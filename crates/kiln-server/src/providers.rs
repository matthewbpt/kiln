//! Provider instances: which agents this server can run, their models, and how they appear in
//! the server config snapshot (`providers`).
//!
//! The instances come from the settings (`providerInstances`, see [`crate::provider_settings`]):
//! each driver's default instance, plus any extra ones (a second Claude with its own config dir,
//! …). [`ProviderRegistry::reconfigure`] re-reads them whenever the settings change: an instance
//! whose binary, environment or arguments changed gets a new adapter, which new sessions use;
//! sessions already running keep the one they were opened with. Disabled instances and ones
//! whose binary is missing are reported (`enabled: false` / `installed: false`) but run nothing.
//!
//! `ProviderSetup::Detect` uses the real drivers (binaries looked up on `PATH`), `Drivers` the
//! given ones (tests pass fakes), and `Explicit` a fixed list that ignores the settings.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use kiln_providers::models::{
    ProviderModel, ProviderSkill, ProviderSlashCommand, UsageProbe, UsageUnavailableReason,
};
use kiln_providers::process::Supervisor;
use kiln_providers::provider::{InstanceConfig, ProviderDriver, ProviderInstance, driver_kind};
use serde_json::{Value, json};

use crate::provider_settings::{self, ResolvedInstance};

mod installation;
pub(crate) mod maintenance;
pub use installation::ReleaseSources;
use installation::{Context, Installation};
use maintenance::Maintenance;
mod workspace_skills;
use workspace_skills::WorkspaceSkills;

/// An instance's id, driver and own environment variables.
pub type InstanceEnv = (String, String, Vec<(String, String)>);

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

/// A title model and the process configuration of the account that will run it.
#[derive(Clone)]
pub(crate) struct TextGenerationCandidate {
    pub selection: Value,
    pub(crate) driver: String,
    pub(crate) config: Option<InstanceConfig>,
    pub(crate) models: Vec<ProviderModel>,
    pub(crate) version: Option<String>,
}

const TEXT_DRIVERS: [(&str, &str); 3] = [
    ("codex", "gpt-6-luna"),
    ("claudeAgent", "claude-haiku-5-5"),
    ("antigravity", "antigravity-default"),
];

/// A driver this server can run instances of.
#[derive(Clone)]
pub struct DriverSpec {
    pub driver: Arc<dyn ProviderDriver>,
    pub display_name: String,
    /// The binary an instance runs when its settings name none.
    pub default_binary: String,
    /// Shown until the provider reports its own.
    pub models: Vec<ProviderModel>,
    /// Look the binary up (on `PATH`, or at its path) and ask its `--version`. Off for fakes,
    /// which are always installed.
    pub locate: bool,
}

impl std::fmt::Debug for DriverSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DriverSpec")
            .field("driver", &self.driver.kind())
            .finish()
    }
}

#[derive(Clone, Debug, Default)]
pub enum ProviderSetup {
    /// The real drivers, configured by the settings.
    #[default]
    Detect,
    /// These drivers, configured by the settings.
    Drivers(Vec<DriverSpec>),
    /// These instances, whatever the settings say.
    Explicit(Vec<ProviderInstanceSpec>),
}

/// What an instance's composer completes: its slash commands and skills.
type ComposerCatalog = (Vec<ProviderSlashCommand>, Vec<ProviderSkill>);

/// One instance as the registry holds it.
#[derive(Clone)]
struct Entry {
    instance_id: String,
    driver: String,
    display_name: String,
    accent_color: Option<String>,
    enabled: bool,
    /// What the adapter was made with (`None` for `Explicit` instances).
    config: Option<InstanceConfig>,
    /// `None` when the binary was not found.
    spec: Option<ProviderInstanceSpec>,
    custom_models: Vec<(String, Option<String>)>,
    /// From the last `--version` check: the version, and why the binary did not run.
    version: Option<String>,
    failure: Option<String>,
    /// The binary the settings or the driver name, for messages.
    binary: String,
    /// Who can update the executable, from the last check of it.
    installation: Option<Installation>,
    ownership_checked: bool,
    maintenance_id: Option<String>,
}

impl Entry {
    fn usable(&self) -> Option<&ProviderInstanceSpec> {
        self.spec.as_ref().filter(|_| self.enabled)
    }
}

/// Why an instance cannot start new work.
#[derive(Debug, Clone, PartialEq)]
pub enum Unavailable {
    Unknown,
    Disabled,
}

impl Unavailable {
    pub fn message(&self, instance_id: &str) -> String {
        match self {
            Unavailable::Unknown => format!("Provider instance {instance_id} is not available."),
            Unavailable::Disabled => format!("Provider instance {instance_id} is disabled."),
        }
    }
}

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

    fn exhausted_for(
        &self,
        driver: &str,
        model: &str,
        now: kiln_protocol::time::Timestamp,
    ) -> bool {
        let codex_plan = driver == "codex"
            && self
                .windows
                .iter()
                .any(|window| matches!(window["id"].as_str(), Some("primary" | "secondary")));
        (self.zero_spend_cap && !codex_plan)
            || self.windows.iter().any(|window| {
                window["usedPercent"]
                    .as_f64()
                    .is_some_and(|used| used >= 100.0)
                    && !(codex_plan && window["id"] == "individual")
                    && (driver != "antigravity"
                        || kiln_protocol::usage::antigravity_window_applies(
                            window["id"].as_str().unwrap_or_default(),
                            model,
                        ))
                    && window["modelIds"]
                        .as_array()
                        .is_none_or(|ids| ids.iter().any(|id| id == model))
                    && window["providerIds"].as_array().is_none_or(|ids| {
                        let prefix = model.split('/').next().unwrap_or_default();
                        ids.iter().any(|id| id == prefix)
                    })
                    && window["resetsAt"]
                        .as_str()
                        .and_then(|reset| reset.parse::<kiln_protocol::time::Timestamp>().ok())
                        .is_none_or(|reset| reset > now)
            })
    }

    /// `makeUsageLimits`: session, weekly, monthly, other; then by id.
    fn sort(&mut self, antigravity: bool) {
        let order = |window: &Value| match window["kind"].as_str() {
            Some("session") => 0,
            Some("weekly") => 1,
            Some("monthly") => 2,
            _ => 3,
        };
        self.windows.sort_by(|a, b| {
            let group = |window: &Value| {
                let id = window["id"].as_str().unwrap_or_default();
                let prefix = id
                    .rsplit_once('-')
                    .filter(|(prefix, suffix)| !prefix.is_empty() && !suffix.is_empty())
                    .map_or(String::new(), |(prefix, _)| prefix.to_lowercase());
                let label = window["label"]
                    .as_str()
                    .unwrap_or_default()
                    .split_once(" · ")
                    .map_or(String::new(), |(group, _)| group.trim().to_lowercase());
                let rank = if prefix == "gemini"
                    || prefix.starts_with("gemini-")
                    || label.starts_with("gemini")
                {
                    0
                } else if prefix == "3p"
                    || prefix.starts_with("3p-")
                    || label.contains("claude")
                    || label.contains("gpt")
                {
                    1
                } else {
                    2
                };
                let key = if label.is_empty() || label == "antigravity" {
                    if prefix.is_empty() {
                        id.to_lowercase()
                    } else {
                        prefix
                    }
                } else {
                    label
                };
                (rank, key)
            };
            let grouped = if antigravity {
                group(a).cmp(&group(b))
            } else {
                std::cmp::Ordering::Equal
            };
            grouped
                .then_with(|| order(a).cmp(&order(b)))
                .then_with(|| a["id"].as_str().cmp(&b["id"].as_str()))
        });
    }
}

pub(crate) struct ProviderRegistry {
    home: PathBuf,
    /// `None` for `Explicit` setups, whose instances never change.
    drivers: Option<Vec<DriverSpec>>,
    entries: RwLock<Vec<Entry>>,
    models: RwLock<HashMap<String, Vec<ProviderModel>>>,
    /// What each instance's composer completes, from its last probe: slash commands and skills.
    composer: RwLock<HashMap<String, ComposerCatalog>>,
    /// The skills each instance offers in the folders clients asked about.
    workspace_skills: WorkspaceSkills,
    /// What each instance's account allowance looks like (`ServerProvider.usageLimits`).
    usage: RwLock<HashMap<String, UsageLimits>>,
    /// Each instance's sign-in, from its last probe (`ServerProvider.auth`).
    auth: RwLock<HashMap<String, Value>>,
    /// Bumped whenever what `server_providers` reports changes.
    changes: tokio::sync::watch::Sender<u64>,
    /// What every process of every instance runs under.
    processes: Supervisor,
    maintenance: Maintenance,
    probe_gate: tokio::sync::Mutex<()>,
}

impl ProviderRegistry {
    pub fn new(setup: &ProviderSetup, home: &Path) -> Self {
        let (drivers, entries) = match setup {
            ProviderSetup::Explicit(specs) => (
                None,
                specs
                    .iter()
                    .map(|spec| Entry {
                        instance_id: spec.instance_id.clone(),
                        driver: spec.driver.clone(),
                        display_name: spec.display_name.clone(),
                        accent_color: None,
                        enabled: true,
                        config: None,
                        spec: Some(spec.clone()),
                        custom_models: Vec::new(),
                        version: spec.version.clone(),
                        failure: None,
                        binary: String::new(),
                        installation: None,
                        ownership_checked: false,
                        maintenance_id: None,
                    })
                    .collect(),
            ),
            ProviderSetup::Drivers(drivers) => (Some(drivers.clone()), Vec::new()),
            ProviderSetup::Detect => (Some(real_drivers()), Vec::new()),
        };
        let models = entries
            .iter()
            .filter_map(|e| Some((e.instance_id.clone(), e.spec.as_ref()?.models.clone())))
            .collect();
        let registry = ProviderRegistry {
            home: home.to_path_buf(),
            drivers,
            entries: RwLock::new(entries),
            models: RwLock::new(models),
            composer: RwLock::new(HashMap::new()),
            workspace_skills: WorkspaceSkills::default(),
            usage: RwLock::new(HashMap::new()),
            auth: RwLock::new(HashMap::new()),
            processes: Supervisor::persistent(home.join("processes")),
            maintenance: Maintenance::default(),
            probe_gate: tokio::sync::Mutex::new(()),
            changes: tokio::sync::watch::channel(0).0,
        };
        registry.reconfigure();
        registry
    }

    pub(crate) fn set_release_sources(&mut self, sources: ReleaseSources) {
        self.maintenance.sources = sources;
    }

    pub fn processes(&self) -> &Supervisor {
        &self.processes
    }

    fn notify_providers_changed(&self) {
        self.changes.send_modify(|revision| *revision += 1);
    }

    /// Fires when provider statuses (models, usage limits) change.
    pub fn changes(&self) -> tokio::sync::watch::Receiver<u64> {
        self.changes.subscribe()
    }

    /// Whether some client watches the providers (a `subscribeServerConfig` stream holds
    /// [`Self::changes`]). T3 asks its background policy for a client lease instead.
    fn watched(&self) -> bool {
        self.changes.receiver_count() > 0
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
            next.sort(false);
            usage.insert(instance_id.to_owned(), next);
        }
        self.changes.send_modify(|revision| *revision += 1);
    }

    /// Takes what a probe read of the account's allowance (`resolveUsageLimitsAfterProbe`): a
    /// reading replaces the windows, an account without windows clears them, and a probe that
    /// failed keeps the last good reading.
    fn apply_usage_probe(
        &self,
        instance_id: &str,
        driver: &str,
        probe: &UsageProbe,
        checked_at: &str,
    ) {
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
        probed.sort(driver == "antigravity");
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

    fn publish_usage(&self, spec: &ProviderInstanceSpec, probe: &UsageProbe) {
        let entries = self.entries.read().unwrap();
        if is_current(&entries, spec) {
            self.apply_usage_probe(
                &spec.instance_id,
                &spec.driver,
                probe,
                &kiln_protocol::time::Timestamp::from(chrono::Utc::now()).to_string(),
            );
        }
    }

    /// Re-reads the provider instance settings. Instances whose adapter settings (binary,
    /// environment, arguments) are unchanged keep their adapter and what was learnt of them;
    /// the others get a new one, which only new sessions use. Returns whether anything changed.
    pub fn reconfigure(&self) -> bool {
        let Some(drivers) = &self.drivers else {
            return false;
        };
        let kinds: Vec<&str> = drivers.iter().map(|d| d.driver.kind()).collect();
        let resolved = provider_settings::resolve(&self.home, &kinds);
        let previous: HashMap<String, Entry> = self
            .entries
            .read()
            .unwrap()
            .iter()
            .map(|e| (e.instance_id.clone(), e.clone()))
            .collect();
        let mut next = Vec::new();
        for instance in resolved {
            let Some(driver) = drivers.iter().find(|d| d.driver.kind() == instance.driver) else {
                continue;
            };
            next.push(entry_for(
                driver,
                instance.clone(),
                previous.get(&instance.instance_id),
                &self.processes,
            ));
        }
        let changed = {
            let mut entries = self.entries.write().unwrap();
            let changed = !same_entries(&entries, &next);
            let mut models = self.models.write().unwrap();
            for entry in &next {
                let renewed = previous.get(&entry.instance_id).is_none_or(|old| {
                    old.config != entry.config || old.spec.is_some() != entry.spec.is_some()
                });
                if renewed {
                    match &entry.spec {
                        Some(spec) => models.insert(entry.instance_id.clone(), spec.models.clone()),
                        None => models.remove(&entry.instance_id),
                    };
                    self.composer.write().unwrap().remove(&entry.instance_id);
                    self.workspace_skills.forget(&entry.instance_id);
                    self.auth.write().unwrap().remove(&entry.instance_id);
                    self.usage.write().unwrap().remove(&entry.instance_id);
                }
            }
            self.usage.write().unwrap().retain(|id, _| {
                next.iter()
                    .any(|entry| entry.enabled && entry.instance_id == *id)
            });
            *entries = next;
            changed
        };
        if changed {
            self.changes.send_modify(|revision| *revision += 1);
        }
        changed
    }

    /// The instance, if it has an adapter (also when it is disabled: threads already on it
    /// still need its driver and capabilities).
    pub fn get(&self, instance_id: &str) -> Option<ProviderInstanceSpec> {
        self.entries
            .read()
            .unwrap()
            .iter()
            .find(|e| e.instance_id == instance_id)?
            .spec
            .clone()
    }

    /// Every instance new work may start on: its id, driver and implementation.
    pub fn usable_instances(&self) -> Vec<(String, String, Arc<dyn ProviderInstance>)> {
        self.entries
            .read()
            .unwrap()
            .iter()
            .filter_map(|entry| {
                let spec = entry.usable()?;
                Some((
                    entry.instance_id.clone(),
                    spec.driver.clone(),
                    spec.instance.clone(),
                ))
            })
            .collect()
    }

    /// Where Terminal threads are possible now. [`Self::changes`] tells when that changes.
    pub fn terminal_support(&self) -> kiln_protocol::terminal_thread::Support {
        let instances = self.usable_instances();
        crate::environment::terminal_support(instances.iter().map(|(id, driver, instance)| {
            (id.as_str(), driver.as_str(), instance.terminal_threads())
        }))
    }

    /// The instance, if new work may start on it.
    pub fn usable(&self, instance_id: &str) -> Result<ProviderInstanceSpec, Unavailable> {
        let entries = self.entries.read().unwrap();
        let entry = entries
            .iter()
            .find(|e| e.instance_id == instance_id)
            .ok_or(Unavailable::Unknown)?;
        if !entry.enabled {
            return Err(Unavailable::Disabled);
        }
        entry.spec.clone().ok_or(Unavailable::Unknown)
    }

    /// The enabled instances with their driver and own environment, in order (IMP2: where each
    /// keeps its session transcripts).
    pub fn enabled_environments(&self) -> Vec<InstanceEnv> {
        self.entries
            .read()
            .unwrap()
            .iter()
            .filter(|e| e.enabled)
            .map(|e| {
                (
                    e.instance_id.clone(),
                    e.driver.clone(),
                    e.config.as_ref().map(|c| c.env.clone()).unwrap_or_default(),
                )
            })
            .collect()
    }

    pub(crate) fn disabled_instance_ids(&self, driver: &str) -> Vec<String> {
        self.entries
            .read()
            .unwrap()
            .iter()
            .filter(|entry| entry.driver == driver && !entry.enabled)
            .map(|entry| entry.instance_id.clone())
            .collect()
    }

    /// The instances new work may start on, in order.
    pub fn specs(&self) -> Vec<ProviderInstanceSpec> {
        self.entries
            .read()
            .unwrap()
            .iter()
            .filter_map(|e| e.usable().cloned())
            .collect()
    }

    /// The instance's models: what it reported (or its driver's defaults), then its custom ones.
    pub fn models(&self, instance_id: &str) -> Vec<ProviderModel> {
        let mut models = self
            .models
            .read()
            .unwrap()
            .get(instance_id)
            .cloned()
            .unwrap_or_default();
        let entries = self.entries.read().unwrap();
        let entry = entries
            .iter()
            .find(|entry| entry.instance_id == instance_id);
        if let Some(entry) = entry {
            for model in &mut models {
                model.is_legacy =
                    kiln_providers::models::is_legacy_model(&entry.driver, &model.slug);
            }
        }
        let custom = entry
            .map(|entry| entry.custom_models.clone())
            .unwrap_or_default();
        for (slug, name) in custom {
            if models.iter().any(|m| m.slug == slug) {
                continue;
            }
            models.push(ProviderModel {
                name: name.unwrap_or_else(|| slug.clone()),
                slug,
                short_name: None,
                is_custom: true,
                is_legacy: None,
                is_default: None,
                supports_text_generation: None,
                capabilities: None,
            });
        }
        models
    }

    pub(crate) fn text_generation_candidates(
        &self,
        selection: &Value,
        thread_model: &kiln_protocol::orchestration::ModelSelection,
        now: kiln_protocol::time::Timestamp,
    ) -> Vec<TextGenerationCandidate> {
        let entries = self.entries.read().unwrap().clone();
        let wanted = selection["instanceId"].as_str().unwrap_or_default();
        let mut instances = entries
            .iter()
            .filter(|entry| {
                entry.usable().is_some()
                    && entry.failure.is_none()
                    && supports_text_generation(entry)
                    && self
                        .auth
                        .read()
                        .unwrap()
                        .get(&entry.instance_id)
                        .is_none_or(|auth| auth["status"] != "unauthenticated")
            })
            .collect::<Vec<_>>();
        instances.sort_by_key(|entry| {
            let priority = TEXT_DRIVERS
                .iter()
                .position(|(driver, _)| entry.driver == *driver)
                .unwrap_or(TEXT_DRIVERS.len());
            let configured = entry.instance_id != entry.driver;
            (configured, if configured { 0 } else { priority })
        });
        let candidate = |entry: &Entry, selected: Value| {
            let models = self.models(&entry.instance_id);
            let name = selected["model"]
                .as_str()
                .filter(|model| !model.trim().is_empty())?;
            let allowance_model = if entry.driver == "antigravity"
                && matches!(name, "default" | "antigravity-default")
            {
                models
                    .iter()
                    .find(|model| model.is_default == Some(true) && model.slug != name)
                    .map_or(name, |model| model.slug.as_str())
            } else {
                name
            };
            if models
                .iter()
                .any(|model| model.slug == name && model.supports_text_generation == Some(false))
                || self
                    .usage
                    .read()
                    .unwrap()
                    .get(&entry.instance_id)
                    .is_some_and(|usage| usage.exhausted_for(&entry.driver, allowance_model, now))
            {
                return None;
            }
            Some(TextGenerationCandidate {
                selection: selected,
                driver: entry.driver.clone(),
                config: entry.config.clone(),
                models: models
                    .into_iter()
                    .filter(|model| model.supports_text_generation != Some(false))
                    .collect(),
                version: entry.version.clone(),
            })
        };
        let mut ordered = Vec::new();
        if let Some(entry) = instances.iter().find(|entry| entry.instance_id == wanted)
            && let Some(candidate) = candidate(entry, selection.clone())
        {
            ordered.push(candidate);
        }
        // Try a different account before trying another model under the selected account.
        instances.sort_by_key(|entry| entry.instance_id == wanted);
        for entry in instances {
            let Some((_, default)) = TEXT_DRIVERS
                .iter()
                .find(|(driver, _)| entry.driver == *driver)
            else {
                continue;
            };
            let models = self.models(&entry.instance_id);
            let custom = (thread_model.instance_id.as_str() == entry.instance_id
                && models
                    .iter()
                    .any(|model| model.slug == thread_model.model && model.is_custom))
            .then(|| json!(thread_model));
            let default = json!({"instanceId": entry.instance_id, "model": default});
            for selection in custom.into_iter().chain([default]) {
                let already_tried = ordered.iter().any(|other| {
                    other.selection["instanceId"] == selection["instanceId"]
                        && other.selection["model"] == selection["model"]
                });
                if !already_tried && let Some(candidate) = candidate(entry, selection) {
                    ordered.push(candidate);
                }
            }
        }
        ordered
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

    /// Checks each enabled instance's binary (`--version`) and asks it what it offers (models,
    /// slash commands, skills), keeping what answers.
    pub async fn probe_models(&self, cwd: PathBuf) {
        self.probe(cwd, None).await;
    }

    async fn probe_installation(&self, cwd: PathBuf, installation: &Installation) {
        self.probe(cwd, Some(installation)).await;
    }

    async fn probe(&self, cwd: PathBuf, installation: Option<&Installation>) {
        let _gate = self.probe_gate.lock().await;
        let mut changed = false;
        let support = self.terminal_support();
        let entries: Vec<Entry> = self.entries.read().unwrap().clone();
        for entry in entries.iter().filter(|entry| entry.enabled) {
            let include = match installation {
                Some(target) => entry.maintenance_id.as_deref() == Some(target.id()),
                None => entry
                    .installation
                    .as_ref()
                    .is_none_or(|target| !self.maintenance.busy(target)),
            };
            if !include {
                continue;
            }
            if let Some(config) = &entry.config
                && self.locates(&entry.driver)
            {
                let (version, failure) = check_version(config, &cwd).await;
                let checked_version = version.clone().filter(|_| failure.is_none());
                {
                    let mut current = self.entries.write().unwrap();
                    if let Some(slot) = current
                        .iter_mut()
                        .find(|e| e.instance_id == entry.instance_id && e.config == entry.config)
                        && (slot.version != version || slot.failure != failure)
                    {
                        slot.version = version;
                        slot.failure = failure;
                        changed = true;
                    }
                }
                if entry.spec.is_some()
                    && let Some(installation) = self.resolve_ownership(entry, &cwd).await
                {
                    self.maintenance
                        .refresh_release(self, &installation, checked_version.as_deref(), &cwd)
                        .await;
                }
            }
            let Some(spec) = entry.usable() else {
                continue;
            };
            match spec.instance.probe(cwd.clone()).await {
                Ok(probe) => {
                    if let Some(usage) = &probe.usage {
                        self.publish_usage(spec, usage);
                    }
                    // Held while storing: once the settings have changed, this is what another
                    // account or home offers.
                    let entries = self.entries.read().unwrap();
                    if !is_current(&entries, spec) {
                        continue;
                    }
                    if !probe.models.is_empty() {
                        let mut models = self.models.write().unwrap();
                        if models.get(&spec.instance_id) != Some(&probe.models) {
                            models.insert(spec.instance_id.clone(), probe.models);
                            changed = true;
                        }
                    }
                    if let Some(auth) = probe.auth {
                        let mut known = self.auth.write().unwrap();
                        if known.get(&spec.instance_id) != Some(&auth) {
                            known.insert(spec.instance_id.clone(), auth);
                            changed = true;
                        }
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
        // Codex's is known once its app-server runs, which the probe starts.
        if changed || support != self.terminal_support() {
            self.changes.send_modify(|revision| *revision += 1);
        }
    }

    /// Finds who can update the instance's executable, and keeps the answer on its entry.
    async fn resolve_ownership(&self, entry: &Entry, cwd: &Path) -> Option<Installation> {
        let config = entry.config.as_ref()?;
        let context = Context {
            binary: config.binary_path.as_deref()?,
            env: &config.env,
            cwd,
            processes: &self.processes,
        };
        let installation = Installation::resolve(&entry.driver, &context).await;
        let changed = {
            let mut entries = self.entries.write().unwrap();
            let slot = entries.iter_mut().find(|current| {
                current.instance_id == entry.instance_id && current.config == entry.config
            })?;
            let changed = !slot.ownership_checked || slot.installation != installation;
            slot.ownership_checked = true;
            // An update that leaves the installation unrecognized still reports how it ended.
            let keeps_id = slot
                .installation
                .as_ref()
                .is_some_and(|old| self.maintenance.busy(old));
            if !keeps_id {
                slot.maintenance_id = installation.as_ref().map(|found| found.id().to_owned());
            }
            slot.installation = installation.clone();
            changed
        };
        if changed {
            self.notify_providers_changed();
        }
        installation
    }

    fn locates(&self, driver: &str) -> bool {
        self.drivers
            .iter()
            .flatten()
            .any(|d| d.driver.kind() == driver && d.locate)
    }

    /// Re-reads each account's allowance and nothing else (`refreshProviders` with `limitsOnly`),
    /// or only `instance`'s when the refresh names one.
    pub async fn probe_usage(&self, cwd: PathBuf, instance: Option<&str>) {
        let specs = self.specs().into_iter();
        for spec in specs.filter(|spec| instance.is_none_or(|id| spec.instance_id == id)) {
            match spec.instance.usage_limits(cwd.clone()).await {
                Ok(Some(usage)) => self.publish_usage(&spec, &usage),
                Ok(_) => {}
                Err(error) => {
                    tracing::warn!(instance = %spec.instance_id, %error, "usage probe failed")
                }
            }
        }
    }

    /// `ServerProvider` entries for the config snapshot: every instance, as T3's
    /// `buildServerProvider` reports it (a disabled one is `status: "disabled"`, one whose
    /// binary is missing `installed: false`).
    pub fn server_providers(&self, home: &Path, checked_at: &str) -> Vec<Value> {
        let entries = self.entries.read().unwrap().clone();
        entries
            .iter()
            .map(|entry| {
                let (slash_commands, skills) = self
                    .composer
                    .read()
                    .unwrap()
                    .get(&entry.instance_id)
                    .map(|(commands, skills)| (json!(commands), json!(skills)))
                    .unwrap_or_else(|| (json!([]), json!([])));
                let can_rollback = entry.spec.as_ref().is_some_and(|spec| {
                    spec.instance
                        .adapter()
                        .capabilities()
                        .threads
                        .can_rollback_thread
                });
                let installed = entry.spec.is_some();
                let auth = self
                    .auth
                    .read()
                    .unwrap()
                    .get(&entry.instance_id)
                    .cloned()
                    .unwrap_or_else(|| json!({"status": "unknown"}));
                let (status, message) = if !entry.enabled {
                    (
                        "disabled",
                        Some(format!("{} is disabled in Kiln settings.", entry.display_name)),
                    )
                } else if !installed {
                    (
                        "error",
                        Some(format!(
                            "{} CLI (`{}`) was not found{}.",
                            entry.display_name,
                            entry.binary,
                            if entry.binary.contains('/') {
                                ""
                            } else {
                                " on PATH"
                            }
                        )),
                    )
                } else if let Some(failure) = &entry.failure {
                    ("error", Some(failure.clone()))
                } else if auth["status"] == "unauthenticated" {
                    ("error", Some(signed_out_message(&entry.driver, &entry.display_name)))
                } else {
                    ("ready", None)
                };
                let mut provider = json!({
                    "instanceId": entry.instance_id,
                    "driver": entry.driver,
                    "displayName": entry.display_name,
                    // T3 reports a disabled instance as not installed (it is not checked).
                    "enabled": entry.enabled,
                    "installed": entry.enabled && installed,
                    "version": entry.version,
                    "status": status,
                    "auth": auth,
                    "checkedAt": checked_at,
                    "supportedRuntimeModes": ["approval-required", "auto-accept-edits", "auto", "full-access"],
                    "showInteractionModeToggle": true,
                    "supportsConversationRollback": can_rollback,
                    "supportsTextGeneration": supports_text_generation(entry),
                    "runtimePaths": {"homePath": home.display().to_string(), "shadowHomePath": null},
                    "models": self.models(&entry.instance_id).iter()
                        .map(|m| serde_json::to_value(m).unwrap_or(Value::Null))
                        .collect::<Vec<_>>(),
                    "slashCommands": slash_commands,
                    "skills": skills,
                });
                let folders = self
                    .workspace_skills
                    .snapshots(&entry.instance_id, &provider["slashCommands"]);
                if let Some(folders) = folders {
                    provider["workspaceSnapshots"] = folders;
                }
                if let Some(color) = &entry.accent_color {
                    provider["accentColor"] = json!(color);
                }
                if let Some(message) = message {
                    provider["message"] = json!(message);
                }
                if let Some(usage) = self.usage.read().unwrap().get(&entry.instance_id) {
                    provider["usageLimits"] = usage.to_value();
                }
                if self.locates(&entry.driver) {
                    self.maintenance.decorate(&mut provider, entry);
                }
                provider
            })
            .collect()
    }
}

/// Whether new work still runs on this very `spec`, which a settings change replaces.
fn is_current(entries: &[Entry], spec: &ProviderInstanceSpec) -> bool {
    let mut usable = entries.iter().filter_map(Entry::usable);
    usable.any(|current| {
        current.instance_id == spec.instance_id && Arc::ptr_eq(&current.instance, &spec.instance)
    })
}

fn supports_text_generation(entry: &Entry) -> bool {
    match entry.driver.as_str() {
        "codex" | "claudeAgent" => true,
        "antigravity" => entry
            .config
            .as_ref()
            .is_none_or(kiln_providers::text_generation::antigravity_available),
        _ => false,
    }
}

/// Applies changed provider instance settings to the registry; a changed instance is checked
/// (and asked for its models) in the background.
pub(crate) fn follow_settings_change(
    orchestrator: &crate::orchestrator::Orchestrator,
    cwd: PathBuf,
) {
    if orchestrator.inner.providers.reconfigure() {
        let orchestrator = orchestrator.clone();
        tokio::spawn(async move { orchestrator.inner.providers.probe_models(cwd).await });
    }
}

/// Follows every settings change (the import writes settings too), for as long as the server runs.
pub(crate) fn spawn_settings_follower(
    orchestrator: crate::orchestrator::Orchestrator,
    mut settings: tokio::sync::watch::Receiver<Value>,
    cwd: PathBuf,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        settings.mark_unchanged();
        loop {
            tokio::select! {
                changed = settings.changed() => {
                    if changed.is_err() {
                        return;
                    }
                    follow_settings_change(&orchestrator, cwd.clone());
                }
                _ = shutdown.changed() => return,
            }
        }
    })
}

/// T3's `DEFAULT_PROVIDER_HEALTH_REFRESH_INTERVAL`.
const DEFAULT_HEALTH_REFRESH: std::time::Duration = std::time::Duration::from_secs(5 * 60);
/// How often a switched-off refresh looks at the settings again (T3 sleeps 60 seconds).
const HEALTH_REFRESH_OFF_RECHECK: std::time::Duration = std::time::Duration::from_secs(60);

/// `providerHealthRefreshInterval` (milliseconds); `None` when it is 0 or less, which turns the
/// periodic check off.
fn health_refresh_interval(settings: &Value) -> Option<std::time::Duration> {
    match settings["providerHealthRefreshInterval"].as_f64() {
        Some(ms) if ms.is_finite() => {
            (ms > 0.0).then(|| std::time::Duration::from_millis(ms as u64))
        }
        _ => Some(DEFAULT_HEALTH_REFRESH),
    }
}

/// T3's periodic provider check (`ManagedServerProvider`): every `providerHealthRefreshInterval`
/// the providers are probed again (models, commands, sign-in and the account's allowance),
/// while some client watches them. Without it a usage reading never moves past startup, as
/// Claude streams utilization only near a limit. A settings change restarts the wait.
pub(crate) fn spawn_health_refresher(
    orchestrator: crate::orchestrator::Orchestrator,
    mut settings: tokio::sync::watch::Receiver<Value>,
    cwd: PathBuf,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            let interval = health_refresh_interval(&settings.borrow_and_update());
            tokio::select! {
                _ = tokio::time::sleep(interval.unwrap_or(HEALTH_REFRESH_OFF_RECHECK)) => {}
                changed = settings.changed() => {
                    if changed.is_err() {
                        return;
                    }
                    continue;
                }
                _ = shutdown.wait_for(|stop| *stop) => return,
            }
            let providers = &orchestrator.inner.providers;
            if interval.is_none() || !providers.watched() {
                continue;
            }
            tokio::select! {
                _ = providers.probe_models(cwd.clone()) => {}
                _ = shutdown.wait_for(|stop| *stop) => return,
            }
        }
    })
}

/// The registry entry for `instance`: the previous one's adapter when nothing it was made with
/// changed, else a new adapter (none when the binary is missing).
fn entry_for(
    driver: &DriverSpec,
    instance: ResolvedInstance,
    previous: Option<&Entry>,
    processes: &Supervisor,
) -> Entry {
    let binary = instance
        .binary_path
        .clone()
        .unwrap_or_else(|| driver.default_binary.clone());
    let located = if driver.locate {
        locate(&binary)
    } else {
        Some(PathBuf::from(&binary))
    };
    let display_name = instance
        .display_name
        .clone()
        .unwrap_or_else(|| driver.display_name.clone());
    let config = InstanceConfig {
        instance_id: instance.instance_id.clone(),
        binary_path: Some(located.clone().unwrap_or_else(|| PathBuf::from(&binary))),
        env: instance.env.clone(),
        launch_args: instance.launch_args.clone(),
        processes: processes.clone(),
    };
    // What was learnt of who owns it stays while nothing it was made with changes, and the
    // update state stays while an update has moved the executable away.
    let unchanged =
        previous.filter(|old| located.is_some() && old.config.as_ref() == Some(&config));
    let installation = unchanged.and_then(|old| old.installation.clone());
    let ownership_checked = unchanged.is_some_and(|old| old.ownership_checked);
    let maintenance_id = previous
        .filter(|old| old.binary == binary && old.driver == instance.driver)
        .and_then(|old| old.maintenance_id.clone());
    let reuse = previous
        .filter(|p| located.is_some() && p.config.as_ref() == Some(&config) && p.spec.is_some());
    let (spec, version, failure) = match (reuse, located) {
        (Some(previous), _) => {
            let mut spec = previous.spec.clone().expect("checked");
            spec.display_name = display_name.clone();
            (
                Some(spec),
                previous.version.clone(),
                previous.failure.clone(),
            )
        }
        (None, None) => (None, None, None),
        (None, Some(_)) => {
            // Creating an instance only builds its adapter; nothing is spawned.
            match futures::executor::block_on(driver.driver.create(config.clone())) {
                Ok(created) => (
                    Some(ProviderInstanceSpec {
                        instance_id: instance.instance_id.clone(),
                        driver: instance.driver.clone(),
                        display_name: display_name.clone(),
                        instance: created,
                        models: driver.models.clone(),
                        version: None,
                    }),
                    None,
                    None,
                ),
                Err(error) => (None, None, Some(error.to_string())),
            }
        }
    };
    if previous.is_none() {
        match &spec {
            Some(_) => tracing::info!(instance = %instance.instance_id, binary, "provider found"),
            None => tracing::info!(
                instance = %instance.instance_id,
                "provider not found: no {binary} on PATH"
            ),
        }
    }
    Entry {
        instance_id: instance.instance_id,
        driver: instance.driver,
        display_name,
        accent_color: instance.accent_color,
        enabled: instance.enabled,
        config: Some(config),
        spec,
        custom_models: instance.custom_models,
        version,
        failure,
        binary,
        installation,
        ownership_checked,
        maintenance_id,
    }
}

fn same_entries(a: &[Entry], b: &[Entry]) -> bool {
    a.len() == b.len()
        && a.iter().zip(b).all(|(a, b)| {
            a.instance_id == b.instance_id
                && a.driver == b.driver
                && a.display_name == b.display_name
                && a.accent_color == b.accent_color
                && a.enabled == b.enabled
                && a.config == b.config
                && a.spec.is_some() == b.spec.is_some()
                && a.custom_models == b.custom_models
                && a.version == b.version
                && a.failure == b.failure
                && a.installation == b.installation
                && a.ownership_checked == b.ownership_checked
                && a.maintenance_id == b.maintenance_id
        })
}

/// What a signed-out instance says (T3's wording for Claude).
fn signed_out_message(driver: &str, display_name: &str) -> String {
    match driver {
        driver_kind::CLAUDE_AGENT => {
            "Claude Code is not authenticated. Run `claude auth login` and try again.".into()
        }
        _ => format!("{display_name} is not signed in."),
    }
}

/// `<binary> --version` (T3's health check): the version it prints, or why it did not run.
async fn check_version(config: &InstanceConfig, cwd: &Path) -> (Option<String>, Option<String>) {
    let Some(binary) = &config.binary_path else {
        return (None, None);
    };
    let mut command = tokio::process::Command::new(binary);
    command
        .arg("--version")
        .envs(config.env.iter().cloned())
        .current_dir(cwd)
        .stdin(std::process::Stdio::null());
    match tokio::time::timeout(Duration::from_secs(20), config.processes.output(command)).await {
        Err(_) => (
            None,
            Some("The CLI is installed but failed to run. Timed out while running command.".into()),
        ),
        Ok(Err(error)) => (None, Some(format!("The CLI failed to start: {error}."))),
        Ok(Ok(output)) => {
            let text = String::from_utf8_lossy(&output.stdout);
            let version = parse_version(&text);
            if output.status.success() {
                (version, None)
            } else {
                (
                    version,
                    Some("The CLI is installed but failed to run.".into()),
                )
            }
        }
    }
}

/// The first word that looks like a version (`2.1.332 (Claude Code)`, `codex-cli 0.5.0`).
fn parse_version(text: &str) -> Option<String> {
    text.split(|c: char| c.is_whitespace() || c == ',' || c == '(' || c == ')')
        .map(|word| word.trim_start_matches('v'))
        .find(|word| {
            word.starts_with(|c: char| c.is_ascii_digit())
                && word.contains('.')
                && word
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '+' | '_'))
        })
        .map(str::to_owned)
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
        let commands = Value::Array(commands);
        let folders = provider["workspaceSnapshots"].as_array_mut();
        for folder in folders.into_iter().flatten() {
            folder["slashCommands"] = commands.clone();
        }
        provider["slashCommands"] = commands;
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
        is_legacy: None,
        is_default: default.then_some(true),
        supports_text_generation: None,
        capabilities: None,
    }
}

/// Where `binary` is: the path itself when it names one, else the first match on `PATH`.
fn locate(binary: &str) -> Option<PathBuf> {
    if binary.contains('/') {
        let path = PathBuf::from(binary);
        return path.is_file().then_some(path);
    }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(binary))
        .find(|candidate| candidate.is_file())
}

/// Claude, Codex, Antigravity and Vibe, with the models shown before they report their own.
fn real_drivers() -> Vec<DriverSpec> {
    provider_settings::DRIVERS
        .iter()
        .map(|info| {
            let (driver, models): (Arc<dyn ProviderDriver>, Vec<ProviderModel>) = match info.kind {
                driver_kind::CLAUDE_AGENT => (
                    Arc::new(kiln_providers::claude::ClaudeDriver),
                    vec![
                        model("claude-sonnet-5-5", "Claude Sonnet 5.5", true),
                        model("claude-opus-5-5", "Claude Opus 5.5", false),
                        model("claude-haiku-5-5", "Claude Haiku 5.5", false),
                    ],
                ),
                driver_kind::CODEX => (
                    Arc::new(kiln_providers::codex::CodexDriver),
                    vec![model("gpt-5.4", "GPT-5.4", true)],
                ),
                driver_kind::VIBE => (
                    Arc::new(kiln_providers::vibe::VibeDriver),
                    vec![model("mistral-large-4-0", "Mistral Large 4", true)],
                ),
                _ => (
                    Arc::new(kiln_providers::antigravity::AntigravityDriver),
                    Vec::new(),
                ),
            };
            DriverSpec {
                driver,
                display_name: info.display_name.to_owned(),
                default_binary: info.binary.to_owned(),
                models,
                locate: true,
            }
        })
        .collect()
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
            "codex",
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
            "codex",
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
            "codex",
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
    fn the_health_refresh_interval_is_milliseconds_and_zero_turns_it_off() {
        use std::time::Duration;
        let interval =
            |v: Value| health_refresh_interval(&json!({"providerHealthRefreshInterval": v}));
        assert_eq!(interval(json!(300_000)), Some(Duration::from_secs(300)));
        assert_eq!(interval(json!(0)), None);
        assert_eq!(interval(json!(-5)), None);
        assert_eq!(
            health_refresh_interval(&json!({})),
            Some(DEFAULT_HEALTH_REFRESH)
        );
    }

    #[test]
    fn a_failed_probe_keeps_the_last_good_reading() {
        let registry = registry();
        registry.apply_usage_probe(
            "i",
            "codex",
            &UsageProbe::Windows {
                windows: vec![window("five_hour", UsageWindowKind::Session, 71.0, None)],
                zero_spend_cap: false,
            },
            "2026-12-02T08:00:00.000Z",
        );
        registry.apply_usage_probe(
            "i",
            "codex",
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
