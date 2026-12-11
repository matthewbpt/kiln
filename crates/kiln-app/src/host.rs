//! The app's own server: started in-process on a stable port so the T3 mobile app and other
//! machines can pair with it, or, when a `kiln-server` of the same home already runs on that port,
//! used as it is.
//!
//! Like T3's desktop app it listens on loopback only until network access is switched on (saved in
//! `desktop-settings.json`); switching moves the listener on the same port without restarting
//! anything else.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Context as _;
use kiln_server::{App, RunningServer, ServerOptions, environment, runtime_state};
use tokio::sync::watch;

use crate::network::{self, DesktopSettings, Endpoint, Exposure, PortProbe};

/// How this machine's server is run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hosting {
    /// In this process.
    Embedded,
    /// By another process (`kiln-server serve`) of the same home, which this app uses.
    Attached,
    /// Not running; see [`HostStatus::notice`].
    Stopped,
}

#[derive(Debug, Clone, PartialEq)]
pub struct HostStatus {
    pub hosting: Hosting,
    pub environment_id: String,
    pub port: u16,
    /// What the server is doing now, not what is saved.
    pub exposure: Exposure,
    /// Why the server is not where it was expected, or not running.
    pub notice: Option<String>,
    pub endpoints: Vec<Endpoint>,
    /// Network access is being switched.
    pub switching: bool,
}

impl HostStatus {
    /// Network access can be switched here only when this process runs the server.
    pub fn controllable(&self) -> bool {
        self.hosting == Hosting::Embedded
    }
}

#[derive(Debug, Clone)]
pub struct HostOptions {
    pub home: PathBuf,
    /// The port to serve on. `0` picks a free one. When something else holds it the server uses a
    /// free port and says so in [`HostStatus::notice`].
    pub port: u16,
    /// Overrides the saved exposure for this run (not saved).
    pub exposure: Option<Exposure>,
    /// Where the session import looks for Claude Code and Codex transcripts (tests); `None`:
    /// this computer's own.
    pub session_env: Option<kiln_server::import::sessions::SessionEnv>,
}

pub struct ServerControl {
    home: PathBuf,
    status: watch::Sender<HostStatus>,
    /// Serializes switches and holds the in-process server.
    running: tokio::sync::Mutex<Option<RunningServer>>,
    tailscale: std::sync::Mutex<Vec<std::net::Ipv4Addr>>,
}

impl ServerControl {
    /// Settles where the server runs and starts it if it is ours to start. Fails only when the home
    /// cannot be opened; a server that could not start is reported as [`Hosting::Stopped`] with the
    /// reason.
    pub async fn start(options: HostOptions) -> anyhow::Result<Arc<ServerControl>> {
        std::fs::create_dir_all(&options.home)
            .with_context(|| format!("creating {}", options.home.display()))?;
        let environment_id = environment::load_or_create_environment_id(&options.home)?;
        let exposure = options
            .exposure
            .unwrap_or_else(|| DesktopSettings::load(&options.home).server_exposure_mode);
        let tailscale = tokio::task::spawn_blocking(network::tailscale_addresses)
            .await
            .unwrap_or_default();

        let mut notice = None;
        let mut port = options.port;
        if port != 0 {
            match network::probe_port(port, &environment_id).await {
                PortProbe::Free => {}
                PortProbe::OurServer => {
                    let status = HostStatus {
                        hosting: Hosting::Attached,
                        environment_id,
                        port,
                        exposure: attached_exposure(&options.home, port),
                        notice: Some(format!(
                            "Using the kiln-server already running on port {port}. Network access is set \
                             by how that server was started (`--host`)."
                        )),
                        endpoints: Vec::new(),
                        switching: false,
                    };
                    return Ok(Self::finish(options.home, status, None, tailscale));
                }
                PortProbe::Occupied { what } => {
                    notice = Some(format!(
                        "Port {port} is used by {what}, so this app's server listens on a free port instead. \
                         Devices paired with the usual port need re-pairing."
                    ));
                    port = 0;
                }
            }
        }

        let mut status = HostStatus {
            hosting: Hosting::Stopped,
            environment_id,
            port,
            exposure,
            notice,
            endpoints: Vec::new(),
            switching: false,
        };
        let mut server = None;
        match start_embedded(&options.home, exposure, port, options.session_env.clone()).await {
            Ok(running) => {
                status.hosting = Hosting::Embedded;
                status.port = running.local_addr().port();
                server = Some(running);
            }
            // A port taken between the probe and the bind: same fallback.
            Err(error) if port != 0 && is_address_in_use(&error) => {
                match start_embedded(&options.home, exposure, 0, options.session_env.clone()).await
                {
                    Ok(running) => {
                        status.hosting = Hosting::Embedded;
                        status.port = running.local_addr().port();
                        status.notice = Some(format!(
                            "Port {port} is in use, so this app's server listens on port {} instead.",
                            status.port
                        ));
                        server = Some(running);
                    }
                    Err(error) => {
                        status.notice = Some(format!("The server could not start: {error:#}"))
                    }
                }
            }
            Err(error) => status.notice = Some(format!("The server could not start: {error:#}")),
        }
        Ok(Self::finish(options.home, status, server, tailscale))
    }

