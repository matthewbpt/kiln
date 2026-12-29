//! The control socket, `<home>/control.sock`: how this user's own programs on this machine ask the
//! home's server for what no RPC client may, such as stopping it. It is no part of the RPC
//! protocol, so paired devices and remote apps can't reach it, and no tool gives agents access. An
//! agent that runs as this user without a sandbox can open it all the same, as any program can.
//!
//! One JSON [`Request`] per line, answered with one JSON [`Reply`] per line, in order. Only
//! [`Request::WatchNetwork`] has more answers, until the connection closes.

use std::os::fd::{AsFd as _, AsRawFd as _};
use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
use std::os::unix::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::watch;
use tokio::task::JoinSet;

use crate::network::{Network, NetworkChange, NetworkState};

pub const CONTROL_SOCKET: &str = "control.sock";
/// Where the socket is made before it is moved into place.
const STAGING: &str = ".control-new";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum Request {
    /// Stop as on SIGTERM. Asking again doesn't hurry it, unlike a second signal.
    Stop {
        /// How an app asks: only the server with this process ID stops, and only if an app started
        /// it. Any other goes on, answered with [`Reply::AnotherServer`] or [`Reply::Refused`].
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pid: Option<u32>,
    },
    /// Answered with [`Reply::Network`] at once and at each change. Takes over the connection.
    WatchNetwork,
    /// Answered with [`Reply::Network`] once made. Refused by a server that no app started.
    ChangeNetwork { change: NetworkChange },
    /// What stopping now would cut off.
    Work,
    /// Stop if that cuts nothing off, and otherwise go on: answered with [`Reply::Busy`]. No work
    /// starts between the look and the stop. `pid` is as for an app's [`Request::Stop`]. Dropped if
    /// the client has closed the connection by the time of the look: whoever gave up on a server
    /// that hung was told that it goes on.
    StopIfIdle { pid: u32 },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum Reply {
    /// The server with this process ID is stopping; its home's lock is free once it has.
    Stopping {
        pid: u32,
    },
    Network(NetworkState),
    Work(Work),
    /// Not stopping, because of this work. Empty: a shell may be about to start a command.
    Busy {
        work: Work,
    },
    /// Not stopping: the request was for a server with another process ID, which this one has
    /// replaced.
    AnotherServer,
    /// Not done, and why.
    Refused {
        reason: String,
    },
}

/// What a stop would cut off.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Work {
    /// Threads with a turn that runs or is queued, or with subagents that still work.
    pub turns: usize,
    /// Threads that wait for an approval or an answer.
    pub waiting: usize,
    /// Terminal threads whose CLI is open, also at its prompt.
    pub agents: usize,
    /// The commands that run in ordinary terminals, by name, also in the background or stopped.
    pub commands: Vec<String>,
    /// Git actions that run: whatever a client or an agent has asked to change a repository or its
    /// worktrees.
    pub git_actions: usize,
    /// Commands, monitors and the like that agents have left running in the background.
    pub background_tasks: usize,
    /// Setup scripts that run beside their agent, and settle scripts, also those that wait for
    /// their turn.
    pub scripts: usize,
    /// Updates of the agents' CLIs.
    pub provider_updates: usize,
    /// Requests for access to other machines that wait for an answer there.
    pub access_requests: usize,
    /// A thread is on its way that the rest doesn't show yet, such as one whose worktree is being
    /// set up.
    pub starting: bool,
}

impl Work {
    pub fn is_empty(&self) -> bool {
        *self == Work::default()
    }

    /// Nothing runs, but something may be about to.
    pub fn is_only_starting(&self) -> bool {
        let running = Work {
            starting: false,
            ..self.clone()
        };
        running.is_empty()
    }
}

/// Whether the client still waits for its answer.
type Asking = Box<dyn Fn() -> bool + Send>;
type Ask<T> = Arc<dyn Fn() -> BoxFuture<'static, anyhow::Result<T>> + Send + Sync>;

/// How the socket finds out about work.
#[derive(Clone)]
pub(crate) struct AskWork {
    /// For [`Request::Work`].
    pub current: Ask<Work>,
    /// For [`Request::StopIfIdle`]: keeps work from starting and says `None`, or says what runs.
    pub close_if_idle:
        Arc<dyn Fn(Asking) -> BoxFuture<'static, anyhow::Result<Option<Work>>> + Send + Sync>,
}

