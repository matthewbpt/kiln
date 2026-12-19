//! One RPC connection with per-stream ack credit and interrupts. WebSocket connections also handle
//! Effect RPC framing, ping/pong, the heartbeat and `frameParts` splitting. See `fa800c2:docs/reference/protocol.md` §2.

use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::ws::{CloseFrame, Message, WebSocket};
use futures::stream::BoxStream;
use futures::{SinkExt, StreamExt};
use kiln_protocol::auth::EnvironmentAuthorizationError;
use kiln_protocol::rpc::{
    ClientMessage, EmbeddedMessage, Exit, FRAME_PART_BYTES, Request, RequestId, ServerMessage,
    StreamItem, decode_client_frame, encode_frame, split_frame, unknown_request_tag,
};
use serde_json::Value;
use tokio::sync::{Notify, Semaphore, mpsc};
use tokio::task::AbortHandle;

use crate::auth::Session;
use crate::rpc::{Invocation, Registry, RpcContext, RpcResult, StreamEncoding, encode};

/// Un-acked chunks a stream may have in flight (T3's output window, `OutputProtocol.ts`).
pub const STREAM_CREDIT: usize = 8;
/// Frames larger than this close the socket with 1009.
pub const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;
/// Items that are ready together are sent in one `Chunk`, up to this many.
const MAX_CHUNK_ITEMS: usize = 64;

#[derive(Debug, Clone)]
pub(crate) struct SessionOptions {
    /// The client asked for large frames to be split (`frameParts`).
    pub frame_parts: bool,
    /// Interval of the unsolicited `Pong` heartbeat.
    pub heartbeat: Duration,
}

enum Outgoing {
    Message(ServerMessage),
    Close(u16, &'static str),
}

#[derive(Clone)]
enum Output {
    Socket(mpsc::Sender<Outgoing>),
    Embedded(mpsc::Sender<EmbeddedMessage>),
}

impl Output {
    async fn message(&self, message: ServerMessage) {
        match self {
            Self::Socket(out) => {
                let _ = out.send(Outgoing::Message(message)).await;
            }
            Self::Embedded(out) => {
                let _ = out.send(EmbeddedMessage::Message(message)).await;
            }
        }
    }

    async fn close(&self, code: u16, reason: &'static str) {
        if let Self::Socket(out) = self {
            let _ = out.send(Outgoing::Close(code, reason)).await;
        }
    }

