//! Provider instance settings: T3's `providerInstances` in `settings.json`
//! (`packages/contracts/src/providerInstance.ts`, `settings.ts`), as `server.updateSettings`
//! writes them (`providerInstanceMutation`, or a whole `providerInstances` map) and as the
//! provider registry reads them.
//!
//! - Ids and configs are checked against T3's schema ([`check_instances`], [`Mutation::parse`]).
//! - Sensitive environment values never stay in `settings.json` nor reach clients: they move to
//!   `<home>/secrets/provider-env-<instance>-<name>.bin` (T3's `settingsSecrets.ts` names, mode
//!   `0600`) and the row keeps `value: ""` with `valueRedacted: true` ([`store_secrets`],
//!   [`redact`]). A row sent back still redacted keeps its stored value.
//! - [`resolve`] turns the settings into what each instance runs with: enabled
//!   (`resolveProviderInstanceEnabled`), binary, environment (secrets read back, `homePath` as
//!   `CLAUDE_CONFIG_DIR` / `CODEX_HOME`), launch arguments and custom models.

use std::path::{Path, PathBuf};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde_json::{Map, Value};

/// The `settings.json` key.
pub const KEY: &str = "providerInstances";
/// Kiln's settings before T3's instances: `providers.<driver>.{binaryPath, enabled}`. Read for a
/// default instance that has no entry of its own, as T3 migrates its own legacy `providers`.
const LEGACY_KEY: &str = "providers";

/// What Kiln knows about each driver it can run.
#[derive(Debug, Clone, Copy)]
pub struct DriverInfo {
    pub kind: &'static str,
    pub display_name: &'static str,
    /// The binary looked up on `PATH` when the instance names none.
    pub binary: &'static str,
    /// The variable `config.homePath` sets.
    pub home_env: Option<&'static str>,
    /// Whether `config.launchArgs` applies.
    pub launch_args: bool,
}

pub const DRIVERS: [DriverInfo; 4] = [
    DriverInfo {
        kind: "claudeAgent",
        display_name: "Claude",
        binary: "claude",
        home_env: Some("CLAUDE_CONFIG_DIR"),
        launch_args: true,
    },
    DriverInfo {
        kind: "codex",
        display_name: "Codex",
        binary: "codex",
        home_env: Some("CODEX_HOME"),
        launch_args: true,
    },
    DriverInfo {
        kind: "antigravity",
        display_name: "Antigravity",
        binary: "agy",
        home_env: Some("GEMINI_HOME"),
        launch_args: true,
    },
    DriverInfo {
        kind: "vibe",
        display_name: "Vibe",
        binary: "vibe-acp",
        home_env: Some("VIBE_HOME"),
        launch_args: false,
    },
];

pub fn driver_info(kind: &str) -> Option<DriverInfo> {
    DRIVERS.iter().copied().find(|d| d.kind == kind)
}

/// `DEFAULT_DISABLED_PROVIDER_DRIVERS`: these start off until switched on.
fn default_enabled_for_driver(driver: &str) -> bool {
    !matches!(
        driver,
        "cursor" | "grok" | "fx" | "kiro" | "muse" | "pi" | "opencode" | "antigravity" | "vibe"
    )
}

// ---------------------------------------------------------------------------------------------
// Checking (T3's schema)
// ---------------------------------------------------------------------------------------------

