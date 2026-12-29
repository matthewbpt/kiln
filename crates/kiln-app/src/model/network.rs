//! Network access to this computer's own server, as Settings shows it: the addresses it answers
//! on, built-in Tailscale, the paired devices (with revoke), and the link that pairs another one.

use chrono::{DateTime, Utc};
use kiln_build::Build;
use kiln_server::control::Work;

/// How this computer's server runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hosting {
    /// By a process of its own, which the app uses.
    Attached,
    Stopped,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AddressKind {
    /// This computer only.
    ThisMachine,
    /// The local network.
    LocalNetwork,
    Tailscale,
    Vpn,
}

/// One address the server answers on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Address {
    pub kind: AddressKind,
    pub label: String,
    pub description: String,
    /// `http://host:port`.
    pub url: String,
}

/// A paired device's session.
#[derive(Clone, Debug, PartialEq)]
pub struct PairedDevice {
    pub session_id: String,
    pub label: String,
    /// `desktop`, `mobile`, …
    pub device_type: String,
    pub os: Option<String>,
    pub connected: bool,
    /// This app's own session: it cannot be revoked from here.
    pub current: bool,
    pub issued_at: DateTime<Utc>,
    pub last_connected_at: Option<DateTime<Utc>>,
}

/// A pairing code that has been made but not used.
#[derive(Clone, Debug, PartialEq)]
pub struct PendingPairing {
    pub id: String,
    pub label: Option<String>,
    pub expires_at: DateTime<Utc>,
}

/// What the user can have the app do to this computer's server.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ServerAction {
    Start,
    Stop,
    Restart,
}

/// The process that runs this computer's server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServerProcess {
    pub pid: u32,
    /// `None`: a server from before it said.
    pub version: Option<String>,
    /// `None`: a server from before builds could be told apart.
    pub build: Option<Build>,
    pub started_at: Option<DateTime<Utc>>,
}

/// How a server's build compares with this app's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Age {
    Older,
    /// Or of the very same moment. The app never replaces such a server by itself.
    Newer,
}

/// What a restart of the server would cut off.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum CutsOff {
    #[default]
    NotAskedYet,
    /// The server can't tell, as those from before this could be asked.
    Unknown,
    Work(Work),
}

/// The server that runs is from another build than this app.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OtherBuild {
    pub age: Age,
    pub cuts_off: CutsOff,
}

impl OtherBuild {
    /// `None`: `server` is of the app's own build, `app`.
    pub fn of(server: Option<&Build>, app: &Build) -> Option<OtherBuild> {
        let age = match server {
            Some(server) if server == app => return None,
            Some(server) if !app.is_newer_than(server) => Age::Newer,
            _ => Age::Older,
        };
        Some(OtherBuild {
            age,
            cuts_off: CutsOff::default(),
        })
    }
}

/// This computer's server as something that runs, and ends.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LocalServer {
    /// `None`: none runs, or it could not be told which.
    pub process: Option<ServerProcess>,
    /// What the app is doing to it.
    pub action: Option<ServerAction>,
    /// It ended without being stopped; [`NetworkAccess::notice`] says how.
    pub crashed: bool,
    /// The app can start one, as a process of its own.
    pub can_start: bool,
    /// The server that runs is not of this app's build.
    pub other_build: Option<OtherBuild>,
    /// Why this app's own server could not take over from the one that runs.
    pub cant_restart: Option<String>,
    /// The app restarts it as soon as that cuts nothing off.
    pub waits_for_idle: bool,
    /// Why the app did not replace it when it would have, in a sentence.
    pub not_replaced: Option<String>,
    /// The app has put it in the place of one from another build, without being asked just then.
    pub replaced_another: bool,
    /// The log of a server that an app started.
    pub log: Option<std::path::PathBuf>,
}

impl LocalServer {
    /// Its process has ended.
    pub fn gone(&mut self) {
        self.process = None;
        self.other_build = None;
        self.cant_restart = None;
        self.waits_for_idle = false;
        self.not_replaced = None;
        self.replaced_another = false;
    }