/// Tells whoever runs the server that it was asked to stop over the socket.
#[derive(Debug, Clone)]
pub struct StopRequests(pub(crate) watch::Receiver<bool>);

impl StopRequests {
    /// Resolves once the server has been asked to stop, also if that was before the call.
    pub async fn requested(&mut self) {
        if self.0.wait_for(|asked| *asked).await.is_err() {
            // The server is gone, so nobody can ask any more.
            std::future::pending().await
        }
    }
}

/// The listening socket. Dropping it closes it and removes its file, so drop it while the home is
/// still locked: afterwards the file may be the next server's.
pub(crate) struct ControlSocket {
    path: PathBuf,
    task: tokio::task::JoinHandle<()>,
}

/// Set once the server is ready to serve; requests about it wait for that.
type NetworkSlot = watch::Receiver<Option<Arc<Network>>>;

impl ControlSocket {
    /// Replaces whatever a crashed server left. The caller holds the home's lock.
    pub fn listen(
        home: &Path,
        started_by_app: bool,
        stop: watch::Sender<bool>,
        work: AskWork,
        network: NetworkSlot,
    ) -> std::io::Result<ControlSocket> {
        let path = home.join(CONTROL_SOCKET);
        let listener = bind(home, &path)?;
        let task = tokio::spawn(async move {
            let mut connections = JoinSet::new();
            loop {
                tokio::select! {
                    accepted = listener.accept() => match accepted {
                        Ok((stream, _)) => {
                            let (stop, work, network) = (stop.clone(), work.clone(), network.clone());
                            let answers = answer(stream, own_uid(), started_by_app, stop, work, network);
                            connections.spawn(answers);
                        }
                        Err(error) => {
                            tracing::warn!(%error, "accepting on the control socket");
                            // Such as too many open files: not again at once.
                            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                        }
                    },
                    Some(_) = connections.join_next() => {}
                }
            }
        });
        Ok(ControlSocket { path, task })
    }
}

