//! The app's own server: started in-process on a stable port so the T3 mobile app and other
//! machines can pair with it, or, when a server of the same home already runs (it holds the home's
//! lock), used as it is, whatever port it is on.
//!
//! Like T3's desktop app it listens on loopback only until network access is switched on (saved in
//! `desktop-settings.json`); switching moves the listener on the same port without restarting
//! anything else. Built-in Tailscale (Kiln-only) is a second switch: the server also becomes its
//! own device on the tailnet, again without a restart.
//!
//! With [`HostOptions::separate`] the server is a process of its own instead
//! ([`kiln_server::detached`]), which goes on when the app quits.

mod lifecycle;

use std::ffi::OsString;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Context as _;
use kiln_build::Build;
use kiln_server::detached::{self, DetachedServer, StartOptions};
use kiln_server::home_lock::{self, Holder, HomeInUse, HomeLock, LockError};
use kiln_server::{App, RunningServer, ServerOptions, environment, runtime_state, stop};
use tokio::sync::watch;

use crate::model::network::{LocalServer, ServerProcess};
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
    /// By another process of the same home, which this app uses: the server an app started
    /// ([`HostStatus::started_by_app`]), or the user's own `kiln-server serve`.
    Attached,
    /// Not running; see [`HostStatus::notice`].
    Stopped,
}

#[derive(Debug, Clone, PartialEq)]
pub struct HostStatus {
    pub hosting: Hosting,
    /// The server is a process of its own that this app, or an earlier one, started.
    pub started_by_app: bool,
    /// It stops when this app quits, however that quits ([`SeparateServer::stop_on_quit`]).
    pub stops_on_quit: bool,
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
    /// Its process, and what is happening to it.
    pub server: LocalServer,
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
    /// Run the server as a process of its own. `None`: in this process.
    pub separate: Option<SeparateServer>,
}

impl HostOptions {
    /// The build of the server this app would start.
    fn build(&self) -> &Build {
        self.separate
            .as_ref()
            .map_or(Build::this(), |separate| &separate.build)
    }
}

/// How to start a server that outlives the app.
#[derive(Debug, Clone)]
pub struct SeparateServer {
    /// `kiln-server`.
    pub program: PathBuf,
    /// Its build, which is this app's: a running server of another one is told apart by it.
    pub build: Build,
    /// This app's environment as it was before it took the login shell's: the server reads that
    /// itself, afresh at each start. `None`: this process's.
    pub env: Option<Vec<(OsString, OsString)>>,
    /// Stop the server when this app ends, if this app started it.
    pub stop_on_quit: bool,
}

impl SeparateServer {
    /// The `kiln-server` beside this program, where a build and every package has it.
    pub fn beside_this_program() -> std::io::Result<SeparateServer> {
        Ok(SeparateServer {
            program: std::env::current_exe()?.with_file_name("kiln-server"),
            build: Build::this().clone(),
            env: None,
            stop_on_quit: false,
        })
    }
}

pub struct ServerControl {
    home: PathBuf,
    /// What the server was started with, to start it again.
    options: HostOptions,
    status: watch::Sender<HostStatus>,
    /// Serializes switches and holds the in-process server.
    running: tokio::sync::Mutex<Option<RunningServer>>,
    /// The process this app started last, if the server is one.
    started: std::sync::Mutex<Option<Arc<DetachedServer>>>,
    /// Held while the server is started or stopped as a process of its own.
    changing: tokio::sync::Mutex<()>,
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

        let mut started = None;
        let settled = loop {
            if let Some(separate) = &options.separate {
                let start = SeparateStart {
                    options: &options,
                    separate,
                    exposure,
                    environment_id: &environment_id,
                    tailscale_hostname: embedded.tailscale.as_ref().map(|t| t.hostname.clone()),
                };
                break start.settle(&mut started).await;
            }
            let error = match settle(&options, exposure, &environment_id, &embedded).await {
                Ok(settled) => break settled,
                Err(error) => error,
            };
            let Some(in_use) = error.downcast_ref::<HomeInUse>() else {
                break Settled::Stopped(format!("The server could not start: {error:#}"));
            };
            match find_holder(in_use.clone(), &environment_id).await {
                Found::Server(port) => break Settled::Attached(port),
                Found::Gone => {}
                Found::Unreachable(reason) => break Settled::Stopped(reason),
            }
        };

