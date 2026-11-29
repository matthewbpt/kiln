//! Records a live ACP session as a replayable transcript (see [`super::replay`]).
//!
//! [`RecordingLauncher`] wraps another [`Launcher`] and tees both directions of every
//! connection into `expect_outbound` / `emit_inbound` entries. Raw JSON-RPC frames are turned
//! into the logical `{"kind", "method", …}` frames T3's fixtures use, so recordings and
//! T3's own transcripts replay through one code path. Redaction happens as frames are
//! recorded: the workspace path becomes `<workspace>`, the home directory `<home>`,
//! `Authorization` header values `<redacted>`, and the very long `available_commands_update`
//! skill catalogue is cut to a few entries.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::replay::ACP_PROTOCOL;
use crate::error::Result;
use crate::transport::{LaunchSpec, Launcher, Transport};

/// Collects transcript entries. Share one between launchers and write it out at the end.
#[derive(Clone)]
pub struct Recording {
    inner: Arc<Mutex<Inner>>,
}

struct Inner {
    entries: Vec<Value>,
    workspace: String,
    home: Option<String>,
    /// Open requests by direction, so responses can name their method.
    client_requests: HashMap<String, String>,
    agent_requests: HashMap<String, String>,
}

impl Recording {
    /// `workspace` is replaced by `<workspace>` everywhere; `metadata` lands in the header.
    pub fn new(scenario: &str, provider: &str, workspace: &str, metadata: Value) -> Self {
        let header = json!({
            "type": "transcript_start", "provider": provider, "protocol": ACP_PROTOCOL,
            "version": "1", "scenario": scenario, "metadata": metadata,
        });
        let home = std::env::var("HOME").ok().filter(|h| h.len() > 1);
        Self {
            inner: Arc::new(Mutex::new(Inner {
                entries: vec![header],
                workspace: workspace.to_string(),
                home,
                client_requests: HashMap::new(),
                agent_requests: HashMap::new(),
            })),
        }
    }

    /// Adds a `runtime_exit` and renders the NDJSON transcript.
    pub fn finish(&self, status: &str) -> String {
        let mut inner = self.inner.lock().expect("recording");
        inner
            .entries
            .push(json!({"type": "runtime_exit", "status": status}));
        let mut out = String::new();
        for entry in &inner.entries {
            out.push_str(&entry.to_string());
            out.push('\n');
        }
        out
    }

    fn record(&self, outbound: bool, frame: &Value) {
        let mut inner = self.inner.lock().expect("recording");
        let Some(mut logical) = inner.logical_frame(outbound, frame) else {
            return;
        };
        redact(&mut logical, &inner.workspace, inner.home.as_deref());
        let entry = if outbound {
            json!({"type": "expect_outbound", "frame": logical})
        } else {
            json!({"type": "emit_inbound", "frame": logical})
        };
        inner.entries.push(entry);
    }
}

impl Inner {
    fn logical_frame(&mut self, outbound: bool, frame: &Value) -> Option<Value> {
        let method = frame["method"].as_str();
        let id = frame
            .get("id")
            .filter(|id| !id.is_null())
            .map(|id| id.to_string());
        let (mine, theirs) = if outbound {
            (&mut self.client_requests, &mut self.agent_requests)
        } else {
            (&mut self.agent_requests, &mut self.client_requests)
        };
        match (method, id) {
            (Some(method), Some(id)) => {
                mine.insert(id, method.to_string());
                Some(with_params(
                    json!({"kind": "request", "method": method}),
                    frame,
                ))
            }
            (Some(method), None) => Some(with_params(
                json!({"kind": "notification", "method": method}),
                frame,
            )),
            (None, Some(id)) => {
                let method = theirs.remove(&id)?;
                let mut logical = json!({"kind": "response", "method": method});
                match frame.get("error") {
                    Some(error) => logical["error"] = error.clone(),
                    None => logical["result"] = frame["result"].clone(),
                }
                Some(logical)
            }
            (None, None) => None,
        }
    }
}

fn with_params(mut logical: Value, frame: &Value) -> Value {
    if let Some(params) = frame.get("params") {
        logical["params"] = params.clone();
    }
    logical
}

fn redact(value: &mut Value, workspace: &str, home: Option<&str>) {
    match value {
        Value::String(text) => {
            if text.contains(workspace) {
                *text = text.replace(workspace, "<workspace>");
            }
            if let Some(home) = home
                && text.contains(home)
            {
                *text = text.replace(home, "<home>");
            }
        }
        Value::Array(items) => items.iter_mut().for_each(|v| redact(v, workspace, home)),
        Value::Object(map) => {
            if map
                .get("name")
                .and_then(Value::as_str)
                .is_some_and(|n| n.eq_ignore_ascii_case("authorization"))
                && let Some(value) = map.get_mut("value")
            {
                *value = json!("<redacted>");
            }
            if map.get("sessionUpdate") == Some(&json!("available_commands_update"))
                && let Some(commands) = map
                    .get_mut("availableCommands")
                    .and_then(Value::as_array_mut)
            {
                // The agent lists every installed skill; keep the built-in commands only.
                commands.retain(|c| {
                    matches!(
                        c["name"].as_str(),
                        Some("goal" | "compact" | "plan" | "schedule")
                    )
                });
            }
            map.values_mut().for_each(|v| redact(v, workspace, home));
        }
        _ => {}
    }
}

/// Wraps a launcher and records every connection it makes.
pub struct RecordingLauncher {
    inner: Arc<dyn Launcher>,
    recording: Recording,
}

impl RecordingLauncher {
    pub fn new(inner: Arc<dyn Launcher>, recording: Recording) -> Self {
        Self { inner, recording }
    }

    pub fn recording(&self) -> Recording {
        self.recording.clone()
    }
}

#[async_trait]
impl Launcher for RecordingLauncher {
    async fn launch(&self, spec: LaunchSpec) -> Result<Transport> {
        let real = self.inner.launch(spec).await?;
        let (real_out, mut real_in, handle) = real.into_parts();
        let (out_tx, mut out_rx) = mpsc::channel::<Value>(64);
        let (in_tx, in_rx) = mpsc::channel::<Value>(256);
        let recording = self.recording.clone();
        tokio::spawn(async move {
            while let Some(frame) = out_rx.recv().await {
                recording.record(true, &frame);
                if real_out.send(frame).await.is_err() {
                    break;
                }
            }
        });
        let recording = self.recording.clone();
        tokio::spawn(async move {
            while let Some(frame) = real_in.recv().await {
                recording.record(false, &frame);
                if in_tx.send(frame).await.is_err() {
                    break;
                }
            }
        });
        let diagnostics = Arc::new(handle);
        let mut transport = Transport::new(
            out_tx,
            in_rx,
            Box::new(DiagnosticsGuard(diagnostics.clone())),
        );
        transport.set_diagnostics(Arc::new(move || diagnostics.diagnostics()));
        Ok(transport)
    }
}

struct DiagnosticsGuard(#[allow(dead_code)] Arc<crate::transport::TransportHandle>);

/// A home path helper for callers that name output files.
pub fn default_fixture_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/antigravity")
}
