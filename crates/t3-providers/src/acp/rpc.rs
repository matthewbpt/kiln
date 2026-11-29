//! A small JSON-RPC 2.0 peer over an NDJSON [`Transport`], as ACP speaks it (every frame
//! carries `"jsonrpc":"2.0"`).
//!
//! One reader task classifies every inbound frame. Responses resolve the matching
//! [`Peer::request`] call; requests and notifications from the agent come out of the
//! [`Inbound`] stream, where requests are answered with [`Peer::respond`]. Responses never
//! travel through the `Inbound` stream, so a consumer may await a call while agent requests
//! are still queued. (Inbound requests do queue on a bounded channel, so a consumer that stops
//! reading it eventually stalls response routing too: the session actor always keeps reading.)
//!
//! Self-contained on purpose: the Codex adapter has its own peer (`crate::jsonrpc` on its
//! branch) that omits the `jsonrpc` member; the two can be reconciled later.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::{Map, Value, json};
use tokio::sync::{mpsc, oneshot};

use crate::transport::{Transport, TransportHandle};

/// A message from the agent that is not a response to one of our calls.
#[derive(Debug, Clone, PartialEq)]
pub enum Inbound {
    /// The agent asks us something; answer with [`Peer::respond`] / [`Peer::respond_error`].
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
}

type Waiter = oneshot::Sender<Result<Value, CallError>>;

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
pub struct Peer {
    core: Arc<Core>,
    outbound: mpsc::Sender<Value>,
    handle: Arc<TransportHandle>,
}

impl Peer {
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
        let rx = self.send_request(method, params).await?;
        rx.await.unwrap_or(Err(CallError::Closed))
    }

    /// Sends a request without waiting; the receiver resolves with its response. Lets an
    /// actor keep serving the agent's requests while a long call (`session/prompt`) runs.
    pub async fn request_deferred(
        &self,
        method: &str,
        params: Value,
    ) -> Result<oneshot::Receiver<Result<Value, CallError>>, CallError> {
        self.send_request(method, params).await
    }

    /// Sends a notification. `Value::Null` params are omitted.
    pub async fn notify(&self, method: &str, params: Value) -> Result<(), CallError> {
        self.write(message(None, method, params)).await
    }

    /// Answers an agent request.
    pub async fn respond(&self, id: Value, result: Value) -> Result<(), CallError> {
        self.write(json!({"jsonrpc": "2.0", "id": id, "result": result}))
            .await
    }

    pub async fn respond_error(&self, id: Value, code: i64, text: &str) -> Result<(), CallError> {
        self.write(json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": text}}))
            .await
    }

    /// Whatever the process said on stderr lately.
    pub fn diagnostics(&self) -> Option<String> {
        self.handle.diagnostics()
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
    ) -> Result<oneshot::Receiver<Result<Value, CallError>>, CallError> {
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
        if self.write(message(Some(id), method, params)).await.is_err() {
            self.core.state.lock().expect("state").pending.remove(&id);
            return Err(CallError::Closed);
        }
        Ok(rx)
    }
}

fn message(id: Option<u64>, method: &str, params: Value) -> Value {
    let mut frame = Map::new();
    frame.insert("jsonrpc".into(), json!("2.0"));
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

#[cfg(test)]
mod tests {
    use super::*;

    /// A peer wired to channels the test plays the agent on.
    fn pair() -> (
        Peer,
        mpsc::Receiver<Inbound>,
        mpsc::Receiver<Value>,
        mpsc::Sender<Value>,
    ) {
        let (out_tx, out_rx) = mpsc::channel(16);
        let (in_tx, in_rx) = mpsc::channel(16);
        let (peer, inbound) = Peer::start(Transport::new(out_tx, in_rx, Box::new(())));
        (peer, inbound, out_rx, in_tx)
    }

    #[tokio::test]
    async fn requests_carry_the_version_member_and_resolve_on_their_response() {
        let (peer, _inbound, mut written, agent) = pair();
        let call = tokio::spawn({
            let peer = peer.clone();
            async move {
                peer.request("initialize", json!({"protocolVersion": 2}))
                    .await
            }
        });
        let frame = written.recv().await.unwrap();
        assert_eq!(
            frame,
            json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": 2}})
        );
        agent
            .send(json!({"jsonrpc": "2.0", "id": 1, "result": {"ok": true}}))
            .await
            .unwrap();
        assert_eq!(call.await.unwrap().unwrap(), json!({"ok": true}));
    }

    #[tokio::test]
    async fn error_responses_surface_code_and_message() {
        let (peer, _inbound, mut written, agent) = pair();
        let call = tokio::spawn({
            let peer = peer.clone();
            async move { peer.request("session/new", Value::Null).await }
        });
        let frame = written.recv().await.unwrap();
        assert!(frame.get("params").is_none());
        agent
            .send(json!({"jsonrpc": "2.0", "id": 1, "error": {"code": -32000, "message": "Authentication required"}}))
            .await
            .unwrap();
        let Err(CallError::Rpc(error)) = call.await.unwrap() else {
            panic!("expected an rpc error");
        };
        assert_eq!(
            (error.code, error.message.as_str()),
            (-32000, "Authentication required")
        );
    }

    #[tokio::test]
    async fn agent_requests_and_notifications_come_out_of_the_inbound_stream() {
        let (peer, mut inbound, mut written, agent) = pair();
        agent
            .send(json!({"jsonrpc": "2.0", "method": "session/update", "params": {"x": 1}}))
            .await
            .unwrap();
        agent
            .send(json!({"jsonrpc": "2.0", "id": "perm-1", "method": "session/request_permission", "params": {}}))
            .await
            .unwrap();
        assert_eq!(
            inbound.recv().await.unwrap(),
            Inbound::Notification {
                method: "session/update".into(),
                params: json!({"x": 1})
            }
        );
        let Inbound::Request { id, .. } = inbound.recv().await.unwrap() else {
            panic!("expected a request");
        };
        peer.respond(id, json!({"outcome": {"outcome": "cancelled"}}))
            .await
            .unwrap();
        assert_eq!(
            written.recv().await.unwrap(),
            json!({"jsonrpc": "2.0", "id": "perm-1", "result": {"outcome": {"outcome": "cancelled"}}})
        );
    }

    #[tokio::test]
    async fn closing_the_connection_fails_waiting_calls() {
        let (peer, _inbound, mut written, agent) = pair();
        let call = tokio::spawn({
            let peer = peer.clone();
            async move { peer.request("session/prompt", json!({})).await }
        });
        written.recv().await.unwrap();
        drop(agent);
        assert_eq!(call.await.unwrap(), Err(CallError::Closed));
        assert_eq!(peer.request("x", Value::Null).await, Err(CallError::Closed));
    }
}
