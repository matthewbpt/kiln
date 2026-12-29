//! This computer's server, a process of its own ([`kiln_server::detached`]) that goes on when the app
//! quits. It is on a stable port, so that the T3 mobile app and other machines can pair with it.
//! When a server of the same home already runs (it holds the home's lock), that one is used,
//! whatever port it is on.
//!
//! Like T3's desktop app's, it listens on loopback only until network access is switched on (saved
//! in `desktop-settings.json`); switching moves the listener on the same port without restarting
//! anything else. Built-in Tailscale (Kiln-only) is a second switch: the server also becomes its
//! own device on the tailnet, again without a restart. Both are switched over the server's control
//! socket ([`kiln_server::control`]), and the server saves the choices itself.

mod lifecycle;
pub use lifecycle::Unasked;

use std::ffi::OsString;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use anyhow::Context as _;
use kiln_build::Build;
use kiln_server::control::{self, NetworkWatch, Reply, Request};
use kiln_server::detached::{self, DetachedServer, StartOptions};
use kiln_server::home_lock::{self, Holder, HomeInUse, HomeLock, LockError};
use kiln_server::network::{NetworkChange, NetworkState};
use kiln_server::{environment, runtime_state, stop};
use tokio::sync::watch;

pub use crate::model::network::Hosting;
use crate::model::network::{LocalServer, ServerAction};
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
    /// Network access and Tailscale can be switched here: an app started the server that runs.
    pub fn controllable(&self) -> bool {
        self.hosting == Hosting::Attached && self.started_by_app
    }
}

