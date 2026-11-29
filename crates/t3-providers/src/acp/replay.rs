//! Replays recorded ACP transcripts (protocol `acp.ndjson-jsonrpc`) against the adapter.
//!
//! The format is T3's (`ProviderReplayTranscript`): entries carry *logical* frames
//! `{"kind": "request"|"response"|"notification", "method", params|result|error}` with no
//! JSON-RPC ids. This module turns them into JSON-RPC frames, pairing responses with
//! requests first-in-first-out per method as T3's replay agent does
//! (`apps/server/scripts/acp-replay-agent.ts`):
//!
//! | entry                                    | wire frame                                             |
//! |------------------------------------------|--------------------------------------------------------|
//! | `expect_outbound` request                | `{jsonrpc, id: <any>, method, params}`; its id is noted |
//! | `emit_inbound` response                  | `{jsonrpc, id: <id of the oldest open request of that method>, result|error}` |
//! | `emit_inbound` request (agent → client)  | `{jsonrpc, id: "agent-N", method, params}`             |
//! | `expect_outbound` response               | `{jsonrpc, id: "agent-N", result|error}`               |
//! | notifications                            | `{jsonrpc, method, params}` both ways                  |
//!
//! A launch step comes first; when the transcript metadata carries `args`, the launched argv
//! must match.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use serde_json::{Map, Value, json};

use crate::error::{ProviderError, Result};
use crate::replay::{ReplayScript, ReplayStep, Transcript, TranscriptEntry};

pub const ACP_PROTOCOL: &str = "acp.ndjson-jsonrpc";

pub struct AcpReplay {
    pub transcript: Transcript,
    pub script: ReplayScript,
}

impl AcpReplay {
    pub fn parse(ndjson: &str, workspace: &str) -> Result<Self> {
        let transcript = Transcript::parse(ndjson, workspace)?;
        if transcript.protocol != ACP_PROTOCOL {
            return Err(ProviderError::Protocol(format!(
                "not an ACP transcript: {}",
                transcript.protocol
            )));
        }
        // Open outbound request ids by method, oldest first.
        let open: Arc<Mutex<HashMap<String, VecDeque<Value>>>> = Arc::default();
        let steps = translate(&transcript)?;
        let observed = open.clone();
        let script = ReplayScript::new(
            steps,
            Box::new(move |frame| {
                if let (Some(method), Some(id)) = (frame["method"].as_str(), frame.get("id")) {
                    observed
                        .lock()
                        .expect("ids")
                        .entry(method.to_string())
                        .or_default()
                        .push_back(id.clone());
                }
                None
            }),
        )
        .with_emit_transform(Box::new(move |mut frame| {
            if let Some(method) = frame["id"]
                .as_str()
                .and_then(|id| id.strip_prefix("<response_to:"))
                .and_then(|rest| rest.strip_suffix('>'))
            {
                let id = open
                    .lock()
                    .expect("ids")
                    .get_mut(method)
                    .and_then(VecDeque::pop_front)
                    .unwrap_or(Value::Null);
                frame["id"] = id;
            }
            frame
        }));
        Ok(Self { transcript, script })
    }

    /// The session id the recording used (`metadata.nativeSessionId`).
    pub fn native_session_id(&self) -> String {
        self.transcript.metadata["nativeSessionId"]
            .as_str()
            .unwrap_or("replay-session")
            .to_string()
    }
}

fn translate(transcript: &Transcript) -> Result<Vec<ReplayStep>> {
    let expected_args: Option<Vec<String>> = transcript.metadata["args"].as_array().map(|a| {
        a.iter()
            .filter_map(|v| v.as_str().map(String::from))
            .collect()
    });
    let mut steps = vec![ReplayStep::Launch {
        label: "launch".into(),
        check: Box::new(move |spec| match &expected_args {
            Some(args) if *args != spec.args => Err(format!(
                "expected args {args:?}, launched with {:?}",
                spec.args
            )),
            _ => Ok(()),
        }),
    }];
    // Agent-initiated requests get stable ids; the client's response must echo them.
    let mut agent_ids: HashMap<String, VecDeque<String>> = HashMap::new();
    let mut agent_count = 0;
    for entry in &transcript.entries {
        match entry {
            TranscriptEntry::TranscriptStart { .. } => {}
            TranscriptEntry::RuntimeExit { .. } => steps.push(ReplayStep::Exit),
            TranscriptEntry::EmitInbound {
                label,
                frame,
                after_ms,
            } => {
                let wire = match frame["kind"].as_str() {
                    Some("request") => {
                        agent_count += 1;
                        let id = format!("agent-{agent_count}");
                        agent_ids
                            .entry(method_of(frame)?.to_string())
                            .or_default()
                            .push_back(id.clone());
                        envelope(frame, json!(id))?
                    }
                    Some("response") => envelope(
                        frame,
                        json!(format!("<response_to:{}>", method_of(frame)?)),
                    )?,
                    _ => envelope(frame, Value::Null)?,
                };
                steps.push(ReplayStep::Emit {
                    label: label.clone().unwrap_or_default(),
                    frame: wire,
                    after_ms: after_ms.unwrap_or(0),
                });
            }
            TranscriptEntry::ExpectOutbound { label, frame } => {
                let wire = match frame["kind"].as_str() {
                    Some("request") => envelope(frame, json!("<any>"))?,
                    Some("response") => {
                        let id = agent_ids
                            .get_mut(method_of(frame)?)
                            .and_then(VecDeque::pop_front)
                            .ok_or_else(|| {
                                ProviderError::Protocol(format!(
                                    "response to {} without an agent request",
                                    method_of(frame).unwrap_or("?")
                                ))
                            })?;
                        envelope(frame, json!(id))?
                    }
                    _ => envelope(frame, Value::Null)?,
                };
                steps.push(ReplayStep::Expect {
                    label: label.clone().unwrap_or_default(),
                    frame: wire,
                    reply: None,
                });
            }
        }
    }
    Ok(steps)
}

fn method_of(frame: &Value) -> Result<&str> {
    frame["method"]
        .as_str()
        .ok_or_else(|| ProviderError::Protocol(format!("frame without a method: {frame}")))
}

/// A logical frame as a JSON-RPC frame. `id` is `Null` for notifications.
fn envelope(frame: &Value, id: Value) -> Result<Value> {
    let mut wire = Map::new();
    wire.insert("jsonrpc".into(), json!("2.0"));
    match frame["kind"].as_str() {
        Some("response") => {
            wire.insert("id".into(), id);
            match frame.get("error") {
                Some(error) => wire.insert("error".into(), error.clone()),
                None => wire.insert("result".into(), frame["result"].clone()),
            };
        }
        Some("request" | "notification") => {
            if !id.is_null() {
                wire.insert("id".into(), id);
            }
            wire.insert("method".into(), json!(method_of(frame)?));
            if let Some(params) = frame.get("params") {
                wire.insert("params".into(), params.clone());
            }
        }
        other => {
            return Err(ProviderError::Protocol(format!(
                "unknown ACP frame kind {other:?}"
            )));
        }
    }
    Ok(Value::Object(wire))
}
