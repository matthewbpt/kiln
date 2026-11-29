//! A small JSON-RPC 2.0 peer over an NDJSON [`Transport`], in the style Codex's app-server and
//! ACP agents speak it: the `"jsonrpc"` member is never written and is ignored when read.
//!
//! One reader task classifies every inbound frame. Responses resolve the matching
//! [`JsonRpcPeer::request`] call; requests and notifications from the other side come out of
//! the [`Inbound`] stream, where requests are answered with [`JsonRpcPeer::respond`]. Because
//! responses never travel through the `Inbound` stream, a consumer may await a call while it
//! still has server requests queued.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Map, Value, json};
use tokio::sync::{mpsc, oneshot};

use crate::transport::{Transport, TransportHandle};

/// A message from the other side that expects no response routing here.
#[derive(Debug, Clone, PartialEq)]
pub enum Inbound {
    /// The other side asks us something; answer with `respond` / `respond_error`, echoing `id`.
    Request {
        id: Value,
        method: String,
        params: Value,
    },
    Notification {
        method: String,
        params: Value,
    },
}

/// The `error` member of a JSON-RPC response.
#[derive(Debug, Clone, PartialEq)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
    pub data: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum CallError {
    #[error("rpc error {}: {}", .0.code, .0.message)]
    Rpc(RpcError),
    #[error("the connection closed")]
    Closed,
    #[error("the call timed out")]
    Timeout,
}

type Waiter = oneshot::Sender<Result<Value, CallError>>;

/// What the reader task needs. It must not own the process guard, or dropping every peer
/// would never stop the process.
struct Core {
    next_id: AtomicU64,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    pending: HashMap<u64, Waiter>,
    closed: bool,
}

impl Core {
    fn close(&self) {
        let mut state = self.state.lock().expect("state");
        state.closed = true;
        for (_, waiter) in state.pending.drain() {
            let _ = waiter.send(Err(CallError::Closed));
        }
    }
}

/// Cheap to clone; every clone talks over the same connection. The process behind the
/// transport stops once the last clone is dropped.
#[derive(Clone)]
pub struct JsonRpcPeer {
    core: Arc<Core>,
    outbound: mpsc::Sender<Value>,
    handle: Arc<TransportHandle>,
}

impl JsonRpcPeer {
    /// Starts the reader task. The returned stream ends when the connection does.
    pub fn start(transport: Transport) -> (Self, mpsc::Receiver<Inbound>) {
        let (outbound, mut frames, handle) = transport.into_parts();
        let core = Arc::new(Core {
            next_id: AtomicU64::new(1),
            state: Mutex::new(State::default()),
        });
        let (inbound_tx, inbound_rx) = mpsc::channel(256);
        let reader = core.clone();
        tokio::spawn(async move {
            while let Some(frame) = frames.recv().await {
                match classify(frame) {
                    Frame::Response { id, outcome } => {
                        let waiter = reader.state.lock().expect("state").pending.remove(&id);
                        match waiter {
                            Some(waiter) => {
                                let _ = waiter.send(outcome);
                            }
                            None => tracing::debug!(id, "dropping a response nobody waits for"),
                        }
                    }
                    Frame::Inbound(message) => {
                        if inbound_tx.send(message).await.is_err() {
                            // Nobody consumes requests any more; keep routing responses.
                            tracing::debug!("inbound consumer gone");
                        }
                    }
                    Frame::Unknown(frame) => {
                        tracing::debug!(%frame, "dropping an unrecognised frame");
                    }
                }
            }
            reader.close();
        });
        (
            Self {
                core,
                outbound,
                handle: Arc::new(handle),
            },
            inbound_rx,
        )
    }

    /// Sends a request and waits for its response. `Value::Null` params are omitted.
    pub async fn request(&self, method: &str, params: Value) -> Result<Value, CallError> {
        let (_guard, waiter) = self.send_request(method, params).await?;
        waiter.await.unwrap_or(Err(CallError::Closed))
    }