impl Drop for ControlSocket {
    fn drop(&mut self) {
        self.task.abort();
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Binds in a folder only this user can enter and moves the socket into place once its own
/// permissions are set, so that there is no moment in which others could connect.
fn bind(home: &Path, path: &Path) -> std::io::Result<UnixListener> {
    let staging = home.join(STAGING);
    match std::fs::remove_dir_all(&staging) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    std::fs::DirBuilder::new().mode(0o700).create(&staging)?;
    let bound = (|| {
        let listener = {
            let near = Near::new(&staging)?;
            std::os::unix::net::UnixListener::bind(near.socket())?
        };
        let made = staging.join(CONTROL_SOCKET);
        std::fs::set_permissions(&made, std::fs::Permissions::from_mode(0o600))?;
        std::fs::rename(&made, path)?;
        listener.set_nonblocking(true)?;
        UnixListener::from_std(listener)
    })();
    let _ = std::fs::remove_dir_all(&staging);
    bound
}

/// A folder by a path short enough for a socket in it: a socket's address holds about 100 bytes
/// (104 on macOS, 108 on Linux), and a home's path may be longer. Then this is a symlink to it from
/// a private temporary folder, which goes when this is dropped.
struct Near {
    folder: PathBuf,
    _link: Option<tempfile::TempDir>,
}

impl Near {
    fn new(folder: &Path) -> std::io::Result<Near> {
        if SocketAddr::from_pathname(folder.join(CONTROL_SOCKET)).is_ok() {
            return Ok(Near {
                folder: folder.to_path_buf(),
                _link: None,
            });
        }
        let private = tempfile::Builder::new()
            .prefix("kiln-")
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir_in("/tmp")?;
        let link = private.path().join("home");
        std::os::unix::fs::symlink(std::path::absolute(folder)?, &link)?;
        Ok(Near {
            folder: link,
            _link: Some(private),
        })
    }

    fn socket(&self) -> PathBuf {
        self.folder.join(CONTROL_SOCKET)
    }
}

fn own_uid() -> libc::uid_t {
    // SAFETY: only reads this process's effective user ID.
    unsafe { libc::geteuid() }
}

/// Answers one connection until it closes. Only `owner` is served: the file's permissions keep
/// others out already, but they can be changed.
async fn answer(
    stream: UnixStream,
    owner: libc::uid_t,
    started_by_app: bool,
    stop: watch::Sender<bool>,
    work: AskWork,
    mut network: NetworkSlot,
) {
    let allowed = stream.peer_cred().is_ok_and(|peer| peer.uid() == owner);
    let (reader, mut writer) = stream.into_split();
    let mut lines = BufReader::new(reader).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let request = serde_json::from_str::<Request>(&line);
        let reply = match &request {
            _ if !allowed => Reply::Refused {
                reason: "this server belongs to another user".to_owned(),
            },
            // Before all else: a server that wasn't meant has nothing more to say.
            Ok(Request::Stop { pid: Some(pid) } | Request::StopIfIdle { pid })
                if *pid != std::process::id() =>
            {
                Reply::AnotherServer
            }
            Ok(Request::Stop { pid: Some(_) } | Request::StopIfIdle { .. }) if !started_by_app => {
                not_the_apps()
            }
            Ok(Request::Stop { .. }) => Reply::Stopping {
                pid: std::process::id(),
            },
            Ok(Request::WatchNetwork) => match ready(&mut network).await {
                Ok(network) => {
                    let mut changes = network.watch();
                    drop(network);
                    loop {
                        tokio::select! {
                            state = changes.next() => {
                                let Some(state) = state else { return };
                                let reply = Reply::Network(state);
                                if write_line(&mut writer, &reply).await.is_err() {
                                    return;
                                }
                            }
                            // The client left; it has nothing more to say.
                            _ = lines.next_line() => return,
                        }
                    }
                }
                Err(refused) => refused,
            },
            Ok(Request::ChangeNetwork { change }) => match ready(&mut network).await {
                Ok(network) if !network.started_by_app() => not_the_apps(),
                Ok(network) => match network.change(change.clone()).await {
                    Ok(state) => Reply::Network(state),
                    Err(reason) => Reply::Refused { reason },
                },
                Err(refused) => refused,
            },
            Ok(Request::Work) => match (work.current)().await {
                Ok(work) => Reply::Work(work),
                Err(error) => cannot_tell(&error),
            },
            Ok(Request::StopIfIdle { .. }) => match ready(&mut network).await {
                Ok(_) => match asking(lines.get_ref().get_ref().as_ref()) {
                    Ok(asking) => match (work.close_if_idle)(asking).await {
                        Ok(None) => Reply::Stopping {
                            pid: std::process::id(),
                        },
                        Ok(Some(work)) => Reply::Busy { work },
                        Err(error) => cannot_tell(&error),
                    },
                    Err(error) => cannot_tell(&error.into()),
                },
                Err(refused) => refused,
            },
            Err(error) => Reply::Refused {
                reason: format!("this server doesn't know the request: {error}"),
            },
        };
        let written = write_line(&mut writer, &reply).await;
        // After the reply: stopping closes this connection.
        if matches!(reply, Reply::Stopping { .. }) {
            tracing::info!("asked to stop over the control socket");
            stop.send_replace(true);
        }
        if written.is_err() {
            return;
        }
    }
}

/// Asks the socket itself, as the runtime may not have heard of the end yet.
fn asking(client: &UnixStream) -> std::io::Result<Asking> {
    let client = client.as_fd().try_clone_to_owned()?;
    Ok(Box::new(move || {
        let mut next = 0u8;
        // SAFETY: reads at most one byte into `next`, from a socket that `client` keeps open.
        let read = unsafe {
            libc::recv(
                client.as_raw_fd(),
                (&raw mut next).cast(),
                1,
                libc::MSG_PEEK | libc::MSG_DONTWAIT,
            )
        };
        // Zero is the end of what the client sends.
        read > 0
            || read < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::WouldBlock
    }))
}

fn not_the_apps() -> Reply {
    Reply::Refused {
        reason: "This server was not started by the app.".to_owned(),
    }
}

fn cannot_tell(error: &anyhow::Error) -> Reply {
    Reply::Refused {
        reason: format!("it could not tell what is running: {error:#}"),
    }
}

async fn ready(network: &mut NetworkSlot) -> Result<Arc<Network>, Reply> {
    let ready = network.wait_for(Option::is_some).await;
    let ready = ready.ok().and_then(|network| network.clone());
    ready.ok_or_else(|| Reply::Refused {
        reason: "The server is stopping.".to_owned(),
    })
}

async fn write_line(
    writer: &mut (impl tokio::io::AsyncWrite + Unpin),
    message: &impl Serialize,
) -> std::io::Result<()> {
    let mut line = serde_json::to_vec(message)?;
    line.push(b'\n');
    writer.write_all(&line).await
}

/// Asks the server of `home`. An error means that none answered: not running, starting, or gone
/// before it replied.
pub async fn request(home: &Path, request: &Request) -> std::io::Result<Reply> {
    Connection::open(home, request).await?.reply().await
}

/// Follows who can reach the server of `home`. Fails like [`request`].
pub async fn watch_network(home: &Path) -> std::io::Result<NetworkWatch> {
    let connection = Connection::open(home, &Request::WatchNetwork).await?;
    Ok(NetworkWatch(connection))
}

pub struct NetworkWatch(Connection);

impl NetworkWatch {
    /// The state at once, then each newer one. An error means that the server is gone, or does not
    /// know the request.
    pub async fn next(&mut self) -> std::io::Result<NetworkState> {
        match self.0.reply().await? {
            Reply::Network(state) => Ok(state),
            other => Err(std::io::Error::other(format!("answered {other:?}"))),
        }
    }
}

struct Connection {
    replies: tokio::io::Lines<BufReader<tokio::net::unix::OwnedReadHalf>>,
    /// Closing it would end the connection.
    _writer: tokio::net::unix::OwnedWriteHalf,
}

impl Connection {
    async fn open(home: &Path, request: &Request) -> std::io::Result<Connection> {
        let stream = {
            let near = Near::new(home)?;
            UnixStream::connect(near.socket()).await?
        };
        let (reader, mut writer) = stream.into_split();
        write_line(&mut writer, request).await?;
        Ok(Connection {
            replies: BufReader::new(reader).lines(),
            _writer: writer,
        })
    }