/// `ProviderInstanceId` / `ProviderDriverKind`: `^[a-zA-Z][a-zA-Z0-9_-]*$`, at most 64.
pub fn is_slug(text: &str) -> bool {
    let mut bytes = text.bytes();
    text.len() <= 64
        && bytes.next().is_some_and(|b| b.is_ascii_alphabetic())
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// `ProviderInstanceEnvironmentVariableName`: `^[a-zA-Z_][a-zA-Z0-9_]*$`, at most 128.
pub fn is_env_name(text: &str) -> bool {
    let mut bytes = text.bytes();
    text.len() <= 128
        && bytes
            .next()
            .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn non_empty_string(value: &Value) -> bool {
    value.as_str().is_some_and(|s| !s.trim().is_empty())
}

/// One `ProviderInstanceConfig` (encoded form).
pub fn check_instance(instance: &Value) -> Result<(), String> {
    let Value::Object(fields) = instance else {
        return Err("a provider instance must be an object".into());
    };
    match fields.get("driver").and_then(Value::as_str) {
        Some(driver) if is_slug(driver) => {}
        _ => return Err("driver must be a provider driver kind".into()),
    }
    for key in ["displayName", "accentColor"] {
        if let Some(value) = fields.get(key)
            && !non_empty_string(value)
        {
            return Err(format!("{key} must be a non-empty string"));
        }
    }
    if let Some(enabled) = fields.get("enabled")
        && !enabled.is_boolean()
    {
        return Err("enabled must be a boolean".into());
    }
    if let Some(access) = fields.get("usageAccess")
        && !matches!(access.as_str(), Some("allowed" | "denied"))
    {
        return Err("usageAccess must be allowed or denied".into());
    }
    if let Some(environment) = fields.get("environment") {
        let Value::Array(variables) = environment else {
            return Err("environment must be an array".into());
        };
        for variable in variables {
            check_variable(variable)?;
        }
    }
    Ok(())
}

fn check_variable(variable: &Value) -> Result<(), String> {
    let Value::Object(fields) = variable else {
        return Err("an environment variable must be an object".into());
    };
    match fields.get("name").and_then(Value::as_str) {
        Some(name) if is_env_name(name) => {}
        Some(name) => return Err(format!("{name:?} is not an environment variable name")),
        None => return Err("an environment variable needs a name".into()),
    }
    if fields.get("value").is_some_and(|v| !v.is_string()) {
        return Err("an environment variable's value must be a string".into());
    }
    for key in ["sensitive", "valueRedacted"] {
        if fields.get(key).is_some_and(|v| !v.is_boolean()) {
            return Err(format!("{key} must be a boolean"));
        }
    }
    if fields.get("secret").is_some_and(|v| !v.is_object()) {
        return Err("secret must be a secret reference".into());
    }
    Ok(())
}

/// A whole `providerInstances` map.
pub fn check_instances(instances: &Value) -> Result<(), String> {
    let Value::Object(map) = instances else {
        return Err(format!("{KEY} must be an object"));
    };
    for (id, instance) in map {
        if !is_slug(id) {
            return Err(format!("{id:?} is not a provider instance id"));
        }
        check_instance(instance).map_err(|e| format!("{KEY}.{id}: {e}"))?;
    }
    Ok(())
}

/// `ProviderInstanceMutation`.
#[derive(Debug, Clone, PartialEq)]
pub enum Mutation {
    Create {
        instance_id: String,
        instance: Value,
    },
    Upsert {
        instance_id: String,
        instance: Value,
    },
    Remove {
        instance_id: String,
    },
}

impl Mutation {
    pub fn parse(wire: &Value) -> Result<Self, String> {
        let instance_id = wire["instanceId"]
            .as_str()
            .filter(|id| is_slug(id))
            .ok_or("instanceId must be a provider instance id")?
            .to_owned();
        let instance = || -> Result<Value, String> {
            let instance = wire.get("instance").ok_or("instance is missing")?;
            check_instance(instance)?;
            Ok(instance.clone())
        };
        match wire["operation"].as_str() {
            Some("create") => Ok(Mutation::Create {
                instance_id,
                instance: instance()?,
            }),
            Some("upsert") => Ok(Mutation::Upsert {
                instance_id,
                instance: instance()?,
            }),
            Some("remove") => Ok(Mutation::Remove { instance_id }),
            _ => Err("operation must be create, upsert or remove".into()),
        }
    }

    pub fn instance_id(&self) -> &str {
        match self {
            Mutation::Create { instance_id, .. }
            | Mutation::Upsert { instance_id, .. }
            | Mutation::Remove { instance_id } => instance_id,
        }
    }

    /// `applyProviderInstanceMutation`.
    pub fn apply(&self, instances: &mut Map<String, Value>) {
        match self {
            Mutation::Create {
                instance_id,
                instance,
            }
            | Mutation::Upsert {
                instance_id,
                instance,
            } => {
                instances.insert(instance_id.clone(), instance.clone());
            }
            Mutation::Remove { instance_id } => {
                instances.remove(instance_id);
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Sensitive values
// ---------------------------------------------------------------------------------------------

/// T3's secret name for a sensitive variable (`settingsSecrets.ts`).
fn secret_name(instance_id: &str, variable: &str) -> String {
    format!(
        "provider-env-{}-{}",
        URL_SAFE_NO_PAD.encode(instance_id),
        URL_SAFE_NO_PAD.encode(variable)
    )
}

pub(crate) fn secret_path(secrets: &Path, name: &str) -> PathBuf {
    secrets.join(format!("{name}.bin"))
}

pub(crate) fn write_secret(secrets: &Path, name: &str, value: &str) -> std::io::Result<()> {
    std::fs::create_dir_all(secrets)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(secrets, std::fs::Permissions::from_mode(0o700))?;
    }
    let path = secret_path(secrets, name);
    let temp = secrets.join(format!(".{name}.tmp"));
    {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        use std::io::Write as _;
        options.open(&temp)?.write_all(value.as_bytes())?;
    }
    std::fs::rename(temp, path)
}

pub(crate) fn read_secret(secrets: &Path, name: &str) -> Option<String> {
    std::fs::read_to_string(secret_path(secrets, name)).ok()
}

fn remove_secret(secrets: &Path, name: &str) {
    let _ = std::fs::remove_file(secret_path(secrets, name));
}

fn variables(instances: &Value) -> Vec<(String, &Map<String, Value>)> {
    let Value::Object(map) = instances else {
        return Vec::new();
    };
    map.iter()
        .flat_map(|(id, instance)| {
            instance["environment"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_object)
                .map(move |variable| (id.clone(), variable))
        })
        .collect()
}

fn is_sensitive(variable: &Map<String, Value>) -> bool {
    variable.get("sensitive").and_then(Value::as_bool) == Some(true)
}

fn is_redacted(variable: &Map<String, Value>) -> bool {
    variable.get("valueRedacted").and_then(Value::as_bool) == Some(true)
}

fn inline_value(variable: &Map<String, Value>) -> &str {
    variable.get("value").and_then(Value::as_str).unwrap_or("")
}

/// `persistSettingsSecrets`: moves each sensitive value of `next` into `secrets` and leaves the
/// row redacted; drops the stored values `previous` had that `next` no longer keeps.
pub fn store_secrets(secrets: &Path, previous: &Value, next: &mut Value) -> std::io::Result<()> {
    // A legacy inline value moves to the store when the row is saved again still redacted.
    let mut inline = std::collections::HashMap::new();
    let mut before = std::collections::HashSet::new();
    for (id, variable) in variables(previous) {
        let Some(name) = variable.get("name").and_then(Value::as_str) else {
            continue;
        };
        if !is_sensitive(variable) {
            continue;
        }
        let secret = secret_name(&id, name);
        if !is_redacted(variable) && !inline_value(variable).is_empty() {
            inline.insert(secret.clone(), inline_value(variable).to_owned());
        }
        before.insert(secret);
    }
    let mut kept = std::collections::HashSet::new();
    if let Value::Object(map) = next {
        for (id, instance) in map.iter_mut() {
            let Some(environment) = instance
                .get_mut("environment")
                .and_then(Value::as_array_mut)
            else {
                continue;
            };
            for variable in environment.iter_mut().filter_map(Value::as_object_mut) {
                let Some(name) = variable.get("name").and_then(Value::as_str) else {
                    continue;
                };
                let secret = secret_name(id, name);
                if variable.contains_key("secret") {
                    // A reference to another secret provider: nothing of ours to keep.
                    continue;
                }
                if !is_sensitive(variable) {
                    remove_secret(secrets, &secret);
                    variable.remove("valueRedacted");
                    continue;
                }
                let value = inline_value(variable).to_owned();
                if is_redacted(variable) && value.is_empty() {
                    if let Some(legacy) = inline.get(&secret)
                        && read_secret(secrets, &secret).is_none()
                    {
                        write_secret(secrets, &secret, legacy)?;
                    }
                    kept.insert(secret);
                } else if value.is_empty() {
                    remove_secret(secrets, &secret);
                    variable.remove("valueRedacted");
                    continue;
                } else {
                    write_secret(secrets, &secret, &value)?;
                    kept.insert(secret);
                }
                variable.insert("value".into(), Value::String(String::new()));
                variable.insert("valueRedacted".into(), Value::Bool(true));
            }
        }
    }
    for secret in before.difference(&kept) {
        remove_secret(secrets, secret);
    }
    Ok(())
}

/// `redactServerSettingsForClient`: a sensitive value is never sent, only that one is saved.
pub fn redact(instances: &mut Value) {
    let Value::Object(map) = instances else {
        return;
    };
    for instance in map.values_mut() {
        let Some(environment) = instance
            .get_mut("environment")
            .and_then(Value::as_array_mut)
        else {
            continue;
        };
        for variable in environment.iter_mut().filter_map(Value::as_object_mut) {
            if !is_sensitive(variable) {
                continue;
            }
            let saved = is_redacted(variable) || !inline_value(variable).is_empty();
            variable.insert("value".into(), Value::String(String::new()));
            if saved {
                variable.insert("valueRedacted".into(), Value::Bool(true));
            }
        }
    }
}

/// The sensitive variables an instance map holds: `(instance id, variable name)`.
pub fn sensitive_variables(instances: &Value) -> Vec<(String, String)> {
    variables(instances)
        .into_iter()
        .filter(|(_, variable)| is_sensitive(variable) || variable.contains_key("secret"))
        .filter_map(|(id, variable)| Some((id, variable.get("name")?.as_str()?.to_owned())))
        .collect()
}

// ---------------------------------------------------------------------------------------------
// Resolution
// ---------------------------------------------------------------------------------------------

/// What one instance runs with.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedInstance {
    pub instance_id: String,
    pub driver: String,
    pub display_name: Option<String>,
    pub accent_color: Option<String>,
    pub enabled: bool,
    /// `config.binaryPath`, when set.
    pub binary_path: Option<String>,
    pub launch_args: Vec<String>,
    pub env: Vec<(String, String)>,
    /// `config.customModels`: `(slug, name)`.
    pub custom_models: Vec<(String, Option<String>)>,
}

/// `resolveProviderInstanceEnabled`; an instance with no entry is on for the default Claude and
/// Codex only (`isUnconfiguredDefaultInstanceEnabled`).
pub fn instance_enabled(instance: &Value) -> bool {
    let config_enabled = instance["config"]["enabled"].as_bool();
    let enabled = instance["enabled"].as_bool();
    if enabled == Some(false) || config_enabled == Some(false) {
        return false;
    }
    enabled
        .or(config_enabled)
        .unwrap_or_else(|| default_enabled_for_driver(instance["driver"].as_str().unwrap_or("")))
}

/// The instances of `drivers` the settings file in `home` describes: each driver's default
/// instance (id = driver kind) first, then the extra instances of that driver in file order.
/// Instances of other drivers are left out (their settings are kept, but Kiln cannot run them).
pub fn resolve(home: &Path, drivers: &[&str]) -> Vec<ResolvedInstance> {
    let file = read_settings(home);
    let configured = file
        .get(KEY)
        .filter(|v| check_instances(v).is_ok())
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let secrets = home.join("secrets");
    let mut resolved = Vec::new();
    for driver in drivers {
        let default = configured.get(*driver).cloned().unwrap_or_else(|| {
            legacy_instance(&file, driver).unwrap_or_else(|| serde_json::json!({"driver": driver}))
        });
        if default["driver"] == *driver {
            resolved.push(resolve_one(driver, &default, &secrets));
        }
        for (id, instance) in &configured {
            if id != driver && instance["driver"] == *driver {
                resolved.push(resolve_one(id, instance, &secrets));
            }
        }
    }
    resolved
}

fn legacy_instance(file: &Value, driver: &str) -> Option<Value> {
    let legacy = file.get(LEGACY_KEY)?.get(driver)?.as_object()?;
    let mut config = legacy.clone();
    let enabled = config.remove("enabled");
    let mut instance = serde_json::json!({"driver": driver, "config": config});
    if let Some(enabled) = enabled.filter(Value::is_boolean) {
        instance["enabled"] = enabled;
    }
    Some(instance)
}

fn trimmed(value: &Value) -> Option<String> {
    value
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn resolve_one(instance_id: &str, instance: &Value, secrets: &Path) -> ResolvedInstance {
    let driver = instance["driver"].as_str().unwrap_or_default().to_owned();
    let info = driver_info(&driver);
    let config = &instance["config"];
    let mut env = Vec::new();
    for variable in instance["environment"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
    {
        let Some(name) = variable.get("name").and_then(Value::as_str) else {
            continue;
        };
        let value = if variable.contains_key("secret") {
            // Secret providers (1Password, …) are not supported yet.
            tracing::warn!(
                instance = instance_id,
                name,
                "secret references are not supported"
            );
            None
        } else if is_sensitive(variable)
            && (is_redacted(variable) || inline_value(variable).is_empty())
        {
            read_secret(secrets, &secret_name(instance_id, name))
        } else {
            Some(inline_value(variable).to_owned())
        };
        if let Some(value) = value {
            env.push((name.to_owned(), value));
        }
    }
    if let (Some(var), Some(home)) = (info.and_then(|i| i.home_env), trimmed(&config["homePath"])) {
        env.retain(|(name, _)| name != var);
        env.push((var.to_owned(), expand_home(&home)));
    }
    let launch_args = if info.is_some_and(|i| i.launch_args) {
        config["launchArgs"]
            .as_str()
            .map(split_args)
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    let custom_models = config["customModels"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|model| match model {
            Value::String(slug) => trimmed(&Value::String(slug.clone())).map(|s| (s, None)),
            Value::Object(entry) => Some((
                trimmed(entry.get("slug")?)?,
                entry.get("name").and_then(trimmed),
            )),
            _ => None,
        })
        .collect();
    ResolvedInstance {
        instance_id: instance_id.to_owned(),
        driver,
        display_name: trimmed(&instance["displayName"]),
        accent_color: trimmed(&instance["accentColor"]),
        enabled: instance_enabled(instance),
        binary_path: trimmed(&config["binaryPath"]),
        launch_args,
        env,
        custom_models,
    }
}

pub(crate) fn expand_home(path: &str) -> String {
    match path.strip_prefix('~') {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => std::env::var("HOME")
            .map(|home| format!("{home}{rest}"))
            .unwrap_or_else(|_| path.to_owned()),
        _ => path.to_owned(),
    }
}

/// `tokenizeCliArgs`: words split on whitespace; single and double quotes group, a backslash
/// escapes the next character (outside single quotes).
pub fn split_args(text: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut in_word = false;
    let mut quote: Option<char> = None;
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some('\''), c) => current.push(c),
            (_, '\\') => {
                if let Some(next) = chars.next() {
                    current.push(next);
                }
                in_word = true;
            }
            (Some(_), c) => current.push(c),
            (None, '"' | '\'') => {
                quote = Some(c);
                in_word = true;
            }
            (None, c) if c.is_whitespace() => {
                if in_word {
                    args.push(std::mem::take(&mut current));
                    in_word = false;
                }
            }
            (None, c) => {
                current.push(c);
                in_word = true;
            }
        }
    }
    if in_word {
        args.push(current);
    }
    args
}

fn read_settings(home: &Path) -> Value {
    std::fs::read_to_string(home.join("settings.json"))
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .filter(Value::is_object)
        .unwrap_or_else(|| Value::Object(Map::new()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn ids_and_names_follow_t3s_patterns() {
        assert!(is_slug("claudeAgent_claude_work"));
        assert!(is_slug("codex-2"));
        assert!(!is_slug("2codex"));
        assert!(!is_slug("has space"));
        assert!(!is_slug(""));
        assert!(!is_slug(&"a".repeat(65)));
        assert!(is_env_name("_ANTHROPIC_API_KEY1"));
        assert!(!is_env_name("1X"));
        assert!(!is_env_name("A-B"));
    }

    #[test]
    fn mutations_parse_as_t3_encodes_them() {
        let create = Mutation::parse(&json!({
            "operation": "create", "instanceId": "claudeAgent_work",
            "instance": {"driver": "claudeAgent", "displayName": "Claude (work)",
                         "environment": [{"name": "X", "value": "1", "sensitive": false}],
                         "config": {"homePath": "~/.claude-work"}}
        }))
        .unwrap();
        assert_eq!(create.instance_id(), "claudeAgent_work");
        assert_eq!(
            Mutation::parse(&json!({"operation": "remove", "instanceId": "codex"})).unwrap(),
            Mutation::Remove {
                instance_id: "codex".into()
            }
        );
        for bad in [
            json!({"operation": "upsert", "instanceId": "codex"}),
            json!({"operation": "upsert", "instanceId": "bad id", "instance": {"driver": "codex"}}),
            json!({"operation": "upsert", "instanceId": "codex", "instance": {"driver": "1x"}}),
            json!({"operation": "rename", "instanceId": "codex"}),
            json!({"operation": "upsert", "instanceId": "codex",
                   "instance": {"driver": "codex", "environment": [{"name": "A-B", "value": ""}]}}),
            json!({"operation": "upsert", "instanceId": "codex",
                   "instance": {"driver": "codex", "enabled": "yes"}}),
        ] {
            assert!(Mutation::parse(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn launch_arguments_split_like_a_shell() {
        assert_eq!(
            split_args(r#"--chrome  --append-system-prompt "be brief" -c 'a b' x\ y"#),
            [
                "--chrome",
                "--append-system-prompt",
                "be brief",
                "-c",
                "a b",
                "x y"
            ]
        );
        assert!(split_args("   ").is_empty());
        assert_eq!(split_args(r#"--x """#), ["--x", ""]);
    }

    #[test]
    fn enabled_follows_t3s_rules() {
        assert!(instance_enabled(&json!({"driver": "claudeAgent"})));
        assert!(!instance_enabled(&json!({"driver": "antigravity"})));
        assert!(instance_enabled(
            &json!({"driver": "antigravity", "enabled": true})
        ));
        assert!(!instance_enabled(
            &json!({"driver": "codex", "enabled": true, "config": {"enabled": false}})
        ));
        assert!(!instance_enabled(
            &json!({"driver": "codex", "config": {"enabled": false}})
        ));
    }

    #[test]
    fn sensitive_values_move_to_the_secret_store_and_never_back_out() {
        let home = tempfile::tempdir().unwrap();
        let secrets = home.path().join("secrets");
        let mut next = json!({"claudeAgent": {"driver": "claudeAgent", "environment": [
            {"name": "ANTHROPIC_API_KEY", "value": "sk-1", "sensitive": true},
            {"name": "PLAIN", "value": "p", "sensitive": false}
        ]}});
        store_secrets(&secrets, &json!({}), &mut next).unwrap();
        assert_eq!(
            next["claudeAgent"]["environment"][0],
            json!({"name": "ANTHROPIC_API_KEY", "value": "", "sensitive": true, "valueRedacted": true})
        );
        assert_eq!(next["claudeAgent"]["environment"][1]["value"], "p");
        let name = secret_name("claudeAgent", "ANTHROPIC_API_KEY");
        assert_eq!(read_secret(&secrets, &name).as_deref(), Some("sk-1"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(secret_path(&secrets, &name))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }

        // Sent back redacted, the value stays; the next save without the row removes it.
        let previous = next.clone();
        let mut again = previous.clone();
        store_secrets(&secrets, &previous, &mut again).unwrap();
        assert_eq!(read_secret(&secrets, &name).as_deref(), Some("sk-1"));
        let mut without = json!({"claudeAgent": {"driver": "claudeAgent"}});
        store_secrets(&secrets, &again, &mut without).unwrap();
        assert_eq!(read_secret(&secrets, &name), None);
    }

    #[test]
    fn redaction_hides_inline_sensitive_values() {
        let mut instances = json!({"codex": {"driver": "codex", "environment": [
            {"name": "K", "value": "inline", "sensitive": true},
            {"name": "E", "value": "", "sensitive": true},
            {"name": "P", "value": "shown", "sensitive": false}
        ]}});
        redact(&mut instances);
        let env = &instances["codex"]["environment"];
        assert_eq!(
            env[0],
            json!({"name": "K", "value": "", "sensitive": true, "valueRedacted": true})
        );
        assert_eq!(env[1], json!({"name": "E", "value": "", "sensitive": true}));
        assert_eq!(env[2]["value"], "shown");
    }

    #[test]
    fn resolution_lists_default_then_extra_instances_with_their_environment() {
        let home = tempfile::tempdir().unwrap();
        let secrets = home.path().join("secrets");
        write_secret(&secrets, &secret_name("claudeAgent_work", "TOKEN"), "t0k").unwrap();
        std::fs::write(
            home.path().join("settings.json"),
            json!({
                "providers": {"codex": {"binaryPath": "/opt/codex", "enabled": false}},
                "providerInstances": {
                    "claudeAgent_work": {"driver": "claudeAgent", "displayName": "Work",
                        "environment": [
                            {"name": "TOKEN", "value": "", "sensitive": true, "valueRedacted": true},
                            {"name": "PLAIN", "value": "1", "sensitive": false}],
                        "config": {"homePath": "/w/.claude", "launchArgs": "--chrome",
                                   "binaryPath": " /bin/claude2 ",
                                   "customModels": ["my-model", {"slug": "m2", "name": "Model 2"}]}},
                    "cursor": {"driver": "cursor"}
                }
            })
            .to_string(),
        )
        .unwrap();
        let resolved = resolve(home.path(), &["claudeAgent", "codex", "antigravity"]);
        let ids: Vec<_> = resolved.iter().map(|r| r.instance_id.as_str()).collect();
        assert_eq!(
            ids,
            ["claudeAgent", "claudeAgent_work", "codex", "antigravity"]
        );
        assert!(resolved[0].enabled);
        assert!(!resolved[3].enabled, "antigravity starts off, as T3's");
        let work = &resolved[1];
        assert_eq!(work.display_name.as_deref(), Some("Work"));
        assert_eq!(work.binary_path.as_deref(), Some("/bin/claude2"));
        assert_eq!(work.launch_args, ["--chrome"]);
        assert_eq!(
            work.env,
            [
                ("TOKEN".to_owned(), "t0k".to_owned()),
                ("PLAIN".to_owned(), "1".to_owned()),
                ("CLAUDE_CONFIG_DIR".to_owned(), "/w/.claude".to_owned())
            ]
        );
        assert_eq!(
            work.custom_models,
            [
                ("my-model".to_owned(), None),
                ("m2".to_owned(), Some("Model 2".to_owned()))
            ]
        );
        // Kiln's earlier `providers.<driver>` still configures a default instance with no entry.
        assert_eq!(resolved[2].binary_path.as_deref(), Some("/opt/codex"));
        assert!(!resolved[2].enabled);
    }

    #[test]
    fn vibe_starts_off_and_its_home_path_sets_vibe_home() {
        assert!(!instance_enabled(&json!({"driver": "vibe"})));
        let home = tempfile::tempdir().unwrap();
        let resolved = resolve(home.path(), &["vibe"]);
        assert_eq!(resolved[0].instance_id, "vibe");
        assert!(!resolved[0].enabled, "vibe is opt-in");
        assert!(resolved[0].env.is_empty());

        std::fs::write(
            home.path().join("settings.json"),
            json!({"providerInstances": {"vibe": {"driver": "vibe", "enabled": true,
                "config": {"homePath": "/w/.vibe", "binaryPath": "/opt/vibe-acp"}}}})
            .to_string(),
        )
        .unwrap();
        let vibe = &resolve(home.path(), &["vibe"])[0];
        assert!(vibe.enabled);
        assert_eq!(vibe.binary_path.as_deref(), Some("/opt/vibe-acp"));
        assert_eq!(vibe.env, [("VIBE_HOME".to_owned(), "/w/.vibe".to_owned())]);
    }
}
