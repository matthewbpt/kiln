//! NDJSON transport: one JSON value per line in each direction. All three providers speak it.
//!
//! A [`Launcher`] turns a [`LaunchSpec`] into a [`Transport`]. [`ProcessLauncher`] spawns the
//! real binary; `crate::replay` supplies one that plays back a recorded transcript instead.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::mpsc;

use crate::error::{ProviderError, Result};

/// How to start a provider process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchSpec {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub env: Vec<(String, String)>,
    pub env_remove: Vec<String>,
}

/// A live NDJSON connection. Dropping it stops the process behind it.
pub struct Transport {
    /// Frames to write. Sending fails once the connection is gone.
    pub outbound: mpsc::Sender<Value>,
    /// Frames read. Ends (`None`) at EOF.
    pub inbound: mpsc::Receiver<Value>,
    diagnostics: Arc<dyn Fn() -> Option<String> + Send + Sync>,
    _guard: Box<dyn Send + Sync>,
}

impl Transport {
    pub fn new(
        outbound: mpsc::Sender<Value>,
        inbound: mpsc::Receiver<Value>,
        guard: Box<dyn Send + Sync>,
    ) -> Self {
        Self {
            outbound,
            inbound,
            diagnostics: Arc::new(|| None),
            _guard: guard,
        }
    }

    /// Whatever the process said on stderr lately, for error reports.
    pub fn diagnostics(&self) -> Option<String> {
        (self.diagnostics)()
    }

    /// Replaces the diagnostics source (for wrappers that proxy another transport).
    pub fn set_diagnostics(&mut self, diagnostics: Arc<dyn Fn() -> Option<String> + Send + Sync>) {
        self.diagnostics = diagnostics;
    }

    /// Splits the connection so a reader task can own the frames while something else keeps
    /// the process alive and its diagnostics reachable.
    pub fn into_parts(self) -> (mpsc::Sender<Value>, mpsc::Receiver<Value>, TransportHandle) {
        (
            self.outbound,
            self.inbound,
            TransportHandle {
                diagnostics: self.diagnostics,
                _guard: self._guard,
            },
        )
    }
}

/// What remains of a [`Transport`] after [`Transport::into_parts`]: dropping it stops the process.
pub struct TransportHandle {
    diagnostics: Arc<dyn Fn() -> Option<String> + Send + Sync>,
    _guard: Box<dyn Send + Sync>,
}

impl TransportHandle {
    pub fn diagnostics(&self) -> Option<String> {
        (self.diagnostics)()
    }
}

#[async_trait]
pub trait Launcher: Send + Sync {
    async fn launch(&self, spec: LaunchSpec) -> Result<Transport>;
}

pub fn encode_line(frame: &Value) -> String {
    let mut line = frame.to_string();
    line.push('\n');
    line
}

/// Parses one line; blank and non-JSON lines (stray CLI output) yield `None`.
pub fn decode_line(line: &str) -> Option<Value> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    match serde_json::from_str(trimmed) {
        Ok(value) => Some(value),
        Err(error) => {
            tracing::debug!(%error, line = trimmed, "dropping non-JSON provider output");
            None
        }
    }
}

/// Spawns the real provider binary with piped stdio.
#[derive(Debug, Clone, Copy, Default)]
pub struct ProcessLauncher;

const STDERR_TAIL_LINES: usize = 40;

/// Owns the child; dropping it stops the whole process group (the CLI spawns tools and MCP
/// servers of its own), then the child itself via `kill_on_drop`.
struct ChildGuard(Mutex<Child>);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Some(pid) = self.0.get_mut().ok().and_then(|child| child.id()) {
            // The child leads its own group (`process_group(0)`), so its pid is the group id.
            // SAFETY: killpg only sends a signal; a stale group id fails harmlessly with ESRCH.
            unsafe {
                libc::killpg(pid as libc::pid_t, libc::SIGTERM);
            }
        }
    }
}

#[async_trait]
impl Launcher for ProcessLauncher {
    async fn launch(&self, spec: LaunchSpec) -> Result<Transport> {
        let mut command = Command::new(&spec.program);
        command
            .args(&spec.args)
            .current_dir(&spec.cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        for key in &spec.env_remove {
            command.env_remove(key);
        }
        command.envs(spec.env.iter().map(|(k, v)| (k, v)));
        #[cfg(unix)]
        command.process_group(0);
        let mut child = command
            .spawn()
            .map_err(|e| ProviderError::Spawn(format!("{}: {e}", spec.program.display())))?;
        let mut stdin = child.stdin.take().expect("piped stdin");
        let stdout = child.stdout.take().expect("piped stdout");
        let stderr = child.stderr.take().expect("piped stderr");

        let (out_tx, mut out_rx) = mpsc::channel::<Value>(64);
        tokio::spawn(async move {
            while let Some(frame) = out_rx.recv().await {
                let line = encode_line(&frame);
                if stdin.write_all(line.as_bytes()).await.is_err() || stdin.flush().await.is_err() {
                    break;
                }
            }
        });

        let (in_tx, in_rx) = mpsc::channel::<Value>(256);
        tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if let Some(frame) = decode_line(&line)
                    && in_tx.send(frame).await.is_err()
                {
                    break;
                }
            }
        });

        let tail = Arc::new(Mutex::new(VecDeque::<String>::new()));
        let writer = tail.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let mut tail = writer.lock().expect("stderr tail");
                if tail.len() == STDERR_TAIL_LINES {
                    tail.pop_front();
                }
                tail.push_back(line);
            }
        });

        let mut transport = Transport::new(out_tx, in_rx, Box::new(ChildGuard(Mutex::new(child))));
        transport.diagnostics = Arc::new(move || {
            let tail = tail.lock().expect("stderr tail");
            (!tail.is_empty()).then(|| tail.iter().cloned().collect::<Vec<_>>().join("\n"))
        });
        Ok(transport)
    }
}
