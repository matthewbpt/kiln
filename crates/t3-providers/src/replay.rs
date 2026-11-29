//! Replay harness: plays a recorded provider transcript instead of spawning a process.
//!
//! The transcript format is T3's `ProviderReplayTranscript` (`orchestrationV2.ts:4871-4915`):
//! NDJSON entries `transcript_start`, `expect_outbound`, `emit_inbound`, `runtime_exit`.
//! Each provider translates its entries into raw [`ReplayStep`]s (see `claude::replay`), and a
//! single cursor walks them like the TS harness does: inbound frames are emitted until the
//! cursor reaches an expectation, which blocks until the adapter writes a matching frame.
//!
//! Matching is exact JSON equality, except that the string `"<any>"` in an expected frame
//! matches any value, `"<optional>"` matches any value or an absent key, and a string that
//! merely contains `<any>` matches any text in its place (`"a<any>b"`).

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::Value;
use tokio::sync::{mpsc, watch};

use crate::error::{ProviderError, Result};
use crate::transport::{LaunchSpec, Launcher, Transport};

/// One entry of a recorded transcript, as stored on disk.
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TranscriptEntry {
    TranscriptStart {
        provider: String,
        protocol: String,
        #[serde(default)]
        version: Option<String>,
        scenario: String,
        #[serde(default)]
        metadata: Value,
    },
    ExpectOutbound {
        #[serde(default)]
        label: Option<String>,
        frame: Value,
    },
    EmitInbound {
        #[serde(default)]
        label: Option<String>,
        frame: Value,
        #[serde(default, rename = "afterMs")]
        after_ms: Option<u64>,
    },
    RuntimeExit {
        status: String,
        #[serde(default)]
        error: Option<Value>,
    },
}

/// A parsed transcript: its header plus the entries after it.
#[derive(Debug, Clone)]
pub struct Transcript {
    pub provider: String,
    pub protocol: String,
    pub scenario: String,
    pub metadata: Value,
    pub entries: Vec<TranscriptEntry>,
}

impl Transcript {
    /// Parses NDJSON text, replacing the `"<workspace>"` placeholder with `workspace`.
    pub fn parse(ndjson: &str, workspace: &str) -> Result<Self> {
        let mut entries = Vec::new();
        for (index, line) in ndjson.lines().enumerate() {
            if line.trim().is_empty() {
                continue;
            }
            let mut value: Value = serde_json::from_str(line)
                .map_err(|e| ProviderError::Protocol(format!("transcript line {index}: {e}")))?;
            replace_workspace(&mut value, workspace);
            let entry: TranscriptEntry = serde_json::from_value(value)
                .map_err(|e| ProviderError::Protocol(format!("transcript line {index}: {e}")))?;
            entries.push(entry);
        }
        let Some(TranscriptEntry::TranscriptStart {
            provider,
            protocol,
            scenario,
            metadata,
            ..
        }) = entries.first().cloned()
        else {
            return Err(ProviderError::Protocol(
                "transcript must open with transcript_start".into(),
            ));
        };
        entries.remove(0);
        Ok(Self {
            provider,
            protocol,
            scenario,
            metadata,
            entries,
        })
    }
}

fn replace_workspace(value: &mut Value, workspace: &str) {
    match value {
        Value::String(s) if s.contains("<workspace>") => *s = s.replace("<workspace>", workspace),
        Value::Array(items) => items
            .iter_mut()
            .for_each(|v| replace_workspace(v, workspace)),
        Value::Object(map) => map
            .values_mut()
            .for_each(|v| replace_workspace(v, workspace)),
        _ => {}
    }
}

pub type LaunchCheck = Box<dyn Fn(&LaunchSpec) -> std::result::Result<(), String> + Send + Sync>;
pub type AutoReply = Box<dyn Fn(&Value) -> Option<Value> + Send + Sync>;
/// Rewrites a recorded inbound frame just before it is emitted (e.g. fills in the id of the
/// request it answers).
pub type EmitTransform = Box<dyn Fn(Value) -> Value + Send + Sync>;