        let mut status = HostStatus {
            hosting: Hosting::Stopped,
            started_by_app: false,
            stops_on_quit: started
                .as_ref()
                .is_some_and(DetachedServer::ends_with_starter),
            environment_id,
            port: options.port,
            exposure,
            notice: None,
            endpoints: Vec::new(),
            switching: false,
            tailscale: tailscale_state,
            server: LocalServer {
                can_start: options.separate.is_some(),
                ..LocalServer::default()
            },
        };
        let mut server = None;
        match settled {
            Settled::Embedded { running, notice } => {
                status.hosting = Hosting::Embedded;
                status.port = running.local_addr().port();
                status.notice = notice;
                status.server.process = Some(ServerProcess {
                    pid: std::process::id(),
                    version: Some(Build::this().version.clone()),
                    build: Some(Build::this().clone()),
                    started_at: Some(chrono::Utc::now()),
                });
                server = Some(*running);
            }
            settled => settled.show(&mut status, &options),
        }
        Ok(Self::finish(options, status, server, started, tailscale))
    }

    fn finish(
        options: HostOptions,
        mut status: HostStatus,
        server: Option<RunningServer>,
        started: Option<DetachedServer>,
        tailscale: Vec<std::net::Ipv4Addr>,
    ) -> Arc<ServerControl> {
        status.endpoints = endpoints(&status, &tailscale);
        let tailnet = server.as_ref().map(RunningServer::tailnet_status);
        let (status, _) = watch::channel(status);
        let separate = server.is_none();
        let control = Arc::new(ServerControl {
            home: options.home.clone(),
            options,
            status,
            running: tokio::sync::Mutex::new(server),
            started: std::sync::Mutex::new(started.map(Arc::new)),
            changing: tokio::sync::Mutex::new(()),
            tailscale: std::sync::Mutex::new(tailscale),
        });
        if let Some(tailnet) = tailnet {
            tokio::spawn(follow_tailnet(Arc::downgrade(&control), tailnet));
        }
        if separate {
            tokio::spawn(lifecycle::follow(Arc::downgrade(&control)));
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
            (Hosting::Attached, _) if before.started_by_app => {
                return Err(SEPARATE_IS_FIXED.to_owned());
            }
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
        let status = self.status();
        match (status.hosting, running) {
            (Hosting::Embedded, Some(server)) => Ok(server),
            (Hosting::Attached, _) if status.started_by_app => Err(SEPARATE_IS_FIXED.to_owned()),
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

    /// Resolves when `kiln-server stop` asks the in-process server to stop; never for any other
    /// server, which acts on that itself.
    pub async fn stop_requested(&self) {
        let requests = self
            .running
            .lock()
            .await
            .as_ref()
            .map(RunningServer::stop_requests);
        match requests {
            Some(mut requests) => requests.requested().await,
            None => std::future::pending().await,
        }
    }

    /// Stops the server that an app started as a process of its own, and returns once it has
    /// stopped. An error says why it goes on. The user's own `kiln-server` is never stopped.
    pub async fn stop_server(&self) -> Result<(), String> {
        self.stop_server_within(stop::PATIENCE).await
    }

    pub async fn stop_server_within(&self, patience: Duration) -> Result<(), String> {
        let deadline = Instant::now() + patience;
        // Whose server has the home now, once it says where it listens: not always the one this
        // app found at its start. One that is stopping leaves the home free.
        while let Some(in_use) = home_lock::in_use(&self.home).map_err(|error| error.to_string())? {
            match in_use.holder {
                Some(Holder {
                    port: Some(port), ..
                }) if attached_to_an_apps(&self.home, port) => break,
                Some(Holder { port: Some(_), .. }) => {
                    return Err(
                        "The server was not started by the app: stop it where it was \
                                started, or with `kiln-server stop`."
                            .to_owned(),
                    );
                }
                _ if Instant::now() >= deadline => {
                    return Err("The server is still starting or stopping.".to_owned());
                }
                _ => tokio::time::sleep(Duration::from_millis(50)).await,
            }
        }
        stop::stop(&self.home, patience)
            .await
            .map_err(|error| format!("{error:#}"))?;
        self.status.send_modify(|status| {
            status.hosting = Hosting::Stopped;
            status.notice = None;
            status.server.gone();
            status.server.crashed = false;
            status.tailscale.status = None;
            status.endpoints = Vec::new();
        });
        Ok(())
    }

    /// Stops the in-process server (if any) and its providers, or the separate one that this app
    /// started and is to stop. Any other goes on. A second call waits for the first.
    pub async fn shutdown(&self) {
        let mut running = self.running.lock().await;
        if let Some(server) = running.take() {
            server.shutdown().await;
        }
        let started = self.started.lock().unwrap().clone();
        if let Some(started) = started
            && started.ends_with_starter()
            && !started.end().await
        {
            tracing::error!(pid = started.pid(), "the server did not stop");
        }
    }
}

const SEPARATE_IS_FIXED: &str = "The server runs as a process of its own (`--separate-server`), \
     where this can't be switched yet. The saved setting applies when it starts.";

/// Whether the server on `port` is one that an app started.
fn attached_to_an_apps(home: &std::path::Path, port: u16) -> bool {
    runtime_state::read(home).is_some_and(|state| state.port == port && state.started_by_app)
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

/// Where this machine's server turned out to run.
enum Settled {
    Embedded {
        running: Box<RunningServer>,
        /// Why it is not on the usual port.
        notice: Option<String>,
    },
    /// Another process runs it, on this port.
    Attached(u16),
    /// The process that this app has just started, on this port.
    Separate {
        port: u16,
        /// Why it is not on the usual port.
        notice: Option<String>,
    },
    /// Nowhere, and why.
    Stopped(String),
}

impl Settled {
    /// Puts a server that is a process of its own, or none, into the status.
    fn show(self, status: &mut HostStatus, options: &HostOptions) {
        match self {
            // Shown by who holds it.
            Settled::Embedded { .. } => {}
            Settled::Attached(port) => status.attach(options, port),
            Settled::Separate { port, notice } => {
                status.attach(options, port);
                status.started_by_app = true;
                status.notice = notice;
            }
            Settled::Stopped(reason) => {
                let log = detached::log_file(&options.home);
                status.hosting = Hosting::Stopped;
                status.notice = Some(reason);
                status.server = LocalServer {
                    log: log.exists().then_some(log),
                    ..status.server.next()
                };
            }
        }
    }
}

/// Uses the server of this home on the usual port, or starts one: there, or on a free port when
/// something else has it. Fails with [`HomeInUse`] when this home's server is somewhere else.
async fn settle(
    options: &HostOptions,
    exposure: Exposure,
    environment_id: &str,
    embedded: &EmbeddedSetup,
) -> anyhow::Result<Settled> {
    let start = |port| start_embedded(&options.home, exposure, port, embedded);
    let port = options.port;
    let probe = match port {
        0 => PortProbe::Free,
        port => network::probe_port(port, environment_id).await,
    };
    match probe {
        PortProbe::OurServer => return Ok(Settled::Attached(port)),
        PortProbe::Occupied { what } => {
            return Ok(Settled::Embedded {
                running: Box::new(start(0).await?),
                notice: Some(port_is_used(port, &what)),
            });
        }
        PortProbe::Free => {}
    }
    let (running, notice) = match start(port).await {
        Ok(running) => (running, None),
        // A port taken between the probe and the bind: same fallback.
        Err(error) if port != 0 && is_address_in_use(&error) => {
            let running = start(0).await?;
            let notice = format!(
                "Port {port} is in use, so this app's server listens on port {} instead.",
                running.local_addr().port()
            );
            (running, Some(notice))
        }
        Err(error) => return Err(error),
    };
    Ok(Settled::Embedded {
        running: Box::new(running),
        notice,
    })
}

fn port_is_used(port: u16, what: &str) -> String {
    format!(
        "Port {port} is used by {what}, so this app's server listens on a free port instead. \
         Devices paired with the usual port need re-pairing."
    )
}

/// How long a server that this app started has to answer. It asks the login shell for its
/// environment first, which alone may take most of a minute.
const START_WAIT: Duration = Duration::from_secs(90);

/// Finds this home's server, or starts one in a process of its own.
struct SeparateStart<'a> {
    options: &'a HostOptions,
    separate: &'a SeparateServer,
    exposure: Exposure,
    environment_id: &'a str,
    tailscale_hostname: Option<String>,
}

impl SeparateStart<'_> {
    /// `started` gets the process this app started, also when that does not answer.
    async fn settle(&self, started: &mut Option<DetachedServer>) -> Settled {
        let usual = self.options.port;
        let mut lost_the_port = false;
        loop {
            match home_lock::in_use(&self.options.home) {
                Ok(None) => {}
                Ok(Some(in_use)) => match find_holder(in_use, self.environment_id).await {
                    Found::Server(port) => return Settled::Attached(port),
                    Found::Gone => continue,
                    Found::Unreachable(reason) => return Settled::Stopped(reason),
                },
                Err(error) => return self.failed(&format!("reading its lock: {error}")),
            }
            let probe = match usual {
                0 => PortProbe::Free,
                port => network::probe_port(port, self.environment_id).await,
            };
            let (port, notice) = match probe {
                PortProbe::OurServer => return Settled::Attached(usual),
                PortProbe::Occupied { what } => (0, Some(port_is_used(usual, &what))),
                PortProbe::Free => (usual, None),
            };
            let server = match self.start(port) {
                Ok(server) => server,
                Err(error) => {
                    let program = self.separate.program.display();
                    return self.failed(&format!("{program}: {error}"));
                }
            };
            let answered = self.answer(&server).await;
            let failure = server.failure();
            let ended = server.exited().is_some();
            if answered.is_some() || !ended {
                *started = Some(server);
            }
            match answered {
                Some(port) => return Settled::Separate { port, notice },
                None if !ended => {
                    let waited = START_WAIT.as_secs();
                    return self.failed(&format!("it has not answered for {waited} seconds"));
                }
                None => {}
            }
            // Another app's server was first.
            if matches!(home_lock::in_use(&self.options.home), Ok(Some(_))) {
                continue;
            }
            // Something took the port between the probe and the start.
            if port != 0
                && !lost_the_port
                && network::probe_port(port, self.environment_id).await != PortProbe::Free
            {
                lost_the_port = true;
                continue;
            }
            return self.failed(&failure);
        }
    }

    fn start(&self, port: u16) -> std::io::Result<DetachedServer> {
        DetachedServer::start(&StartOptions {
            program: self.separate.program.clone(),
            home: self.options.home.clone(),
            host: self.exposure.bind_host().into(),
            port,
            tailscale_hostname: self.tailscale_hostname.clone(),
            env: self.separate.env.clone(),
            ends_with_starter: self.separate.stop_on_quit,
        })
    }

    /// The port `server` answers on, unless it ends or takes too long.
    async fn answer(&self, server: &DetachedServer) -> Option<u16> {
        let deadline = Instant::now() + START_WAIT;
        while server.exited().is_none() && Instant::now() < deadline {
            if let Some(state) = runtime_state::read(&self.options.home)
                && state.pid == server.pid()
                && network::probe_port(state.port, self.environment_id).await
                    == PortProbe::OurServer
            {
                return Some(state.port);
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        None
    }

    fn failed(&self, reason: &str) -> Settled {
        let mut notice = format!("The server could not start: {reason}.");
        let log = detached::log_file(&self.options.home);
        if log.exists() {
            notice.push_str(&format!(" Its log is {}.", log.display()));
        }
        Settled::Stopped(notice)
    }
}

/// How long another server of this home has to answer, if it is starting, or to end, if stopping.
const HOLDER_WAIT: Duration = Duration::from_secs(30);
/// How long a server that says it listens may refuse connections, as it does for a moment while
/// it switches network access.
const REFUSED_WAIT: Duration = Duration::from_secs(3);

enum Found {
    /// It answers on this port.
    Server(u16),
    /// It went away: the home is free.
    Gone,
    Unreachable(String),
}

/// Waits until the server that holds the home answers.
async fn find_holder(mut in_use: HomeInUse, environment_id: &str) -> Found {
    let deadline = Instant::now() + HOLDER_WAIT;
    let mut refused_since = None;
    loop {
        let mut refused = false;
        if let Some(port) = in_use.holder.and_then(|holder| holder.port) {
            match network::probe_port(port, environment_id).await {
                PortProbe::OurServer => return Found::Server(port),
                PortProbe::Free => refused = true,
                // Listening, but not answering yet.
                PortProbe::Occupied { .. } => {}
            }
        }
        let now = Instant::now();
        if !refused {
            refused_since = None;
        }
        let gave_up =
            refused && now.duration_since(*refused_since.get_or_insert(now)) >= REFUSED_WAIT;
        if gave_up || now >= deadline {
            return Found::Unreachable(format!(
                "{in_use}, which does not answer on 127.0.0.1. Stop that server, or start it with \
                 `--host 127.0.0.1` or `--host 0.0.0.0`."
            ));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        match HomeLock::acquire(&in_use.home) {
            Err(LockError::InUse(still)) => in_use = still,
            // Free, or a failure that starting a server will report.
            _ => return Found::Gone,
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
