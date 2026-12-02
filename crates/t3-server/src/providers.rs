//! Provider instances: which agents this server can run, their models, and how they appear in
//! the server config snapshot (`providers`).
//!
//! `ProviderSetup::Detect` enables Claude, Codex and Antigravity when their binaries are on
//! `PATH` (or named in `<home>/settings.json` under `providers.<driver>.binaryPath`, and
//! switched off with `providers.<driver>.enabled: false`). Tests pass `Explicit` specs.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use serde_json::{Value, json};
use t3_providers::models::{ProviderModel, ProviderSkill, ProviderSlashCommand};
use t3_providers::provider::{InstanceConfig, ProviderDriver, ProviderInstance, driver_kind};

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

pub(crate) struct ProviderRegistry {
    specs: Vec<ProviderInstanceSpec>,
    models: RwLock<HashMap<String, Vec<ProviderModel>>>,
    /// What each instance's composer completes, from its last probe: slash commands and skills.
    composer: RwLock<HashMap<String, ComposerCatalog>>,
    /// Latest usage windows per instance: `(checkedAt, windows by id)`.
    usage: RwLock<HashMap<String, (String, Vec<Value>)>>,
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

    /// Merges a provider's usage windows (by id) into what clients see for the instance.
    pub fn record_usage(
        &self,
        instance_id: &str,
        windows: &[t3_providers::events::UsageWindow],
        checked_at: &str,
    ) {
        {
            let mut usage = self.usage.write().unwrap();
            let entry = usage
                .entry(instance_id.to_owned())
                .or_insert_with(|| (checked_at.to_owned(), Vec::new()));
            entry.0 = checked_at.to_owned();
            for window in windows {
                let wire = usage_window_json(window);
                match entry.1.iter_mut().find(|w| w["id"] == wire["id"]) {
                    Some(existing) => *existing = wire,
                    None => entry.1.push(wire),
                }
            }
        }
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
                if let Some((checked, windows)) = self.usage.read().unwrap().get(&spec.instance_id) {
                    provider["usageLimits"] = json!({"checkedAt": checked, "windows": windows});
                }
                provider
            })
            .collect()
    }
}

/// `ServerProviderUsageWindow`: the reset as an ISO time.
fn usage_window_json(window: &t3_providers::events::UsageWindow) -> Value {
    use t3_providers::events::UsageWindowKind;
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
        wire["resetsAt"] = json!(t3_protocol::time::Timestamp::from(reset).to_string());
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
        let Some(binary) = binary else { continue };
        let driver: Arc<dyn ProviderDriver> = match known.driver {
            driver_kind::CLAUDE_AGENT => Arc::new(t3_providers::claude::ClaudeDriver),
            driver_kind::CODEX => Arc::new(t3_providers::codex::CodexDriver),
            _ => Arc::new(t3_providers::antigravity::AntigravityDriver),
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
