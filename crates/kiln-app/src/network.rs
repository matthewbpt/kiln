//! Network access for the app's own server, as T3's desktop app does it
//! (`apps/desktop/src/backend/DesktopServerExposure.ts`): the saved exposure mode, which
//! addresses a phone or another machine can reach it on, and what already listens on its port.
//! Nothing here starts a server; see [`crate::host`].

use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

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
            .unwrap_or_else(kiln_server::tailnet::default_hostname)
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

/// A network interface address, as the OS reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Interface {
    pub name: String,
    pub ip: IpAddr,
    pub loopback: bool,
}

pub fn interfaces() -> Vec<Interface> {
    if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .map(|interface| Interface {
            loopback: interface.is_loopback(),
            ip: interface.ip(),
            name: interface.name,
        })
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndpointKind {
    /// This machine.
    Loopback,
    /// The local network.
    Lan,
    /// A Tailscale address: reachable from the tailnet.
    Tailscale,
    /// Another VPN's address (carrier-grade NAT range without a Tailscale adapter).
    Vpn,
}

/// An address the server can be reached on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoint {
    pub kind: EndpointKind,
    pub label: String,
    pub description: String,
    /// `http://host:port`, no trailing slash.
    pub url: String,
}

/// `100.64.0.0/10`: Tailscale's range (shared with carrier-grade NAT).
pub fn is_tailscale_ipv4(ip: Ipv4Addr) -> bool {
    let [a, b, ..] = ip.octets();
    a == 100 && (64..=127).contains(&b)
}

/// Private bridges and VM adapters: used for the LAN address only when nothing else exists.
fn is_host_only_interface(name: &str) -> bool {
    const PREFIXES: &[&str] = &[
        "utun",
        "ipsec",
        "ppp",
        "tun",
        "tap",
        "wg",
        "docker",
        "br-",
        "veth",
        "virbr",
        "vmnet",
        "vboxnet",
        "VirtualBox",
        "VMware",
    ];
    // `bridge0`, `bridge100`: macOS's own bridges, not a name that merely starts so.
    let bridge = name
        .strip_prefix("bridge")
        .is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_digit()));
    bridge || PREFIXES.iter().any(|prefix| name.starts_with(prefix))
}

fn is_tailscale_interface(name: &str) -> bool {
    name.strip_prefix("tailscale")
        .is_some_and(|rest| rest.chars().all(|c| c.is_ascii_digit()))
}

fn url(ip: IpAddr, port: u16) -> String {
    match ip {
        IpAddr::V4(ip) => format!("http://{ip}:{port}"),
        IpAddr::V6(ip) => format!("http://[{ip}]:{port}"),
    }
}

/// The server's own tailnet device's address (built-in Tailscale), once it serves.
pub fn tailnet_endpoint(status: &kiln_tailnet::Status) -> Option<Endpoint> {
    Some(Endpoint {
        kind: EndpointKind::Tailscale,
        label: "Tailscale (built in)".to_owned(),
        description: "This server's own device on your tailnet, with HTTPS".to_owned(),
        url: status.https_url()?,
    })
}

