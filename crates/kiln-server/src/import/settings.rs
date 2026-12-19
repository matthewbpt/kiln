//! T3's `settings.json` (server settings) onto this server's (spec: `fa800c2:docs/reference/import.md` §6).
//!
//! Only keys this server reads are carried over; everything else is listed as skipped so the
//! wizard can say so. Secrets are never copied, whatever their key.

use std::path::Path;

use kiln_protocol::import::SettingsReport;
use serde_json::{Map, Value, json};

/// Keys that sound like credentials: never imported.
fn is_secret(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    [
        "secret",
        "token",
        "credential",
        "password",
        "apikey",
        "api_key",
    ]
    .iter()
    .any(|word| lower.contains(word))
}

/// The settings this server reads from `settings.json`, as T3 names them.
const SHARED_KEYS: &[&str] = &[
    "sidebarAutoSettleAfterDays",
    "sidebarAutoSettleOnMerge",
    "sidebarAutoSettleKeepPullRequests",
    "autoResumeLimitedThreads",
    "snoozeLimitedThreads",
    "textGenerationModelSelection",
    "threadTitleInstructions",
];

/// One of T3's provider instances, without its credentials: sensitive environment rows
/// (their values live in T3's secret store, which is never read) and secret config fields.
/// Each thing left out is listed in `report`.
fn import_instance(id: &str, instance: &Value, report: &mut SettingsReport) -> Value {
    let mut instance = instance.clone();
    if let Some(environment) = instance
        .get_mut("environment")
        .and_then(Value::as_array_mut)
    {
        environment.retain(|variable| {
            let secret = variable["sensitive"] == true
                || variable.get("secret").is_some()
                || variable["valueRedacted"] == true;
            if secret {
                report.skipped(
                    format!(
                        "providerInstances.{id}.environment.{}",
                        variable["name"].as_str().unwrap_or("?")
                    ),
                    "never imported (credentials)",
                );
            }
            !secret
        });
    }
    if let Some(config) = instance.get_mut("config").and_then(Value::as_object_mut) {
        let secret_keys: Vec<String> = config.keys().filter(|k| is_secret(k)).cloned().collect();
        for key in secret_keys {
            config.remove(&key);
            report.skipped(
                format!("providerInstances.{id}.config.{key}"),
                "never imported (credentials)",
            );
        }
    }
    instance
}

pub struct ServerSettingsImport {
    /// `existing` with the mapped keys set.
    pub merged: Value,
    pub report: SettingsReport,
    /// T3's `defaultModelSelection`, which the desktop app keeps in its own preferences.
    pub default_model_selection: Option<Value>,
}

/// Maps `source` (T3's `settings.json`) onto `existing` (this server's). Pure.
pub fn map_server_settings(source: &Value, existing: &Value) -> ServerSettingsImport {
    let mut merged = match existing {
        Value::Object(_) => existing.clone(),
        _ => json!({}),
    };
    let mut report = SettingsReport::default();
    let mut default_model_selection = None;
    let empty = Map::new();
    let source_map = source.as_object().unwrap_or(&empty);
    for (key, value) in source_map {
        if is_secret(key) {
            report.skipped(key, "never imported (credentials)");
        } else if SHARED_KEYS.contains(&key.as_str()) {
            merged[key.as_str()] = value.clone();
            report.applied(key, "same setting here");
        } else if key == crate::provider_settings::KEY {
            let Some(instances) = value.as_object() else {
                report.skipped(key, "not an object");
                continue;
            };
            if !merged[key.as_str()].is_object() {
                merged[key.as_str()] = json!({});
            }
            for (id, instance) in instances {
                let path = format!("{key}.{id}");
                if !crate::provider_settings::is_slug(id)
                    || crate::provider_settings::check_instance(instance).is_err()
                {
                    report.skipped(path, "not a provider instance this server can read");
                    continue;
                }
                let mut imported = import_instance(id, instance, &mut report);
                // Kiln's earlier `providers.<driver>.binaryPath` stays the default instance's.
                let driver = imported["driver"].as_str().unwrap_or_default().to_owned();
                if *id == driver
                    && imported["config"]["binaryPath"].is_null()
                    && let Some(binary) = merged["providers"][driver.as_str()]["binaryPath"]
                        .as_str()
                        .map(str::to_owned)
                {
                    if !imported["config"].is_object() {
                        imported["config"] = json!({});
                    }
                    imported["config"]["binaryPath"] = json!(binary);
                }
                let note = if crate::provider_settings::driver_info(&driver).is_some() {
                    "same provider instance here"
                } else {
                    "kept; this server cannot run this provider yet"
                };
                merged[key.as_str()][id.as_str()] = imported;
                report.applied(path, note);
            }
        } else if key == "defaultModelSelection" {
            if value.is_object() {
                default_model_selection = Some(value.clone());
                report.applied(key, "the app's default model");
            }
        } else {
            report.skipped(key, "not used by this server yet");
        }
    }
    ServerSettingsImport {
        merged,
        report,
        default_model_selection,
    }
}

