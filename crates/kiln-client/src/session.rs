//! One RPC session over WebSocket or in-process channels: request ids, unary calls, streams with `Ack` per
//! consumed chunk, interrupts, keepalive and frame-part reassembly (`docs/reference/protocol.md`
//! §2). Knows nothing about HTTP, auth or what the methods mean.
//!
//! The socket is abstracted as a pair of channels of text frames ([`SocketIo`]) so the session is
//! testable against a scripted peer; [`crate::ws`] adapts a real WebSocket to it.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use kiln_protocol::rpc::{
    Cause, ClientMessage, EmbeddedMessage, Exit, FramePartJoiner, Request, RequestId,
    ServerMessage, StreamItem, encode_frame,
};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::Instant;

/// How the client keeps a socket alive (`packages/client-runtime/src/rpc/protocol.ts`, mobile's
/// `pingInterval`).
#[derive(Debug, Clone, Copy)]
pub struct SessionConfig {
    pub ping_interval: Duration,
    /// Drop the socket after this long without any frame.
    pub ping_timeout: Duration,
}

impl Default for SessionConfig {
    fn default() -> Self {
        SessionConfig {
            ping_interval: Duration::from_secs(10),
            ping_timeout: Duration::from_secs(15),
        }
    }
}

/// The two halves of a socket as text frames. A closed `incoming` means the socket closed.
pub struct SocketIo {
    pub incoming: mpsc::Receiver<String>,
    pub outgoing: mpsc::Sender<String>,
}

enum Transport {
    Socket(SocketIo),
    Embedded {
        incoming: mpsc::Receiver<EmbeddedMessage>,
        outgoing: mpsc::UnboundedSender<ClientMessage>,
    },
}

enum Sender {
    Socket(mpsc::Sender<String>),
    Embedded(mpsc::UnboundedSender<ClientMessage>),
}

impl Sender {
    async fn send(&self, message: ClientMessage) -> Result<(), ()> {
        match self {
            Self::Socket(sender) => sender.send(encode_frame(&message)).await.map_err(|_| ()),
            Self::Embedded(sender) => sender.send(message).map_err(|_| ()),
        }
    }
}

/// Why a session ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionClosed {
    /// The peer closed the socket.
    Remote,
    /// No frame for `ping_timeout`.
    Timeout,
    /// The server sent a connection-level `Defect`.
    Defect(String),
    /// A frame could not be sent or decoded.
    Protocol(String),
    /// [`RpcSession::close`] or every handle was dropped.
    Local,
}

impl std::fmt::Display for SessionClosed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SessionClosed::Remote => f.write_str("socket closed by the server"),
            SessionClosed::Timeout => f.write_str("no frames received before the ping timeout"),
            SessionClosed::Defect(defect) => write!(f, "server defect: {defect}"),
            SessionClosed::Protocol(message) => write!(f, "protocol error: {message}"),
            SessionClosed::Local => f.write_str("session closed locally"),
        }
    }
}

/// How one request failed.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum RpcError {
    /// A typed error from the method's error schema, with its `_tag`.
    #[error("rpc failed: {0}")]
    Fail(Value),
    /// A defect: unknown method, payload that did not decode, handler bug.
    #[error("rpc defect: {0}")]
    Die(Value),
    /// The request was interrupted.
    #[error("rpc interrupted")]
    Interrupted,
    /// The socket went away before the request finished.
    #[error("disconnected: {0}")]
    Disconnected(SessionClosed),
}

/// What a request's `Exit` or chunks decoded to.
enum StreamEvent {
    Chunk(Vec<StreamItem>),
    End(Result<(), RpcError>),
}

enum Pending {
    Unary(oneshot::Sender<Result<Value, RpcError>>),
    Stream(mpsc::UnboundedSender<StreamEvent>, ItemType),
}