/// The addresses to offer for pairing: loopback always; with network access also the LAN
/// address(es) and Tailscale / VPN addresses. `tailscale` lists the addresses the Tailscale CLI
/// reports, for macOS where the adapter is an anonymous `utun`.
pub fn endpoints(
    port: u16,
    exposure: Exposure,
    interfaces: &[Interface],
    tailscale: &[Ipv4Addr],
) -> Vec<Endpoint> {
    let mut found = vec![Endpoint {
        kind: EndpointKind::Loopback,
        label: "This machine".into(),
        description: "Loopback address: only apps on this computer.".into(),
        url: url(Ipv4Addr::LOCALHOST.into(), port),
    }];
    if !exposure.is_remote() {
        return found;
    }

    let ipv4s: Vec<(&Interface, Ipv4Addr)> = interfaces
        .iter()
        .filter(|interface| !interface.loopback)
        .filter_map(|interface| match interface.ip {
            IpAddr::V4(ip) if !ip.is_loopback() && !ip.is_link_local() => Some((interface, ip)),
            _ => None,
        })
        .collect();

    let (shared_range, lan): (Vec<_>, Vec<_>) = ipv4s
        .into_iter()
        .partition(|(_, ip)| is_tailscale_ipv4(*ip));

    let (private, host_only): (Vec<_>, Vec<_>) = lan
        .into_iter()
        .partition(|(interface, _)| !is_host_only_interface(&interface.name));
    // Bridges and VM adapters are a fallback: the real LAN address is listed alone when there is one.
    let chosen = if private.is_empty() {
        host_only
    } else {
        private
    };
    let mut seen = Vec::new();
    for (interface, ip) in chosen {
        if seen.contains(&ip) {
            continue;
        }
        seen.push(ip);
        found.push(Endpoint {
            kind: EndpointKind::Lan,
            label: "Local network".into(),
            description: format!(
                "Reachable from devices on the same network ({}).",
                interface.name
            ),
            url: url(ip.into(), port),
        });
    }

    // A stopped Tailscale keeps its adapter without an address, so the address proves the adapter
    // is up. Without any Tailscale identity the range is only "some VPN".
    let host_runs_tailscale = !tailscale.is_empty()
        || shared_range
            .iter()
            .any(|(interface, _)| is_tailscale_interface(&interface.name));
    let mut seen = Vec::new();
    for (interface, ip) in shared_range {
        if seen.contains(&ip) {
            continue;
        }
        let is_tailscale = is_tailscale_interface(&interface.name) || tailscale.contains(&ip);
        if !is_tailscale && host_runs_tailscale {
            continue;
        }
        seen.push(ip);
        found.push(if is_tailscale {
            Endpoint {
                kind: EndpointKind::Tailscale,
                label: "Tailscale IP".into(),
                description: "Reachable from devices on the same tailnet.".into(),
                url: url(ip.into(), port),
            }
        } else {
            Endpoint {
                kind: EndpointKind::Vpn,
                label: "VPN IP".into(),
                description: "Reachable from devices on the same VPN.".into(),
                url: url(ip.into(), port),
            }
        });
    }
    found
}

/// The addresses the Tailscale CLI reports (`tailscale ip -4`); empty when it is not installed,
/// not running, or does not answer in time.
pub fn tailscale_addresses() -> Vec<Ipv4Addr> {
    const CANDIDATES: &[&str] = &[
        "tailscale",
        "/Applications/Tailscale.app/Contents/MacOS/Tailscale",
    ];
    for program in CANDIDATES {
        let Ok(mut child) = std::process::Command::new(program)
            .args(["ip", "-4"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
        else {
            continue;
        };
        let deadline = std::time::Instant::now() + Duration::from_millis(1500);
        let finished = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status.success(),
                Ok(None) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(20))
                }
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break false;
                }
            }
        };
        if !finished {
            continue;
        }
        let Ok(output) = child.wait_with_output() else {
            continue;
        };
        return String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(|line| line.trim().parse().ok())
            .filter(|ip| is_tailscale_ipv4(*ip))
            .collect();
    }
    Vec::new()
}

/// What answers on a port, as far as starting our server there is concerned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PortProbe {
    /// Nothing listens.
    Free,
    /// A Kiln server of this home (a `kiln-server serve` already running).
    OurServer,
    /// Something else: another Kiln or T3 Code server, or an unrelated program.
    Occupied { what: String },
}