#[derive(Debug, Clone)]
pub struct HostOptions {
    pub home: PathBuf,
    /// The port to serve on. `0` picks a free one. When something else holds it the server uses a
    /// free port and says so in [`HostStatus::notice`].
    pub port: u16,
    /// Overrides the saved exposure (not saved) until the server stops or it is switched. Ignored,
    /// with a notice, by a server that no app started.
    pub exposure: Option<Exposure>,
    pub separate: SeparateServer,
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
    /// The process this app started last, if it started any.
    started: std::sync::Mutex<Option<Arc<DetachedServer>>>,
    /// Held while the server is started or stopped.
    changing: tokio::sync::Mutex<()>,
    tailscale: std::sync::Mutex<Vec<std::net::Ipv4Addr>>,
    /// The newest [`NetworkState::revision`] shown.
    revision: std::sync::Mutex<u64>,
    /// The status was set for another server, whose network state is wanted now.
    attached: Arc<tokio::sync::Notify>,
    /// Follows the server's network state; ends with this.
    follower: std::sync::Mutex<tokio::task::JoinSet<()>>,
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
            available: kiln_tailnet::AVAILABLE,
            enabled: saved_tailscale.enabled,
            hostname: hostname.clone(),
            status: None,
        };
        let tailscale = tokio::task::spawn_blocking(network::tailscale_addresses)
            .await
            .unwrap_or_default();

        let mut started = None;
        let start = SeparateStart {
            options: &options,
            exposure,
            environment_id: &environment_id,
            tailscale_hostname: saved_tailscale.enabled.then_some(hostname),
        };
        let settled = start.settle(&mut started).await;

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
            server: LocalServer::default(),
        };
        // One that this app starts gets the flag at its start.
        let found = matches!(settled, Settled::Attached(_));
        settled.show(&mut status, &options);
        let flag = options.exposure.filter(|_| found);
        if let (Some(exposure), false, Some(notice)) =
            (flag, status.started_by_app, &mut status.notice)
        {
            notice.push_str(&format!(" `{}` was ignored.", flag_name(exposure)));
        }
        let to_apply = flag.filter(|_| status.started_by_app);
        let control = Self::finish(options, status, started, tailscale).await;
        if let Some(exposure) = to_apply {
            let change = NetworkChange::Access {
                exposure,
                save: false,
            };
            if let Err(error) = control.change_network(change).await {
                let notice = format!("`{}` was not applied. {error}", flag_name(exposure));
                control
                    .status
                    .send_modify(|status| status.notice = Some(notice));
            }
        }
        control.replace_older().await;
        Ok(control)
    }

    async fn finish(
        options: HostOptions,
        mut status: HostStatus,
        started: Option<DetachedServer>,
        tailscale: Vec<std::net::Ipv4Addr>,
    ) -> Arc<ServerControl> {
        status.endpoints = endpoints(&status, &tailscale);
        let attached = status.hosting == Hosting::Attached;
        let (status, _) = watch::channel(status);
        let control = Arc::new(ServerControl {
            home: options.home.clone(),
            options,
            status,
            started: std::sync::Mutex::new(started.map(Arc::new)),
            changing: tokio::sync::Mutex::new(()),
            tailscale: std::sync::Mutex::new(tailscale),
            revision: std::sync::Mutex::new(0),
            attached: Default::default(),
            follower: Default::default(),
        });
        let weak = Arc::downgrade(&control);
        let watch = match attached {
            true => control.watch_attached().await,
            false => None,
        };
        let follow = follow_attached(weak.clone(), control.attached.clone(), watch);
        control.follower.lock().unwrap().spawn(follow);
        tokio::spawn(lifecycle::follow(weak));
        control
    }

    pub fn status(&self) -> HostStatus {
        self.status.borrow().clone()
    }

    /// Changes when the status does (network access switched, new addresses).
    pub fn watch(&self) -> watch::Receiver<HostStatus> {
        self.status.subscribe()
    }

    /// The loopback address of the server, when one runs.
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
            status.endpoints = endpoints(status, &tailscale);
        });
    }

    /// Saves the choice and moves the server's listener to loopback only or every interface, on the
    /// same port. Nothing else restarts: running turns, provider sessions and connected clients
    /// carry on. Refused unless [`HostStatus::controllable`].
    pub async fn set_remote_access(&self, enabled: bool) -> Result<(), String> {
        self.status.send_modify(|status| status.switching = true);
        let exposure = Exposure::from_remote_access(enabled);
        let save = true;
        let result = self
            .change_network(NetworkChange::Access { exposure, save })
            .await;
        self.status.send_modify(|status| status.switching = false);
        result
    }

    /// Saves the choice and puts the server on the tailnet as its own device, or takes it off,
    /// without a restart. Its progress (sign-in link, address) follows in the status. Refused unless
    /// [`HostStatus::controllable`].
    pub async fn set_tailscale(&self, enabled: bool) -> Result<(), String> {
        self.change_network(NetworkChange::Tailscale { enabled })
            .await
    }

    /// Saves the device name (`None`: `kiln-<this machine>`), made a valid one (`Work Mac` →
    /// `work-mac`). A device that is on rejoins the tailnet under it, without a restart.
    pub async fn set_tailscale_hostname(&self, hostname: Option<String>) -> Result<(), String> {
        self.change_network(NetworkChange::TailscaleHostname { hostname })
            .await
    }

    /// Has the server make the change, and shows what it has then.
    async fn change_network(&self, change: NetworkChange) -> Result<(), String> {
        let status = self.status();
        let state = match status.hosting {
            Hosting::Attached if status.started_by_app => {
                match control::request(&self.home, &Request::ChangeNetwork { change }).await {
                    Ok(Reply::Network(state)) => state,
                    Ok(Reply::Refused { reason }) => return Err(reason),
                    Ok(other) => return Err(format!("The server answered {other:?}.")),
                    Err(error) => return Err(format!("The server did not answer: {error}.")),
                }
            }
            Hosting::Attached => {
                return Err(match change {
                    NetworkChange::Access { .. } => {
                        "This server is run by kiln-server, not by the app: restart it with \
                         `--host 0.0.0.0` (or `--host 127.0.0.1`) to change who can connect."
                    }
                    _ => {
                        "This server is run by kiln-server, not by the app: start it with \
                         `--tailscale` (and `--tailscale-hostname`) to put it on your tailnet."
                    }
                }
                .to_owned());
            }
            Hosting::Stopped => return Err("The server is not running.".to_owned()),
        };
        self.show(state, false);
        Ok(())
    }

    /// Shows the server's network state, unless a newer one is shown already. `first`: of a server
    /// just connected to, which counts afresh.
    fn show(&self, state: NetworkState, first: bool) {
        let mut shown = self.revision.lock().unwrap();
        if !first && state.revision < *shown {
            return;
        }
        *shown = state.revision;
        let addresses = self.tailscale.lock().unwrap().clone();
        self.status.send_if_modified(|status| {
            // Said before it stopped, or by a server that this app doesn't use.
            if status.hosting == Hosting::Stopped {
                return false;
            }
            let before = status.clone();
            status.port = state.port;
            status.exposure = state.exposure;
            status.tailscale = TailnetDevice {
                available: state.tailscale.available,
                enabled: state.tailscale.enabled,
                hostname: state.tailscale.hostname,
                status: state.tailscale.status,
            };
            status.endpoints = endpoints(status, &addresses);
            *status != before
        });
    }

    /// Follows the attached server, and shows what it has now. `None`: it doesn't answer.
    async fn watch_attached(&self) -> Option<NetworkWatch> {
        let connect = async {
            let mut watch = control::watch_network(&self.home).await?;
            let state = watch.next().await?;
            Ok::<_, std::io::Error>((watch, state))
        };
        match tokio::time::timeout(CONTROL_WAIT, connect).await {
            Ok(Ok((watch, state))) => {
                self.show(state, true);
                Some(watch)
            }
            Ok(Err(error)) => {
                tracing::debug!(%error, "following the server's network state");
                None
            }
            Err(_) => None,
        }
    }

    /// Stops the server that an app started, and returns once it has
    /// stopped. An error says why it goes on. The user's own `kiln-server` is never stopped. One
    /// that is being started or restarted is stopped once that is done, so it doesn't come back.
    pub async fn stop_server(&self) -> Result<(), String> {
        self.stop_server_within(stop::PATIENCE).await
    }

    /// `patience`: for the stop itself.
    pub async fn stop_server_within(&self, patience: Duration) -> Result<(), String> {
        let _one = self.changing.lock().await;
        self.show_action(ServerAction::Stop, self.stop_now(patience))
            .await
    }

    /// [`Self::stop_server`] without having asked the user, so only if that cuts nothing off.
    pub async fn stop_server_unasked(&self) -> Result<Unasked, String> {
        let _one = self.changing.lock().await;
        self.do_unasked(ServerAction::Stop).await
    }

    /// The caller holds [`Self::changing`].
    async fn stop_now(&self, patience: Duration) -> Result<(), String> {
        if let Some(pid) = self.apps_server(patience).await? {
            stop::stop_the_apps(&self.home, pid, patience)
                .await
                .map_err(|error| format!("{error:#}"))?;
        }
        self.has_stopped();
        Ok(())
    }

    /// The process ID of the server that has the home now, once it says where it listens: not
    /// always the one this app found at its start. `None`: none has it, as when one is stopping.
    /// An error for one that no app started.
    async fn apps_server(&self, patience: Duration) -> Result<Option<u32>, String> {
        let deadline = Instant::now() + patience;
        while let Some(in_use) = home_lock::in_use(&self.home).map_err(|error| error.to_string())? {
            match in_use.holder {
                Some(Holder {
                    pid,
                    port: Some(port),
                }) if attached_to_an_apps(&self.home, port) => {
                    return Ok(Some(pid));
                }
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
        Ok(None)
    }

    fn has_stopped(&self) {
        self.status.send_modify(|status| {
            status.hosting = Hosting::Stopped;
            status.notice = None;
            status.server.gone();
            status.server.crashed = false;
            status.tailscale.status = None;
            status.endpoints = Vec::new();
        });
    }

    /// Stops the server if this app started it and is to stop it. Any other goes on.
    pub async fn shutdown(&self) {
        let started = self.started.lock().unwrap().clone();
        if let Some(started) = started
            && started.ends_with_starter()
            && !started.end().await
        {
            tracing::error!(pid = started.pid(), "the server did not stop");
        }
    }
}

/// How long a server has to say what its network state is.
const CONTROL_WAIT: Duration = Duration::from_secs(5);
/// How often to look for a server that stopped answering.
const RECONNECT_PAUSE: Duration = Duration::from_secs(1);

/// The app's flag for `exposure`.
fn flag_name(exposure: Exposure) -> &'static str {
    match exposure {
        Exposure::NetworkAccessible => "--remote-access",
        Exposure::LocalOnly => "--local-only",
    }
}