/// Reads this server's `<home>/settings.json` (missing or unreadable: none yet).
pub fn read_home_settings(home: &Path) -> Value {
    std::fs::read_to_string(home.join("settings.json"))
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_else(|| json!({}))
}

/// Writes `imported.merged` as `<home>/settings.json`, first keeping what was there as
/// `settings.json.before-import` (once: a second import does not overwrite the first backup).
pub fn write_home_settings(home: &Path, merged: &Value) -> std::io::Result<()> {
    let path = home.join("settings.json");
    let backup = home.join("settings.json.before-import");
    if path.is_file() && !backup.exists() {
        std::fs::copy(&path, &backup)?;
    }
    std::fs::create_dir_all(home)?;
    std::fs::write(
        &path,
        serde_json::to_string_pretty(merged).unwrap_or_default(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_this_server_reads_are_carried_over_and_the_rest_is_listed() {
        let source = json!({
            "sidebarAutoSettleAfterDays": 7,
            "providerInstances": {
                "codex": {"driver": "codex", "enabled": false},
                "claudeAgent": {"driver": "claudeAgent", "enabled": true},
                "claudeAgent_work": {"driver": "claudeAgent", "displayName": "Work",
                    "environment": [
                        {"name": "ANTHROPIC_API_KEY", "value": "", "sensitive": true,
                         "valueRedacted": true},
                        {"name": "INLINE_KEY", "value": "sk-inline", "sensitive": true},
                        {"name": "PLAIN", "value": "1", "sensitive": false}],
                    "config": {"homePath": "~/.claude-work", "launchArgs": "--chrome"}},
                "antigravity": {"driver": "antigravity", "enabled": true,
                    "config": {"authMethod": "gemini-api-key", "apiKey": "sk-gem"}},
                "bad id": {"driver": "claudeAgent"},
            },
            "defaultModelSelection": {"instanceId": "claudeAgent", "model": "claude-opus-5-5"},
            "worktreesDirectory": "/Users/a/wt",
            "cloudSpeechCredentials": {"openai": "sk-secret"},
            "someToken": "x",
        });
        let existing = json!({"providers": {"codex": {"binaryPath": "/bin/codex"}}, "keep": 1});
        let out = map_server_settings(&source, &existing);
        assert_eq!(out.merged["sidebarAutoSettleAfterDays"], 7);
        let instances = &out.merged["providerInstances"];
        assert_eq!(instances["codex"]["enabled"], false);
        // Kiln's earlier binary path is kept for the default instance.
        assert_eq!(instances["codex"]["config"]["binaryPath"], "/bin/codex");
        assert_eq!(instances["claudeAgent"]["enabled"], true);
        let work = &instances["claudeAgent_work"];
        assert_eq!(work["displayName"], "Work");
        assert_eq!(work["config"]["homePath"], "~/.claude-work");
        assert_eq!(
            work["environment"],
            json!([{"name": "PLAIN", "value": "1", "sensitive": false}])
        );
        assert_eq!(
            instances["antigravity"]["config"],
            json!({"authMethod": "gemini-api-key"})
        );
        assert_eq!(out.merged["keep"], 1);
        assert_eq!(
            out.default_model_selection.unwrap()["model"],
            "claude-opus-5-5"
        );
        let skipped: Vec<&str> = out.report.skipped.iter().map(|l| l.key.as_str()).collect();
        assert_eq!(
            skipped,
            [
                "providerInstances.claudeAgent_work.environment.ANTHROPIC_API_KEY",
                "providerInstances.claudeAgent_work.environment.INLINE_KEY",
                "providerInstances.antigravity.config.apiKey",
                "providerInstances.bad id",
                "worktreesDirectory",
                "cloudSpeechCredentials",
                "someToken"
            ]
        );
        // Credentials are not copied under any key.
        for secret in ["sk-secret", "sk-inline", "sk-gem"] {
            assert!(!out.merged.to_string().contains(secret), "{secret}");
        }
    }

    /// ORC6: a user who had T3 resume (or snooze) limited threads keeps that here.
    #[test]
    fn usage_limit_recovery_settings_are_carried_over() {
        let source = json!({"autoResumeLimitedThreads": true, "snoozeLimitedThreads": true});
        let out = map_server_settings(&source, &json!({}));
        assert_eq!(out.merged["autoResumeLimitedThreads"], true);
        assert_eq!(out.merged["snoozeLimitedThreads"], true);
        assert!(out.report.skipped.is_empty());
    }

    #[test]
    fn a_backup_is_kept_once() {
        let home = tempfile::tempdir().unwrap();
        std::fs::write(home.path().join("settings.json"), r#"{"a":1}"#).unwrap();
        write_home_settings(home.path(), &json!({"a": 2})).unwrap();
        write_home_settings(home.path(), &json!({"a": 3})).unwrap();
        let backup = std::fs::read_to_string(home.path().join("settings.json.before-import"));
        assert_eq!(backup.unwrap(), r#"{"a":1}"#);
        assert_eq!(read_home_settings(home.path())["a"], 3);
    }
}