/// Looks at `127.0.0.1:port`: free, our own server (it answers the T3 discovery route with this
/// home's environment id), or something else.
pub async fn probe_port(port: u16, environment_id: &str) -> PortProbe {
    let client = match reqwest::Client::builder()
        .timeout(Duration::from_secs(2))
        .build()
    {
        Ok(client) => client,
        Err(_) => return PortProbe::Free,
    };
    let url = format!("http://127.0.0.1:{port}/.well-known/t3/environment");
    match client.get(url).send().await {
        Err(error) if error.is_connect() => PortProbe::Free,
        Err(_) => PortProbe::Occupied {
            what: "another program".into(),
        },
        Ok(response) => {
            let body: serde_json::Value = response.json().await.unwrap_or(serde_json::Value::Null);
            match body.get("environmentId").and_then(|id| id.as_str()) {
                Some(id) if id == environment_id => PortProbe::OurServer,
                Some(_) => PortProbe::Occupied {
                    what: "another Kiln or T3 Code server".into(),
                },
                None => PortProbe::Occupied {
                    what: "another program".into(),
                },
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn iface(name: &str, ip: &str) -> Interface {
        let ip: IpAddr = ip.parse().unwrap();
        Interface {
            name: name.into(),
            ip,
            loopback: ip.is_loopback(),
        }
    }

    fn urls(endpoints: &[Endpoint]) -> Vec<String> {
        endpoints.iter().map(|e| e.url.clone()).collect()
    }

    #[test]
    fn local_only_offers_loopback_alone() {
        let found = endpoints(
            3774,
            Exposure::LocalOnly,
            &[iface("en0", "192.168.1.20")],
            &[],
        );
        assert_eq!(urls(&found), ["http://127.0.0.1:3774"]);
        assert_eq!(found[0].kind, EndpointKind::Loopback);
    }

    #[test]
    fn network_access_offers_the_lan_address_after_loopback() {
        let found = endpoints(
            3774,
            Exposure::NetworkAccessible,
            &[
                iface("lo0", "127.0.0.1"),
                iface("en0", "192.168.1.20"),
                iface("en0", "169.254.3.4"),
                iface("en0", "fe80::1"),
            ],
            &[],
        );
        assert_eq!(
            urls(&found),
            ["http://127.0.0.1:3774", "http://192.168.1.20:3774"]
        );
        assert_eq!(found[1].kind, EndpointKind::Lan);
    }

    #[test]
    fn bridges_and_vm_adapters_are_only_a_fallback() {
        let both = endpoints(
            3774,
            Exposure::NetworkAccessible,
            &[
                iface("bridge100", "192.168.64.1"),
                iface("docker0", "172.17.0.1"),
                iface("eth0", "10.0.0.7"),
            ],
            &[],
        );
        assert_eq!(
            urls(&both),
            ["http://127.0.0.1:3774", "http://10.0.0.7:3774"]
        );
        let only_bridges = endpoints(
            3774,
            Exposure::NetworkAccessible,
            &[iface("bridge100", "192.168.64.1")],
            &[],
        );
        assert_eq!(
            urls(&only_bridges),
            ["http://127.0.0.1:3774", "http://192.168.64.1:3774"]
        );
    }

    #[test]
    fn a_tailscale_adapter_gives_a_tailscale_endpoint() {
        let found = endpoints(
            3774,
            Exposure::NetworkAccessible,
            &[
                iface("eth0", "10.0.0.7"),
                iface("tailscale0", "100.101.102.103"),
            ],
            &[],
        );
        assert_eq!(found.last().unwrap().kind, EndpointKind::Tailscale);
        assert_eq!(found.last().unwrap().url, "http://100.101.102.103:3774");
    }

    #[test]
    fn the_cli_identifies_tailscale_behind_an_anonymous_utun() {
        let found = endpoints(
            3774,
            Exposure::NetworkAccessible,
            &[
                iface("en0", "192.168.1.20"),
                iface("utun4", "100.88.1.2"),
                iface("utun5", "100.64.9.9"),
            ],
            &["100.88.1.2".parse().unwrap()],
        );
        let tailscale: Vec<_> = found
            .iter()
            .filter(|e| e.kind == EndpointKind::Tailscale)
            .map(|e| e.url.as_str())
            .collect();
        // The other CGNAT address is some other VPN's, and the host is known to run Tailscale.
        assert_eq!(tailscale, ["http://100.88.1.2:3774"]);
        assert!(found.iter().all(|e| e.kind != EndpointKind::Vpn));
    }

    #[test]
    fn a_carrier_grade_address_without_tailscale_is_a_vpn() {
        let found = endpoints(
            3774,
            Exposure::NetworkAccessible,
            &[iface("wlan0", "100.70.0.5")],
            &[],
        );
        assert_eq!(found.last().unwrap().kind, EndpointKind::Vpn);
    }

    #[test]
    fn tailscale_range_is_100_64_to_100_127() {
        assert!(is_tailscale_ipv4("100.64.0.1".parse().unwrap()));
        assert!(is_tailscale_ipv4("100.127.255.254".parse().unwrap()));
        assert!(!is_tailscale_ipv4("100.63.0.1".parse().unwrap()));
        assert!(!is_tailscale_ipv4("100.128.0.1".parse().unwrap()));
        assert!(!is_tailscale_ipv4("10.64.0.1".parse().unwrap()));
    }

    #[test]
    fn exposure_is_saved_under_t3s_key_and_defaults_to_local_only() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            DesktopSettings::load(dir.path()).server_exposure_mode,
            Exposure::LocalOnly
        );
        DesktopSettings {
            server_exposure_mode: Exposure::NetworkAccessible,
            ..DesktopSettings::default()
        }
        .save(dir.path())
        .unwrap();
        let text = std::fs::read_to_string(dir.path().join(DESKTOP_SETTINGS_FILE)).unwrap();
        assert!(
            text.contains(r#""serverExposureMode": "network-accessible""#),
            "{text}"
        );
        assert_eq!(
            DesktopSettings::load(dir.path()).server_exposure_mode,
            Exposure::NetworkAccessible
        );
        std::fs::write(dir.path().join(DESKTOP_SETTINGS_FILE), "not json").unwrap();
        assert_eq!(
            DesktopSettings::load(dir.path()).server_exposure_mode,
            Exposure::LocalOnly
        );
    }
}
