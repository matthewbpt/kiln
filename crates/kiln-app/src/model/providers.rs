//! Settings → Providers, as T3's `ProviderSettingsPanel` / `ProviderInstanceCard` show them: one
//! row per provider instance (its status, version and enable switch), and the edits its editor
//! makes. Every edit is a `providerInstanceMutation` (`upsert` of the whole instance, `create`,
//! `remove`) sent with `server.updateSettings` to this computer's server, as T3's client does.
//!
//! Pure: built from the server's config (`settings.providerInstances` and `providers`).
//!
//! Also the provider-update workflow: [`AppState`] remembers each requested update, so what may be
//! requested and what to show of it are decided here rather than in the page.

use serde_json::{Map, Value, json};

use super::{AppState, Command, ConnectionState, EnvironmentId};

/// A provider update runs on the environment that reported this instance.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ProviderUpdateTarget {
    pub environment_id: EnvironmentId,
    pub driver: String,
    pub instance_id: String,
}

pub struct ProviderMaintenance<'a> {
    provider: &'a Value,
}

impl<'a> ProviderMaintenance<'a> {
    pub fn new(provider: &'a Value) -> Self {
        Self { provider }
    }

    pub fn latest(&self) -> Option<String> {
        let advisory = &self.provider["versionAdvisory"];
        (advisory["status"] == "behind_latest")
            .then(|| version_label(advisory["latestVersion"].as_str()))
            .flatten()
    }

    pub fn update_state(&self) -> &Value {
        &self.provider["updateState"]
    }

    pub fn is_active(&self) -> bool {
        matches!(
            self.update_state()["status"].as_str(),
            Some("queued" | "running")
        )
    }

    pub fn update_status(&self) -> Option<String> {
        let state = self.update_state();
        let label = match state["status"].as_str()? {
            "queued" => "Update queued",
            "running" => "Updating",
            "succeeded" => "Update succeeded",
            "unchanged" => "Version unchanged",
            "failed" => "Update failed",
            _ => return None,
        };
        Some(match state["message"].as_str() {
            Some(message) => format!("{label} · {message}"),
            None => label.to_owned(),
        })
    }

    fn individual_update_blocker(
        &self,
        connection: ConnectionState,
        can_manage: Option<bool>,
    ) -> Option<&'static str> {
        self.update_blocker_for(connection, can_manage, true)
    }

    pub fn update_blocker(
        &self,
        connection: ConnectionState,
        can_manage: Option<bool>,
    ) -> Option<&'static str> {
        self.update_blocker_for(connection, can_manage, false)
    }

    fn update_blocker_for(
        &self,
        connection: ConnectionState,
        can_manage: Option<bool>,
        allow_retry: bool,
    ) -> Option<&'static str> {
        if connection != ConnectionState::Connected {
            return Some(connection.label());
        }
        if self.provider["enabled"] != true {
            return Some("Provider disabled");
        }
        if self.provider["installed"] != true {
            return Some("CLI not installed");
        }
        if self.is_active() {
            return Some("Update in progress");
        }
        match can_manage {
            Some(true) => {}
            Some(false) => return Some("Requires providers:manage"),
            None => return Some("Provider update access unverified"),
        }
        let advisory = &self.provider["versionAdvisory"];
        let status = advisory["status"].as_str();
        let retry = allow_retry
            && status == Some("unknown")
            && self.update_state()["status"] == "failed"
            && advisory["canUpdate"] == true;
        match status {
            Some("current") => Some("Up to date"),
            _ if status == Some("behind_latest") || retry => {
                let latest_compatibility =
                    self.provider["compatibilityAdvisory"]["latestVersionStatus"].as_str();
                if matches!(latest_compatibility, Some("broken" | "unsupported")) {
                    Some("Latest version is incompatible")
                } else if advisory["canUpdate"] != true {
                    Some("Manual update required")
                } else {
                    None
                }
            }
            Some("unknown")
                if advisory["canUpdate"] == false && advisory["updateCommand"].is_null() =>
            {
                Some("Manual update required")
            }
            _ => Some("Update availability unknown"),
        }
    }
}

/// An update this app asked for, kept until it finishes without an error.
pub(super) struct RequestedUpdate {
    /// The server's update state when it was asked, to tell when newer state overtakes an error.
    previous_state: Value,
    error: Option<String>,
}

impl RequestedUpdate {
    fn is_pending(&self) -> bool {
        self.error.is_none()
    }

    /// The error, unless the server has reported something newer: its state can arrive even when
    /// the request's connection was lost. Read afresh each time, so the request itself is kept.
    fn state(&self, maintenance: Option<&ProviderMaintenance>) -> ProviderUpdateRequestState {
        let Some(error) = &self.error else {
            return ProviderUpdateRequestState::Requesting;
        };
        let overtaken = maintenance.is_some_and(|maintenance| {
            maintenance.update_status().is_some()
                && maintenance.update_state() != &self.previous_state
        });
        if overtaken {
            ProviderUpdateRequestState::None
        } else {
            ProviderUpdateRequestState::Failed(error.clone())
        }
    }
}

