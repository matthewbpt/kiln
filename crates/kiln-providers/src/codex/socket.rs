//! `codex app-server` over a private Unix socket, so that Codex's own CLI can attach to the same
//! server. The socket speaks WebSocket, with one JSON-RPC message in each text message. When it
//! can't be used, Codex is driven over standard input and output instead.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::UnixStream;
use tokio::sync::mpsc;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::protocol::frame::Frame;
use tokio_tungstenite::tungstenite::protocol::frame::coding::{Data, OpCode};
use tokio_tungstenite::tungstenite::{Bytes, Message, Utf8Bytes};

use crate::error::Result;
use crate::transport::{LaunchSpec, Launcher, Transport, decode_line};

/// How long Codex may take to open its socket. It exits at once when it doesn't know the option.
const PATIENCE: Duration = Duration::from_secs(15);
/// Codex hangs up, on every thread, over a frame of 16 MiB or a message of 64 MiB.
const FRAME_BYTES: usize = 8 << 20;
const MESSAGE_BYTES: usize = 64 << 20;
const TOO_LARGE: &str =
    "This message is too large for Codex, which takes 64 MB. Attach fewer or smaller images.";
const RETRY: Duration = Duration::from_millis(20);

/// Starts `codex app-server` with `--listen unix://PATH` and connects to it.
pub struct SocketLauncher {
    inner: Arc<dyn Launcher>,
    patience: Duration,
}

impl SocketLauncher {
    /// `inner` starts the process.
    pub fn new(inner: Arc<dyn Launcher>) -> Self {
        Self {
            inner,
            patience: PATIENCE,
        }
    }

    pub fn with_patience(mut self, patience: Duration) -> Self {
        self.patience = patience;
        self
    }

    async fn over_socket(&self, mut spec: LaunchSpec) -> std::result::Result<Transport, String> {
        let folder = private_folder(&[std::env::temp_dir(), "/tmp".into()])?;
        let path = socket_in(folder.path());
        let url = path.to_str().ok_or("the temporary folder isn't UTF-8")?;
        spec.args
            .extend(["--listen".into(), format!("unix://{url}")]);
        spec.socket = Some(path.clone());
        let mut process = self.inner.launch(spec).await.map_err(|e| e.to_string())?;
        // From here the folder goes when the process has ended (`LaunchSpec::socket`).
        let _ = folder.keep();

        let connected = tokio::select! {
            connected = tokio::time::timeout(self.patience, connect(&path)) => {
                connected.unwrap_or_else(|_| Err("Codex did not open its socket in time".into()))
            }
            () = exited(&mut process) => {
                // Its last words are read by another task.
                tokio::time::sleep(Duration::from_millis(50)).await;
                Err(process
                    .diagnostics()
                    .unwrap_or_else(|| "Codex exited before opening its socket".into()))
            }
        };
        let mut transport = bridge(connected?, process);
        transport.socket = Some(path);
        Ok(transport)
    }
}

#[async_trait]
impl Launcher for SocketLauncher {
    async fn launch(&self, spec: LaunchSpec) -> Result<Transport> {
        // Codex accepts one transport, and the user's own launch arguments may name it.
        if spec
            .args
            .iter()
            .any(|arg| arg == "--stdio" || arg.starts_with("--listen"))
        {
            tracing::info!("the launch arguments choose Codex's transport; not using a socket");
            return self.inner.launch(spec).await;
        }
        match self.over_socket(spec.clone()).await {
            Ok(transport) => Ok(transport),
            Err(reason) => {
                tracing::warn!(
                    reason,
                    "can't reach Codex over a socket; using standard input and output"
                );
                self.inner.launch(spec).await
            }
        }
    }
}

pub(super) fn socket_in(folder: &Path) -> PathBuf {
    folder.join("codex.sock")
}

/// A new folder only this user can enter, in the first of `parents` that leaves the socket's
/// path within the platform's limit (104 bytes on macOS, 108 on Linux).
pub(super) fn private_folder(
    parents: &[PathBuf],
) -> std::result::Result<tempfile::TempDir, String> {
    let mut problem = String::new();
    for parent in parents {
        let folder = tempfile::Builder::new()
            .prefix("kiln-codex-")
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir_in(parent);
        let checked = folder.and_then(|folder| {
            std::os::unix::net::SocketAddr::from_pathname(socket_in(folder.path()))?;
            Ok(folder)
        });
        match checked {
            Ok(folder) => return Ok(folder),
            Err(error) => problem = format!("no folder for the socket: {error}"),
        }
    }
    Err(problem)
}

/// Resolves when the process has closed its standard output, which a socket server doesn't use.
async fn exited(process: &mut Transport) {
    while process.inbound.recv().await.is_some() {}
}