    async fn chunk(&self, request_id: RequestId, values: Vec<StreamItem>) -> RpcResult<()> {
        match self {
            Self::Socket(_) => {
                let values = values
                    .into_iter()
                    .map(|item| match item {
                        StreamItem::Value(value) => Ok(value),
                        StreamItem::Shell(item) => encode(item.as_ref()),
                        StreamItem::Thread(item) => encode(item.as_ref()),
                    })
                    .collect::<RpcResult<Vec<_>>>()?;
                self.message(ServerMessage::Chunk { request_id, values })
                    .await;
            }
            Self::Embedded(out) => {
                let _ = out
                    .send(EmbeddedMessage::Chunk { request_id, values })
                    .await;
            }
        }
        Ok(())
    }
}

/// How a request is answered (`effect@4.1.6 src/rpc/RpcServer.ts` `handleRequest`).
#[derive(Debug, Clone, Copy, PartialEq)]
enum Reply {
    /// Chunks and a final `Exit`.
    Normal,
    /// `discard: true`: one `Exit Success(null)` once the handler starts, then nothing.
    Discard,
    /// `isNotification: true`: nothing, ever.
    Notification,
}

struct InFlight {
    abort: AbortHandle,
    reply: Reply,
    /// Ack credit, for streams.
    credit: Option<Arc<Semaphore>>,
    fiber_id: i64,
}

type InFlightMap = Arc<Mutex<HashMap<RequestId, InFlight>>>;

static NEXT_FIBER_ID: AtomicI64 = AtomicI64::new(1);
static NEXT_CONNECTION_ID: AtomicU64 = AtomicU64::new(1);

/// Serves RPC on `socket` until it closes or the session expires.
pub(crate) async fn run(
    socket: WebSocket,
    registry: Arc<Registry>,
    session: Arc<Session>,
    options: SessionOptions,
    shutdown: tokio::sync::watch::Receiver<bool>,
    revoked: tokio::sync::broadcast::Receiver<String>,
) {
    let (sink, incoming) = socket.split();
    let (out, out_rx) = mpsc::channel(64);
    let writer = tokio::spawn(write_loop(sink, out_rx, options));
    let incoming = incoming.map(|frame| match frame {
        Ok(Message::Text(text)) => Input::Text(text.to_string()),
        Ok(Message::Binary(bytes)) => Input::Text(String::from_utf8_lossy(&bytes).into_owned()),
        Ok(Message::Ping(_) | Message::Pong(_)) => Input::Ignore,
        Ok(Message::Close(_)) => Input::Close,
        Err(error) => {
            tracing::debug!(%error, "rpc socket read failed");
            if is_capacity_error(&error) {
                Input::TooLarge
            } else {
                Input::Close
            }
        }
    });
    run_session(
        incoming,
        registry,
        session,
        Output::Socket(out),
        shutdown,
        revoked,
    )
    .await;
    if tokio::time::timeout(Duration::from_secs(1), writer)
        .await
        .is_err()
    {
        tracing::debug!("rpc writer did not finish in time");
    }
}

enum Input {
    Text(String),
    Embedded(ClientMessage),
    Ignore,
    TooLarge,
    Close,
}

pub(crate) async fn run_embedded(
    mut incoming: mpsc::UnboundedReceiver<ClientMessage>,
    outgoing: mpsc::Sender<EmbeddedMessage>,
    registry: Arc<Registry>,
    session: Arc<Session>,
    shutdown: tokio::sync::watch::Receiver<bool>,
    revoked: tokio::sync::broadcast::Receiver<String>,
) {
    let incoming = futures::stream::poll_fn(|cx| incoming.poll_recv(cx)).map(Input::Embedded);
    run_session(
        incoming,
        registry,
        session,
        Output::Embedded(outgoing),
        shutdown,
        revoked,
    )
    .await;
}

async fn run_session(
    incoming: impl futures::Stream<Item = Input>,
    registry: Arc<Registry>,
    session: Arc<Session>,
    out: Output,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
    mut revoked: tokio::sync::broadcast::Receiver<String>,
) {
    tokio::pin!(incoming);
    let in_flight: InFlightMap = Arc::default();
    let finished = Arc::new(Notify::new());
    let connection_id = NEXT_CONNECTION_ID.fetch_add(1, Ordering::Relaxed);
    let mut ended = false;

    let expires_in = (session.expires_at - chrono::Utc::now())
        .to_std()
        .unwrap_or_default();
    let expiry = tokio::time::sleep(expires_in);
    tokio::pin!(expiry);

    loop {
        if ended && in_flight.lock().unwrap().is_empty() {
            break;
        }
        let frame = tokio::select! {
            frame = incoming.next() => frame,
            () = &mut expiry => {
                out.close(1008, "session expired").await;
                break;
            }
            () = finished.notified(), if ended => continue,
            () = async {
                loop {
                    match revoked.recv().await {
                        Ok(id) if id == session.id => break,
                        Ok(_) => {}
                        // Missed news: it may have been this session's. Closing is safe, the
                        // client reconnects and a revoked session is refused then.
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => break,
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                            std::future::pending::<()>().await;
                        }
                    }
                }
            } => {
                out.close(1008, "session revoked").await;
                break;
            }
            () = async { let _ = shutdown.wait_for(|stopping| *stopping).await; } => {
                out.close(1001, "server shutting down").await;
                break;
            }
        };
        let messages = match frame {
            None | Some(Input::Close) => break,
            Some(Input::Ignore) => continue,
            Some(Input::TooLarge) => {
                out.close(1009, "message too large").await;
                break;
            }
            Some(Input::Embedded(message)) => vec![message],
            Some(Input::Text(text)) => match decode_client_frame(&text) {
                Ok(messages) => messages,
                Err(error) => {
                    out.message(ServerMessage::Defect {
                        defect: error.defect(),
                    })
                    .await;
                    continue;
                }
            },
        };
        for message in messages {
            match message {
                ClientMessage::Request(request) if !ended => {
                    start_request(
                        request,
                        &registry,
                        &session,
                        connection_id,
                        &in_flight,
                        &out,
                        &finished,
                    )
                    .await;
                }
                ClientMessage::Request(_) => {}
                ClientMessage::Ack { request_id } => {
                    if let Some(credit) = in_flight
                        .lock()
                        .unwrap()
                        .get(&request_id)
                        .and_then(|f| f.credit.clone())
                    {
                        // Ignore acks for chunks that were never sent.
                        if credit.available_permits() < STREAM_CREDIT {
                            credit.add_permits(1);
                        }
                    }
                }
                ClientMessage::Interrupt { request_id } => {
                    let running = in_flight.lock().unwrap().remove(&request_id);
                    if let Some(running) = &running {
                        running.abort.abort();
                        if running.reply != Reply::Normal {
                            continue;
                        }
                    }
                    let fiber_id = running.map(|running| running.fiber_id);
                    out.message(ServerMessage::Exit {
                        request_id,
                        exit: Exit::interrupt(fiber_id),
                    })
                    .await;
                }
                ClientMessage::Ping => out.message(ServerMessage::Pong).await,
                ClientMessage::Eof => ended = true,
            }
        }
    }