/// How far this app's own request for an update has got.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProviderUpdateRequestState {
    None,
    Requesting,
    Failed(String),
}

/// What Settings → Providers shows of a provider's updates.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderUpdateStatus {
    /// The newer version there is, labelled ("v2.1.333").
    pub available: Option<String>,
    /// What the server says of the last update, or the one it is running.
    pub outcome: Option<String>,
    /// The server has the update queued or running.
    pub active: bool,
    pub request: ProviderUpdateRequestState,
    /// Why the provider itself cannot be updated on its own, if anything stops it. A pending
    /// `request` or a target naming another driver is not among the reasons, though
    /// [`AppState::request_provider_update`] refuses both.
    pub blocker: Option<&'static str>,
}

impl AppState {
    /// Asks for one provider's update, unless it may not be updated or is already being asked for.
    pub fn request_provider_update(&mut self, target: ProviderUpdateTarget) -> Option<Command> {
        let provider = self.update_target_provider(&target)?;
        if provider["driver"] != target.driver
            || self.individual_update_blocker(&target).is_some()
            || self
                .provider_updates
                .get(&target)
                .is_some_and(RequestedUpdate::is_pending)
        {
            return None;
        }
        self.record_update_request(&target);
        Some(Command::UpdateProvider(target))
    }

    /// Whether **Update all** has anything to ask for.
    pub fn can_update_all_providers(&self) -> bool {
        self.eligible_provider_updates().next().is_some()
    }

    /// **Update all**: one batch of every eligible provider.
    pub fn request_all_provider_updates(&mut self) -> Option<Command> {
        let targets: Vec<_> = self.eligible_provider_updates().collect();
        for target in &targets {
            self.record_update_request(target);
        }
        (!targets.is_empty()).then_some(Command::UpdateAllProviders(targets))
    }

    /// Every provider **Update all** takes, in environment order and then the server's. An
    /// environment with a request still pending is left out whole, so a batch never competes
    /// with it.
    fn eligible_provider_updates(&self) -> impl Iterator<Item = ProviderUpdateTarget> {
        self.environments
            .iter()
            .filter(|environment| {
                !self.provider_updates.iter().any(|(target, request)| {
                    target.environment_id == environment.id && request.is_pending()
                })
            })
            .filter_map(|environment| {
                Some((environment, self.provider_settings_for(&environment.id)?))
            })
            .flat_map(|(environment, settings)| {
                let access = self.can_manage_providers(&environment.id);
                settings.providers.iter().filter_map(move |provider| {
                    let driver = provider["driver"].as_str()?;
                    let instance_id = provider["instanceId"].as_str()?;
                    ProviderMaintenance::new(provider)
                        .update_blocker(environment.connection, access)
                        .is_none()
                        .then(|| ProviderUpdateTarget {
                            environment_id: environment.id.clone(),
                            driver: driver.into(),
                            instance_id: instance_id.into(),
                        })
                })
            })
    }

    /// The answer to a requested update. An error stays, to show and to retry; without one the
    /// server's own state says how the update went.
    pub(super) fn finish_provider_update(
        &mut self,
        target: &ProviderUpdateTarget,
        error: Option<String>,
    ) {
        if error.is_none() {
            self.provider_updates.remove(target);
        } else if let Some(request) = self.provider_updates.get_mut(target) {
            request.error = error;
        }
    }

    /// What to show of one provider's updates, whether or not it can be updated.
    pub fn provider_update_status(&self, target: &ProviderUpdateTarget) -> ProviderUpdateStatus {
        let maintenance = self
            .update_target_provider(target)
            .map(ProviderMaintenance::new);
        let request = self
            .provider_updates
            .get(target)
            .map_or(ProviderUpdateRequestState::None, |request| {
                request.state(maintenance.as_ref())
            });
        ProviderUpdateStatus {
            available: maintenance.as_ref().and_then(ProviderMaintenance::latest),
            outcome: maintenance
                .as_ref()
                .and_then(ProviderMaintenance::update_status),
            active: maintenance
                .as_ref()
                .is_some_and(ProviderMaintenance::is_active),
            request,
            blocker: self.individual_update_blocker(target),
        }
    }

