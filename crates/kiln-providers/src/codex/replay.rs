//! Replays T3's recorded Codex transcripts (protocol `codex.app-server`). Those are raw
//! JSON-RPC frames, so they replay verbatim; the translator only adds the process launch and
//! relaxes the fields the recordings pin through an explicit approval/sandbox override that
//! `OpenSessionInput` does not carry (those mappings have their own literal tests).

use async_trait::async_trait;
use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::UnixListener;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;

use super::CodexAdapter;
use crate::error::{ProviderError, Result};
use crate::replay::{ReplayScript, ReplayStep, Transcript, TranscriptEntry};
use crate::transport::{LaunchSpec, Launcher, Transport};

pub struct CodexReplay {
    pub transcript: Transcript,
    pub script: ReplayScript,
}

impl CodexReplay {
    pub fn parse(ndjson: &str, workspace: &str) -> Result<Self> {
        let transcript = Transcript::parse(ndjson, workspace)?;
        if transcript.protocol != "codex.app-server" {
            return Err(ProviderError::Protocol(format!(
                "not a Codex app-server transcript: {}",
                transcript.protocol
            )));
        }
        let steps = translate(&transcript.entries, &transcript.metadata);
        let model = transcript.metadata["model"].clone();
        let records_model_lookup = transcript.entries.iter().any(|entry| {
            matches!(entry, TranscriptEntry::ExpectOutbound { frame, .. } if frame["method"] == "thread/read")
        });
        let script = ReplayScript::new(
            steps,
            Box::new(move |frame| {
                (!records_model_lookup && frame["method"] == "thread/read").then(|| {
                json!({"id": frame["id"], "result": {"thread": {"id": frame["params"]["threadId"]}, "model": model}})
            })
            }),
        );
        Ok(Self { transcript, script })
    }

    pub fn scenario(&self) -> &str {
        &self.transcript.scenario
    }

    /// The model the recording ran with.
    pub fn model(&self) -> String {
        self.transcript.metadata["model"]
            .as_str()
            .unwrap_or("gpt-6-luna")
            .to_string()
    }

    /// The prompts the recording sent with `turn/start`, in order.
    pub fn prompts(&self) -> Vec<String> {
        self.transcript
            .entries
            .iter()
            .filter_map(|entry| match entry {
                TranscriptEntry::ExpectOutbound { frame, .. }
                    if frame["method"] == "turn/start" =>
                {
                    frame["params"]["input"][0]["text"]
                        .as_str()
                        .map(String::from)
                }
                _ => None,
            })
            .collect()
    }

    /// The thread id the recorded `thread/start` returned.
    pub fn native_thread_id(&self) -> Option<String> {
        self.transcript
            .entries
            .iter()
            .find_map(|entry| match entry {
                TranscriptEntry::EmitInbound { frame, .. }
                    if frame["result"]["thread"]["id"].is_string() =>
                {
                    frame["result"]["thread"]["id"].as_str().map(String::from)
                }
                _ => None,
            })
    }
}

fn launch_step() -> ReplayStep {
    ReplayStep::Launch {
        label: "codex app-server".into(),
        check: Box::new(|spec| {
            let want = CodexAdapter::launch_args(&Default::default());
            if spec.args != want {
                return Err(format!("argv: expected {want:?}, got {:?}", spec.args));
            }
            let originator = spec
                .env
                .iter()
                .any(|(k, v)| k == "CODEX_INTERNAL_ORIGINATOR_OVERRIDE" && v == "T3 Code");
            originator
                .then_some(())
                .ok_or_else(|| "CODEX_INTERNAL_ORIGINATOR_OVERRIDE is not T3 Code".to_string())
        }),
    }
}

