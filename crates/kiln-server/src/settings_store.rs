//! The server's settings (T3's `ServerSettings`): the defaults, as `<home>/settings.json` (T3's
//! `userdata/settings.json`) changes them, and `server.updateSettings`, which patches the file and
//! tells every `subscribeServerConfig` subscriber (`settingsUpdated`).
//!
//! `linkedEnvironmentsEnabled` acts on the running server here (it is the shared [`LinksFlag`]);
//! `providerInstances` is read by the provider registry, which follows [`ServerSettings::subscribe`]
//! (see [`crate::provider_settings`]: whole-map patches, `providerInstanceMutation`, sensitive
//! values kept out of the file and out of what clients see). The rest are kept and reported for
//! the clients that read them.
//!
//! Kiln adds `worktreeManager` ([`crate::server_settings::worktree_manager`]) so its Settings can
//! switch it. T3 clients decode settings with Effect Schema, which ignores keys it does not know,
//! and T3's `ServerSettings` JSON schema allows them.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use kiln_protocol::server_config::default_server_settings;
use serde_json::{Map, Value, json};
use tokio::sync::watch;

use crate::peer::LinksFlag;
use crate::provider_settings::{self, Mutation};

pub const TEXT_GENERATION_MODEL: &str = "textGenerationModelSelection";

const FILE: &str = "settings.json";
const LINKED_ENVIRONMENTS: &str = "linkedEnvironmentsEnabled";

/// T3's defaults plus Kiln's own settings that clients see.
fn defaults() -> Value {
    let mut settings = default_server_settings();
    settings[crate::server_settings::WORKTREE_MANAGER_KEY] =
        json!(crate::server_settings::WORKTREE_MANAGERS[0]);
    settings
}

/// The settings of one server.
pub struct ServerSettings {
    path: PathBuf,
    links: LinksFlag,
    /// Serialises read-modify-write of the file.
    write: Mutex<()>,
    changes: watch::Sender<Value>,
}

/// Why a patch was refused: T3's `ServerSettingsError`.
#[derive(Debug, Clone, PartialEq)]
pub struct SettingsError {
    pub operation: &'static str,
    pub detail: Option<String>,
    pub provider_instance_id: Option<String>,
}

impl SettingsError {
    pub fn to_wire(&self, path: &Path) -> Value {
        let mut wire = json!({
            "_tag": "ServerSettingsError",
            "settingsPath": path.display().to_string(),
            "operation": self.operation,
        });
        if let Some(id) = &self.provider_instance_id {
            wire["providerInstanceId"] = json!(id);
        }
        if let Some(detail) = &self.detail {
            // T3's `cause` is a defect, encoded as Effect does.
            wire["cause"] = json!({"name": "Error", "message": detail});
        }
        wire
    }
}