/// What a stream's items are decoded as when they arrive. Decoding large ones as a [`Value`] first
/// would take about twice as long.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ItemType {
    Value,
    Shell,
    Thread,
}

enum Command {
    Start {
        id: u64,
        tag: String,
        payload: Value,
        pending: Pending,
    },
    Ack(u64),
    /// Forget the request and tell the server.
    Interrupt(u64),
    Close,
}

struct Shared {
    next_id: AtomicU64,
    commands: mpsc::UnboundedSender<Command>,
    closed: watch::Receiver<Option<SessionClosed>>,
}

/// A handle to a running session. Cheap to clone; the socket closes when every handle (and every
/// open [`RpcStream`]) is gone.
#[derive(Clone)]
pub struct RpcSession {
    shared: Arc<Shared>,
}

impl RpcSession {
    /// Starts the session task on `io`.
    pub fn start(io: SocketIo, config: SessionConfig) -> RpcSession {
        Self::start_transport(Transport::Socket(io), config)
    }

    /// Starts a session on in-process channels. Requests are queued without waiting so the
    /// session can keep draining the bounded reply channel while the server sends replies.
    pub fn start_embedded(
        incoming: mpsc::Receiver<EmbeddedMessage>,
        outgoing: mpsc::UnboundedSender<ClientMessage>,
    ) -> Self {
        Self::start_transport(
            Transport::Embedded { incoming, outgoing },
            SessionConfig::default(),
        )
    }

    fn start_transport(io: Transport, config: SessionConfig) -> Self {
        let (commands, command_rx) = mpsc::unbounded_channel();
        let (closed_tx, closed) = watch::channel(None);
        tokio::spawn(run(io, config, command_rx, closed_tx));
        RpcSession {
            shared: Arc::new(Shared {
                next_id: AtomicU64::new(0),
                commands,
                closed,
            }),
        }
    }

    /// A unary call. Dropping the future before it resolves interrupts the request.
    pub async fn call(&self, tag: &str, payload: Value) -> Result<Value, RpcError> {
        let id = self.shared.next_id.fetch_add(1, Ordering::Relaxed);
        let (reply, response) = oneshot::channel();
        let mut guard = InterruptOnDrop {
            commands: self.shared.commands.clone(),
            id,
            armed: true,
        };
        let sent = self.shared.commands.send(Command::Start {
            id,
            tag: tag.to_owned(),
            payload,
            pending: Pending::Unary(reply),
        });
        if sent.is_err() {
            guard.armed = false;
            return Err(self.disconnected());
        }
        let result = response.await;
        guard.armed = false;
        match result {
            Ok(result) => result,
            Err(_) => Err(self.disconnected()),
        }
    }

    /// Starts a stream request. Items are acked as they are pulled with [`RpcStream::next`].
    pub fn stream(&self, tag: &str, payload: Value) -> RpcStream {
        self.typed_stream(tag, payload, ItemType::Value)
    }

    pub(crate) fn typed_stream(&self, tag: &str, payload: Value, items_are: ItemType) -> RpcStream {
        let id = self.shared.next_id.fetch_add(1, Ordering::Relaxed);
        let (items, events) = mpsc::unbounded_channel();
        let sent = self.shared.commands.send(Command::Start {
            id,
            tag: tag.to_owned(),
            payload,
            pending: Pending::Stream(items, items_are),
        });
        RpcStream {
            id,
            events,
            buffered: VecDeque::new(),
            commands: self.shared.commands.clone(),
            session: self.clone(),
            finished: sent.is_err(),
        }
    }

    /// Resolves when the session ends.
    pub async fn closed(&self) -> SessionClosed {
        let mut closed = self.shared.closed.clone();
        match closed.wait_for(Option::is_some).await {
            Ok(reason) => reason.clone().unwrap_or(SessionClosed::Local),
            Err(_) => SessionClosed::Local,
        }
    }

    /// Why the session ended, if it has.
    pub fn close_reason(&self) -> Option<SessionClosed> {
        self.shared.closed.borrow().clone()
    }