fn translate(entries: &[TranscriptEntry], metadata: &Value) -> Vec<ReplayStep> {
    let mut steps = vec![launch_step()];
    for (index, entry) in entries.iter().enumerate() {
        match entry {
            TranscriptEntry::TranscriptStart { .. } => {}
            TranscriptEntry::RuntimeExit { .. } => {
                steps.push(ReplayStep::Exit);
                // A recording that restarts the runtime continues with a fresh launch.
                if index + 1 < entries.len() {
                    steps.push(launch_step());
                }
            }
            TranscriptEntry::EmitInbound {
                label,
                frame,
                after_ms,
            } => steps.push(ReplayStep::Emit {
                label: label.clone().unwrap_or_default(),
                frame: frame.clone(),
                after_ms: after_ms.unwrap_or(0),
            }),
            TranscriptEntry::ExpectOutbound { label, frame } => steps.push(ReplayStep::Expect {
                label: label.clone().unwrap_or_default(),
                frame: relax(frame.clone(), metadata),
                reply: None,
            }),
        }
    }
    steps
}

/// Wildcards what the adapter chooses itself and the recording pinned another way.
fn relax(mut frame: Value, metadata: &Value) -> Value {
    match frame["method"].as_str() {
        Some("initialize") => {
            frame["params"]["clientInfo"]["version"] = json!("<any>");
        }
        Some("thread/start" | "thread/resume") if frame["params"]["config"].is_object() => {
            if let Some(config) = frame["params"]["config"].as_object_mut() {
                for key in metadata["recorderThreadConfigKeys"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                {
                    config.remove(key);
                }
            }
            frame["params"]["config"]["shell_environment_policy.set.T3CODE_THREAD_ID"] =
                json!("<any>");
        }
        Some("turn/start") => {
            for key in ["approvalPolicy", "approvalsReviewer", "sandboxPolicy"] {
                frame["params"][key] = json!("<any>");
            }
        }
        _ => {}
    }
    frame
}

/// Plays a script the way `codex app-server --listen unix://PATH` does: one JSON-RPC message in
/// each WebSocket text message, and nothing on standard input and output. A launch that doesn't
/// ask for a socket fails, so a test can't fall back to the other transport unnoticed.
pub struct SocketReplay(pub ReplayScript);

#[async_trait]
impl Launcher for SocketReplay {
    async fn launch(&self, mut spec: LaunchSpec) -> Result<Transport> {
        let url = spec.args.pop().unwrap_or_default();
        let (Some("--listen"), Some(path)) =
            (spec.args.pop().as_deref(), url.strip_prefix("unix://"))
        else {
            return Err(ProviderError::Spawn("not asked for a socket".into()));
        };
        let listener = UnixListener::bind(path).map_err(|e| ProviderError::Spawn(e.to_string()))?;
        spec.socket = None;
        let (to_script, mut from_script, script) = self.0.launch(spec).await?.into_parts();
        let (stdin, no_input) = mpsc::channel(1);
        let (no_output, stdout) = mpsc::channel(1);
        let path = std::path::PathBuf::from(path);
        tokio::spawn(async move {
            // Held until the "process" ends.
            let _process = (script, no_input, no_output);
            let accepted = listener.accept().await;
            let _ = std::fs::remove_file(&path);
            let _ = path.parent().map(std::fs::remove_dir);
            let Ok((stream, _)) = accepted else { return };
            let Ok(socket) = tokio_tungstenite::accept_async(stream).await else {
                return;
            };
            let (mut sink, mut source) = socket.split();
            let read = async move {
                while let Some(Ok(message)) = source.next().await {
                    if let Message::Text(text) = message
                        && let Ok(frame) = serde_json::from_str(&text)
                        && to_script.send(frame).await.is_err()
                    {
                        break;
                    }
                }
                // Tells the script that the connection has closed.
                drop(to_script);
                std::future::pending::<()>().await;
            };
            let write = async {
                while let Some(frame) = from_script.recv().await {
                    if sink.send(Message::text(frame.to_string())).await.is_err() {
                        break;
                    }
                }
            };
            tokio::select! {
                () = read => {}
                () = write => {}
            }
        });
        Ok(Transport::new(stdin, stdout, Box::new(())))
    }
}
