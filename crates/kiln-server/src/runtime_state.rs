//! `<home>/server-runtime.json`: where the running server listens, so the CLI can build pairing
//! links without being told the address, and its tailnet device's state (Kiln-only).

use std::path::Path;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

pub const RUNTIME_STATE_FILE: &str = "server-runtime.json";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RuntimeState {
    /// The bind host, as configured (`0.0.0.0` for every interface).
    pub host: String,
    pub port: u16,
    pub pid: u32,
    /// The desktop app started it, as a process of its own, so apps may control it. Any other
    /// server is its user's.
    #[serde(
        default,
        rename = "startedByApp",
        skip_serializing_if = "std::ops::Not::not"
    )]
    pub started_by_app: bool,
    /// `None`: from a build that did not say.
    #[serde(
        default,
        rename = "serverVersion",
        skip_serializing_if = "Option::is_none"
    )]
    pub server_version: Option<String>,
    /// `None`: from before builds could be told apart, so older than any that can.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build: Option<kiln_build::Build>,
    #[serde(default, rename = "startedAt", skip_serializing_if = "Option::is_none")]
    pub started_at: Option<DateTime<Utc>>,
    /// The server's own tailnet device (built-in Tailscale), when it has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tailscale: Option<kiln_tailnet::Status>,
}

impl RuntimeState {
    /// The address to give other devices on the tailnet: `https://<name>.<tailnet>.ts.net`.
    pub fn tailnet_url(&self) -> Option<String> {
        self.tailscale.as_ref()?.https_url()
    }
}

pub fn write(home: &Path, state: &RuntimeState) -> std::io::Result<()> {
    let temp = home.join(format!(".{RUNTIME_STATE_FILE}.{}", std::process::id()));
    std::fs::write(&temp, serde_json::to_vec_pretty(state)?)?;
    std::fs::rename(temp, home.join(RUNTIME_STATE_FILE))
}

pub fn read(home: &Path) -> Option<RuntimeState> {
    let bytes = std::fs::read(home.join(RUNTIME_STATE_FILE)).ok()?;
    serde_json::from_slice(&bytes).ok()
}