pub(super) type Socket = WebSocketStream<UnixStream>;

/// Connects as soon as something listens at `path`.
pub(super) async fn connect(path: &Path) -> std::result::Result<Socket, String> {
    let stream = loop {
        match UnixStream::connect(path).await {
            Ok(stream) => break stream,
            Err(_) => tokio::time::sleep(RETRY).await,
        }
    };
    // Standard input and output had no limit either.
    let config = WebSocketConfig::default()
        .max_message_size(None)
        .max_frame_size(None);
    tokio_tungstenite::client_async_with_config("ws://localhost/", stream, Some(config))
        .await
        .map(|(socket, _)| socket)
        .map_err(|error| format!("Codex's socket did not answer as a WebSocket: {error}"))
}

/// Answers the request `id` in Codex's place.
pub(super) fn refusal(id: &Value, message: &str) -> Value {
    json!({"id": id, "error": {"code": -32600, "message": message}})
}

/// The connection as a [`Transport`]. Losing it ends the process, as nothing else would.
fn bridge(socket: WebSocketStream<UnixStream>, process: Transport) -> Transport {
    let diagnostics = process.diagnostics_source();
    let (mut sink, mut source) = socket.split();
    // Codex disconnects a client that falls behind, so reading never waits for the consumer.
    let (raw_tx, mut raw_rx) = mpsc::unbounded_channel::<Utf8Bytes>();
    // Weak, so that the connection's end still ends the inbound frames.
    let refusals = raw_tx.downgrade();
    let (out_tx, mut out_rx) = mpsc::channel::<Value>(64);
    tokio::spawn(async move {
        while let Some(frame) = out_rx.recv().await {
            let text = frame.to_string();
            if text.len() > MESSAGE_BYTES {
                tracing::warn!(bytes = text.len(), "refusing a message too large for Codex");
                if let Some(refusals) = refusals.upgrade() {
                    let _ = refusals.send(refusal(&frame["id"], TOO_LARGE).to_string().into());
                }
                continue;
            }
            for part in fragments(text) {
                if sink.send(part).await.is_err() {
                    return;
                }
            }
        }
    });

    let reader = tokio::spawn(async move {
        let mut process = process;
        let mut running = true;
        loop {
            tokio::select! {
                message = source.next() => match message {
                    Some(Ok(Message::Text(text))) => {
                        if raw_tx.send(text).is_err() {
                            break;
                        }
                    }
                    Some(Ok(Message::Close(_)) | Err(_)) | None => break,
                    Some(Ok(_)) => {}
                },
                // Keeps the pipe drained. What Codex sent before it exited is still to be read.
                () = exited(&mut process), if running => running = false,
            }
        }
    });
    let (in_tx, in_rx) = mpsc::channel(256);
    tokio::spawn(async move {
        while let Some(text) = raw_rx.recv().await {
            if let Some(frame) = decode_line(&text)
                && in_tx.send(frame).await.is_err()
            {
                break;
            }
        }
    });

    let mut transport = Transport::new(out_tx, in_rx, Box::new(Reader(reader)));
    transport.set_diagnostics(diagnostics);
    transport
}

/// `text` as one WebSocket message, in frames Codex accepts.
pub(super) fn fragments(text: String) -> impl Iterator<Item = Message> {
    let mut rest = Bytes::from(text);
    let mut kind = Some(Data::Text);
    std::iter::from_fn(move || {
        let kind = match kind.take() {
            Some(kind) => kind,
            None if rest.is_empty() => return None,
            None => Data::Continue,
        };
        let part = rest.split_to(rest.len().min(FRAME_BYTES));
        Some(Message::Frame(Frame::message(
            part,
            OpCode::Data(kind),
            rest.is_empty(),
        )))
    })
}

/// The task that owns the process: ending it ends both.
struct Reader(tokio::task::JoinHandle<()>);

impl Drop for Reader {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_long_temporary_folder_is_passed_over_for_one_where_the_socket_fits() {
        let long = tempfile::tempdir().unwrap();
        let long = long.path().join("x".repeat(100));
        std::fs::create_dir(&long).unwrap();
        let short = tempfile::tempdir_in("/tmp").unwrap();

        let folder = private_folder(&[long.clone(), short.path().into()]).unwrap();

        assert_eq!(folder.path().parent(), Some(short.path()));
        std::os::unix::net::UnixListener::bind(socket_in(folder.path())).unwrap();
        assert!(private_folder(std::slice::from_ref(&long)).is_err());
        assert_eq!(std::fs::read_dir(&long).unwrap().count(), 0);
    }
}