    fn individual_update_blocker(&self, target: &ProviderUpdateTarget) -> Option<&'static str> {
        let Some(environment) = self
            .environments
            .iter()
            .find(|e| e.id == target.environment_id)
        else {
            return Some("Environment not found");
        };
        let Some(provider) = self.update_target_provider(target) else {
            return Some("Provider not found");
        };
        ProviderMaintenance::new(provider).individual_update_blocker(
            environment.connection,
            self.can_manage_providers(&environment.id),
        )
    }

    fn can_manage_providers(&self, environment: &EnvironmentId) -> Option<bool> {
        self.environment_access(environment.as_str())?
            .can_manage_providers()
    }

    fn update_target_provider(&self, target: &ProviderUpdateTarget) -> Option<&Value> {
        self.provider_settings_for(&target.environment_id)?
            .provider(&target.instance_id)
    }

    fn record_update_request(&mut self, target: &ProviderUpdateTarget) {
        let previous_state = self
            .update_target_provider(target)
            .map(|provider| ProviderMaintenance::new(provider).update_state().clone())
            .unwrap_or_default();
        self.provider_updates.insert(
            target.clone(),
            RequestedUpdate {
                previous_state,
                error: None,
            },
        );
    }
}

fn installed_version(provider: &Value) -> Option<&str> {
    provider
        .get("installedVersion")
        .unwrap_or(&provider["version"])
        .as_str()
}

/// The providers part of a server's config.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ProviderSettings {
    /// `settings.providerInstances` (sensitive values arrive redacted).
    pub instances: Map<String, Value>,
    /// `providers`: one `ServerProvider` per instance the server runs.
    pub providers: Vec<Value>,
}

/// The drivers this build can add instances of, with T3's labels.
pub const DRIVERS: [(&str, &str); 4] = [
    ("claudeAgent", "Claude"),
    ("codex", "Codex"),
    ("antigravity", "Antigravity"),
    ("vibe", "Vibe"),
];

pub fn driver_label(driver: &str) -> Option<&'static str> {
    DRIVERS.iter().find(|(d, _)| *d == driver).map(|(_, l)| *l)
}

/// `PROVIDER_STATUS_STYLES` keys: the status dot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StatusKey {
    Disabled,
    Error,
    Neutral,
    Ready,
    Warning,
}

/// One row of the list.
#[derive(Clone, Debug, PartialEq)]
pub struct ProviderRow {
    pub instance_id: String,
    pub driver: String,
    pub name: String,
    pub version_label: Option<String>,
    pub status: StatusKey,
    pub headline: String,
    pub detail: Option<String>,
    pub enabled: bool,
    /// Extra instances can be deleted; a driver's default instance cannot.
    pub removable: bool,
    /// The driver runs in this build (else its settings are only kept).
    pub supported: bool,
}

/// One field of the Runtime section (T3's driver settings schema, the fields Kiln applies).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RuntimeField {
    pub key: &'static str,
    pub title: &'static str,
    pub description: &'static str,
    pub placeholder: &'static str,
}

/// `ClaudeSettings` / `CodexSettings` / `AntigravitySettings`, in T3's order.
pub fn runtime_fields(driver: &str) -> &'static [RuntimeField] {
    const CLAUDE: &[RuntimeField] = &[
        RuntimeField {
            key: "binaryPath",
            title: "Binary path",
            description: "Path to the Claude binary used by this instance.",
            placeholder: "claude",
        },
        RuntimeField {
            key: "homePath",
            title: "CLAUDE_CONFIG_DIR path",
            description: "Custom Claude home and config directory. Keeps .claude.json and .claude separate.",
            placeholder: "~/.claude",
        },
        RuntimeField {
            key: "launchArgs",
            title: "Launch arguments",
            description: "Additional CLI arguments passed on session start.",
            placeholder: "e.g. --chrome",
        },
    ];
    const CODEX: &[RuntimeField] = &[
        RuntimeField {
            key: "binaryPath",
            title: "Binary path",
            description: "Path to the Codex binary used by this instance.",
            placeholder: "codex",
        },
        RuntimeField {
            key: "homePath",
            title: "CODEX_HOME path",
            description: "Custom Codex home and config directory.",
            placeholder: "~/.codex",
        },
        RuntimeField {
            key: "launchArgs",
            title: "Launch arguments",
            description: "Additional CLI arguments passed to codex app-server on session start.",
            placeholder: "",
        },
    ];
    const ANTIGRAVITY: &[RuntimeField] = &[RuntimeField {
        key: "binaryPath",
        title: "Binary path",
        description: "Custom ACP executable. Leave empty to select automatically.",
        placeholder: "Automatic",
    }];
    const VIBE: &[RuntimeField] = &[
        RuntimeField {
            key: "binaryPath",
            title: "Binary path",
            description: "Custom vibe-acp executable. Leave empty to select automatically.",
            placeholder: "Automatic",
        },
        RuntimeField {
            key: "homePath",
            title: "VIBE_HOME path",
            description: "Custom Vibe home and config directory.",
            placeholder: "~/.vibe",
        },
    ];
    match driver {
        "claudeAgent" => CLAUDE,
        "codex" => CODEX,
        "antigravity" => ANTIGRAVITY,
        "vibe" => VIBE,
        _ => &[],
    }
}

