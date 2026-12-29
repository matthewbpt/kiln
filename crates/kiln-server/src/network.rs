//! Who can reach the running server: network access, and its own device on the tailnet (built-in
//! Tailscale). Both can be switched while it runs, and the choice is saved for the next start.
//!
//! The desktop app asks for that, over the control socket ([`crate::control`]) or, with the server
//! in its own process, directly. No RPC method does, so paired devices can't.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};

use anyhow::Context as _;
use serde::{Deserialize, Serialize};
use tokio::sync::watch;

use crate::listener::RebindHandle;
use crate::tailnet::Tailnet;
use crate::{ServerState, TailscaleOptions};

/// Who may connect: this machine only, or anyone who can reach the port (and holds a
/// credential). Off by default, as in T3.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum Exposure {
    #[default]
    #[serde(rename = "local-only")]
    LocalOnly,
    #[serde(rename = "network-accessible")]
    NetworkAccessible,
}

impl Exposure {
    pub fn from_remote_access(enabled: bool) -> Self {
        if enabled {
            Exposure::NetworkAccessible
        } else {
            Exposure::LocalOnly
        }
    }

    pub fn is_remote(self) -> bool {
        self == Exposure::NetworkAccessible
    }

    /// The address the server binds: loopback, or every interface.
    pub fn bind_host(self) -> &'static str {
        match self {
            Exposure::LocalOnly => "127.0.0.1",
            Exposure::NetworkAccessible => "0.0.0.0",
        }
    }
}

/// `<home>/desktop-settings.json`, with T3's key (`serverExposureMode`) and Kiln's own.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DesktopSettings {
    #[serde(default)]
    pub server_exposure_mode: Exposure,
    /// Kiln-only: built-in Tailscale (T3 has no such key).
    #[serde(
        default,
        rename = "kilnBuiltInTailscale",
        skip_serializing_if = "Option::is_none"
    )]
    pub built_in_tailscale: Option<TailscaleSetting>,
}

/// The server as its own tailnet device (Settings → Sharing & access → Built-in Tailscale).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TailscaleSetting {
    pub enabled: bool,
    /// The device name chosen in Settings; `None`: `kiln-<this machine's name>`, which follows
    /// the machine if it is renamed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hostname: Option<String>,
}

impl TailscaleSetting {
    /// The name the device asks for.
    pub fn effective_hostname(&self) -> String {
        self.hostname
            .clone()
            .unwrap_or_else(crate::tailnet::default_hostname)
    }
}

impl DesktopSettings {
    /// Built-in Tailscale's setting, off when never set.
    pub fn tailscale(&self) -> TailscaleSetting {
        self.built_in_tailscale.clone().unwrap_or_default()
    }

    /// Loads the settings, changes them and saves them, keeping what `change` does not touch.
    pub fn update(home: &Path, change: impl FnOnce(&mut DesktopSettings)) -> std::io::Result<()> {
        let mut settings = DesktopSettings::load(home);
        change(&mut settings);
        settings.save(home)
    }
}

pub const DESKTOP_SETTINGS_FILE: &str = "desktop-settings.json";

impl DesktopSettings {
    /// Missing or unreadable settings are the defaults.
    pub fn load(home: &Path) -> Self {
        std::fs::read(home.join(DESKTOP_SETTINGS_FILE))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, home: &Path) -> std::io::Result<()> {
        let path: PathBuf = home.join(DESKTOP_SETTINGS_FILE);
        let temp = home.join(format!(".{DESKTOP_SETTINGS_FILE}.{}", std::process::id()));
        std::fs::write(&temp, serde_json::to_vec_pretty(self)?)?;
        std::fs::rename(temp, path)
    }
}

/// What is in effect now, which may differ from what is saved.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NetworkState {
    /// Higher for a newer state of the same server.
    pub revision: u64,
    pub port: u16,
    pub exposure: Exposure,
    pub tailscale: TailscaleState,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TailscaleState {
    /// This server has Tailscale built in.
    pub available: bool,
    pub enabled: bool,
    /// The device name it has, or would ask for.
    pub hostname: String,
    /// What the device is doing (`None`: off).
    pub status: Option<kiln_tailnet::Status>,
}