    pub fn is_closed(&self) -> bool {
        self.close_reason().is_some()
    }

    /// Closes the socket; in-flight requests fail with `Disconnected(Local)`.
    pub fn close(&self) {
        let _ = self.shared.commands.send(Command::Close);
    }

    fn disconnected(&self) -> RpcError {
        RpcError::Disconnected(self.close_reason().unwrap_or(SessionClosed::Local))
    }
}

struct InterruptOnDrop {
    commands: mpsc::UnboundedSender<Command>,
    id: u64,
    armed: bool,
}

impl Drop for InterruptOnDrop {
    fn drop(&mut self) {
        if self.armed {
            let _ = self.commands.send(Command::Interrupt(self.id));
        }
    }
}

/// The items of a stream request. Dropping it before it ends interrupts the request.
pub struct RpcStream {
    id: u64,
    events: mpsc::UnboundedReceiver<StreamEvent>,
    buffered: VecDeque<StreamItem>,
    commands: mpsc::UnboundedSender<Command>,
    session: RpcSession,
    finished: bool,
}

impl RpcStream {
    /// The next item. `None` when the stream ended cleanly; an `Err` ends it too.
    pub async fn next(&mut self) -> Option<Result<Value, RpcError>> {
        self.next_item().await.map(|item| {
            item.and_then(|item| {
                match item {
                    StreamItem::Value(value) => return Ok(value),
                    StreamItem::Shell(item) => serde_json::to_value(item),
                    StreamItem::Thread(item) => serde_json::to_value(item),
                }
                .map_err(|error| RpcError::Die(Value::String(error.to_string())))
            })
        })
    }

    pub(crate) async fn next_item(&mut self) -> Option<Result<StreamItem, RpcError>> {
        loop {
            if let Some(value) = self.buffered.pop_front() {
                return Some(Ok(value));
            }
            if self.finished {
                return None;
            }
            match self.events.recv().await {
                Some(StreamEvent::Chunk(values)) => {
                    // Consuming a chunk is what releases the server to send the next one.
                    let _ = self.commands.send(Command::Ack(self.id));
                    self.buffered.extend(values);
                }
                Some(StreamEvent::End(Ok(()))) => {
                    self.finished = true;
                    return None;
                }
                Some(StreamEvent::End(Err(error))) => {
                    self.finished = true;
                    return Some(Err(error));
                }
                None => {
                    self.finished = true;
                    return Some(Err(self.session.disconnected()));
                }
            }
        }
    }
}

impl Drop for RpcStream {
    fn drop(&mut self) {
        if !self.finished {
            let _ = self.commands.send(Command::Interrupt(self.id));
        }
    }
}

fn exit_to_result(exit: Exit) -> Result<Value, RpcError> {
    match exit {
        Exit::Success { value } => Ok(value),
        Exit::Failure { cause } => Err(cause_to_error(cause)),
    }
}

fn cause_to_error(cause: Vec<Cause>) -> RpcError {
    // A cause is a list of reasons; report the first typed failure, then defect, else interrupt.
    let mut die = None;
    for reason in cause {
        match reason {
            Cause::Fail { error } => return RpcError::Fail(error),
            Cause::Die { defect } => die = die.or(Some(defect)),
            Cause::Interrupt { .. } => {}
        }
    }
    match die {
        Some(defect) => RpcError::Die(defect),
        None => RpcError::Interrupted,
    }
}

enum Received {
    Frame(String),
    Embedded(EmbeddedMessage),
}