    /// What stays true when another server, or none, takes this one's place.
    pub fn next(&self) -> LocalServer {
        LocalServer {
            action: self.action,
            can_start: self.can_start,
            ..LocalServer::default()
        }
    }
}

/// What Settings shows about this computer's server.
#[derive(Clone, Debug, PartialEq)]
pub struct NetworkAccess {
    pub hosting: Hosting,
    /// The server is a process of its own that this app, or an earlier one, started.
    pub started_by_app: bool,
    /// It stops when this app quits.
    pub stops_on_quit: bool,
    pub port: u16,
    /// Whether devices on the network (not just this computer) can connect now.
    pub remote_access: bool,
    /// Network access is being switched.
    pub switching: bool,
    /// Why the server is not where it was expected, or not running.
    pub notice: Option<String>,
    pub addresses: Vec<Address>,
    pub devices: Vec<PairedDevice>,
    pub pending: Vec<PendingPairing>,
    /// The device list could not be read (this app's session lacks the access scope, or the
    /// server is unreachable).
    pub devices_error: Option<String>,
    /// Built-in Tailscale; `None` when this build has no Tailscale built in.
    pub tailscale: Option<BuiltInTailscale>,
    /// Its process, for the Server section.
    pub server: LocalServer,
}

/// The server as its own device on the tailnet (Kiln-only).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BuiltInTailscale {
    /// The switch as saved.
    pub enabled: bool,
    /// The device name (`kiln` → `kiln.<tailnet>.ts.net`).
    pub hostname: String,
    pub state: TailnetState,
    /// Only when this app, or an earlier one, started the server.
    pub can_toggle: bool,
}

/// What the tailnet device is doing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TailnetState {
    Off,
    Starting,
    /// Waiting for someone to sign in at `url` (on its way when `None`).
    SignIn {
        url: Option<String>,
    },
    /// The tailnet's admin has to approve the device.
    Approval,
    /// On the tailnet at `url` (`https://kiln.tail1234.ts.net`).
    Serving {
        url: String,
    },
    Failed {
        reason: String,
    },
}

impl TailnetState {
    pub fn from_status(status: Option<&kiln_tailnet::Status>) -> TailnetState {
        use kiln_tailnet::Status;
        match status {
            None | Some(Status::Stopped) => TailnetState::Off,
            Some(Status::Starting) => TailnetState::Starting,
            Some(Status::NeedsLogin { url }) => TailnetState::SignIn { url: url.clone() },
            Some(Status::NeedsApproval) => TailnetState::Approval,
            Some(status @ Status::Running { .. }) => match status.https_url() {
                Some(url) => TailnetState::Serving { url },
                None => TailnetState::Starting,
            },
            Some(Status::Failed { reason }) => TailnetState::Failed {
                reason: reason.clone(),
            },
        }
    }

    /// One line for Settings.
    pub fn describe(&self) -> String {
        match self {
            TailnetState::Off => "Off.".to_owned(),
            TailnetState::Starting => "Connecting to Tailscale…".to_owned(),
            TailnetState::SignIn { url: Some(_) } => {
                "Sign in to add this server to your tailnet.".to_owned()
            }
            TailnetState::SignIn { url: None } => "Waiting for a sign-in link…".to_owned(),
            TailnetState::Approval => {
                "Signed in. Approve the device in the Tailscale admin console.".to_owned()
            }
            TailnetState::Serving { url } => format!("On your tailnet at {url}"),
            TailnetState::Failed { reason } => format!("Not serving: {reason}"),
        }
    }
}

impl NetworkAccess {
    /// Network access can be switched here only when this app, or an earlier one, started the
    /// server.
    pub fn can_toggle(&self) -> bool {
        self.controllable() && !self.switching
    }

    fn controllable(&self) -> bool {
        self.can_stop()
    }

