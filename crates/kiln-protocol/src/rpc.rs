//! Effect RPC over WebSocket with JSON serialization (`effect@4.1.6 src/rpc/RpcMessage.ts`).
//!
//! One text message is one JSON value: a message object, or an array of them (a batch). See
//! `docs/reference/protocol.md` §2.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// A request id. TS clients send JSON numbers; replies must echo the same JSON type.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(untagged)]
pub enum RequestId {
    Number(serde_json::Number),
    String(String),
}

impl From<u64> for RequestId {
    fn from(value: u64) -> Self {
        RequestId::Number(value.into())
    }
}

impl std::fmt::Display for RequestId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RequestId::Number(n) => write!(f, "{n}"),
            RequestId::String(s) => f.write_str(s),
        }
    }
}

/// Client → server messages.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "_tag")]
pub enum ClientMessage {
    Request(Request),
    #[serde(rename_all = "camelCase")]
    Ack {
        request_id: RequestId,
    },
    #[serde(rename_all = "camelCase")]
    Interrupt {
        request_id: RequestId,
    },
    Ping,
    Eof,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Request {
    pub id: RequestId,
    /// The method name, e.g. `subscribeServerConfig`.
    pub tag: String,
    #[serde(default)]
    pub payload: Value,
    /// `[name, value]` pairs.
    #[serde(default)]
    pub headers: Vec<(String, String)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trace_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub span_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sampled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub discard: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_notification: Option<bool>,
}

impl Request {
    pub fn new(id: impl Into<RequestId>, tag: impl Into<String>, payload: Value) -> Self {
        Request {
            id: id.into(),
            tag: tag.into(),
            payload,
            headers: Vec::new(),
            trace_id: None,
            span_id: None,
            sampled: None,
            discard: None,
            is_notification: None,
        }
    }
}

/// Server → client messages.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "_tag")]
pub enum ServerMessage {
    /// One or more stream items for a stream request.
    #[serde(rename_all = "camelCase")]
    Chunk {
        request_id: RequestId,
        values: Vec<Value>,
    },
    /// Terminal for its request.
    #[serde(rename_all = "camelCase")]
    Exit {
        request_id: RequestId,
        exit: Exit,
    },
    /// Connection-level failure: the client fails every in-flight request.
    Defect {
        defect: Value,
    },
    Pong,
}

/// Server replies carried by in-process channels. This type has no wire encoding.
pub enum EmbeddedMessage {
    Message(ServerMessage),
    Chunk {
        request_id: RequestId,
        values: Vec<StreamItem>,
    },
}

/// Stream items, typed where server and client share the type.
#[derive(Serialize)]
#[serde(untagged)]
pub enum StreamItem {
    Value(Value),
    Shell(Box<crate::orchestration::ShellStreamItem>),
    Thread(Box<crate::orchestration::ThreadStreamItem>),
}

/// `Schema.Exit` encoded as JSON.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "_tag")]
pub enum Exit {
    /// The unary result, or `null` when a stream ends.
    Success {
        value: Value,
    },
    Failure {
        cause: Vec<Cause>,
    },
}

impl Exit {
    pub fn success(value: Value) -> Self {
        Exit::Success { value }
    }

    /// A typed error from the method's error schema.
    pub fn fail(error: Value) -> Self {
        Exit::Failure {
            cause: vec![Cause::Fail { error }],
        }
    }

    /// A defect: unknown method, payload decode failure, handler bug.
    pub fn die(defect: Value) -> Self {
        Exit::Failure {
            cause: vec![Cause::Die { defect }],
        }
    }

    pub fn interrupt(fiber_id: Option<i64>) -> Self {
        Exit::Failure {
            cause: vec![Cause::Interrupt { fiber_id }],
        }
    }
}

/// One reason in a failure cause.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "_tag")]
pub enum Cause {
    Fail {
        error: Value,
    },
    Die {
        defect: Value,
    },
    #[serde(rename_all = "camelCase")]
    Interrupt {
        #[serde(default)]
        fiber_id: Option<i64>,
    },
}

/// The defect Effect sends for an unknown method.
pub fn unknown_request_tag(tag: &str) -> Value {
    json!(format!("Unknown request tag: {tag}"))
}

/// Why a client frame could not be decoded. The server answers with a `Defect` frame.
#[derive(Debug, Clone, PartialEq)]
pub struct FrameDecodeError(Value);

impl FrameDecodeError {
    /// The `defect` of the `Defect` frame to send back.
    pub fn defect(&self) -> Value {
        self.0.clone()
    }
}

impl std::fmt::Display for FrameDecodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "undecodable RPC frame: {}", self.0)
    }
}

