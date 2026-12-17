//! Account quota via `agy usage --json` (T3's antigravityUsageLimits.ts).

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde_json::Value;
use tokio::process::Command;

use crate::events::{UsageWindow, UsageWindowKind};
use crate::models::{UsageProbe, UsageUnavailableReason};
use crate::process::Supervisor;

const FAILED: &str = "Could not read Antigravity limits. Refresh provider status to retry.";
const UPDATE: &str = "Update Antigravity to 1.5.22 or newer to see limits.";
const SIGN_IN: &str = "Sign in with Google to see Antigravity limits.";

fn unavailable(reason: UsageUnavailableReason, message: &str) -> UsageProbe {
    UsageProbe::Unavailable {
        reason,
        message: Some(message.into()),
    }
}

pub(super) async fn probe(
    binary: &Path,
    env: &[(String, String)],
    processes: &Supervisor,
    cwd: &Path,
) -> UsageProbe {
    use UsageUnavailableReason::{ProbeFailed, Unsupported};

    let var = |name: &str| {
        env.iter()
            .rev()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.clone())
            .or_else(|| std::env::var(name).ok())
    };
    if [
        "GEMINI_API_KEY",
        "GOOGLE_API_KEY",
        "GOOGLE_APPLICATION_CREDENTIALS",
        "AGY_ACP_CCPA_PROJECT",
    ]
    .iter()
    .any(|name| var(name).is_some_and(|value| !value.is_empty()))
    {
        return UsageProbe::Unavailable {
            reason: Unsupported,
            message: None,
        };
    }

    let profile = var("GEMINI_HOME")
        .filter(|path| !path.is_empty())
        .map(PathBuf::from);
    let gemini = profile
        .clone()
        .or_else(|| var("HOME").map(|home| PathBuf::from(home).join(".gemini")));
    let mut cli = Command::new(binary);
    cli.args(["usage", "--json"])
        .current_dir(cwd)
        .envs(env.iter().map(|(key, value)| (key, value)))
        .env("AGY_CLI_DISABLE_AUTO_UPDATE", "true")
        .stdin(Stdio::null());
    let mut isolated_home = None;
    if let Some(token) = gemini.map(|dir| dir.join("antigravity-acp/antigravity-oauth-token")) {
        if token.is_file() {
            let Ok(home) = tempfile::tempdir() else {
                return unavailable(ProbeFailed, FAILED);
            };
            let destination = home
                .path()
                .join(".gemini/antigravity-cli/antigravity-oauth-token");
            if copy_token(&token, &destination).await.is_err() {
                return unavailable(ProbeFailed, FAILED);
            }
            cli.current_dir(home.path())
                .env_remove("GEMINI_HOME")
                .env("HOME", home.path())
                .env("USERPROFILE", home.path())
                .env("AGY_ACP_FORCE_FILE_STORAGE", "1")
                .env("SSH_CONNECTION", "127.0.0.1 0 127.0.0.1 0");
            isolated_home = Some(home);
        } else if profile.is_some() {
            return unavailable(Unsupported, SIGN_IN);
        }
    }
    let output = tokio::time::timeout(Duration::from_secs(30), processes.output(cli)).await;
    drop(isolated_home);
    let Ok(Ok(output)) = output else {
        return unavailable(ProbeFailed, FAILED);
    };
    if output.status.success() {
        return serde_json::from_slice(&output.stdout).ok().map_or_else(
            || unavailable(ProbeFailed, FAILED),
            |report| windows(&report),
        );
    }
    let diagnostic = String::from_utf8_lossy(&output.stderr).to_lowercase();
    if diagnostic.contains("please sign in") {
        unavailable(Unsupported, SIGN_IN)
    } else if diagnostic.contains("unexpected argument") && diagnostic.contains("usage") {
        unavailable(Unsupported, UPDATE)
    } else {
        unavailable(ProbeFailed, FAILED)
    }
}

async fn copy_token(from: &Path, to: &Path) -> std::io::Result<()> {
    use tokio::io::AsyncWriteExt;
    let bytes = tokio::fs::read(from).await?;
    if let Some(parent) = to.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    let mut options = tokio::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600);
    options.open(to).await?.write_all(&bytes).await
}