    fn finish(
        home: PathBuf,
        mut status: HostStatus,
        server: Option<RunningServer>,
        tailscale: Vec<std::net::Ipv4Addr>,
    ) -> Arc<ServerControl> {
        status.endpoints = network::endpoints(
            status.port,
            status.exposure,
            &network::interfaces(),
            &tailscale,
        );
        let (status, _) = watch::channel(status);
        Arc::new(ServerControl {
            home,
            status,
            running: tokio::sync::Mutex::new(server),
            tailscale: std::sync::Mutex::new(tailscale),
        })
    }

    pub fn status(&self) -> HostStatus {
        self.status.borrow().clone()
    }

    /// Changes when the status does (network access switched, new addresses).
    pub fn watch(&self) -> watch::Receiver<HostStatus> {
        self.status.subscribe()
    }

    /// The RPC endpoint exists only when this app owns the running server.
    pub async fn embedded_rpc(&self) -> Option<kiln_server::EmbeddedRpc> {
        self.running
            .lock()
            .await
            .as_ref()
            .map(RunningServer::embedded_rpc)
    }

    /// The loopback address of the server (embedded or attached), when one runs.
    pub fn loopback_addr(&self) -> Option<SocketAddr> {
        let status = self.status.borrow();
        (status.hosting != Hosting::Stopped)
            .then(|| SocketAddr::from(([127, 0, 0, 1], status.port)))
    }

    /// Looks at the network interfaces again (a phone joined Wi-Fi, Tailscale came up).
    pub async fn refresh_addresses(&self) {
        let tailscale = tokio::task::spawn_blocking(network::tailscale_addresses)
            .await
            .unwrap_or_default();
        *self.tailscale.lock().unwrap() = tailscale.clone();
        self.status.send_modify(|status| {
            status.endpoints = network::endpoints(
                status.port,
                status.exposure,
                &network::interfaces(),
                &tailscale,
            );
        });
    }

    /// Saves the choice and moves the in-process server's listener to loopback only or every
    /// interface, on the same port. Nothing else restarts: running turns, provider sessions and
    /// connected clients carry on. Refused when another process runs the server.
    pub async fn set_remote_access(&self, enabled: bool) -> Result<(), String> {
        let exposure = Exposure::from_remote_access(enabled);
        let running = self.running.lock().await;
        let before = self.status();
        let server = match (&before.hosting, running.as_ref()) {
            (Hosting::Embedded, Some(server)) => server,
            (Hosting::Attached, _) => {
                return Err(
                    "This server is run by kiln-server, not by the app: restart it with `--host 0.0.0.0` \
                     (or `--host 127.0.0.1`) to change who can connect."
                        .to_owned(),
                );
            }
            _ => return Err("The server is not running.".to_owned()),
        };
        if before.exposure == exposure {
            return Ok(());
        }
        self.status.send_modify(|status| status.switching = true);
        let result = match server.rebind(exposure.bind_host()).await {
            Ok(_) => DesktopSettings {
                server_exposure_mode: exposure,
            }
            .save(&self.home)
            .map_err(|error| format!("Could not save the setting: {error}")),
            Err(error) => Err(format!("Could not change who can connect: {error:#}")),
        };
        // The listener moved even if saving failed; show what the server does now.
        let applied = Exposure::from_remote_access(!server.local_addr().ip().is_loopback());
        let tailscale = self.tailscale.lock().unwrap().clone();
        self.status.send_modify(|status| {
            status.switching = false;
            status.exposure = applied;
            status.endpoints = network::endpoints(
                status.port,
                status.exposure,
                &network::interfaces(),
                &tailscale,
            );
        });
        result
    }

    /// Stops the in-process server (if any).
    pub async fn shutdown(&self) {
        if let Some(server) = self.running.lock().await.take() {
            server.shutdown().await;
        }
    }
}

/// An attached `kiln-server`'s exposure, from the bind host it recorded.
fn attached_exposure(home: &std::path::Path, port: u16) -> Exposure {
    match runtime_state::read(home) {
        Some(state) if state.port == port => {
            let loopback = state
                .host
                .parse::<std::net::IpAddr>()
                .map(|ip| ip.is_loopback())
                .unwrap_or(state.host == "localhost");
            Exposure::from_remote_access(!loopback)
        }
        _ => Exposure::LocalOnly,
    }
}

fn is_address_in_use(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|io| io.kind() == std::io::ErrorKind::AddrInUse)
    })
}

async fn start_embedded(
    home: &std::path::Path,
    exposure: Exposure,
    port: u16,
    session_env: Option<kiln_server::import::sessions::SessionEnv>,
) -> anyhow::Result<RunningServer> {
    let mut options = ServerOptions::new(home.to_path_buf());
    options.session_env = session_env;
    options.host = exposure.bind_host().into();
    options.port = port;
    let app = App::open(options)?;
    let registry = app.default_registry();
    app.serve(registry).await
}