impl std::error::Error for FrameDecodeError {}

/// Decodes one incoming text frame (a message or a batch of messages).
pub fn decode_client_frame(text: &str) -> Result<Vec<ClientMessage>, FrameDecodeError> {
    let value: Value = serde_json::from_str(text).map_err(|error| {
        // Effect encodes the thrown `SyntaxError` as `{name, message}`.
        FrameDecodeError(json!({"name": "SyntaxError", "message": error.to_string()}))
    })?;
    match value {
        Value::Array(items) => items.into_iter().map(decode_client_message).collect(),
        single => Ok(vec![decode_client_message(single)?]),
    }
}

fn decode_client_message(value: Value) -> Result<ClientMessage, FrameDecodeError> {
    let tag = value.get("_tag").and_then(Value::as_str).unwrap_or("");
    match tag {
        "Request" | "Ack" | "Interrupt" | "Ping" | "Eof" => {}
        other => {
            return Err(FrameDecodeError(json!(format!(
                "Unknown request tag: {other}"
            ))));
        }
    }
    if tag == "Request" && !matches!(value.get("id"), Some(Value::Number(_) | Value::String(_))) {
        let id = value.get("id").map(Value::to_string).unwrap_or_default();
        return Err(FrameDecodeError(json!(format!("Invalid request id: {id}"))));
    }
    serde_json::from_value(value)
        .map_err(|error| FrameDecodeError(json!({"name": "Error", "message": error.to_string()})))
}

/// Encodes one message as a text frame.
pub fn encode_frame<T: Serialize>(message: &T) -> String {
    serde_json::to_string(message).expect("RPC messages always serialize")
}

/// Encodes a [`ServerMessage::Chunk`] from typed items, without a [`Value`] of each in between.
pub fn encode_chunk(request_id: &RequestId, values: &[StreamItem]) -> serde_json::Result<String> {
    #[derive(Serialize)]
    #[serde(tag = "_tag", rename_all = "camelCase")]
    struct Chunk<'a> {
        request_id: &'a RequestId,
        values: &'a [StreamItem],
    }
    serde_json::to_string(&Chunk { request_id, values })
}

/// Query parameter with which a client asks for large frames to be split.
pub const FRAME_PARTS_QUERY_PARAM: &str = "frameParts";
/// Maximum UTF-8 size of one part, prefix included.
pub const FRAME_PART_BYTES: usize = 48 * 1024;
/// Marks every part but the last. No JSON message starts with it.
pub const FRAME_PART_PREFIX: char = '\u{1e}';

/// Splits an outgoing frame into parts (`packages/shared/src/socketFrameParts.ts`). Frames that fit
/// are returned whole.
pub fn split_frame(frame: &str, part_bytes: usize) -> Vec<String> {
    // T3 sends a frame whole when three bytes for each of its UTF-16 units would fit. There are
    // never more units than bytes, so only a frame that would fit in one part needs the count.
    if frame.len() <= part_bytes && frame.encode_utf16().count() * 3 <= part_bytes {
        return vec![frame.to_owned()];
    }
    // One character always goes in, however small the parts.
    let room = (part_bytes - FRAME_PART_PREFIX.len_utf8()).max(char::MAX.len_utf8());
    let mut parts = Vec::with_capacity(frame.len() / room + 1);
    let mut rest = frame;
    while rest.len() > room {
        let (part, after) = rest.split_at(rest.floor_char_boundary(room));
        parts.push(format!("{FRAME_PART_PREFIX}{part}"));
        rest = after;
    }
    parts.push(rest.to_owned());
    parts
}

/// Joins incoming frame parts back into whole frames (the client side of `frameParts=1`).
#[derive(Debug, Default)]
pub struct FramePartJoiner {
    pending: String,
}

impl FramePartJoiner {
    /// Feeds one received text frame. Returns the whole frame once its last part arrives.
    pub fn push(&mut self, frame: &str) -> Option<String> {
        if let Some(part) = frame.strip_prefix(FRAME_PART_PREFIX) {
            self.pending.push_str(part);
            return None;
        }
        if self.pending.is_empty() {
            return Some(frame.to_owned());
        }
        let mut whole = std::mem::take(&mut self.pending);
        whole.push_str(frame);
        Some(whole)
    }
}
