//! `<home>/server-runtime.json`: where the running server listens, so the CLI can build pairing
//! links without being told the address.

use std::path::Path;

use serde::{Deserialize, Serialize};

pub const RUNTIME_STATE_FILE: &str = "server-runtime.json";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RuntimeState {
    /// The bind host, as configured (`0.0.0.0` for every interface).
    pub host: String,
    pub port: u16,
    pub pid: u32,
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