/// A provider-neutral replay step over raw wire frames.
pub enum ReplayStep {
    /// The adapter starts a process; `check` validates its launch spec.
    Launch { label: String, check: LaunchCheck },
    /// The adapter must write `frame`. `reply` is emitted right after a match, with every
    /// `"<request_id>"` string replaced by the matched frame's `request_id`.
    Expect {
        label: String,
        frame: Value,
        reply: Option<Value>,
    },
    /// The provider writes `frame`.
    Emit {
        label: String,
        frame: Value,
        after_ms: u64,
    },
    /// The process exits (EOF on its output).
    Exit,
}

/// Plays a list of steps across one or more launches and records what the adapter wrote.
#[derive(Clone)]
pub struct ReplayScript {
    state: Arc<Mutex<ReplayState>>,
    progress: watch::Sender<usize>,
    auto_reply: Arc<AutoReply>,
    emit_transform: Option<Arc<EmitTransform>>,
}

struct ReplayState {
    steps: Vec<ReplayStep>,
    cursor: usize,
    failure: Option<String>,
    outbound: Vec<Value>,
    launches: Vec<LaunchSpec>,
}

impl ReplayScript {
    /// `auto_reply` answers frames the transcript does not record (such as a handshake): when
    /// it returns a frame, the written frame is consumed and the reply emitted at any time.
    pub fn new(steps: Vec<ReplayStep>, auto_reply: AutoReply) -> Self {
        Self {
            state: Arc::new(Mutex::new(ReplayState {
                steps,
                cursor: 0,
                failure: None,
                outbound: Vec::new(),
                launches: Vec::new(),
            })),
            progress: watch::channel(0).0,
            auto_reply: Arc::new(auto_reply),
            emit_transform: None,
        }
    }

    pub fn with_emit_transform(mut self, transform: EmitTransform) -> Self {
        self.emit_transform = Some(Arc::new(transform));
        self
    }

    /// Every frame the adapter wrote, in order, across all launches.
    pub fn outbound_frames(&self) -> Vec<Value> {
        self.lock().outbound.clone()
    }

    pub fn launches(&self) -> Vec<LaunchSpec> {
        self.lock().launches.clone()
    }

