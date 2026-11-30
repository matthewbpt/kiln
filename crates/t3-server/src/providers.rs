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
use t3_providers::models::ProviderModel;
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

pub(crate) struct ProviderRegistry {
    specs: Vec<ProviderInstanceSpec>,
    models: RwLock<HashMap<String, Vec<ProviderModel>>>,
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
        }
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

    /// Asks each provider for its own model list and keeps what answers.
    pub async fn probe_models(&self, cwd: PathBuf) {
        for spec in &self.specs {
            match spec.instance.list_models(cwd.clone()).await {
                Ok(models) if !models.is_empty() => {
                    self.models
                        .write()
                        .unwrap()
                        .insert(spec.instance_id.clone(), models);
                }
                Ok(_) => {}
                Err(error) => {
                    tracing::warn!(instance = %spec.instance_id, %error, "model probe failed")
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
                json!({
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
                })
            })
            .collect()
    }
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
