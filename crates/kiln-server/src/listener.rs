//! The server's TCP listener, which can move to another host on the same port while the server
//! runs (switching network access on or off). Only the accepting socket changes: connections
//! already accepted, and everything behind them, carry on.

use std::io;
use std::net::SocketAddr;
use std::time::Duration;

use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot};

struct Rebind {
    host: String,
    reply: oneshot::Sender<io::Result<SocketAddr>>,
}

/// Asks the serving listener to move; see [`switchable`].
#[derive(Clone)]
pub(crate) struct RebindHandle(mpsc::UnboundedSender<Rebind>);

impl RebindHandle {
    /// Listens on `host` (same port) instead. On failure the old address keeps serving.
    pub(crate) async fn rebind(&self, host: &str) -> io::Result<SocketAddr> {
        let (reply, answer) = oneshot::channel();
        let stopped = || io::Error::other("the server has stopped");
        self.0
            .send(Rebind {
                host: host.to_owned(),
                reply,
            })
            .map_err(|_| stopped())?;
        answer.await.map_err(|_| stopped())?
    }
}

pub(crate) struct SwitchableListener {
    listener: Option<TcpListener>,
    requests: mpsc::UnboundedReceiver<Rebind>,
}

pub(crate) fn switchable(listener: TcpListener) -> (SwitchableListener, RebindHandle) {
    let (sender, requests) = mpsc::unbounded_channel();
    (
        SwitchableListener {
            listener: Some(listener),
            requests,
        },
        RebindHandle(sender),
    )
}

impl SwitchableListener {
    async fn switch(&mut self, host: &str) -> io::Result<SocketAddr> {
        let old = axum::serve::Listener::local_addr(self)?;
        // Loopback and wildcard on one port conflict on Linux, so the old socket goes first.
        // Accepted connections are separate sockets and stay open.
        self.listener = None;
        match TcpListener::bind((host, old.port())).await {
            Ok(listener) => {
                let addr = listener.local_addr()?;
                self.listener = Some(listener);
                Ok(addr)
            }
            Err(error) => match TcpListener::bind(old).await {
                Ok(listener) => {
                    self.listener = Some(listener);
                    Err(error)
                }
                Err(again) => Err(io::Error::new(
                    error.kind(),
                    format!("{error}; and {old} could not be listened on again: {again}"),
                )),
            },
        }
    }
}

impl axum::serve::Listener for SwitchableListener {
    type Io = TcpStream;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (TcpStream, SocketAddr) {
        loop {
            let accepted = async {
                match &self.listener {
                    Some(listener) => listener.accept().await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                accepted = accepted => match accepted {
                    Ok(connection) => return connection,
                    // As axum's own listener: per-connection errors are the peer's; anything
                    // else (out of file descriptors) gets a pause before trying again.
                    Err(error) if is_connection_error(&error) => {}
                    Err(error) => {
                        tracing::error!(%error, "accept error");
                        tokio::time::sleep(Duration::from_secs(1)).await;
                    }
                },
                Some(request) = self.requests.recv() => {
                    let result = self.switch(&request.host).await;
                    let _ = request.reply.send(result);
                }
            }
        }
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        match &self.listener {
            Some(listener) => listener.local_addr(),
            None => Err(io::Error::other("not listening")),
        }
    }
}

fn is_connection_error(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::ConnectionRefused
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::ConnectionReset
    )
}

/// The address a request came from, for handlers that read it (`ConnectInfo<RemoteAddr>`).
#[derive(Clone, Copy, Debug)]
pub(crate) struct RemoteAddr(pub SocketAddr);

impl axum::extract::connect_info::Connected<axum::serve::IncomingStream<'_, SwitchableListener>>
    for RemoteAddr
{
    fn connect_info(stream: axum::serve::IncomingStream<'_, SwitchableListener>) -> Self {
        RemoteAddr(*stream.remote_addr())
    }
}
