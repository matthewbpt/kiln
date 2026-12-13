use std::future::Future;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use kiln_protocol::editor::{EditorId, RemoteOpenTarget, RemoteOpenTargetKind};
use serde_json::Value;
use tokio::sync::watch;
use tokio::time::Instant;

use super::EditorHost;
use crate::peer::TailscaleStatus;

const TTL: Duration = Duration::from_secs(60);

/// One stale-while-revalidate value. Each connection can request a refresh; connected clients
/// see changes through the receiver. A refresh belongs to the server, not the requesting client.
struct Discovery<T> {
    value: watch::Sender<T>,
    refresh: Arc<Mutex<Refresh>>,
}

#[derive(Default)]
struct Refresh {
    running: bool,
    completed: Option<Instant>,
}

impl<T: Default + PartialEq + Send + Sync + 'static> Default for Discovery<T> {
    fn default() -> Self {
        Self {
            value: watch::channel(T::default()).0,
            refresh: Arc::default(),
        }
    }
}

impl<T: Default + PartialEq + Send + Sync + 'static> Discovery<T> {
    fn start(&self, discover: impl Future<Output = T> + Send + 'static) {
        let mut refresh = self.refresh.lock().unwrap();
        if refresh.running || refresh.completed.is_some_and(|last| last.elapsed() < TTL) {
            return;
        }
        refresh.running = true;
        let refresh = self.refresh.clone();
        let value = self.value.clone();
        tokio::spawn(async move {
            let result = discover.await;
            value.send_if_modified(|old| {
                if *old == result {
                    return false;
                }
                *old = result;
                true
            });
            *refresh.lock().unwrap() = Refresh {
                running: false,
                completed: Some(Instant::now()),
            };
        });
    }
}

#[derive(Clone)]
pub struct SshHost {
    hostname: String,
    username: Option<String>,
    listening: Arc<dyn Fn(IpAddr) -> bool + Send + Sync>,
    tailscale_ssh: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
}

impl std::fmt::Debug for SshHost {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SshHost")
            .field("hostname", &self.hostname)
            .finish_non_exhaustive()
    }
}

impl SshHost {
    pub fn new(
        hostname: String,
        username: Option<String>,
        listening: impl Fn(IpAddr) -> bool + Send + Sync + 'static,
        tailscale_ssh: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Self {
        Self {
            hostname,
            username,
            listening: Arc::new(listening),
            tailscale_ssh: Some(Arc::new(tailscale_ssh)),
        }
    }

    pub(crate) fn system() -> Self {
        fn output(command: &str, args: &[&str]) -> Option<String> {
            let output = std::process::Command::new(command)
                .args(args)
                .output()
                .ok()?;
            let text = String::from_utf8_lossy(&output.stdout).trim().to_owned();
            (output.status.success() && !text.is_empty()).then_some(text)
        }

        Self {
            hostname: output("hostname", &[]).unwrap_or_default(),
            username: output("id", &["-un"]),
            listening: Arc::new(|ip| {
                TcpStream::connect_timeout(&SocketAddr::new(ip, 22), Duration::from_millis(250))
                    .is_ok()
            }),
            tailscale_ssh: None,
        }
    }

    async fn discover(
        self,
        editor: Arc<EditorHost>,
        tailscale: Option<TailscaleStatus>,
    ) -> Vec<RemoteOpenTarget> {
        let host = self.clone();
        let Ok((loopback, tailnet_listener, magic_dns)) = tokio::task::spawn_blocking(move || {
            let loopback = (host.listening)(Ipv4Addr::LOCALHOST.into())
                || (host.listening)(Ipv6Addr::LOCALHOST.into());
            let status = tailscale
                .and_then(|source| (source.0)())
                .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
                .unwrap_or(Value::Null);
            let magic_dns = status["Self"]["DNSName"]
                .as_str()
                .map(|name| {
                    let name = name.trim();
                    name.strip_suffix('.').unwrap_or(name)
                })
                .filter(|name| {
                    !name.is_empty()
                        && status["BackendState"]
                            .as_str()
                            .is_none_or(|s| s == "Running")
                });
            let tailnet_listener = !loopback
                && magic_dns.is_some()
                && status["Self"]["TailscaleIPs"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|value| value.as_str()?.parse::<Ipv4Addr>().ok())
                    .filter(|ip| ip.octets()[0] == 100 && (64..=127).contains(&ip.octets()[1]))
                    .any(|ip| (host.listening)(ip.into()));
            (loopback, tailnet_listener, magic_dns.map(str::to_owned))
        })
        .await
        else {
            return Vec::new();
        };

        let mut targets = Vec::new();
        if let Some(host) = magic_dns
            && (loopback || tailnet_listener || self.tailscale_ssh(&editor).await)
        {
            targets.push(RemoteOpenTarget {
                kind: RemoteOpenTargetKind::Tailscale,
                host,
                username: self.username.clone(),
            });
        }
        if loopback {
            let label = self.hostname.split('.').next().unwrap_or_default().trim();
            if !label.is_empty() {
                targets.push(RemoteOpenTarget {
                    kind: RemoteOpenTargetKind::Mdns,
                    host: format!("{label}.local"),
                    username: self.username,
                });
            }
        }
        targets
    }

    async fn tailscale_ssh(&self, editor: &EditorHost) -> bool {
        if let Some(probe) = &self.tailscale_ssh {
            return probe();
        }
        for cli in [
            "tailscale",
            "/Applications/Tailscale.app/Contents/MacOS/Tailscale",
        ] {
            let mut command = editor.command(cli);
            command.args(["debug", "prefs"]);
            if let Some(bytes) = editor.probe_output(command).await
                && let Ok(prefs) = serde_json::from_slice::<Value>(&bytes)
            {
                return prefs["RunSSH"] == true && prefs["WantRunning"] != false;
            }
        }
        false
    }
}

#[derive(Default)]
pub(crate) struct EditorDiscovery {
    editors: Discovery<Vec<EditorId>>,
    targets: Discovery<Option<Vec<RemoteOpenTarget>>>,
}

impl EditorDiscovery {
    pub(crate) fn refresh(
        &self,
        host: &Arc<EditorHost>,
        ssh: &SshHost,
        tailscale: Option<TailscaleStatus>,
    ) {
        let editor_host = host.clone();
        self.editors
            .start(async move { editor_host.available_editors().await });
        let (host, ssh) = (host.clone(), ssh.clone());
        let already_advertised = self.targets.value.borrow().is_some();
        self.targets.start(async move {
            let targets = ssh.discover(host, tailscale).await;
            // Keep the initial empty result optional. Once advertised, send an empty list
            // when the host loses its SSH routes so clients can clear the previous list.
            (already_advertised || !targets.is_empty()).then_some(targets)
        });
    }

    pub(crate) fn editors(&self) -> watch::Receiver<Vec<EditorId>> {
        self.editors.value.subscribe()
    }

    pub(crate) fn targets(&self) -> watch::Receiver<Option<Vec<RemoteOpenTarget>>> {
        self.targets.value.subscribe()
    }
}