/// `getProviderSummary`: the status headline and its detail.
pub fn summary(provider: Option<&Value>) -> (String, Option<String>) {
    let Some(p) = provider else {
        return (
            "Checking provider status".into(),
            Some(
                "Waiting for the server to report installation and authentication details.".into(),
            ),
        );
    };
    let message = p["message"].as_str().map(str::to_owned);
    let auth_label = p["auth"]["label"]
        .as_str()
        .or(p["auth"]["type"].as_str())
        .map(str::to_owned);
    if p["enabled"] != true || p["status"] == "disabled" {
        return (
            "Disabled".into(),
            Some(message.unwrap_or_else(|| {
                "This provider is installed but disabled for new sessions in Kiln.".into()
            })),
        );
    }
    if p["installed"] != true {
        return (
            "Not found".into(),
            Some(message.unwrap_or_else(|| "CLI not detected on PATH.".into())),
        );
    }
    if p["auth"]["status"] == "unauthenticated" {
        return (
            match auth_label {
                Some(label) => format!("Not authenticated · {label}"),
                None => "Not authenticated".into(),
            },
            message,
        );
    }
    match p["status"].as_str() {
        Some("warning") => {
            return (
                "Needs attention".into(),
                Some(message.unwrap_or_else(|| {
                    "The provider is installed, but the server could not fully verify it.".into()
                })),
            );
        }
        Some("error") => {
            return (
                "Unavailable".into(),
                Some(message.unwrap_or_else(|| "The provider failed its startup checks.".into())),
            );
        }
        _ => {}
    }
    if p["auth"]["status"] == "authenticated" {
        return (
            match auth_label {
                Some(label) => format!("Authenticated · {label}"),
                None => "Authenticated".into(),
            },
            message,
        );
    }
    ("Available".into(), message)
}

/// `getProviderStatusKey`.
pub fn status_key(provider: Option<&Value>) -> StatusKey {
    match provider {
        Some(p) if p["enabled"] != true => StatusKey::Disabled,
        Some(p) => match p["status"].as_str() {
            Some("ready") => StatusKey::Ready,
            Some("error") => StatusKey::Error,
            Some("disabled") => StatusKey::Disabled,
            _ => StatusKey::Warning,
        },
        None => StatusKey::Warning,
    }
}

/// `getProviderVersionLabel`.
pub fn version_label(version: Option<&str>) -> Option<String> {
    let version = version.filter(|v| !v.is_empty())?;
    Some(if version.starts_with(|c: char| c.is_ascii_digit()) {
        format!("v{version}")
    } else {
        version.to_owned()
    })
}

/// Names whose values Settings masks and saves as sensitive by default.
pub fn looks_secret(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    [
        "KEY",
        "TOKEN",
        "SECRET",
        "PASSWORD",
        "PASSWD",
        "CREDENTIAL",
        "AUTH",
    ]
    .iter()
    .any(|word| upper.contains(word))
}

/// `slugifyLabel` + `deriveInstanceId` + `deriveAvailableInstanceId`.
pub fn derive_instance_id<'a>(
    driver: &str,
    label: &str,
    existing: impl IntoIterator<Item = &'a str> + Clone,
) -> String {
    let mut slug = String::new();
    for c in label.trim().to_lowercase().chars() {
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            slug.push(c);
        } else if !slug.ends_with('_') {
            slug.push('_');
        }
    }
    let slug: String = slug.trim_matches('_').chars().take(48).collect();
    let base = if slug.is_empty() || Some(label.trim()) == driver_label(driver) {
        driver.to_owned()
    } else {
        format!("{driver}_{slug}")
    };
    let taken = |id: &str| existing.clone().into_iter().any(|e| e == id);
    if !taken(&base) {
        return base;
    }
    (2..)
        .map(|n| {
            let suffix = format!("_{n}");
            format!("{}{suffix}", &base[..base.len().min(64 - suffix.len())])
        })
        .find(|id| !taken(id))
        .expect("an unused suffix exists")
}

/// `validateInstanceId` (T3's wording).
pub fn validate_instance_id<'a>(
    id: &str,
    existing: impl IntoIterator<Item = &'a str>,
) -> Option<String> {
    if id.is_empty() {
        return Some("Instance ID is required.".into());
    }
    if id.len() > 64 {
        return Some("Instance ID must be 64 characters or fewer.".into());
    }
    let mut bytes = id.bytes();
    let valid = bytes.next().is_some_and(|b| b.is_ascii_alphabetic())
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if !valid {
        return Some(
            "Instance ID must start with a letter and use only letters, digits, '-', or '_'."
                .into(),
        );
    }
    if existing.into_iter().any(|e| e == id) {
        return Some(format!("An instance named '{id}' already exists."));
    }
    None
}