    /// Waits until every step has played (or the replay failed), then reports the outcome.
    pub async fn finished(&self) -> std::result::Result<(), String> {
        let mut progress = self.progress.subscribe();
        let wait = async {
            loop {
                {
                    let state = self.lock();
                    if let Some(failure) = &state.failure {
                        return Err(failure.clone());
                    }
                    if state.cursor >= state.steps.len() {
                        return Ok(());
                    }
                }
                if progress.changed().await.is_err() {
                    return Err("replay dropped".into());
                }
            }
        };
        match tokio::time::timeout(Duration::from_secs(10), wait).await {
            Ok(outcome) => outcome,
            Err(_) => {
                let state = self.lock();
                let label = state.steps.get(state.cursor).map(step_label);
                Err(format!(
                    "replay stalled at step {} ({:?}) of {}",
                    state.cursor,
                    label,
                    state.steps.len()
                ))
            }
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, ReplayState> {
        self.state.lock().expect("replay state")
    }

    fn fail(&self, message: String) {
        let mut state = self.lock();
        if state.failure.is_none() {
            state.failure = Some(message);
        }
        drop(state);
        self.progress.send_modify(|n| *n += 1);
    }

    fn advance(&self, state: &mut ReplayState) {
        state.cursor += 1;
        self.progress.send_modify(|n| *n += 1);
    }

    async fn run_connection(
        self,
        mut outbound: mpsc::Receiver<Value>,
        inbound: mpsc::Sender<Value>,
    ) {
        loop {
            let next = {
                let mut state = self.lock();
                if state.failure.is_some() {
                    return;
                }
                match state.steps.get(state.cursor) {
                    None => None,
                    Some(ReplayStep::Launch { .. }) => return,
                    Some(ReplayStep::Exit) => {
                        self.advance(&mut state);
                        drop(state);
                        self.drain_after_exit(&mut outbound, &inbound);
                        return;
                    }
                    Some(ReplayStep::Emit {
                        frame, after_ms, ..
                    }) => {
                        let step = Some(Next::Emit(frame.clone(), *after_ms));
                        self.advance(&mut state);
                        step
                    }
                    Some(ReplayStep::Expect {
                        label,
                        frame,
                        reply,
                    }) => Some(Next::Expect(label.clone(), frame.clone(), reply.clone())),
                }
            };
            match next {
                Some(Next::Emit(frame, after_ms)) => {
                    let frame = match &self.emit_transform {
                        Some(transform) => transform(frame),
                        None => frame,
                    };
                    if after_ms > 0 {
                        tokio::time::sleep(Duration::from_millis(after_ms)).await;
                    }
                    if inbound.send(frame).await.is_err() {
                        return;
                    }
                }
                Some(Next::Expect(label, expected, reply)) => {
                    let Some(actual) = outbound.recv().await else {
                        self.fail(format!("connection closed while expecting {label}"));
                        return;
                    };
                    self.lock().outbound.push(actual.clone());
                    if let Some(reply) = (self.auto_reply)(&actual) {
                        let _ = inbound.send(reply).await;
                        continue;
                    }
                    if !frame_matches(&expected, &actual) {
                        self.fail(format!(
                            "frame mismatch at {label}:\n expected {expected}\n   actual {actual}"
                        ));
                        return;
                    }
                    {
                        let mut state = self.lock();
                        self.advance(&mut state);
                    }
                    if let Some(reply) = reply {
                        let request_id = actual.get("request_id").cloned().unwrap_or(Value::Null);
                        if inbound
                            .send(fill_request_id(reply, &request_id))
                            .await
                            .is_err()
                        {
                            return;
                        }
                    }
                }
                None => {
                    // Script exhausted: keep answering handshakes, reject anything else.
                    let Some(actual) = outbound.recv().await else {
                        return;
                    };
                    self.lock().outbound.push(actual.clone());
                    match (self.auto_reply)(&actual) {
                        Some(reply) => {
                            let _ = inbound.send(reply).await;
                        }
                        None => {
                            self.fail(format!(
                                "unexpected frame after the transcript ended: {actual}"
                            ));
                            return;
                        }
                    }
                }
            }
        }
    }

    /// Frames written before the exit that the script never asked for are failures.
    fn drain_after_exit(
        &self,
        outbound: &mut mpsc::Receiver<Value>,
        inbound: &mpsc::Sender<Value>,
    ) {
        while let Ok(actual) = outbound.try_recv() {
            self.lock().outbound.push(actual.clone());
            if (self.auto_reply)(&actual).is_none() {
                self.fail(format!("unexpected frame before process exit: {actual}"));
            }
        }
        let _ = inbound;
    }
}

enum Next {
    Emit(Value, u64),
    Expect(String, Value, Option<Value>),
}

fn step_label(step: &ReplayStep) -> String {
    match step {
        ReplayStep::Launch { label, .. }
        | ReplayStep::Expect { label, .. }
        | ReplayStep::Emit { label, .. } => label.clone(),
        ReplayStep::Exit => "runtime_exit".into(),
    }
}

#[async_trait]
impl Launcher for ReplayScript {
    async fn launch(&self, spec: LaunchSpec) -> Result<Transport> {
        {
            let mut state = self.lock();
            state.launches.push(spec.clone());
            let check = match state.steps.get(state.cursor) {
                Some(ReplayStep::Launch { label, check }) => {
                    check(&spec).map_err(|e| format!("launch mismatch at {label}: {e}"))
                }
                other => Err(format!(
                    "unexpected launch at step {}: {:?}",
                    state.cursor,
                    other.map(step_label)
                )),
            };
            match check {
                Ok(()) => self.advance(&mut state),
                Err(message) => {
                    drop(state);
                    self.fail(message.clone());
                    return Err(ProviderError::Spawn(message));
                }
            }
        }
        let (out_tx, out_rx) = mpsc::channel(64);
        let (in_tx, in_rx) = mpsc::channel(256);
        tokio::spawn(self.clone().run_connection(out_rx, in_tx));
        Ok(Transport::new(out_tx, in_rx, Box::new(())))
    }
}

/// Exact JSON equality with `"<any>"` / `"<optional>"` wildcards in `expected`.
pub fn frame_matches(expected: &Value, actual: &Value) -> bool {
    match (expected, actual) {
        (Value::String(s), _) if s == "<any>" || s == "<optional>" => true,
        (Value::String(e), Value::String(a)) if e.contains("<any>") => text_matches(e, a),
        (Value::Object(e), Value::Object(a)) => {
            e.iter().all(|(key, ev)| match a.get(key) {
                Some(av) => frame_matches(ev, av),
                None => ev.as_str() == Some("<optional>"),
            }) && a.keys().all(|key| e.contains_key(key))
        }
        (Value::Array(e), Value::Array(a)) => {
            e.len() == a.len() && e.iter().zip(a).all(|(ev, av)| frame_matches(ev, av))
        }
        _ => expected == actual,
    }
}

/// `a<any>b<any>c` matches `a…b…c`: the first literal part is a prefix, the last a suffix,
/// the others appear in order in between.
fn text_matches(expected: &str, actual: &str) -> bool {
    let parts: Vec<&str> = expected.split("<any>").collect();
    let (first, rest) = parts.split_first().expect("split yields a part");
    let Some(mut remaining) = actual.strip_prefix(first) else {
        return false;
    };
    let Some((last, middle)) = rest.split_last() else {
        return remaining.is_empty();
    };
    for part in middle {
        match remaining.find(part) {
            Some(index) => remaining = &remaining[index + part.len()..],
            None => return false,
        }
    }
    remaining.ends_with(last)
}

fn fill_request_id(mut frame: Value, request_id: &Value) -> Value {
    fn walk(value: &mut Value, request_id: &Value) {
        match value {
            Value::String(s) if s == "<request_id>" => *value = request_id.clone(),
            Value::Array(items) => items.iter_mut().for_each(|v| walk(v, request_id)),
            Value::Object(map) => map.values_mut().for_each(|v| walk(v, request_id)),
            _ => {}
        }
    }
    walk(&mut frame, request_id);
    frame
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_wildcard_inside_text_matches_anything_between_the_literal_parts() {
        let expected = json!({"text": "<head>\n<any>\n</head>\n\nask: hi"});
        assert!(frame_matches(
            &expected,
            &json!({"text": "<head>\nlots\nof stuff\n</head>\n\nask: hi"})
        ));
        assert!(!frame_matches(
            &expected,
            &json!({"text": "<head>\nx\n</head>\n\nask: bye"})
        ));
    }

    #[test]
    fn wildcards_match_any_value_and_optional_keys() {
        let expected = json!({"a": "<any>", "b": "<optional>", "c": [1, 2]});
        assert!(frame_matches(&expected, &json!({"a": 5, "c": [1, 2]})));
        assert!(frame_matches(
            &expected,
            &json!({"a": 5, "b": "x", "c": [1, 2]})
        ));
        assert!(!frame_matches(&expected, &json!({"c": [1, 2]})));
        assert!(!frame_matches(
            &expected,
            &json!({"a": 5, "c": [1, 2], "d": 0})
        ));
        assert!(!frame_matches(&expected, &json!({"a": 5, "c": [2, 1]})));
    }
}