async fn run(
    mut io: Transport,
    config: SessionConfig,
    mut commands: mpsc::UnboundedReceiver<Command>,
    closed: watch::Sender<Option<SessionClosed>>,
) {
    let outgoing = match &io {
        Transport::Socket(io) => Sender::Socket(io.outgoing.clone()),
        Transport::Embedded { outgoing, .. } => Sender::Embedded(outgoing.clone()),
    };
    let socket = matches!(io, Transport::Socket(_));
    let mut pending: HashMap<u64, Pending> = HashMap::new();
    let mut joiner = FramePartJoiner::default();
    let mut last_frame = Instant::now();
    let mut ping =
        tokio::time::interval_at(Instant::now() + config.ping_interval, config.ping_interval);
    ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    let reason = loop {
        let deadline = last_frame + config.ping_timeout;
        tokio::select! {
            received = async {
                match &mut io {
                    Transport::Socket(io) => io.incoming.recv().await
                        .map(Received::Frame),
                    Transport::Embedded { incoming, .. } => incoming.recv().await
                        .map(Received::Embedded),
                }
            } => {
                let result = match received {
                    None => break SessionClosed::Remote,
                    Some(Received::Frame(frame)) => {
                        // Every frame, split parts included, proves the server is alive.
                        last_frame = Instant::now();
                        let Some(whole) = joiner.push(&frame) else { continue };
                        handle_frame(&whole, &mut pending)
                    }
                    Some(Received::Embedded(EmbeddedMessage::Message(message))) => {
                        handle_message(message, &mut pending)
                    }
                    Some(Received::Embedded(EmbeddedMessage::Chunk { request_id, values })) => {
                        handle_chunk(&pending, &request_id, values);
                        Ok(())
                    }
                };
                if let Err(reason) = result {
                    break reason;
                }
            }
            command = commands.recv() => {
                match command {
                    None | Some(Command::Close) => break SessionClosed::Local,
                    Some(command) => {
                        if let Err(reason) = handle_command(command, &mut pending, &outgoing).await {
                            break reason;
                        }
                    }
                }
            }
            _ = ping.tick(), if socket => {
                if outgoing.send(ClientMessage::Ping).await.is_err() {
                    break SessionClosed::Protocol("socket closed while pinging".into());
                }
            }
            _ = tokio::time::sleep_until(deadline), if socket => break SessionClosed::Timeout,
        }
    };

    // Publish the reason first so failed requests can report it.
    let _ = closed.send(Some(reason.clone()));
    for (_, entry) in pending.drain() {
        let error = RpcError::Disconnected(reason.clone());
        match entry {
            Pending::Unary(reply) => {
                let _ = reply.send(Err(error));
            }
            Pending::Stream(items, _) => {
                let _ = items.send(StreamEvent::End(Err(error)));
            }
        }
    }
}

async fn handle_command(
    command: Command,
    pending: &mut HashMap<u64, Pending>,
    outgoing: &Sender,
) -> Result<(), SessionClosed> {
    let message = match command {
        Command::Start {
            id,
            tag,
            payload,
            pending: entry,
        } => {
            pending.insert(id, entry);
            ClientMessage::Request(Request::new(id, tag, payload))
        }
        Command::Ack(id) => {
            if !pending.contains_key(&id) {
                // The stream already ended; the server ignores acks for finished requests, but
                // there is no reason to send one.
                return Ok(());
            }
            ClientMessage::Ack {
                request_id: id.into(),
            }
        }
        Command::Interrupt(id) => {
            if pending.remove(&id).is_none() {
                return Ok(());
            }
            ClientMessage::Interrupt {
                request_id: id.into(),
            }
        }
        Command::Close => unreachable!("handled by the caller"),
    };
    outgoing
        .send(message)
        .await
        .map_err(|()| SessionClosed::Protocol("connection closed while sending".into()))
}

fn numeric_id(id: &RequestId) -> Option<u64> {
    match id {
        RequestId::Number(number) => number.as_u64(),
        RequestId::String(text) => text.parse().ok(),
    }
}