/// One environment variable as the editor shows it.
#[derive(Clone, Debug, PartialEq)]
pub struct EnvRow {
    pub name: String,
    /// Empty for a sensitive one (the server never sends it back).
    pub value: String,
    pub sensitive: bool,
    /// A sensitive value is saved on the server.
    pub saved: bool,
}

/// A custom model's slug and name.
pub type CustomModel = (String, Option<String>);

impl ProviderSettings {
    pub fn from_config(settings: &Value, providers: &[Value]) -> Self {
        ProviderSettings {
            instances: settings["providerInstances"]
                .as_object()
                .cloned()
                .unwrap_or_default(),
            providers: providers.to_vec(),
        }
    }

    pub fn provider(&self, id: &str) -> Option<&Value> {
        self.providers.iter().find(|p| p["instanceId"] == id)
    }

    /// The rows: the server's instances in its order, then configured instances it does not run.
    pub fn rows(&self) -> Vec<ProviderRow> {
        let mut ids: Vec<String> = self
            .providers
            .iter()
            .filter_map(|p| p["instanceId"].as_str().map(str::to_owned))
            .collect();
        for id in self.instances.keys() {
            if !ids.contains(id) {
                ids.push(id.clone());
            }
        }
        ids.into_iter().map(|id| self.row(&id)).collect()
    }

    fn row(&self, id: &str) -> ProviderRow {
        let provider = self.provider(id);
        let instance = self.instance(id);
        let driver = instance["driver"].as_str().unwrap_or_default().to_owned();
        let supported = provider.is_some();
        let name = instance["displayName"]
            .as_str()
            .map(str::trim)
            .filter(|n| !n.is_empty())
            .map(str::to_owned)
            .or_else(|| provider.and_then(|p| p["displayName"].as_str().map(str::to_owned)))
            .or_else(|| driver_label(&driver).map(str::to_owned))
            .unwrap_or_else(|| driver.clone());
        let (headline, detail) = if supported {
            summary(provider)
        } else {
            (
                "Not available".into(),
                Some(format!(
                    "This instance uses {driver}, which is not available in this build. Its configuration is preserved."
                )),
            )
        };
        ProviderRow {
            instance_id: id.to_owned(),
            removable: id != driver,
            enabled: provider.map_or_else(
                || instance["enabled"].as_bool().unwrap_or(false),
                |p| p["enabled"] == true,
            ),
            version_label: version_label(provider.and_then(installed_version)),
            status: if supported {
                status_key(provider)
            } else {
                StatusKey::Disabled
            },
            driver,
            name,
            headline,
            detail,
            supported,
        }
    }

    /// The instance's settings as saved, or a bare `{driver}` for a default instance with none.
    pub fn instance(&self, id: &str) -> Value {
        self.instances.get(id).cloned().unwrap_or_else(|| {
            let driver = self
                .provider(id)
                .and_then(|p| p["driver"].as_str())
                .unwrap_or(id);
            json!({"driver": driver})
        })
    }

    fn upsert(id: &str, instance: Value) -> Value {
        json!({"operation": "upsert", "instanceId": id, "instance": instance})
    }

    /// The enable switch.
    pub fn set_enabled(&self, id: &str, enabled: bool) -> Value {
        let mut instance = self.instance(id);
        instance["enabled"] = json!(enabled);
        // T3 folds a legacy `config.enabled` into the instance's own flag.
        if let Some(config) = instance.get_mut("config").and_then(Value::as_object_mut) {
            config.remove("enabled");
        }
        Self::upsert(id, instance)
    }

    /// Display name: empty clears it.
    pub fn set_display_name(&self, id: &str, name: &str) -> Value {
        let mut instance = self.instance(id);
        let object = instance.as_object_mut().expect("an instance is an object");
        match name.trim() {
            "" => object.remove("displayName"),
            name => object.insert("displayName".into(), json!(name)),
        };
        Self::upsert(id, instance)
    }

    /// A Runtime field (`clearWhenEmpty: "omit"`: empty removes it).
    pub fn set_config_field(&self, id: &str, key: &str, value: &str) -> Value {
        let mut instance = self.instance(id);
        if !instance["config"].is_object() {
            instance["config"] = json!({});
        }
        let config = instance["config"].as_object_mut().expect("just made");
        let value = if key == "launchArgs" {
            value.to_owned()
        } else {
            value.trim().to_owned()
        };
        if value.trim().is_empty() {
            config.remove(key);
        } else {
            config.insert(key.into(), json!(value));
        }
        Self::upsert(id, instance)
    }

    /// The config value a Runtime field shows.
    pub fn config_field(&self, id: &str, key: &str) -> String {
        self.instance(id)["config"][key]
            .as_str()
            .unwrap_or_default()
            .to_owned()
    }

