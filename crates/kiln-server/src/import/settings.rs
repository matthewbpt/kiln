//! T3's `settings.json` (server settings) onto this server's (spec: `docs/reference/import.md` §6).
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
];

/// The drivers `providers.<driver>.enabled` is read for (`providers.rs`).
const DRIVERS: &[&str] = &["claudeAgent", "codex", "antigravity"];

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
        } else if key == "providerInstances" {
            let mut any = false;
            for driver in DRIVERS {
                let Some(enabled) = value
                    .get(*driver)
                    .and_then(|instance| instance.get("enabled"))
                    .and_then(Value::as_bool)
                else {
                    continue;
                };
                if !merged["providers"].is_object() {
                    merged["providers"] = json!({});
                }
                if !merged["providers"][*driver].is_object() {
                    merged["providers"][*driver] = json!({});
                }
                merged["providers"][*driver]["enabled"] = json!(enabled);
                report.applied(
                    format!("providerInstances.{driver}.enabled"),
                    if enabled {
                        "provider enabled"
                    } else {
                        "provider disabled"
                    },
                );
                any = true;
            }
            if !any {
                report.skipped(key, "no built-in provider's enabled flag in it");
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
                "custom": {"driver": "claudeAgent", "enabled": true},
            },
            "defaultModelSelection": {"instanceId": "claudeAgent", "model": "claude-opus-5-5"},
            "worktreesDirectory": "/Users/a/wt",
            "cloudSpeechCredentials": {"openai": "sk-secret"},
            "someToken": "x",
        });
        let existing = json!({"providers": {"codex": {"binaryPath": "/bin/codex"}}, "keep": 1});
        let out = map_server_settings(&source, &existing);
        assert_eq!(out.merged["sidebarAutoSettleAfterDays"], 7);
        assert_eq!(out.merged["providers"]["codex"]["enabled"], false);
        assert_eq!(out.merged["providers"]["codex"]["binaryPath"], "/bin/codex");
        assert_eq!(out.merged["providers"]["claudeAgent"]["enabled"], true);
        assert_eq!(out.merged["keep"], 1);
        assert_eq!(
            out.default_model_selection.unwrap()["model"],
            "claude-opus-5-5"
        );
        let skipped: Vec<&str> = out.report.skipped.iter().map(|l| l.key.as_str()).collect();
        assert_eq!(
            skipped,
            ["worktreesDirectory", "cloudSpeechCredentials", "someToken"]
        );
        // Credentials are not copied under any key.
        assert!(!out.merged.to_string().contains("sk-secret"));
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