/// What the app may ask for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "setting", rename_all = "camelCase")]
pub enum NetworkChange {
    /// `save: false`: only until the server stops or this is changed again.
    Access {
        exposure: Exposure,
        save: bool,
    },
    Tailscale {
        enabled: bool,
    },
    /// `None`: `kiln-<this machine>`. Made a valid name (`Work Mac` → `work-mac`); a device that is
    /// on rejoins the tailnet under it.
    TailscaleHostname {
        hostname: Option<String>,
    },
}

/// What was last set, as opposed to what the tailnet device reports.
#[derive(Debug, Clone)]
struct Chosen {
    addr: SocketAddr,
    tailscale: bool,
    hostname: String,
}

/// The running server's network settings.
pub struct Network {
    state: Arc<ServerState>,
    rebinder: RebindHandle,
    tailnet: Tailnet,
    tailscale_available: bool,
    chosen: watch::Sender<Chosen>,
    /// The newest state given out.
    latest: Mutex<Option<NetworkState>>,
    /// One change at a time.
    turn: tokio::sync::Mutex<()>,
    closed: AtomicBool,
}

impl Network {
    /// For a server that listens on `addr`, whose `tailnet` was started with `tailscale`.
    pub(crate) fn new(
        state: Arc<ServerState>,
        rebinder: RebindHandle,
        addr: SocketAddr,
        tailnet: Tailnet,
        tailscale: Option<&TailscaleOptions>,
    ) -> Network {
        let hostname = match tailscale {
            Some(options) => options.hostname.clone(),
            None => DesktopSettings::load(&state.home)
                .tailscale()
                .effective_hostname(),
        };
        Network {
            rebinder,
            tailscale_available: tailnet.available(),
            tailnet,
            chosen: watch::channel(Chosen {
                addr,
                tailscale: tailscale.is_some(),
                hostname,
            })
            .0,
            state,
            latest: Mutex::new(None),
            turn: tokio::sync::Mutex::new(()),
            closed: AtomicBool::new(false),
        }
    }

    pub(crate) fn local_addr(&self) -> SocketAddr {
        self.chosen.borrow().addr
    }

    /// Whether apps may change it over the control socket.
    pub(crate) fn started_by_app(&self) -> bool {
        self.state.runtime.lock().unwrap().started_by_app
    }

    pub fn state(&self) -> NetworkState {
        let mut latest = self.latest.lock().unwrap();
        let chosen = self.chosen.borrow().clone();
        let status = self.state.tailnet_status.borrow().clone();
        let mut now = NetworkState {
            revision: latest.as_ref().map_or(1, |latest| latest.revision),
            port: chosen.addr.port(),
            exposure: Exposure::from_remote_access(!chosen.addr.ip().is_loopback()),
            tailscale: TailscaleState {
                // A device that was asked for says why it is missing.
                available: self.tailscale_available || status.is_some(),
                enabled: chosen.tailscale,
                hostname: chosen.hostname,
                status,
            },
        };
        if latest.as_ref().is_some_and(|latest| *latest != now) {
            now.revision += 1;
        }
        *latest = Some(now.clone());
        now
    }

    /// The state now and as it changes.
    pub fn watch(self: &Arc<Self>) -> NetworkChanges {
        NetworkChanges {
            network: Arc::downgrade(self),
            chosen: self.chosen.subscribe(),
            tailnet: self.state.tailnet_status.subscribe(),
            seen: None,
        }
    }

