//! Replays T3's recorded Codex transcripts (protocol `codex.app-server`). Those are raw
//! JSON-RPC frames, so they replay verbatim; the translator only adds the process launch and
//! relaxes the fields the recordings pin through an explicit approval/sandbox override that
//! `OpenSessionInput` does not carry (those mappings have their own literal tests).

use serde_json::{Value, json};

use super::CodexAdapter;
use crate::error::{ProviderError, Result};
use crate::replay::{ReplayScript, ReplayStep, Transcript, TranscriptEntry};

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