    async fn reply(&mut self) -> std::io::Result<Reply> {
        let line = self.replies.next_line().await?;
        let line = line.ok_or(std::io::ErrorKind::UnexpectedEof)?;
        Ok(serde_json::from_str(&line)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Sends `line` to a socket that serves `owner`, from this user.
    async fn ask(line: &str, owner: libc::uid_t) -> (Reply, bool) {
        let (client, server) = UnixStream::pair().unwrap();
        let (stop, asked) = watch::channel(false);
        let work = AskWork {
            current: Arc::new(|| Box::pin(async { Ok(Work::default()) })),
            close_if_idle: Arc::new(|_| Box::pin(async { Ok(None) })),
        };
        let network = watch::channel(None).1;
        tokio::spawn(answer(server, owner, true, stop, work, network));
        let (reader, mut writer) = client.into_split();
        writer
            .write_all(format!("{line}\n").as_bytes())
            .await
            .unwrap();
        // The connection ends with the request, so that `asked` is settled.
        drop(writer);
        let mut lines = BufReader::new(reader).lines();
        let reply = lines.next_line().await.unwrap().unwrap();
        assert_eq!(lines.next_line().await.unwrap(), None);
        let asked = *asked.borrow();
        (serde_json::from_str(&reply).unwrap(), asked)
    }

    #[tokio::test]
    async fn the_owner_can_stop_the_server() {
        let (reply, asked) = ask(r#"{"type":"stop"}"#, own_uid()).await;
        let pid = std::process::id();
        assert_eq!(reply, Reply::Stopping { pid });
        assert!(asked);
    }

    #[tokio::test]
    async fn another_user_who_gets_to_the_socket_is_refused() {
        let (reply, asked) = ask(r#"{"type":"stop"}"#, own_uid() + 1).await;
        assert!(matches!(reply, Reply::Refused { .. }), "{reply:?}");
        assert!(!asked);
    }

    /// From a newer build, say.
    #[tokio::test]
    async fn an_unknown_request_is_refused() {
        let (reply, asked) = ask(r#"{"type":"dance"}"#, own_uid()).await;
        assert!(matches!(reply, Reply::Refused { .. }), "{reply:?}");
        assert!(!asked);
    }
}