    /// Makes the change, without stopping anything else, and saves it unless told not to. The
    /// state after it, or why it was not made.
    pub async fn change(&self, change: NetworkChange) -> Result<NetworkState, String> {
        let _turn = self.turn.lock().await;
        if self.closed.load(Ordering::Acquire) {
            return Err("The server is stopping.".to_owned());
        }
        match change {
            NetworkChange::Access { exposure, save } => {
                if self.state().exposure != exposure {
                    self.rebind(exposure.bind_host())
                        .await
                        .map_err(|error| format!("Could not change who can connect: {error:#}"))?;
                }
                if save {
                    self.save(|settings| settings.server_exposure_mode = exposure)?;
                }
            }
            NetworkChange::Tailscale { enabled } => {
                let setting = DesktopSettings::load(&self.state.home).tailscale();
                let hostname = setting.effective_hostname();
                self.put_on_tailnet(enabled.then(|| TailscaleOptions::named(hostname)))
                    .await?;
                self.save(|settings| {
                    settings.built_in_tailscale = Some(TailscaleSetting { enabled, ..setting });
                })?;
            }
            NetworkChange::TailscaleHostname { hostname } => {
                let name = match hostname.as_deref().map(str::trim).filter(|n| !n.is_empty()) {
                    Some(name) => Some(kiln_tailnet::device_name(name).ok_or_else(|| {
                        format!("{name:?} is not a device name: use letters, digits and dashes.")
                    })?),
                    None => None,
                };
                let setting = TailscaleSetting {
                    hostname: name.filter(|name| *name != crate::tailnet::default_hostname()),
                    ..DesktopSettings::load(&self.state.home).tailscale()
                };
                let hostname = setting.effective_hostname();
                let chosen = self.chosen.borrow().clone();
                if chosen.tailscale && chosen.hostname != hostname {
                    self.put_on_tailnet(Some(TailscaleOptions::named(hostname.clone())))
                        .await?;
                }
                self.chosen.send_modify(|chosen| chosen.hostname = hostname);
                self.save(|settings| settings.built_in_tailscale = Some(setting))?;
            }
        }
        Ok(self.state())
    }

    fn save(&self, change: impl FnOnce(&mut DesktopSettings)) -> Result<(), String> {
        DesktopSettings::update(&self.state.home, change)
            .map_err(|error| format!("Could not save the setting: {error}"))
    }

    async fn put_on_tailnet(&self, options: Option<TailscaleOptions>) -> Result<(), String> {
        self.set_tailscale(options)
            .await
            .map_err(|error| format!("Built-in Tailscale did not start: {error:#}"))
    }

    pub(crate) async fn set_tailscale(
        &self,
        options: Option<TailscaleOptions>,
    ) -> anyhow::Result<()> {
        let hostname = options.as_ref().map(|options| options.hostname.clone());
        self.tailnet.set(options).await?;
        self.chosen.send_modify(|chosen| {
            chosen.tailscale = hostname.is_some();
            if let Some(hostname) = hostname {
                chosen.hostname = hostname;
            }
        });
        Ok(())
    }

    pub(crate) async fn rebind(&self, host: &str) -> anyhow::Result<SocketAddr> {
        let addr = self
            .rebinder
            .rebind(host)
            .await
            .with_context(|| format!("listening on {host}:{}", self.local_addr().port()))?;
        self.chosen.send_modify(|chosen| chosen.addr = addr);
        self.state
            .update_runtime(|runtime| {
                runtime.host = host.to_owned();
                runtime.port = addr.port();
            })
            .context("writing runtime state")?;
        Ok(addr)
    }

    /// Takes the device off the tailnet for good: later changes are refused.
    pub(crate) async fn close(&self) {
        self.closed.store(true, Ordering::Release);
        let _turn = self.turn.lock().await;
        let _ = self.tailnet.set(None).await;
    }
}

/// See [`Network::watch`]. Does not keep the server's state alive.
pub struct NetworkChanges {
    network: Weak<Network>,
    chosen: watch::Receiver<Chosen>,
    tailnet: watch::Receiver<Option<kiln_tailnet::Status>>,
    seen: Option<u64>,
}

impl NetworkChanges {
    /// The state at once, then each newer one. `None` once the server is gone.
    pub async fn next(&mut self) -> Option<NetworkState> {
        loop {
            self.chosen.mark_unchanged();
            self.tailnet.mark_unchanged();
            let state = self.network.upgrade()?.state();
            if self.seen != Some(state.revision) {
                self.seen = Some(state.revision);
                return Some(state);
            }
            tokio::select! {
                changed = self.chosen.changed() => changed.ok()?,
                changed = self.tailnet.changed() => changed.ok()?,
            }
        }
    }
}