fn windows(report: &Value) -> UsageProbe {
    use UsageUnavailableReason::ProbeFailed;
    let command = &report["command"];
    if report["status"] != "SUCCESS" || command["name"] != "usage" {
        return unavailable(ProbeFailed, FAILED);
    }
    let windows = command["data"]["groups"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|group| {
            let name = label(&group["name"], "Antigravity");
            group["buckets"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(move |bucket| {
                    let (kind, period, duration) = match bucket["window"].as_str() {
                        Some("5h") => (UsageWindowKind::Session, "5-hour", Some(300)),
                        Some("weekly") => (UsageWindowKind::Weekly, "Weekly", Some(10080)),
                        _ => (
                            UsageWindowKind::Other,
                            label(&bucket["name"], "Quota"),
                            None,
                        ),
                    };
                    let reset = bucket["reset_time"]
                        .as_str()
                        .and_then(|time| chrono::DateTime::parse_from_rfc3339(time).ok())
                        .map(|time| time.timestamp())
                        .filter(|at| *at > 0);
                    Some(UsageWindow {
                        id: bucket["id"].as_str()?.to_owned(),
                        kind,
                        label: format!("{name} · {period}"),
                        used_percent: ((1.0 - bucket["remaining_fraction"].as_f64()?) * 100.0)
                            .clamp(0.0, 100.0),
                        resets_at_epoch_secs: reset,
                        window_duration_mins: duration,
                    })
                })
        })
        .collect::<Vec<_>>();
    if windows.is_empty() {
        unavailable(
            ProbeFailed,
            "Antigravity did not return usable quota information.",
        )
    } else {
        UsageProbe::Windows {
            windows,
            zero_spend_cap: false,
        }
    }
}

fn label<'a>(value: &'a Value, fallback: &'a str) -> &'a str {
    value
        .as_str()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(fallback)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;

    #[tokio::test]
    async fn instance_token_opens_the_cli_quota_and_epoch_means_no_reset() {
        let temp = tempfile::tempdir().unwrap();
        let profile = temp.path().join("profile/antigravity-acp");
        std::fs::create_dir_all(&profile).unwrap();
        std::fs::write(profile.join("antigravity-oauth-token"), "fixture-token").unwrap();
        let binary = temp.path().join("agy");
        // The groups and reset forms come from T3's recorded agy 1.5.22 output.
        std::fs::write(&binary, r#"#!/bin/sh
[ "$1 $2" = 'usage --json' ] || exit 9
[ "$(cat "$HOME/.gemini/antigravity-cli/antigravity-oauth-token")" = fixture-token ] || exit 8
cat <<'JSON'
{"status":"SUCCESS","command":{"name":"usage","data":{"groups":[{"name":"Gemini Models","buckets":[{"id":"gemini-5h","window":"5h","remaining_fraction":0,"reset_time":"2026-12-02T20:37:12Z"}]},{"name":"Claude and GPT models","buckets":[{"id":"3p-5h","window":"5h","remaining_fraction":1,"reset_time":"1970-01-01T00:00:00Z"}]}]}}}
JSON
"#).unwrap();
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o700)).unwrap();
        let env = [
            "GEMINI_API_KEY",
            "GOOGLE_API_KEY",
            "GOOGLE_APPLICATION_CREDENTIALS",
            "AGY_ACP_CCPA_PROJECT",
        ]
        .map(|key| (key.to_owned(), String::new()));
        let mut env = env.to_vec();
        env.push((
            "GEMINI_HOME".into(),
            profile.parent().unwrap().display().to_string(),
        ));
        let UsageProbe::Windows { windows, .. } =
            probe(&binary, &env, &Default::default(), temp.path()).await
        else {
            panic!("expected quota windows");
        };
        assert_eq!(windows[0].label, "Gemini Models · 5-hour");
        assert_eq!(windows[0].used_percent, 100.0);
        assert_eq!(windows[0].resets_at_epoch_secs, Some(1_796_243_832));
        assert_eq!(windows[1].used_percent, 0.0);
        assert_eq!(windows[1].resets_at_epoch_secs, None);
    }
}
