//! A node for tests: its status is set by hand, and connections are made from chosen tailnet
//! addresses through a local socket pair.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};

use tokio::sync::{mpsc, watch};

use crate::{Config, Incoming, Launcher, Node, Status, TailnetListener, WhoIs};

/// Starts [`FakeNode`]s and remembers what it was asked for.
#[derive(Debug)]
pub struct FakeLauncher {
    initial: Status,
    started: Mutex<Vec<(Config, Arc<FakeNode>)>>,
    refuse: Option<String>,
}

impl FakeLauncher {
    /// Nodes start in `initial` (`Running` to serve at once, `NeedsLogin` to sign in first).
    pub fn new(initial: Status) -> Arc<FakeLauncher> {
        Arc::new(FakeLauncher {
            initial,
            started: Mutex::new(Vec::new()),
            refuse: None,
        })
    }

    /// Fails every start with `reason`.
    pub fn refusing(reason: &str) -> Arc<FakeLauncher> {
        Arc::new(FakeLauncher {
            initial: Status::Starting,
            started: Mutex::new(Vec::new()),
            refuse: Some(reason.to_owned()),
        })
    }

    /// A running node's status, named `dns_name`, at `100.100.100.100`.
    pub fn running(dns_name: &str) -> Status {
        Status::Running {
            dns_name: dns_name.to_owned(),
            ips: vec!["100.100.100.100".parse().unwrap()],
        }
    }

    /// The configs of every start so far, oldest first.
    pub fn configs(&self) -> Vec<Config> {
        self.started
            .lock()
            .unwrap()
            .iter()
            .map(|(config, _)| config.clone())
            .collect()
    }

    /// The node started last.
    pub fn last(&self) -> Option<Arc<FakeNode>> {
        self.started
            .lock()
            .unwrap()
            .last()
            .map(|(_, node)| node.clone())
    }
}

#[async_trait::async_trait]
impl Launcher for FakeLauncher {
    async fn start(&self, config: Config) -> Result<Arc<dyn Node>, String> {
        if let Some(reason) = &self.refuse {
            return Err(reason.clone());
        }
        let node = Arc::new(FakeNode {
            status: watch::channel(self.initial.clone()).0,
            listeners: Mutex::new(Vec::new()),
            peers: Mutex::new(HashMap::new()),
            listen_error: Mutex::new(None),
            listen_gate: watch::channel(true).0,
        });
        self.started.lock().unwrap().push((config, node.clone()));
        Ok(node)
    }
}

#[derive(Debug)]
pub struct FakeNode {
    status: watch::Sender<Status>,
    listeners: Mutex<Vec<mpsc::Sender<Incoming>>>,
    peers: Mutex<HashMap<IpAddr, WhoIs>>,
    listen_error: Mutex<Option<String>>,
    /// `listen_tls` returns only while this is open, as the real one waits on a certificate.
    listen_gate: watch::Sender<bool>,
}

impl FakeNode {
    /// Holds `listen_tls` (`false`) until let go (`true`).
    pub fn hold_listen(&self, hold: bool) {
        self.listen_gate.send_replace(!hold);
    }

    pub fn set_status(&self, status: Status) {
        self.status.send_replace(status);
    }

    /// The next `listen_tls` fails with `reason`, as a tailnet without HTTPS certificates does.
    pub fn fail_listen(&self, reason: &str) {
        *self.listen_error.lock().unwrap() = Some(reason.to_owned());
    }

    pub fn add_peer(&self, ip: IpAddr, whois: WhoIs) {
        self.peers.lock().unwrap().insert(ip, whois);
    }

    /// Connects to the newest listener as `from` would over the tailnet; `None` when nothing
    /// listens.
    pub async fn connect(&self, from: SocketAddr) -> Option<tokio::net::UnixStream> {
        let listener = self.listeners.lock().unwrap().last().cloned()?;
        let (ours, theirs) = std::os::unix::net::UnixStream::pair().ok()?;
        listener.send((theirs, from)).await.ok()?;
        ours.set_nonblocking(true).ok()?;
        tokio::net::UnixStream::from_std(ours).ok()
    }

    /// Whether anything listens (a listener that was dropped no longer counts).
    pub fn listening(&self) -> bool {
        self.listeners
            .lock()
            .unwrap()
            .iter()
            .any(|sender| !sender.is_closed())
    }
}

#[async_trait::async_trait]
impl Node for FakeNode {
    fn status(&self) -> watch::Receiver<Status> {
        self.status.subscribe()
    }

    async fn listen_tls(&self, port: u16) -> Result<TailnetListener, String> {
        let mut status = self.status.subscribe();
        let ip = match status
            .wait_for(|s| matches!(s, Status::Running { .. } | Status::Stopped))
            .await
            .map(|s| s.clone())
        {
            Ok(Status::Running { ips, .. }) => ips.first().copied(),
            _ => return Err("the node was closed".to_owned()),
        };
        let _ = self.listen_gate.subscribe().wait_for(|open| *open).await;
        if let Some(reason) = self.listen_error.lock().unwrap().take() {
            return Err(reason);
        }
        let local = SocketAddr::new(ip.unwrap_or(IpAddr::from([100, 100, 100, 100])), port);
        let (sender, listener) = TailnetListener::new(local, || {});
        self.listeners.lock().unwrap().push(sender);
        Ok(listener)
    }

    fn whois(&self, ip: IpAddr) -> Option<WhoIs> {
        self.peers.lock().unwrap().get(&ip).cloned()
    }

    async fn close(&self) {
        self.listeners.lock().unwrap().clear();
        self.status.send_replace(Status::Stopped);
    }
}