    for (_, running) in in_flight.lock().unwrap().drain() {
        running.abort.abort();
    }
}

async fn start_request(
    request: Request,
    registry: &Registry,
    session: &Arc<Session>,
    connection_id: u64,
    in_flight: &InFlightMap,
    out: &Output,
    finished: &Arc<Notify>,
) {
    let id = request.id;
    if in_flight.lock().unwrap().contains_key(&id) {
        // Effect drops a request whose id is already in flight.
        return;
    }
    let reply = if request.is_notification == Some(true) {
        Reply::Notification
    } else if request.discard == Some(true) {
        Reply::Discard
    } else {
        Reply::Normal
    };
    let reject = |exit| {
        (reply != Reply::Notification).then(|| ServerMessage::Exit {
            request_id: id.clone(),
            exit,
        })
    };
    let Some(method) = registry.get(&request.tag) else {
        send_some(out, reject(Exit::die(unknown_request_tag(&request.tag)))).await;
        return;
    };
    let prepared = match (method.prepare)(request.payload) {
        Ok(prepared) => prepared,
        Err(reason) => {
            send_some(out, reject(Exit::die(Value::String(reason)))).await;
            return;
        }
    };
    if !session.has_scope(method.scope) {
        let error = EnvironmentAuthorizationError::missing(method.scope);
        send_some(
            out,
            reject(Exit::fail(serde_json::to_value(error).unwrap())),
        )
        .await;
        return;
    }

    let invocation = prepared(
        RpcContext {
            session: session.clone(),
            connection_id,
        },
        match out {
            Output::Socket(_) => StreamEncoding::Json,
            Output::Embedded(_) => StreamEncoding::Embedded,
        },
    );
    let credit = matches!(invocation, Invocation::Stream(_))
        .then(|| Arc::new(Semaphore::new(STREAM_CREDIT)));
    let fiber_id = NEXT_FIBER_ID.fetch_add(1, Ordering::Relaxed);

    if reply == Reply::Discard {
        out.message(ServerMessage::Exit {
            request_id: id.clone(),
            exit: Exit::success(Value::Null),
        })
        .await;
    }

    // Hold the map while spawning so the task cannot finish before it is registered.
    let mut map = in_flight.lock().unwrap();
    let task = {
        let id = id.clone();
        let credit = credit.clone();
        let out = out.clone();
        let in_flight = in_flight.clone();
        let finished = finished.clone();
        tokio::spawn(async move {
            let exit = match (invocation, reply) {
                (Invocation::Unary(future), _) => match future.await {
                    Ok(value) => Exit::success(value),
                    Err(error) => error.into_exit(),
                },
                (Invocation::Stream(stream), Reply::Normal) => {
                    pump(stream, credit.expect("streams have credit"), &out, &id).await
                }
                // Silent streams run to completion without sending anything.
                (Invocation::Stream(stream), _) => {
                    stream.for_each(|_| async {}).await;
                    Exit::success(Value::Null)
                }
            };
            // An interrupted request was already answered; silent ones never are.
            let still_running = in_flight.lock().unwrap().remove(&id).is_some();
            if still_running && reply == Reply::Normal {
                out.message(ServerMessage::Exit {
                    request_id: id,
                    exit,
                })
                .await;
            }
            finished.notify_one();
        })
    };
    map.insert(
        id,
        InFlight {
            abort: task.abort_handle(),
            reply,
            credit,
            fiber_id,
        },
    );
}

