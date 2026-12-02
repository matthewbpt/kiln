//! The app's own server: started in-process on a stable port so the T3 mobile app and other
//! machines can pair with it, or, when a `kiln-server` of the same home already runs on that port,
//! used as it is.
//!
//! Like T3's desktop app it listens on loopback only until network access is switched on (saved in
//! `desktop-settings.json`); switching restarts the server on the same port.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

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
    /// A restart (switching network access) is under way.
    pub restarting: bool,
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
}

pub struct ServerControl {
    home: PathBuf,
    status: watch::Sender<HostStatus>,
    /// Serializes restarts and holds the in-process server.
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
                        restarting: false,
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
            restarting: false,
        };
        let mut server = None;
        match start_embedded(&options.home, exposure, port).await {
            Ok(running) => {
                status.hosting = Hosting::Embedded;
                status.port = running.local_addr().port();
                server = Some(running);
            }
            // A port taken between the probe and the bind: same fallback.
            Err(error) if port != 0 && is_address_in_use(&error) => {
                match start_embedded(&options.home, exposure, 0).await {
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

    /// Changes when the status does (a restart, new addresses).
    pub fn watch(&self) -> watch::Receiver<HostStatus> {
        self.status.subscribe()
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

    /// Saves the choice and restarts the in-process server on the same port, listening on loopback
    /// only or on every interface. Running turns end with the restart. Refused when another
    /// process runs the server.
    pub async fn set_remote_access(&self, enabled: bool) -> Result<(), String> {
        let exposure = Exposure::from_remote_access(enabled);
        let mut running = self.running.lock().await;
        let before = self.status();
        if before.hosting != Hosting::Embedded {
            return Err(match before.hosting {
                Hosting::Attached => {
                    "This server is run by kiln-server, not by the app: restart it with `--host 0.0.0.0` \
                     (or `--host 127.0.0.1`) to change who can connect."
                        .to_owned()
                }
                _ => "The server is not running.".to_owned(),
            });
        }
        if before.exposure == exposure {
            return Ok(());
        }
        DesktopSettings {
            server_exposure_mode: exposure,
        }
        .save(&self.home)
        .map_err(|error| format!("Could not save the setting: {error}"))?;
        self.status.send_modify(|status| status.restarting = true);
        if let Some(server) = running.take() {
            server.shutdown().await;
        }
        let started = start_with_retries(&self.home, exposure, before.port).await;
        let (restored, result) = match started {
            Ok(server) => (Some(server), Ok(())),
            Err(error) => {
                // Back to what worked.
                let _ = DesktopSettings {
                    server_exposure_mode: before.exposure,
                }
                .save(&self.home);
                let message = format!("Could not restart the server: {error:#}");
                (
                    start_with_retries(&self.home, before.exposure, before.port)
                        .await
                        .ok(),
                    Err(message),
                )
            }
        };
        let tailscale = self.tailscale.lock().unwrap().clone();
        let applied = if result.is_ok() {
            exposure
        } else {
            before.exposure
        };
        let stopped = restored.is_none();
        *running = restored;
        self.status.send_modify(|status| {
            status.restarting = false;
            status.exposure = applied;
            if stopped {
                status.hosting = Hosting::Stopped;
                status.notice = Some("The server stopped and could not be restarted.".into());
            }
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
) -> anyhow::Result<RunningServer> {
    let mut options = ServerOptions::new(home.to_path_buf());
    options.host = exposure.bind_host().into();
    options.port = port;
    let app = App::open(options)?;
    let registry = app.default_registry();
    app.serve(registry).await
}

/// The port of a server that just stopped may take a moment to be free again.
async fn start_with_retries(
    home: &std::path::Path,
    exposure: Exposure,
    port: u16,
) -> anyhow::Result<RunningServer> {
    let mut attempt = 0;
    loop {
        match start_embedded(home, exposure, port).await {
            Err(error) if attempt < 20 && is_address_in_use(&error) => {
                attempt += 1;
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            other => return other,
        }
    }
}
