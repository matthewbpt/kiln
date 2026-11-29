//! Adapts a real WebSocket to [`SocketIo`].

use std::time::Duration;

use futures::{SinkExt, StreamExt};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::{Error as WsError, Message};

use crate::session::SocketIo;

/// How long the TCP/TLS/upgrade handshake may take (`packages/client-runtime/src/rpc/session.ts:54`).
pub const OPEN_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug, thiserror::Error)]
pub enum WsOpenError {
    /// The server answered the upgrade with an HTTP error.
    #[error("websocket upgrade refused with HTTP {status}")]
    Status { status: u16, body: String },
    #[error("websocket connect failed: {0}")]
    Other(String),
    #[error("websocket connect timed out")]
    Timeout,
}

/// Opens `url` and pumps text frames through channels until either side closes.
pub async fn open(url: &str) -> Result<SocketIo, WsOpenError> {
    let (socket, _) = tokio::time::timeout(OPEN_TIMEOUT, tokio_tungstenite::connect_async(url))
        .await
        .map_err(|_| WsOpenError::Timeout)?
        .map_err(|error| match error {
            WsError::Http(response) => WsOpenError::Status {
                status: response.status().as_u16(),
                body: response
                    .body()
                    .as_deref()
                    .map(|bytes| String::from_utf8_lossy(bytes).into_owned())
                    .unwrap_or_default(),
            },
            other => WsOpenError::Other(other.to_string()),
        })?;
    let (mut sink, mut stream) = socket.split();
    let (frames_in, incoming) = mpsc::channel::<String>(256);
    let (outgoing, mut frames_out) = mpsc::channel::<String>(256);

    tokio::spawn(async move {
        while let Some(message) = stream.next().await {
            match message {
                Ok(Message::Text(text)) => {
                    if frames_in.send(text.to_string()).await.is_err() {
                        break;
                    }
                }
                Ok(Message::Close(_)) | Err(_) => break,
                // Pings are answered by tungstenite; binary frames are not part of the protocol.
                Ok(_) => {}
            }
        }
        // Dropping `frames_in` tells the session the socket is gone.
    });
    tokio::spawn(async move {
        while let Some(frame) = frames_out.recv().await {
            if sink.send(Message::text(frame)).await.is_err() {
                return;
            }
        }
        // The session dropped its handle: close politely.
        let _ = sink.close().await;
    });
    Ok(SocketIo { incoming, outgoing })
}