    /// Why network access can't be switched here, when it can't.
    pub fn access_is_fixed(&self) -> Option<&'static str> {
        self.fixed("Set by how kiln-server was started (`--host 0.0.0.0` or `--host 127.0.0.1`).")
    }

    /// Why built-in Tailscale can't be switched here, when it can't.
    pub fn tailscale_is_fixed(&self) -> Option<&'static str> {
        self.fixed("Set by how kiln-server was started (`--tailscale` and `--tailscale-hostname`).")
    }

    fn fixed(&self, by_the_user: &'static str) -> Option<&'static str> {
        match self.hosting {
            Hosting::Stopped => Some("Unavailable while the server is not running."),
            _ if self.controllable() => None,
            _ => Some(by_the_user),
        }
    }

    /// The server goes on when this app quits.
    pub fn outlives_the_app(&self) -> bool {
        self.hosting == Hosting::Attached && !self.stops_on_quit
    }

    /// The app may stop the server: a process of its own that an app started, not the user.
    pub fn can_stop(&self) -> bool {
        self.hosting == Hosting::Attached && self.started_by_app
    }

    /// Quitting can stop the server too: also one that is only just being started or restarted,
    /// which would otherwise go on without the app.
    pub fn can_stop_on_quit(&self) -> bool {
        self.can_stop() || self.server.action.is_some()
    }

    /// The address a pairing link is made for when none is picked: the first beyond this
    /// computer, else loopback.
    pub fn default_address(&self) -> Option<&Address> {
        self.addresses
            .iter()
            .find(|address| address.kind != AddressKind::ThisMachine)
            .or_else(|| self.addresses.first())
    }

    pub fn other_devices(&self) -> usize {
        self.devices.iter().filter(|device| !device.current).count()
    }
}

/// A pairing link just made: scan the QR code or paste the link into the other device.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CreatedPairing {
    /// `http://host:port/pair#token=CODE`.
    pub url: String,
    /// `t3code://pair?pairingUrl=…`, which the T3 mobile app opens.
    pub app_link: String,
    /// The address the link points at.
    pub base_url: String,
    pub expires_at: DateTime<Utc>,
}

/// "Last seen" wording for a device row.
pub fn last_seen(device: &PairedDevice, now: DateTime<Utc>) -> String {
    if device.connected {
        return "Connected now".to_owned();
    }
    match device.last_connected_at {
        None => "Never connected".to_owned(),
        Some(at) => {
            let minutes = (now - at).num_minutes().max(0);
            let ago = if minutes < 1 {
                "just now".to_owned()
            } else if minutes < 60 {
                format!("{minutes} min ago")
            } else if minutes < 60 * 24 {
                format!("{} h ago", minutes / 60)
            } else {
                format!("{} d ago", minutes / (60 * 24))
            };
            format!("Last connected {ago}")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn device(connected: bool, last: Option<i64>) -> PairedDevice {
        PairedDevice {
            session_id: "s".into(),
            label: "iPhone".into(),
            device_type: "mobile".into(),
            os: Some("iOS".into()),
            connected,
            current: false,
            issued_at: Utc.timestamp_opt(0, 0).unwrap(),
            last_connected_at: last.map(|s| Utc.timestamp_opt(s, 0).unwrap()),
        }
    }

    #[test]
    fn last_seen_reads_naturally() {
        let now = Utc.timestamp_opt(100_000, 0).unwrap();
        assert_eq!(last_seen(&device(true, None), now), "Connected now");
        assert_eq!(last_seen(&device(false, None), now), "Never connected");
        assert_eq!(
            last_seen(&device(false, Some(100_000 - 30)), now),
            "Last connected just now"
        );
        assert_eq!(
            last_seen(&device(false, Some(100_000 - 5 * 60)), now),
            "Last connected 5 min ago"
        );
        assert_eq!(
            last_seen(&device(false, Some(100_000 - 3 * 3600)), now),
            "Last connected 3 h ago"
        );
        assert_eq!(
            last_seen(&device(false, Some(100_000 - 2 * 86_400)), now),
            "Last connected 2 d ago"
        );
    }
}