    /// Like [`request`](Self::request), but gives up after `timeout`; a late answer is dropped.
    pub async fn request_with_timeout(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, CallError> {
        let (_guard, waiter) = self.send_request(method, params).await?;
        match tokio::time::timeout(timeout, waiter).await {
            Ok(outcome) => outcome.unwrap_or(Err(CallError::Closed)),
            Err(_) => Err(CallError::Timeout),
        }
    }

    /// Sends a notification. `Value::Null` params are omitted.
    pub async fn notify(&self, method: &str, params: Value) -> Result<(), CallError> {
        self.write(message(None, method, params)).await
    }

    /// Answers a server request.
    pub async fn respond(&self, id: Value, result: Value) -> Result<(), CallError> {
        self.write(json!({"id": id, "result": result})).await
    }

    pub async fn respond_error(&self, id: Value, code: i64, text: &str) -> Result<(), CallError> {
        self.write(json!({"id": id, "error": {"code": code, "message": text}}))
            .await
    }

    /// Whatever the process said on stderr lately.
    pub fn diagnostics(&self) -> Option<String> {
        self.handle.diagnostics()
    }

    pub fn is_closed(&self) -> bool {
        self.core.state.lock().expect("state").closed
    }

    async fn write(&self, frame: Value) -> Result<(), CallError> {
        self.outbound
            .send(frame)
            .await
            .map_err(|_| CallError::Closed)
    }

    async fn send_request(
        &self,
        method: &str,
        params: Value,
    ) -> Result<(PendingGuard, oneshot::Receiver<Result<Value, CallError>>), CallError> {
        let (tx, rx) = oneshot::channel();
        let id = {
            let mut state = self.core.state.lock().expect("state");
            if state.closed {
                return Err(CallError::Closed);
            }
            let id = self.core.next_id.fetch_add(1, Ordering::Relaxed);
            state.pending.insert(id, tx);
            id
        };
        // Dropping the guard (answered, timed out or cancelled) forgets the call.
        let guard = PendingGuard {
            core: self.core.clone(),
            id,
        };
        if self.write(message(Some(id), method, params)).await.is_err() {
            return Err(CallError::Closed);
        }
        Ok((guard, rx))
    }
}

struct PendingGuard {
    core: Arc<Core>,
    id: u64,
}

impl Drop for PendingGuard {
    fn drop(&mut self) {
        self.core
            .state
            .lock()
            .expect("state")
            .pending
            .remove(&self.id);
    }
}

fn message(id: Option<u64>, method: &str, params: Value) -> Value {
    let mut frame = Map::new();
    if let Some(id) = id {
        frame.insert("id".into(), json!(id));
    }
    frame.insert("method".into(), json!(method));
    if !params.is_null() {
        frame.insert("params".into(), params);
    }
    Value::Object(frame)
}

enum Frame {
    Response {
        id: u64,
        outcome: Result<Value, CallError>,
    },
    Inbound(Inbound),
    Unknown(Value),
}

fn classify(frame: Value) -> Frame {
    let method = frame
        .get("method")
        .and_then(Value::as_str)
        .map(String::from);
    let id = frame.get("id").filter(|id| !id.is_null()).cloned();
    match (method, id) {
        (Some(method), Some(id)) => Frame::Inbound(Inbound::Request {
            id,
            method,
            params: frame.get("params").cloned().unwrap_or(Value::Null),
        }),
        (Some(method), None) => Frame::Inbound(Inbound::Notification {
            method,
            params: frame.get("params").cloned().unwrap_or(Value::Null),
        }),
        (None, Some(id)) => {
            let Some(numeric) = id.as_u64() else {
                return Frame::Unknown(frame);
            };
            let outcome = match frame.get("error") {
                Some(error) if !error.is_null() => Err(CallError::Rpc(RpcError {
                    code: error.get("code").and_then(Value::as_i64).unwrap_or(-32603),
                    message: error
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown error")
                        .to_string(),
                    data: error.get("data").cloned(),
                })),
                _ => Ok(frame.get("result").cloned().unwrap_or(Value::Null)),
            };
            Frame::Response {
                id: numeric,
                outcome,
            }
        }
        (None, None) => Frame::Unknown(frame),
    }
}