/// Sends a stream's items as `Chunk`s, holding back while [`STREAM_CREDIT`] chunks are un-acked.
async fn pump(
    stream: BoxStream<'static, RpcResult<StreamItem>>,
    credit: Arc<Semaphore>,
    out: &Output,
    request_id: &RequestId,
) -> Exit {
    let mut batches = stream.ready_chunks(MAX_CHUNK_ITEMS);
    loop {
        let Some(batch) = batches.next().await else {
            return Exit::success(Value::Null);
        };
        let mut values = Vec::with_capacity(batch.len());
        let mut failure = None;
        for item in batch {
            match item {
                Ok(value) => values.push(value),
                Err(error) => {
                    failure = Some(error.into_exit());
                    break;
                }
            }
        }
        if !values.is_empty() {
            match credit.acquire().await {
                Ok(permit) => permit.forget(),
                Err(_) => return Exit::interrupt(None),
            }
            if let Err(error) = out.chunk(request_id.clone(), values).await {
                return error.into_exit();
            }
        }
        if let Some(exit) = failure {
            return exit;
        }
    }
}

/// tungstenite's `Error::Capacity` (frame over [`MAX_FRAME_BYTES`]), which axum does not expose
/// as a type.
fn is_capacity_error(error: &axum::Error) -> bool {
    let text = error.to_string();
    text.contains("Space limit exceeded") || text.contains("too long")
}

async fn send_some(out: &Output, message: Option<ServerMessage>) {
    if let Some(message) = message {
        out.message(message).await;
    }
}

async fn write_loop(
    mut sink: futures::stream::SplitSink<WebSocket, Message>,
    mut rx: mpsc::Receiver<Outgoing>,
    options: SessionOptions,
) {
    let start = tokio::time::Instant::now() + options.heartbeat;
    let mut heartbeat = tokio::time::interval_at(start, options.heartbeat);
    loop {
        let outgoing = tokio::select! {
            outgoing = rx.recv() => match outgoing {
                Some(outgoing) => outgoing,
                None => break,
            },
            _ = heartbeat.tick() => Outgoing::Message(ServerMessage::Pong),
        };
        match outgoing {
            Outgoing::Message(message) => {
                let frame = encode_frame(&message);
                let parts = if options.frame_parts {
                    split_frame(&frame, FRAME_PART_BYTES)
                } else {
                    vec![frame]
                };
                for part in parts {
                    if sink.send(Message::text(part)).await.is_err() {
                        return;
                    }
                }
            }
            Outgoing::Close(code, reason) => {
                let _ = sink
                    .send(Message::Close(Some(CloseFrame {
                        code,
                        reason: reason.into(),
                    })))
                    .await;
                break;
            }
        }
    }
    let _ = sink.close().await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use kiln_protocol::orchestration::ShellStreamItem;
    use serde_json::json;

    #[tokio::test]
    async fn typed_shell_item_is_encoded_as_a_socket_chunk() {
        let (sender, mut receiver) = mpsc::channel(1);
        let exit = pump(
            futures::stream::iter([Ok(StreamItem::Shell(Box::new(
                ShellStreamItem::Synchronized,
            )))])
            .boxed(),
            Arc::new(Semaphore::new(STREAM_CREDIT)),
            &Output::Socket(sender),
            &1_u64.into(),
        )
        .await;

        assert_eq!(exit, Exit::success(Value::Null));
        let Some(Outgoing::Message(message)) = receiver.try_recv().ok() else {
            panic!("expected a socket message");
        };
        assert_eq!(
            serde_json::to_value(message).unwrap(),
            json!({"_tag": "Chunk", "requestId": 1, "values": [{"kind": "synchronized"}]}),
        );
    }
}