/// Reads a frame that is one chunk of a typed stream straight into its type. `None` for any other
/// frame, and for one that does not decode: [`handle_frame`] then goes through a [`Value`].
fn typed_chunk(
    frame: &str,
    pending: &HashMap<u64, Pending>,
) -> Option<(RequestId, Vec<StreamItem>)> {
    #[derive(Deserialize)]
    enum Tag {
        Chunk,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Chunk<T> {
        #[serde(rename = "_tag")]
        _tag: Tag,
        request_id: RequestId,
        #[serde(default = "Vec::new")]
        values: Vec<T>,
    }
    fn decode<T: DeserializeOwned>(
        frame: &str,
        item: fn(T) -> StreamItem,
    ) -> Option<(RequestId, Vec<StreamItem>)> {
        let chunk: Chunk<T> = serde_json::from_str(frame).ok()?;
        let values = chunk.values.into_iter().map(item).collect();
        Some((chunk.request_id, values))
    }

    // The request, which says what the items are, comes before them.
    let (head, _) = frame.split_once(r#","values":"#)?;
    let head: Chunk<Value> = serde_json::from_str(&format!("{head}}}")).ok()?;
    match pending.get(&numeric_id(&head.request_id)?)? {
        Pending::Stream(_, ItemType::Shell) => decode(frame, StreamItem::Shell),
        Pending::Stream(_, ItemType::Thread) => decode(frame, StreamItem::Thread),
        Pending::Stream(_, ItemType::Value) | Pending::Unary(_) => None,
    }
}

fn handle_frame(frame: &str, pending: &mut HashMap<u64, Pending>) -> Result<(), SessionClosed> {
    if let Some((request_id, values)) = typed_chunk(frame, pending) {
        handle_chunk(pending, &request_id, values);
        return Ok(());
    }
    let value: Value = serde_json::from_str(frame)
        .map_err(|error| SessionClosed::Protocol(format!("undecodable frame: {error}")))?;
    // A frame is one message or a batch of them.
    let messages = match value {
        Value::Array(items) => items,
        single => vec![single],
    };
    for message in messages {
        let message: ServerMessage = serde_json::from_value(message)
            .map_err(|error| SessionClosed::Protocol(format!("undecodable message: {error}")))?;
        handle_message(message, pending)?;
    }
    Ok(())
}

fn handle_chunk(pending: &HashMap<u64, Pending>, request_id: &RequestId, values: Vec<StreamItem>) {
    if let Some(Pending::Stream(items, _)) = numeric_id(request_id).and_then(|id| pending.get(&id))
    {
        let _ = items.send(StreamEvent::Chunk(values));
    }
}

pub(crate) fn decode_stream_item<T: DeserializeOwned + 'static>(
    item: StreamItem,
) -> Result<T, String> {
    let typed: Box<dyn std::any::Any> = match item {
        StreamItem::Value(value) => {
            return serde_json::from_value(value).map_err(|e| e.to_string());
        }
        StreamItem::Shell(item) => item,
        StreamItem::Thread(item) => item,
    };
    typed
        .downcast::<T>()
        .map(|item| *item)
        .map_err(|_| "unexpected embedded stream item type".into())
}

fn handle_message(
    message: ServerMessage,
    pending: &mut HashMap<u64, Pending>,
) -> Result<(), SessionClosed> {
    match message {
        ServerMessage::Pong => {}
        ServerMessage::Defect { defect } => {
            return Err(SessionClosed::Defect(defect.to_string()));
        }
        ServerMessage::Chunk { request_id, values } => {
            handle_chunk(
                pending,
                &request_id,
                values.into_iter().map(StreamItem::Value).collect(),
            );
        }
        ServerMessage::Exit { request_id, exit } => {
            let Some(id) = numeric_id(&request_id) else {
                return Ok(());
            };
            match pending.remove(&id) {
                Some(Pending::Unary(reply)) => {
                    let _ = reply.send(exit_to_result(exit));
                }
                Some(Pending::Stream(items, _)) => {
                    let end = exit_to_result(exit).map(|_| ());
                    let _ = items.send(StreamEvent::End(end));
                }
                // An interrupted request's `Exit` arrives after we forgot it.
                None => {}
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use kiln_protocol::orchestration::ThreadStreamItem;
    use kiln_protocol::rpc::split_frame;
    use serde_json::json;

    /// A scripted peer: reads what the session sends and writes frames to it.
    struct Peer {
        sent: mpsc::Receiver<String>,
        to_client: mpsc::Sender<String>,
    }

    fn fake_socket() -> (SocketIo, Peer) {
        let (to_client, incoming) = mpsc::channel(64);
        let (outgoing, sent) = mpsc::channel(64);
        (SocketIo { incoming, outgoing }, Peer { sent, to_client })
    }

    impl Peer {
        async fn recv(&mut self) -> Value {
            let frame = tokio::time::timeout(Duration::from_secs(60), self.sent.recv())
                .await
                .expect("the session sent nothing")
                .expect("the session closed the socket");
            serde_json::from_str(&frame).unwrap()
        }

        /// The next frame that is not a keepalive `Ping`.
        async fn recv_non_ping(&mut self) -> Value {
            loop {
                let frame = self.recv().await;
                if frame["_tag"] != "Ping" {
                    return frame;
                }
            }
        }

        async fn send(&self, frame: Value) {
            self.to_client.send(frame.to_string()).await.unwrap();
        }

        async fn send_text(&self, frame: String) {
            self.to_client.send(frame).await.unwrap();
        }
    }

    fn start() -> (RpcSession, Peer) {
        let (io, peer) = fake_socket();
        (RpcSession::start(io, SessionConfig::default()), peer)
    }

    #[tokio::test(start_paused = true)]
    async fn unary_call_sends_a_numbered_request_and_returns_the_exit_value() {
        let (session, mut peer) = start();
        let call = tokio::spawn({
            let session = session.clone();
            async move { session.call("server.probe", json!({})).await }
        });
        let request = peer.recv_non_ping().await;
        assert_eq!(
            request,
            json!({"_tag":"Request","id":0,"tag":"server.probe","payload":{},"headers":[]})
        );
        peer.send(json!({"_tag":"Exit","requestId":0,"exit":{"_tag":"Success","value":{"serverTime":"t"}}}))
            .await;
        assert_eq!(call.await.unwrap().unwrap(), json!({"serverTime":"t"}));
    }

    #[tokio::test(start_paused = true)]
    async fn typed_failures_and_defects_are_distinguished() {
        let (session, mut peer) = start();
        let failing = tokio::spawn({
            let session = session.clone();
            async move { session.call("a", json!({})).await }
        });
        let dying = tokio::spawn({
            let session = session.clone();
            async move { session.call("b", json!({})).await }
        });
        let first = peer.recv_non_ping().await;
        let second = peer.recv_non_ping().await;
        let id_of = |tag: &str| {
            [&first, &second]
                .into_iter()
                .find(|r| r["tag"] == tag)
                .unwrap()["id"]
                .clone()
        };
        peer.send(
            json!({"_tag":"Exit","requestId":id_of("a"),"exit":{"_tag":"Failure","cause":[
            {"_tag":"Fail","error":{"_tag":"EnvironmentAuthorizationError","message":"no"}}]}}),
        )
        .await;
        peer.send(
            json!({"_tag":"Exit","requestId":id_of("b"),"exit":{"_tag":"Failure","cause":[
            {"_tag":"Die","defect":"Unknown request tag: b"}]}}),
        )
        .await;
        assert_eq!(
            failing.await.unwrap(),
            Err(RpcError::Fail(
                json!({"_tag":"EnvironmentAuthorizationError","message":"no"})
            ))
        );
        assert_eq!(
            dying.await.unwrap(),
            Err(RpcError::Die(json!("Unknown request tag: b")))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_stream_acks_each_chunk_as_it_is_consumed() {
        let (session, mut peer) = start();
        let mut stream = session.stream("orchestration.subscribeShell", json!({}));
        let request = peer.recv_non_ping().await;
        assert_eq!(request["tag"], "orchestration.subscribeShell");

        // Two chunks, the first with two values.
        peer.send(json!({"_tag":"Chunk","requestId":0,"values":[1, 2]}))
            .await;
        peer.send(json!({"_tag":"Chunk","requestId":0,"values":[3]}))
            .await;
        assert_eq!(stream.next().await.unwrap().unwrap(), json!(1));
        assert_eq!(
            peer.recv_non_ping().await,
            json!({"_tag":"Ack","requestId":0})
        );
        // The second value belongs to the already-acked chunk: no further ack yet.
        assert_eq!(stream.next().await.unwrap().unwrap(), json!(2));
        assert_eq!(stream.next().await.unwrap().unwrap(), json!(3));
        assert_eq!(
            peer.recv_non_ping().await,
            json!({"_tag":"Ack","requestId":0})
        );

        peer.send(json!({"_tag":"Exit","requestId":0,"exit":{"_tag":"Success","value":null}}))
            .await;
        assert!(stream.next().await.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn dropping_a_stream_interrupts_it_and_ignores_the_late_exit() {
        let (session, mut peer) = start();
        let stream = session.stream("orchestration.subscribeThread", json!({"threadId":"t"}));
        peer.recv_non_ping().await;
        drop(stream);
        assert_eq!(
            peer.recv_non_ping().await,
            json!({"_tag":"Interrupt","requestId":0})
        );
        // The server's answer to the interrupt must not disturb the session.
        peer.send(json!({"_tag":"Exit","requestId":0,"exit":{"_tag":"Failure","cause":[{"_tag":"Interrupt","fiberId":null}]}}))
            .await;
        let call = tokio::spawn({
            let session = session.clone();
            async move { session.call("server.probe", json!({})).await }
        });
        let request = peer.recv_non_ping().await;
        assert_eq!(request["id"], 1);
        peer.send(json!({"_tag":"Exit","requestId":1,"exit":{"_tag":"Success","value":{}}}))
            .await;
        assert_eq!(call.await.unwrap().unwrap(), json!({}));
    }

    #[tokio::test(start_paused = true)]
    async fn dropping_a_pending_call_interrupts_it() {
        let (session, mut peer) = start();
        let call = tokio::spawn({
            let session = session.clone();
            async move { session.call("slow", json!({})).await }
        });
        peer.recv_non_ping().await;
        call.abort();
        assert_eq!(
            peer.recv_non_ping().await,
            json!({"_tag":"Interrupt","requestId":0})
        );
    }

    #[tokio::test(start_paused = true)]
    async fn pings_every_ten_seconds_and_drops_the_socket_after_fifteen_of_silence() {
        let (session, mut peer) = start();
        let call = tokio::spawn({
            let session = session.clone();
            async move { session.call("server.probe", json!({})).await }
        });
        peer.recv_non_ping().await;
        // First ping at 10 s.
        assert_eq!(peer.recv().await, json!({"_tag":"Ping"}));
        assert!(!session.is_closed());
        // Nothing arrives; at 15 s the session gives up and fails the call.
        assert_eq!(session.closed().await, SessionClosed::Timeout);
        assert_eq!(
            call.await.unwrap(),
            Err(RpcError::Disconnected(SessionClosed::Timeout))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn any_frame_counts_as_liveness() {
        let (session, mut peer) = start();
        // A Pong every 10 s for a minute keeps the session up.
        for _ in 0..6 {
            tokio::time::sleep(Duration::from_secs(10)).await;
            peer.send(json!({"_tag":"Pong"})).await;
            tokio::task::yield_now().await;
        }
        assert!(!session.is_closed());
        // Draining proves pings kept being sent.
        let mut pings = 0;
        while let Ok(frame) = peer.sent.try_recv() {
            assert_eq!(frame, r#"{"_tag":"Ping"}"#);
            pings += 1;
        }
        assert!(pings >= 5, "{pings} pings");
    }

    #[tokio::test(start_paused = true)]
    async fn split_frames_are_reassembled_and_parts_keep_the_socket_alive() {
        let (session, mut peer) = start();
        let mut stream = session.stream("orchestration.subscribeShell", json!({}));
        peer.recv_non_ping().await;
        let big = "é".repeat(100);
        let frame = json!({"_tag":"Chunk","requestId":0,"values":[{"text":big}]}).to_string();
        let parts = split_frame(&frame, 64);
        assert!(parts.len() > 2, "{} parts", parts.len());
        for part in parts {
            peer.send_text(part).await;
        }
        assert_eq!(stream.next().await.unwrap().unwrap(), json!({"text":big}));
    }

    #[tokio::test(start_paused = true)]
    async fn a_typed_stream_gets_its_items_decoded_in_any_frame_the_server_may_send() {
        let (session, mut peer) = start();
        let mut stream = session.typed_stream("s", json!({}), ItemType::Thread);
        peer.recv_non_ping().await;
        let done = r#"{"kind":"synchronized"}"#;
        // As servers write it, with its fields in another order, and in a batch.
        for frame in [
            format!(r#"{{"_tag":"Chunk","requestId":0,"values":[{done},{done}]}}"#),
            format!(r#"{{"values":[{done}],"requestId":"0","_tag":"Chunk"}}"#),
            format!(r#"[{{"_tag":"Chunk","requestId":0,"values":[{done}]}},{{"_tag":"Pong"}}]"#),
        ] {
            peer.send_text(frame).await;
        }
        for _ in 0..4 {
            let item = stream.next_item().await.unwrap().unwrap();
            assert_eq!(
                decode_stream_item::<ThreadStreamItem>(item),
                Ok(ThreadStreamItem::Synchronized)
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn an_item_a_typed_stream_cannot_decode_leaves_the_session_open() {
        let (session, mut peer) = start();
        let mut stream = session.typed_stream("s", json!({}), ItemType::Thread);
        peer.recv_non_ping().await;
        peer.send(json!({"_tag":"Chunk","requestId":0,"values":[
            {"kind":"synchronized"}, {"kind":"from-a-newer-server"}]}))
            .await;
        let mut next = async || {
            let item = stream.next_item().await.unwrap().unwrap();
            decode_stream_item::<ThreadStreamItem>(item)
        };
        assert_eq!(next().await, Ok(ThreadStreamItem::Synchronized));
        assert!(next().await.is_err());
        assert!(!session.is_closed());
    }

    #[tokio::test(start_paused = true)]
    async fn a_defect_frame_fails_every_request_and_closes_the_session() {
        let (session, mut peer) = start();
        let call = tokio::spawn({
            let session = session.clone();
            async move { session.call("x", json!({})).await }
        });
        let mut stream = session.stream("y", json!({}));
        peer.recv_non_ping().await;
        peer.recv_non_ping().await;
        peer.send(json!({"_tag":"Defect","defect":"boom"})).await;
        assert!(matches!(
            call.await.unwrap(),
            Err(RpcError::Disconnected(SessionClosed::Defect(_)))
        ));
        assert!(matches!(
            stream.next().await,
            Some(Err(RpcError::Disconnected(SessionClosed::Defect(_))))
        ));
        assert!(matches!(session.closed().await, SessionClosed::Defect(_)));
    }

    #[tokio::test(start_paused = true)]
    async fn the_peer_closing_the_socket_ends_the_session() {
        let (session, peer) = start();
        drop(peer);
        assert_eq!(session.closed().await, SessionClosed::Remote);
        assert_eq!(
            session.call("x", json!({})).await,
            Err(RpcError::Disconnected(SessionClosed::Remote))
        );
    }
}
