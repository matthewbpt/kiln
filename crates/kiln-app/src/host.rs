//! The app's own server: started in-process on a stable port so the T3 mobile app and other
//! machines can pair with it, or, when a `kiln-server` of the same home already runs on that port,
//! used as it is.
//!
//! Like T3's desktop app it listens on loopback only until network access is switched on (saved in
//! `desktop-settings.json`); switching moves the listener on the same port without restarting
//! anything else. Built-in Tailscale (Kiln-only) is a second switch: the server also becomes its
//! own device on the tailnet, again without a restart.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Context as _;
use kiln_server::{App, RunningServer, ServerOptions, environment, runtime_state};
use tokio::sync::watch;

use crate::network::{self, DesktopSettings, Endpoint, Exposure, PortProbe};

/// Built-in Tailscale as the app shows it.
#[derive(Debug, Clone, PartialEq)]
pub struct TailnetDevice {
    /// This build has Tailscale built in.
    pub available: bool,
    /// The saved switch.
    pub enabled: bool,
    /// The device name.
    pub hostname: String,
    /// What the device is doing (`None`: off).
    pub status: Option<kiln_tailnet::Status>,
}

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
    pub tailscale: TailnetDevice,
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
    /// What starts the tailnet device (tests); `None`: Tailscale built into this build.
    pub tailnet_launcher: Option<Arc<dyn kiln_tailnet::Launcher>>,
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
        let settings = DesktopSettings::load(&options.home);
        let exposure = options.exposure.unwrap_or(settings.server_exposure_mode);
        let saved_tailscale = settings.tailscale();
        let hostname = saved_tailscale.effective_hostname();
        let tailscale_state = TailnetDevice {
            available: kiln_tailnet::AVAILABLE || options.tailnet_launcher.is_some(),
            enabled: saved_tailscale.enabled,
            hostname: hostname.clone(),
            status: None,
        };
        let embedded = EmbeddedSetup {
            session_env: options.session_env.clone(),
            tailscale: saved_tailscale
                .enabled
                .then(|| kiln_server::TailscaleOptions::named(hostname)),
            launcher: options.tailnet_launcher.clone(),
        };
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
                        tailscale: attached_tailnet(&options.home, port),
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
            tailscale: tailscale_state,
        };
        let mut server = None;
        match start_embedded(&options.home, exposure, port, &embedded).await {
            Ok(running) => {
                status.hosting = Hosting::Embedded;
                status.port = running.local_addr().port();
                server = Some(running);
            }
            // A port taken between the probe and the bind: same fallback.
            Err(error) if port != 0 && is_address_in_use(&error) => {
                match start_embedded(&options.home, exposure, 0, &embedded).await {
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
        status.endpoints = endpoints(&status, &tailscale);
        let tailnet = server.as_ref().map(RunningServer::tailnet_status);
        let (status, _) = watch::channel(status);
        let control = Arc::new(ServerControl {
            home,
            status,
            running: tokio::sync::Mutex::new(server),
            tailscale: std::sync::Mutex::new(tailscale),
        });
        if let Some(tailnet) = tailnet {
            tokio::spawn(follow_tailnet(Arc::downgrade(&control), tailnet));
        }
        control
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

    /// Looks at the network interfaces again (a phone joined Wi-Fi, Tailscale came up), and at
    /// an attached server's tailnet device.
    pub async fn refresh_addresses(&self) {
        let tailscale = tokio::task::spawn_blocking(network::tailscale_addresses)
            .await
            .unwrap_or_default();
        *self.tailscale.lock().unwrap() = tailscale.clone();
        self.status.send_modify(|status| {
            if status.hosting == Hosting::Attached {
                status.tailscale = attached_tailnet(&self.home, status.port);
            }
            status.endpoints = endpoints(status, &tailscale);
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
            Ok(_) => DesktopSettings::update(&self.home, |settings| {
                settings.server_exposure_mode = exposure;
            })
            .map_err(|error| format!("Could not save the setting: {error}")),
            Err(error) => Err(format!("Could not change who can connect: {error:#}")),
        };
        // The listener moved even if saving failed; show what the server does now.
        let applied = Exposure::from_remote_access(!server.local_addr().ip().is_loopback());
        let tailscale = self.tailscale.lock().unwrap().clone();
        self.status.send_modify(|status| {
            status.switching = false;
            status.exposure = applied;
            status.endpoints = endpoints(status, &tailscale);
        });
        result
    }

    /// Saves the choice and puts the in-process server on the tailnet as its own device, or takes
    /// it off, without a restart. Its progress (sign-in link, address) follows in the status.
    /// Refused when another process runs the server.
    pub async fn set_tailscale(&self, enabled: bool) -> Result<(), String> {
        let running = self.running.lock().await;
        let server = self.tailnet_server(running.as_ref())?;
        let setting = DesktopSettings::load(&self.home).tailscale();
        self.apply_tailnet(server, enabled, setting.effective_hostname())
            .await?;
        self.save_tailscale(network::TailscaleSetting { enabled, ..setting })
    }

    /// Saves the device name (`None`: `kiln-<this machine>`), made a valid one (`Work Mac` →
    /// `work-mac`). A device that is on rejoins the tailnet under it, without a restart.
    pub async fn set_tailscale_hostname(&self, name: Option<String>) -> Result<(), String> {
        let name = match name.as_deref().map(str::trim).filter(|n| !n.is_empty()) {
            Some(name) => Some(kiln_tailnet::device_name(name).ok_or_else(|| {
                format!("{name:?} is not a device name: use letters, digits and dashes.")
            })?),
            None => None,
        };
        let running = self.running.lock().await;
        let server = self.tailnet_server(running.as_ref())?;
        let setting = network::TailscaleSetting {
            hostname: name.filter(|name| *name != kiln_server::tailnet::default_hostname()),
            ..DesktopSettings::load(&self.home).tailscale()
        };
        let hostname = setting.effective_hostname();
        if hostname != self.status().tailscale.hostname && setting.enabled {
            self.apply_tailnet(server, true, hostname.clone()).await?;
        }
        self.status
            .send_modify(|status| status.tailscale.hostname = hostname);
        self.save_tailscale(setting)
    }

    /// The in-process server, whose tailnet device this app may change.
    fn tailnet_server<'a>(
        &self,
        running: Option<&'a RunningServer>,
    ) -> Result<&'a RunningServer, String> {
        match (self.status().hosting, running) {
            (Hosting::Embedded, Some(server)) => Ok(server),
            (Hosting::Attached, _) => Err(
                "This server is run by kiln-server, not by the app: start it with `--tailscale` \
                 (and `--tailscale-hostname`) to put it on your tailnet."
                    .to_owned(),
            ),
            _ => Err("The server is not running.".to_owned()),
        }
    }

    /// Puts the device on the tailnet as `hostname` (again, when it was on), or takes it off,
    /// and shows what the server has now.
    async fn apply_tailnet(
        &self,
        server: &RunningServer,
        enabled: bool,
        hostname: String,
    ) -> Result<(), String> {
        let options = enabled.then(|| kiln_server::TailscaleOptions::named(hostname.clone()));
        server
            .set_tailscale(options)
            .await
            .map_err(|error| format!("Built-in Tailscale did not start: {error:#}"))?;
        // As the server has it now, not when the follower next wakes.
        let now = server.tailnet_status().borrow().clone();
        let addresses = self.tailscale.lock().unwrap().clone();
        self.status.send_modify(|status| {
            status.tailscale.enabled = enabled;
            status.tailscale.hostname = hostname;
            status.tailscale.status = now;
            status.endpoints = endpoints(status, &addresses);
        });
        Ok(())
    }

    fn save_tailscale(&self, setting: network::TailscaleSetting) -> Result<(), String> {
        DesktopSettings::update(&self.home, |settings| {
            settings.built_in_tailscale = Some(setting);
        })
        .map_err(|error| format!("Could not save the setting: {error}"))
    }

    /// Stops the in-process server (if any) and its providers. A second call waits for the first.
    pub async fn shutdown(&self) {
        let mut running = self.running.lock().await;
        if let Some(server) = running.take() {
            server.shutdown().await;
        }
    }
}

/// An attached `kiln-server`'s tailnet device, from its runtime file: shown, not switchable here.
fn attached_tailnet(home: &std::path::Path, port: u16) -> TailnetDevice {
    let status = runtime_state::read(home)
        .filter(|state| state.port == port)
        .and_then(|state| state.tailscale);
    TailnetDevice {
        available: status.is_some(),
        enabled: status.is_some(),
        hostname: match &status {
            Some(kiln_tailnet::Status::Running { dns_name, .. }) => {
                dns_name.split('.').next().unwrap_or_default().to_owned()
            }
            _ => kiln_server::tailnet::default_hostname(),
        },
        status,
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

/// The addresses to show: the tailnet device's first (pairing links default to it), then the
/// machine's own.
fn endpoints(status: &HostStatus, tailscale: &[std::net::Ipv4Addr]) -> Vec<Endpoint> {
    status
        .tailscale
        .status
        .as_ref()
        .and_then(network::tailnet_endpoint)
        .into_iter()
        .chain(network::endpoints(
            status.port,
            status.exposure,
            &network::interfaces(),
            tailscale,
        ))
        .collect()
}

/// Mirrors the server's tailnet device into the status as it changes.
async fn follow_tailnet(
    control: std::sync::Weak<ServerControl>,
    mut tailnet: watch::Receiver<Option<kiln_tailnet::Status>>,
) {
    loop {
        let now = tailnet.borrow_and_update().clone();
        let Some(control) = control.upgrade() else {
            return;
        };
        let addresses = control.tailscale.lock().unwrap().clone();
        control.status.send_if_modified(|status| {
            if status.tailscale.status == now {
                return false;
            }
            status.tailscale.status = now;
            status.endpoints = endpoints(status, &addresses);
            true
        });
        drop(control);
        if tailnet.changed().await.is_err() {
            return;
        }
    }
}

/// What the in-process server starts with besides its address.
struct EmbeddedSetup {
    session_env: Option<kiln_server::import::sessions::SessionEnv>,
    tailscale: Option<kiln_server::TailscaleOptions>,
    launcher: Option<Arc<dyn kiln_tailnet::Launcher>>,
}

async fn start_embedded(
    home: &std::path::Path,
    exposure: Exposure,
    port: u16,
    embedded: &EmbeddedSetup,
) -> anyhow::Result<RunningServer> {
    let mut options = ServerOptions::new(home.to_path_buf());
    options.session_env = embedded.session_env.clone();
    options.tailscale = embedded.tailscale.clone();
    if let Some(launcher) = &embedded.launcher {
        options.tailnet_launcher = launcher.clone();
    }
    options.host = exposure.bind_host().into();
    options.port = port;
    let app = App::open(options)?;
    let registry = app.default_registry();
    app.serve(registry).await
}
