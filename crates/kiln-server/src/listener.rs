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
        // Try the new host while still holding the old socket: once it is closed, anything can
        // take the port (an ephemeral bind or outbound connection elsewhere), and then the old
        // address cannot be listened on again either. So a host that cannot be bound at all
        // (not an address of this machine) fails here without touching the old socket. The
        // addresses are tried in resolution order, as `TcpListener::bind` would, but the first
        // one in use stops the search so a name like `localhost` cannot settle on `::1` just
        // because the old socket holds `127.0.0.1`.
        let mut last_error = None;
        for addr in tokio::net::lookup_host((host, old.port())).await? {
            match TcpListener::bind(addr).await {
                Ok(listener) => {
                    let addr = listener.local_addr()?;
                    self.listener = Some(listener);
                    return Ok(addr);
                }
                Err(error) if error.kind() == io::ErrorKind::AddrInUse => {
                    last_error = Some(error);
                    break;
                }
                Err(error) => last_error = Some(error),
            }
        }
        match last_error {
            Some(error) if error.kind() == io::ErrorKind::AddrInUse => {}
            Some(error) => return Err(error),
            None => {
                return Err(io::Error::new(
                    io::ErrorKind::AddrNotAvailable,
                    format!("{host} resolved to no address"),
                ));
            }
        }
        // In use, most likely by the old socket itself: the same host again, or loopback and
        // wildcard on one port, which conflict on Linux. Then the old socket has to go first.
        // Accepted connections are separate sockets and stay open.
        self.listener = None;
        match bind_once_free((host, old.port())).await {
            Ok(listener) => {
                let addr = listener.local_addr()?;
                self.listener = Some(listener);
                Ok(addr)
            }
            Err(error) => match bind_once_free(old).await {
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

/// How long a just-released port may stay held by another copy of its socket.
const RELEASE_GRACE: Duration = Duration::from_secs(2);

/// Binds `addr`, waiting out a port that is still in use because the socket just closed has
/// another open copy: a child process spawned elsewhere in the server holds every descriptor
/// between its fork and exec, so the port frees a moment later. Other errors fail at once.
async fn bind_once_free(addr: impl tokio::net::ToSocketAddrs + Copy) -> io::Result<TcpListener> {
    let deadline = tokio::time::Instant::now() + RELEASE_GRACE;
    loop {
        match TcpListener::bind(addr).await {
            Err(error)
                if error.kind() == io::ErrorKind::AddrInUse
                    && tokio::time::Instant::now() < deadline =>
            {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            result => return result,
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

/// A caller through the tailnet device is seen at its tailnet address, never as this machine.
impl
    axum::extract::connect_info::Connected<
        axum::serve::IncomingStream<'_, kiln_tailnet::TailnetListener>,
    > for RemoteAddr
{
    fn connect_info(
        stream: axum::serve::IncomingStream<'_, kiln_tailnet::TailnetListener>,
    ) -> Self {
        RemoteAddr(*stream.remote_addr())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A host that cannot be bound must not cost the old socket, not even for a moment: while it
    /// is closed another socket can take the port, and then the server listens nowhere. A
    /// connection waiting in the old socket's backlog shows whether it survived.
    #[tokio::test]
    async fn an_unbindable_host_never_releases_the_old_socket() {
        let (mut listener, _handle) = switchable(TcpListener::bind("127.0.0.1:0").await.unwrap());
        let addr = axum::serve::Listener::local_addr(&listener).unwrap();
        let _waiting = TcpStream::connect(addr).await.unwrap();

        // TEST-NET-3: never an address of this machine.
        let error = listener.switch("203.0.113.7").await.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AddrNotAvailable, "{error}");

        let accepted = tokio::time::timeout(
            Duration::from_secs(5),
            listener.listener.as_ref().unwrap().accept(),
        )
        .await;
        assert!(
            matches!(accepted, Ok(Ok(_))),
            "the connection queued before the failed switch is still there"
        );
    }

    /// The same host again is in use by the old socket itself: that one is released first.
    #[tokio::test]
    async fn the_same_host_again_releases_the_old_socket_and_listens_there() {
        let (mut listener, _handle) = switchable(TcpListener::bind("127.0.0.1:0").await.unwrap());
        let addr = axum::serve::Listener::local_addr(&listener).unwrap();
        assert_eq!(listener.switch("127.0.0.1").await.unwrap(), addr);
        assert!(TcpStream::connect(addr).await.is_ok());
    }

    /// Closing the old socket does not free the port while another copy of it is open: a child
    /// process between fork and exec holds every descriptor for a moment. The switch waits for
    /// it rather than failing, and failing to listen anywhere.
    #[tokio::test]
    async fn a_briefly_held_copy_of_the_old_socket_does_not_fail_the_switch() {
        let std = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        std.set_nonblocking(true).unwrap();
        let copy = std.try_clone().unwrap();
        let (mut listener, _handle) = switchable(TcpListener::from_std(std).unwrap());
        let addr = axum::serve::Listener::local_addr(&listener).unwrap();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            drop(copy);
        });
        assert_eq!(listener.switch("127.0.0.1").await.unwrap(), addr);
        assert!(TcpStream::connect(addr).await.is_ok());
    }
}
