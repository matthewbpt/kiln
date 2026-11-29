//! One RPC WebSocket connection: Effect RPC framing, per-stream ack credit, interrupts, ping/pong,
//! the 20 s heartbeat and `frameParts` splitting. See `docs/reference/protocol.md` §2.

use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::ws::{CloseFrame, Message, WebSocket};
use futures::stream::BoxStream;
use futures::{SinkExt, StreamExt};
use serde_json::Value;
use t3_protocol::auth::EnvironmentAuthorizationError;
use t3_protocol::rpc::{
    ClientMessage, Exit, FRAME_PART_BYTES, Request, RequestId, ServerMessage, decode_client_frame,
    encode_frame, split_frame, unknown_request_tag,
};
use tokio::sync::{Notify, Semaphore, mpsc};
use tokio::task::AbortHandle;

use crate::auth::Session;
use crate::rpc::{Invocation, Registry, RpcContext, RpcResult};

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

struct InFlight {
    abort: AbortHandle,
    /// Ack credit, for streams.
    credit: Option<Arc<Semaphore>>,
    fiber_id: i64,
}

type InFlightMap = Arc<Mutex<HashMap<RequestId, InFlight>>>;

static NEXT_FIBER_ID: AtomicI64 = AtomicI64::new(1);

/// Serves RPC on `socket` until it closes or the session expires.
pub(crate) async fn run(
    socket: WebSocket,
    registry: Arc<Registry>,
    session: Arc<Session>,
    options: SessionOptions,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) {
    let (sink, mut incoming) = socket.split();
    let (out, out_rx) = mpsc::channel::<Outgoing>(64);
    let writer = tokio::spawn(write_loop(sink, out_rx, options.clone()));
    let in_flight: InFlightMap = Arc::default();
    let finished = Arc::new(Notify::new());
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
                let _ = out.send(Outgoing::Close(1008, "session expired")).await;
                break;
            }
            () = finished.notified(), if ended => continue,
            () = async { let _ = shutdown.wait_for(|stopping| *stopping).await; } => {
                let _ = out.send(Outgoing::Close(1001, "server shutting down")).await;
                break;
            }
        };
        let text = match frame {
            None | Some(Ok(Message::Close(_))) => break,
            Some(Ok(Message::Text(text))) => text.to_string(),
            Some(Ok(Message::Binary(bytes))) => String::from_utf8_lossy(&bytes).into_owned(),
            Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
            Some(Err(error)) => {
                tracing::debug!(%error, "rpc socket read failed");
                let _ = out.send(Outgoing::Close(1009, "message too large")).await;
                break;
            }
        };
        let messages = match decode_client_frame(&text) {
            Ok(messages) => messages,
            Err(error) => {
                send(
                    &out,
                    ServerMessage::Defect {
                        defect: error.defect(),
                    },
                )
                .await;
                continue;
            }
        };
        for message in messages {
            match message {
                ClientMessage::Request(request) if !ended => {
                    start_request(request, &registry, &session, &in_flight, &out, &finished).await;
                }
                ClientMessage::Request(_) => {}
                ClientMessage::Ack { request_id } => {
                    if let Some(credit) = in_flight
                        .lock()
                        .unwrap()
                        .get(&request_id)
                        .and_then(|f| f.credit.clone())
                    {
                        credit.add_permits(1);
                    }
                }
                ClientMessage::Interrupt { request_id } => {
                    let running = in_flight.lock().unwrap().remove(&request_id);
                    let fiber_id = running.map(|running| {
                        running.abort.abort();
                        running.fiber_id
                    });
                    send(
                        &out,
                        ServerMessage::Exit {
                            request_id,
                            exit: Exit::interrupt(fiber_id),
                        },
                    )
                    .await;
                }
                ClientMessage::Ping => send(&out, ServerMessage::Pong).await,
                ClientMessage::Eof => ended = true,
            }
        }
    }

    for (_, running) in in_flight.lock().unwrap().drain() {
        running.abort.abort();
    }
    drop(out);
    if tokio::time::timeout(Duration::from_secs(1), writer)
        .await
        .is_err()
    {
        tracing::debug!("rpc writer did not finish in time");
    }
}

async fn start_request(
    request: Request,
    registry: &Registry,
    session: &Arc<Session>,
    in_flight: &InFlightMap,
    out: &mpsc::Sender<Outgoing>,
    finished: &Arc<Notify>,
) {
    let id = request.id;
    if in_flight.lock().unwrap().contains_key(&id) {
        // Effect drops a request whose id is already in flight.
        return;
    }
    let reject = |exit| ServerMessage::Exit {
        request_id: id.clone(),
        exit,
    };
    let Some(method) = registry.get(&request.tag) else {
        send(out, reject(Exit::die(unknown_request_tag(&request.tag)))).await;
        return;
    };
    let prepared = match (method.prepare)(request.payload) {
        Ok(prepared) => prepared,
        Err(reason) => {
            send(out, reject(Exit::die(Value::String(reason)))).await;
            return;
        }
    };
    if !session.has_scope(method.scope) {
        let error = EnvironmentAuthorizationError::missing(method.scope);
        send(
            out,
            reject(Exit::fail(serde_json::to_value(error).unwrap())),
        )
        .await;
        return;
    }

    let invocation = prepared(RpcContext {
        session: session.clone(),
    });
    let credit = matches!(invocation, Invocation::Stream(_))
        .then(|| Arc::new(Semaphore::new(STREAM_CREDIT)));
    let fiber_id = NEXT_FIBER_ID.fetch_add(1, Ordering::Relaxed);

    // Hold the map while spawning so the task cannot finish before it is registered.
    let mut map = in_flight.lock().unwrap();
    let task = {
        let id = id.clone();
        let credit = credit.clone();
        let out = out.clone();
        let in_flight = in_flight.clone();
        let finished = finished.clone();
        tokio::spawn(async move {
            let exit = match invocation {
                Invocation::Unary(future) => match future.await {
                    Ok(value) => Exit::success(value),
                    Err(error) => error.into_exit(),
                },
                Invocation::Stream(stream) => {
                    pump(stream, credit.expect("streams have credit"), &out, &id).await
                }
            };
            // An interrupted request was already answered.
            let still_running = in_flight.lock().unwrap().remove(&id).is_some();
            if still_running {
                send(
                    &out,
                    ServerMessage::Exit {
                        request_id: id,
                        exit,
                    },
                )
                .await;
            }
            finished.notify_one();
        })
    };
    map.insert(
        id,
        InFlight {
            abort: task.abort_handle(),
            credit,
            fiber_id,
        },
    );
}

/// Sends a stream's items as `Chunk`s, holding back while [`STREAM_CREDIT`] chunks are un-acked.
async fn pump(
    stream: BoxStream<'static, RpcResult<Value>>,
    credit: Arc<Semaphore>,
    out: &mpsc::Sender<Outgoing>,
    request_id: &RequestId,
) -> Exit {
    let mut batches = stream.ready_chunks(MAX_CHUNK_ITEMS);
    loop {
        match credit.acquire().await {
            Ok(permit) => permit.forget(),
            Err(_) => return Exit::interrupt(None),
        }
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
            send(
                out,
                ServerMessage::Chunk {
                    request_id: request_id.clone(),
                    values,
                },
            )
            .await;
        }
        if let Some(exit) = failure {
            return exit;
        }
    }
}

async fn send(out: &mpsc::Sender<Outgoing>, message: ServerMessage) {
    // The socket is gone when this fails; the read loop is about to stop.
    let _ = out.send(Outgoing::Message(message)).await;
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
