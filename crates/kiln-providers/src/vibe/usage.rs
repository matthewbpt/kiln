//! Vibe's app-server exposes its account budget over the session-scoped account/read RPC.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Value, json};

use crate::events::{UsageWindow, UsageWindowKind};
use crate::models::{UsageProbe, UsageUnavailableReason};
use crate::process::Supervisor;
use crate::transport::{LaunchSpec, Launcher, ProcessLauncher, Transport};

pub(super) async fn probe(
    binary: &Path,
    env: &[(String, String)],
    processes: &Supervisor,
    cwd: PathBuf,
) -> UsageProbe {
    let mut program = binary.with_file_name("vibe-app-server");
    if program.components().count() > 1 && !program.is_file() {
        program = PathBuf::from("vibe-app-server");
    }
    let reading = tokio::time::timeout(Duration::from_secs(15), async {
        let mut wire = ProcessLauncher::new(processes.clone())
            .launch(LaunchSpec {
                program,
                args: Vec::new(),
                cwd: cwd.clone(),
                env: env.to_vec(),
                env_remove: Vec::new(),
                socket: None,
            })
            .await
            .ok()?;
        request(
            &mut wire,
            1,
            "initialize",
            json!({
                "clientInfo": {"name": "kiln", "version": env!("CARGO_PKG_VERSION"), "entrypoint": "acp"}
            }),
        )
        .await?;
        wire.outbound
            .send(json!({"jsonrpc":"2.0", "method":"initialized", "params":{}}))
            .await
            .ok()?;
        let session = request(
            &mut wire,
            2,
            "session/start",
            json!({
                "kind":"ephemeral", "agentConfig":{"cwd":cwd},
            }),
        )
        .await?;
        let id = session["state"]["session"]["id"].as_str()?;
        let answer = request(&mut wire, 3, "account/read", json!({"sessionId": id})).await?;
        Some(budget(&answer["account"]))
    })
    .await
    .ok()
    .flatten();
    reading.unwrap_or_else(|| unavailable(UsageUnavailableReason::ProbeFailed))
}

async fn request(wire: &mut Transport, id: u64, method: &str, params: Value) -> Option<Value> {
    wire.outbound
        .send(json!({"jsonrpc":"2.0", "id":id, "method":method, "params":params}))
        .await
        .ok()?;
    while let Some(mut frame) = wire.inbound.recv().await {
        if frame["id"] == id && frame.get("method").is_none() {
            return frame.get_mut("result").map(Value::take);
        }
    }
    None
}

fn budget(account: &Value) -> UsageProbe {
    let Some(used) = account["budget"]["usagePercentage"].as_f64() else {
        return unavailable(UsageUnavailableReason::Unsupported);
    };
    let resets_at_epoch_secs = account["budget"]["resetAt"]
        .as_str()
        .and_then(|time| chrono::DateTime::parse_from_rfc3339(time).ok())
        .map(|time| time.timestamp())
        .filter(|at| *at > 0);
    UsageProbe::Windows {
        windows: vec![UsageWindow {
            id: "vibe-plan".into(),
            kind: UsageWindowKind::Monthly,
            label: "Monthly plan".into(),
            used_percent: used.clamp(0.0, 100.0),
            resets_at_epoch_secs,
            window_duration_mins: None,
        }],
        zero_spend_cap: false,
    }
}

fn unavailable(reason: UsageUnavailableReason) -> UsageProbe {
    UsageProbe::Unavailable {
        reason,
        message: Some("Vibe account limits are unavailable.".into()),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;

    #[tokio::test]
    async fn app_server_reports_the_instance_monthly_budget() {
        let dir = tempfile::tempdir().unwrap();
        let server = dir.path().join("vibe-app-server");
        // Same response paths as the Vibe 3.2.3 app-server over stdio.
        std::fs::write(&server, r#"#!/bin/sh
read -r initialize
case "$initialize" in *'"method":"initialize"'*) ;; *) exit 9;; esac
printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"1"}}'
read -r initialized
read -r start
case "$start" in *'"kind":"ephemeral"'*) ;; *) exit 8;; esac
printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"state":{"session":{"id":"fixture"}}}}'
read -r account
case "$account" in *'"method":"account/read"'*'"sessionId":"fixture"'*) ;; *) exit 7;; esac
printf '%s\n' '{"jsonrpc":"2.0","id":3,"result":{"account":{"status":"ready","budget":{"usagePercentage":34,"resetAt":"2027-01-11T00:00:00Z"}}}}'
"#).unwrap();
        std::fs::set_permissions(&server, std::fs::Permissions::from_mode(0o700)).unwrap();
        let UsageProbe::Windows { windows, .. } = probe(
            &dir.path().join("vibe-acp"),
            &[],
            &Default::default(),
            dir.path().to_owned(),
        )
        .await
        else {
            panic!("expected an account budget");
        };
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].kind, UsageWindowKind::Monthly);
        assert_eq!(windows[0].used_percent, 34.0);
        assert_eq!(windows[0].resets_at_epoch_secs, Some(1_799_625_600));
    }
}