    pub fn environment(&self, id: &str) -> Vec<EnvRow> {
        self.instance(id)["environment"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|v| {
                let sensitive = v["sensitive"] == true || v.get("secret").is_some();
                EnvRow {
                    name: v["name"].as_str().unwrap_or_default().to_owned(),
                    value: if sensitive {
                        String::new()
                    } else {
                        v["value"].as_str().unwrap_or_default().to_owned()
                    },
                    sensitive,
                    saved: v["valueRedacted"] == true || v.get("secret").is_some(),
                }
            })
            .collect()
    }

    fn with_environment(&self, id: &str, edit: impl FnOnce(&mut Vec<Value>)) -> Value {
        let mut instance = self.instance(id);
        let mut rows = instance["environment"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        edit(&mut rows);
        let object = instance.as_object_mut().expect("an instance is an object");
        if rows.is_empty() {
            object.remove("environment");
        } else {
            object.insert("environment".into(), Value::Array(rows));
        }
        Self::upsert(id, instance)
    }

    /// Sets (adds or replaces) a variable. A name that looks secret is saved as sensitive.
    pub fn set_variable(&self, id: &str, name: &str, value: &str) -> Result<Value, String> {
        let name = name.trim();
        let mut bytes = name.bytes();
        let valid = name.len() <= 128
            && bytes
                .next()
                .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
            && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_');
        if !valid {
            return Err(
                "Use letters, digits and '_' for the name, not starting with a digit.".into(),
            );
        }
        let row = json!({"name": name, "value": value, "sensitive": looks_secret(name)});
        Ok(self.with_environment(id, |rows| {
            match rows.iter_mut().find(|r| r["name"] == name) {
                Some(existing) => *existing = row,
                None => rows.push(row),
            }
        }))
    }

    pub fn remove_variable(&self, id: &str, name: &str) -> Value {
        self.with_environment(id, |rows| rows.retain(|r| r["name"] != name))
    }

    /// Marks a variable sensitive (its value is then kept on the server only) or plain. A saved
    /// sensitive value cannot be shown, so making it plain clears it.
    pub fn set_variable_sensitive(&self, id: &str, name: &str, sensitive: bool) -> Value {
        self.with_environment(id, |rows| {
            if let Some(row) = rows.iter_mut().find(|r| r["name"] == name) {
                if !sensitive && row["sensitive"] == true {
                    row["value"] = json!("");
                    row.as_object_mut().expect("a row").remove("valueRedacted");
                }
                row["sensitive"] = json!(sensitive);
            }
        })
    }

    pub fn custom_models(&self, id: &str) -> Vec<CustomModel> {
        self.instance(id)["config"]["customModels"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|m| match m {
                Value::String(slug) => Some((slug.clone(), None)),
                Value::Object(o) => Some((
                    o.get("slug")?.as_str()?.to_owned(),
                    o.get("name").and_then(Value::as_str).map(str::to_owned),
                )),
                _ => None,
            })
            .collect()
    }

    /// `ProviderModelsSection`'s add, with T3's checks.
    pub fn add_custom_model(&self, id: &str, slug: &str) -> Result<Value, String> {
        let slug = slug.trim();
        if slug.is_empty() {
            return Err("Enter a model slug.".into());
        }
        if slug.len() > 256 {
            return Err("Model slugs must be 256 characters or less.".into());
        }
        if self.custom_models(id).iter().any(|(s, _)| s == slug) {
            return Err("That custom model is already saved.".into());
        }
        if self.provider(id).is_some_and(|p| {
            p["models"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|m| m["slug"] == slug && m["isCustom"] != true)
        }) {
            return Err("That model is already built in.".into());
        }
        let mut instance = self.instance(id);
        if !instance["config"].is_object() {
            instance["config"] = json!({});
        }
        let models = instance["config"]
            .as_object_mut()
            .expect("just made")
            .entry("customModels")
            .or_insert_with(|| json!([]));
        if let Some(list) = models.as_array_mut() {
            list.push(json!(slug));
        }
        Ok(Self::upsert(id, instance))
    }

    pub fn remove_custom_model(&self, id: &str, slug: &str) -> Value {
        let mut instance = self.instance(id);
        if let Some(list) = instance
            .get_mut("config")
            .and_then(|c| c.get_mut("customModels"))
            .and_then(Value::as_array_mut)
        {
            list.retain(|m| m.as_str() != Some(slug) && m["slug"] != slug);
            if list.is_empty() {
                instance["config"]
                    .as_object_mut()
                    .expect("has customModels")
                    .remove("customModels");
            }
        }
        Self::upsert(id, instance)
    }

    /// The ids in use (configured or running).
    pub fn ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = self.instances.keys().cloned().collect();
        for p in &self.providers {
            if let Some(id) = p["instanceId"].as_str()
                && !ids.iter().any(|i| i == id)
            {
                ids.push(id.to_owned());
            }
        }
        ids
    }