/// Whether the server on `port` is one that an app started.
fn attached_to_an_apps(home: &std::path::Path, port: u16) -> bool {
    runtime_state::read(home).is_some_and(|state| state.port == port && state.started_by_app)
}

/// An attached server's tailnet device, from its runtime file, until it says more itself.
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

/// Goes on with the next server of the home when this one is gone, unless the app has stopped it.
async fn follow_attached(
    control: Weak<ServerControl>,
    attached: Arc<tokio::sync::Notify>,
    mut watch: Option<NetworkWatch>,
) {
    loop {
        let changes = async {
            if let Some(watch) = &mut watch {
                while let Ok(state) = watch.next().await {
                    let Some(control) = control.upgrade() else {
                        return;
                    };
                    control.show(state, false);
                }
            }
            tokio::time::sleep(RECONNECT_PAUSE).await;
        };
        tokio::select! {
            () = changes => {}
            () = attached.notified() => {}
        }
        let Some(control) = control.upgrade() else {
            return;
        };
        watch = match control.status().hosting {
            Hosting::Stopped => None,
            _ => control.watch_attached().await,
        };
    }
}

/// Where this machine's server turned out to run.
enum Settled {
    /// It ran already, on this port.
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
    /// Puts the server, or that there is none, into the status.
    fn show(self, status: &mut HostStatus, options: &HostOptions) {
        match self {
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

fn port_is_used(port: u16, what: &str) -> String {
    format!(
        "Port {port} is used by {what}, so this app's server listens on a free port instead. \
         Devices paired with the usual port need re-pairing."
    )
}

/// How long a server that this app started has to answer. It asks the login shell for its
/// environment first, which alone may take most of a minute.
const START_WAIT: Duration = Duration::from_secs(90);

/// Finds this home's server, or starts one.
struct SeparateStart<'a> {
    options: &'a HostOptions,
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
                Ok(None) => {
                    if let Some(port) = older_server(&self.options.home, self.environment_id).await
                    {
                        return Settled::Attached(port);
                    }
                }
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
                    let program = self.options.separate.program.display();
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
            program: self.options.separate.program.clone(),
            home: self.options.home.clone(),
            host: self.exposure.bind_host().into(),
            port,
            tailscale_hostname: self.tailscale_hostname.clone(),
            env: self.options.separate.env.clone(),
            ends_with_starter: self.options.separate.stop_on_quit,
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

/// What says that it serves `home` without holding its lock: a server from before there was one,
/// such as the one inside an app of that time.
fn without_a_lock(home: &std::path::Path) -> Option<Holder> {
    runtime_state::read(home)
        .filter(|state| state.build.is_none() && kiln_server::process_alive(state.pid))
        .map(|state| Holder {
            pid: state.pid,
            port: Some(state.port),
        })
}

/// How long such a server has to answer, when something listens where it says it does.
const OLDER_WAIT: Duration = Duration::from_secs(5);

/// The port of a server that runs without holding the home's lock. The process ID alone doesn't
/// prove one: another process may have it by now.
async fn older_server(home: &std::path::Path, environment_id: &str) -> Option<u16> {
    let deadline = Instant::now() + OLDER_WAIT;
    loop {
        let port = without_a_lock(home)?.port?;
        match network::probe_port(port, environment_id).await {
            PortProbe::OurServer => return Some(port),
            PortProbe::Occupied { .. } if Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            _ => return None,
        }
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