impl ServerSettings {
    /// Reads `<home>/settings.json`. Linked environments starts as the file says, else as
    /// `links_default` (the server's option), and `links` follows it from then on.
    pub fn open(home: &Path, links: LinksFlag, links_default: bool) -> Self {
        let path = home.join(FILE);
        let file = read_file(&path);
        links.set(
            file.get(LINKED_ENVIRONMENTS)
                .and_then(Value::as_bool)
                .unwrap_or(links_default),
        );
        let (changes, _) = watch::channel(Value::Null);
        let settings = ServerSettings {
            path,
            links,
            write: Mutex::new(()),
            changes,
        };
        settings.changes.send_replace(settings.current());
        settings
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The settings as they stand: the defaults, each known key the file sets, and whether
    /// Linked environments is on.
    pub fn current(&self) -> Value {
        let mut settings = defaults();
        let default_model = settings[TEXT_GENERATION_MODEL].clone();
        if let (Some(settings), Value::Object(file)) =
            (settings.as_object_mut(), read_file(&self.path))
        {
            for (key, value) in file {
                if let Some(slot) = settings.get_mut(&key)
                    && same_kind(slot, &value)
                {
                    *slot = value;
                }
            }
        }
        settings[TEXT_GENERATION_MODEL] =
            stored_model_selection(&settings[TEXT_GENERATION_MODEL]).unwrap_or(default_model);
        settings["threadTitleInstructions"] = json!(
            settings["threadTitleInstructions"]
                .as_str()
                .unwrap_or_default()
                .trim()
        );
        settings[LINKED_ENVIRONMENTS] = Value::Bool(self.links.get());
        provider_settings::redact(&mut settings[provider_settings::KEY]);
        settings
    }

    /// `providerInstances` as saved, sensitive values redacted (as [`Self::current`] has it).
    pub fn provider_instances(&self) -> Value {
        self.current()[provider_settings::KEY].clone()
    }

    /// Each change of [`Self::current`], starting with the current settings.
    pub fn subscribe(&self) -> watch::Receiver<Value> {
        self.changes.subscribe()
    }

    /// Applies `patch` (a deep partial of the settings), saves it, and returns the settings.
    pub fn update(&self, patch: &Value) -> Result<Value, SettingsError> {
        self.update_with(patch, None)
    }

    /// `updateProviderInstance` when `mutation` (a `ProviderInstanceMutation`) is given: the
    /// patch, then the mutation. `create` of an id that exists is refused
    /// (`create-provider-instance`).
    pub fn update_with(
        &self,
        patch: &Value,
        mutation: Option<&Value>,
    ) -> Result<Value, SettingsError> {
        let Value::Object(patch) = patch else {
            return Err(normalize("the patch is not an object"));
        };
        let mutation = mutation
            .map(Mutation::parse)
            .transpose()
            .map_err(normalize)?;
        let defaults = defaults();
        for (key, value) in patch {
            if key == "setModelFavorites" {
                if !value.as_array().is_some_and(|changes| {
                    changes.iter().all(|change| {
                        change["provider"]
                            .as_str()
                            .is_some_and(|id| !id.trim().is_empty())
                            && change["model"]
                                .as_str()
                                .is_some_and(|id| !id.trim().is_empty())
                            && change["favorite"].is_boolean()
                    })
                }) {
                    return Err(normalize("invalid setModelFavorites"));
                }
                continue;
            }
            match defaults.get(key) {
                Some(default) if same_kind(default, value) => {}
                Some(_) => return Err(normalize(format!("{key} has the wrong type"))),
                None => return Err(normalize(format!("{key} is not a setting"))),
            }
            if key == crate::server_settings::WORKTREE_MANAGER_KEY
                && !crate::server_settings::WORKTREE_MANAGERS
                    .contains(&value.as_str().unwrap_or(""))
            {
                return Err(normalize(format!("{key} must be \"git\" or \"worktrunk\"")));
            }
        }
        if let Some(instances) = patch.get(provider_settings::KEY) {
            provider_settings::check_instances(instances).map_err(normalize)?;
        }
        {
            let _guard = self.write.lock().unwrap();
            let mut file = match read_file(&self.path) {
                Value::Object(file) => file,
                _ => Map::new(),
            };
            let previous = file
                .get(provider_settings::KEY)
                .cloned()
                .unwrap_or_else(|| json!({}));
            if let Some(Mutation::Create { instance_id, .. }) = &mutation
                && previous.get(instance_id).is_some()
            {
                return Err(SettingsError {
                    operation: "create-provider-instance",
                    detail: None,
                    provider_instance_id: Some(instance_id.clone()),
                });
            }
            for (key, value) in patch
                .iter()
                .filter(|(key, _)| key.as_str() != "setModelFavorites")
            {
                if key == TEXT_GENERATION_MODEL {
                    let old = file
                        .get(key)
                        .and_then(stored_model_selection)
                        .unwrap_or_else(|| defaults[key].clone());
                    file.insert(key.clone(), patch_model_selection(&old, value)?);
                    continue;
                }
                if key == "threadTitleInstructions" {
                    file.insert(
                        key.clone(),
                        json!(value.as_str().unwrap_or_default().trim()),
                    );
                    continue;
                }
                match (file.get_mut(key), value) {
                    // Whole maps, so a driver's config is never half merged (T3).
                    (Some(Value::Object(old)), Value::Object(new))
                        if key != provider_settings::KEY =>
                    {
                        merge(old, new)
                    }
                    _ => {
                        file.insert(key.clone(), value.clone());
                    }
                }
            }
            if let Some(changes) = patch.get("setModelFavorites").and_then(Value::as_array) {
                let mut favorites = file
                    .get("favorites")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                for change in changes {
                    let matches = |favorite: &Value| {
                        favorite["provider"] == change["provider"]
                            && favorite["model"] == change["model"]
                    };
                    if change["favorite"] == true {
                        if !favorites.iter().any(matches) {
                            favorites.push(
                                json!({"provider": change["provider"], "model": change["model"]}),
                            );
                        }
                    } else {
                        favorites.retain(|favorite| !matches(favorite));
                    }
                }
                file.insert("favorites".into(), Value::Array(favorites));
            }
            if let Some(mutation) = &mutation {
                let instances = file
                    .entry(provider_settings::KEY)
                    .or_insert_with(|| json!({}));
                if !instances.is_object() {
                    *instances = json!({});
                }
                if let Value::Object(instances) = instances {
                    mutation.apply(instances);
                }
            }
            if mutation.is_some() || patch.contains_key(provider_settings::KEY) {
                let secrets = self.path.with_file_name("secrets");
                if let Some(next) = file.get_mut(provider_settings::KEY) {
                    provider_settings::store_secrets(&secrets, &previous, next).map_err(
                        |error| SettingsError {
                            operation: "write-secret",
                            detail: Some(error.to_string()),
                            provider_instance_id: None,
                        },
                    )?;
                }
            }
            let text = serde_json::to_string_pretty(&Value::Object(file)).map_err(write_error)?;
            std::fs::write(&self.path, text).map_err(write_error)?;
            if let Some(on) = patch.get(LINKED_ENVIRONMENTS).and_then(Value::as_bool) {
                self.links.set(on);
            }
            let current = self.current();
            self.changes.send_replace(current.clone());
            Ok(current)
        }
    }
}

fn read_file(path: &Path) -> Value {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .filter(Value::is_object)
        .unwrap_or_else(|| Value::Object(Map::new()))
}

/// Whether `value` may stand where `default` does. `null` defaults (optional settings) take
/// anything.
fn same_kind(default: &Value, value: &Value) -> bool {
    match default {
        Value::Null => true,
        Value::Bool(_) => value.is_boolean(),
        Value::Number(_) => value.is_number() || value.is_null(),
        Value::String(_) => value.is_string(),
        Value::Array(_) => value.is_array(),
        Value::Object(_) => value.is_object(),
    }
}

/// Migrate the provider key and object-shaped options that older T3 settings used.
fn stored_model_selection(value: &Value) -> Option<Value> {
    let selection: kiln_protocol::orchestration::ModelSelection =
        serde_json::from_value(value.clone()).ok()?;
    let mut patch = json!({"instanceId": selection.instance_id, "model": selection.model});
    if let Some(options) = selection.options {
        patch["options"] = match options {
            Value::Object(options) => Value::Array(
                options
                    .into_iter()
                    .map(|(id, value)| json!({"id": id, "value": value}))
                    .collect(),
            ),
            other => other,
        };
    }
    patch_model_selection(&Value::Null, &patch).ok()
}

fn patch_model_selection(old: &Value, patch: &Value) -> Result<Value, SettingsError> {
    let identity_changed = patch.get("instanceId").is_some() || patch.get("model").is_some();
    let mut selection = json!({
        "instanceId": patch.get("instanceId").unwrap_or(&old["instanceId"]),
        "model": patch.get("model").unwrap_or(&old["model"]),
    });
    for key in ["instanceId", "model"] {
        let value = selection[key]
            .as_str()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .ok_or_else(|| normalize(format!("Invalid {TEXT_GENERATION_MODEL}.{key}")))?;
        selection[key] = json!(value);
    }
    let mut options = if identity_changed {
        Vec::new()
    } else {
        old["options"].as_array().cloned().unwrap_or_default()
    };
    if let Some(changes) = patch.get("options") {
        let changes = changes
            .as_array()
            .ok_or_else(|| normalize("Invalid model options"))?;
        if changes.is_empty() {
            options.clear();
        }
        for change in changes {
            let id = change["id"]
                .as_str()
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .ok_or_else(|| normalize("Invalid model option id"))?;
            let value = &change["value"];
            if !value.is_string() && !value.is_boolean() {
                return Err(normalize("Invalid model option value"));
            }
            let option = json!({"id": id, "value": value});
            if let Some(existing) = options.iter_mut().find(|old| old["id"] == id) {
                *existing = option;
            } else {
                options.push(option);
            }
        }
    }
    if !options.is_empty() {
        selection["options"] = json!(options);
    }
    Ok(selection)
}

fn merge(old: &mut Map<String, Value>, new: &Map<String, Value>) {
    for (key, value) in new {
        match (old.get_mut(key), value) {
            (Some(Value::Object(old)), Value::Object(new)) => merge(old, new),
            _ => {
                old.insert(key.clone(), value.clone());
            }
        }
    }
}

fn normalize(detail: impl Into<String>) -> SettingsError {
    SettingsError {
        operation: "normalize",
        detail: Some(detail.into()),
        provider_instance_id: None,
    }
}

fn write_error(error: impl std::fmt::Display) -> SettingsError {
    SettingsError {
        operation: "write-file",
        detail: Some(error.to_string()),
        provider_instance_id: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn turning_linked_environments_off_flips_the_flag_every_part_reads() {
        let home = tempfile::tempdir().unwrap();
        let links = LinksFlag::new(false);
        let settings = ServerSettings::open(home.path(), links.clone(), true);
        assert!(links.get(), "the option's default when the file is silent");
        let mut changes = settings.subscribe();
        settings
            .update(&json!({"linkedEnvironmentsEnabled": false}))
            .unwrap();
        assert!(!links.get());
        assert!(changes.has_changed().unwrap());
        assert_eq!(changes.borrow_and_update()[LINKED_ENVIRONMENTS], false);
        // The file wins over the option at the next start.
        let again = ServerSettings::open(home.path(), LinksFlag::new(true), true);
        assert_eq!(again.current()[LINKED_ENVIRONMENTS], false);
    }
}