    /// Add provider: a `create` of a new instance of `driver` labelled `label`.
    pub fn create(&self, driver: &str, label: &str) -> Result<(String, Value), String> {
        let ids = self.ids();
        let id = derive_instance_id(driver, label, ids.iter().map(String::as_str));
        if let Some(error) = validate_instance_id(&id, ids.iter().map(String::as_str)) {
            return Err(error);
        }
        let mut instance = json!({"driver": driver, "enabled": true});
        if !label.trim().is_empty() {
            instance["displayName"] = json!(label.trim());
        }
        let mutation = json!({"operation": "create", "instanceId": id, "instance": instance});
        Ok((id, mutation))
    }

    pub fn remove(id: &str) -> Value {
        json!({"operation": "remove", "instanceId": id})
    }

    /// When the providers were last checked (the latest `checkedAt`).
    pub fn checked_at(&self) -> Option<&str> {
        self.providers
            .iter()
            .filter_map(|p| p["checkedAt"].as_str())
            .max()
    }
}

#[cfg(test)]
mod update_tests;

#[cfg(test)]
mod tests {
    use super::*;

    fn provider(id: &str, extra: Value) -> Value {
        let mut p = json!({"instanceId": id, "driver": "claudeAgent", "displayName": "Claude",
            "enabled": true, "installed": true, "version": "2.1.332", "status": "ready",
            "auth": {"status": "unknown"}, "checkedAt": "2026-12-04T10:00:00.000Z",
            "models": [{"slug": "claude-sonnet-5-5", "name": "Sonnet", "isCustom": false}]});
        for (k, v) in extra.as_object().unwrap() {
            p[k] = v.clone();
        }
        p
    }

    fn settings() -> ProviderSettings {
        ProviderSettings::from_config(
            &json!({"providerInstances": {
                "claudeAgent_work": {"driver": "claudeAgent", "displayName": "Work",
                    "environment": [
                        {"name": "ANTHROPIC_API_KEY", "value": "", "sensitive": true, "valueRedacted": true},
                        {"name": "PLAIN", "value": "1", "sensitive": false}],
                    "config": {"homePath": "~/.claude-work", "customModels": ["m1"]}},
                "cursor": {"driver": "cursor", "enabled": true}
            }}),
            &[
                provider("claudeAgent", json!({})),
                provider(
                    "claudeAgent_work",
                    json!({"displayName": "Work",
                    "auth": {"status": "authenticated", "label": "Claude Max Subscription"}}),
                ),
                provider(
                    "codex",
                    json!({"driver": "codex", "displayName": "Codex",
                    "enabled": false, "installed": false, "status": "disabled", "version": null,
                    "message": "Codex is disabled in Kiln settings."}),
                ),
            ],
        )
    }

    #[test]
    fn rows_follow_the_server_then_the_instances_it_cannot_run() {
        let rows = settings().rows();
        let ids: Vec<&str> = rows.iter().map(|r| r.instance_id.as_str()).collect();
        assert_eq!(ids, ["claudeAgent", "claudeAgent_work", "codex", "cursor"]);
        assert_eq!(rows[0].headline, "Available");
        assert_eq!(rows[0].version_label.as_deref(), Some("v2.1.332"));
        assert!(!rows[0].removable);
        assert_eq!(rows[1].name, "Work");
        assert_eq!(rows[1].headline, "Authenticated · Claude Max Subscription");
        assert!(rows[1].removable);
        assert_eq!(rows[2].status, StatusKey::Disabled);
        assert_eq!(rows[2].headline, "Disabled");
        assert!(!rows[2].enabled);
        assert!(!rows[3].supported);
        assert!(
            rows[3]
                .detail
                .as_deref()
                .unwrap()
                .contains("not available in this build")
        );
    }

    #[test]
    fn rows_show_the_installed_version_over_the_reported_one() {
        let updated = provider("claudeAgent", json!({"installedVersion": "2.1.333"}));
        let rows = ProviderSettings::from_config(&Value::Null, &[updated]).rows();
        assert_eq!(rows[0].version_label.as_deref(), Some("v2.1.333"));
    }

    #[test]
    fn t3s_summaries() {
        let base = provider("x", json!({}));
        let with = |extra: Value| {
            let mut p = base.clone();
            for (k, v) in extra.as_object().unwrap() {
                p[k] = v.clone();
            }
            summary(Some(&p))
        };
        assert_eq!(
            with(
                json!({"installed": false, "message": "Claude Agent CLI (`claude`) was not found on PATH."})
            ),
            (
                "Not found".into(),
                Some("Claude Agent CLI (`claude`) was not found on PATH.".into())
            )
        );
        assert_eq!(
            with(json!({"auth": {"status": "unauthenticated"}, "status": "error"})).0,
            "Not authenticated"
        );
        assert_eq!(
            with(json!({"status": "error"})),
            (
                "Unavailable".into(),
                Some("The provider failed its startup checks.".into())
            )
        );
        assert_eq!(summary(None).0, "Checking provider status");
    }

    #[test]
    fn edits_upsert_the_whole_instance() {
        let s = settings();
        assert_eq!(
            s.set_enabled("claudeAgent", false),
            json!({"operation": "upsert", "instanceId": "claudeAgent",
                   "instance": {"driver": "claudeAgent", "enabled": false}})
        );
        let m = s.set_config_field("claudeAgent_work", "binaryPath", " /opt/claude ");
        assert_eq!(m["instance"]["config"]["binaryPath"], "/opt/claude");
        assert_eq!(m["instance"]["config"]["homePath"], "~/.claude-work");
        assert_eq!(m["instance"]["displayName"], "Work");
        let cleared = s.set_config_field("claudeAgent_work", "homePath", "");
        assert!(cleared["instance"]["config"].get("homePath").is_none());
        // The redacted row is sent back as it came, so the server keeps its value.
        let added = s
            .set_variable("claudeAgent_work", "GITHUB_TOKEN", "ghp")
            .unwrap();
        let env = added["instance"]["environment"].as_array().unwrap();
        assert_eq!(env[0]["valueRedacted"], true);
        assert_eq!(
            env[2],
            json!({"name": "GITHUB_TOKEN", "value": "ghp", "sensitive": true})
        );
        assert!(s.set_variable("claudeAgent_work", "1BAD", "x").is_err());
        let plain = s.set_variable_sensitive("claudeAgent_work", "ANTHROPIC_API_KEY", false);
        assert_eq!(
            plain["instance"]["environment"][0],
            json!({"name": "ANTHROPIC_API_KEY", "value": "", "sensitive": false})
        );
        let removed = s.remove_variable("claudeAgent_work", "PLAIN");
        assert_eq!(
            removed["instance"]["environment"].as_array().unwrap().len(),
            1
        );
    }

    #[test]
    fn the_environment_masks_sensitive_values() {
        let env = settings().environment("claudeAgent_work");
        assert_eq!(
            env[0],
            EnvRow {
                name: "ANTHROPIC_API_KEY".into(),
                value: String::new(),
                sensitive: true,
                saved: true
            }
        );
        assert_eq!(env[1].value, "1");
        assert!(looks_secret("OPENAI_API_KEY"));
        assert!(!looks_secret("PATH"));
    }

    #[test]
    fn custom_models_are_checked_as_t3_does() {
        let s = settings();
        assert_eq!(
            s.custom_models("claudeAgent_work"),
            [("m1".to_owned(), None)]
        );
        assert_eq!(
            s.add_custom_model("claudeAgent_work", "m1").unwrap_err(),
            "That custom model is already saved."
        );
        assert_eq!(
            s.add_custom_model("claudeAgent", "claude-sonnet-5-5")
                .unwrap_err(),
            "That model is already built in."
        );
        assert_eq!(
            s.add_custom_model("claudeAgent", " ").unwrap_err(),
            "Enter a model slug."
        );
        let added = s.add_custom_model("claudeAgent", "claude-next").unwrap();
        assert_eq!(
            added["instance"]["config"]["customModels"],
            json!(["claude-next"])
        );
        let removed = s.remove_custom_model("claudeAgent_work", "m1");
        assert!(removed["instance"]["config"].get("customModels").is_none());
    }

    #[test]
    fn vibe_can_be_added_with_its_binary_and_home() {
        assert_eq!(driver_label("vibe"), Some("Vibe"));
        assert!(DRIVERS.iter().any(|(driver, _)| *driver == "vibe"));
        let keys: Vec<_> = runtime_fields("vibe").iter().map(|f| f.key).collect();
        assert_eq!(keys, ["binaryPath", "homePath"]);
    }

    #[test]
    fn new_instances_get_t3s_ids() {
        let s = settings();
        let (id, mutation) = s.create("claudeAgent", "Work").unwrap();
        assert_eq!(id, "claudeAgent_work_2");
        assert_eq!(
            mutation,
            json!({"operation": "create", "instanceId": "claudeAgent_work_2",
                   "instance": {"driver": "claudeAgent", "enabled": true, "displayName": "Work"}})
        );
        assert_eq!(derive_instance_id("codex", "My Team!", []), "codex_my_team");
        assert_eq!(derive_instance_id("codex", "", ["codex"]), "codex_2");
        assert_eq!(
            validate_instance_id("9x", []).unwrap(),
            "Instance ID must start with a letter and use only letters, digits, '-', or '_'."
        );
    }
}
