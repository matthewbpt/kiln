//! What a node's `ipnstate.Status` (the JSON of `tailscale status --json`) says, for Kiln.

use std::net::IpAddr;

use serde::{Deserialize, Serialize};

/// A node's state, as the server reports it in `server-runtime.json` and the app shows it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "state",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum Status {
    /// Connecting.
    Starting,
    /// Someone has to sign in at `url` (no URL yet: it is on its way).
    NeedsLogin { url: Option<String> },
    /// Signed in, but the tailnet's admin has to approve the device.
    NeedsApproval,
    /// On the tailnet as `dns_name` (`kiln.tail1234.ts.net`, no trailing dot).
    Running { dns_name: String, ips: Vec<IpAddr> },
    /// Not serving, and why.
    Failed { reason: String },
    /// Taken off the tailnet.
    Stopped,
}

impl Status {
    /// The state in an `ipnstate.Status`; `None` when it is not one.
    pub fn from_ipn_json(json: &str) -> Option<Status> {
        let status: serde_json::Value = serde_json::from_str(json).ok()?;
        Some(match status["BackendState"].as_str()? {
            "NeedsLogin" => Status::NeedsLogin {
                url: status["AuthURL"]
                    .as_str()
                    .filter(|url| !url.is_empty())
                    .map(str::to_owned),
            },
            "NeedsMachineAuth" => Status::NeedsApproval,
            "Running" => {
                let me = &status["Self"];
                Status::Running {
                    dns_name: me["DNSName"]
                        .as_str()
                        .unwrap_or_default()
                        .trim_end_matches('.')
                        .to_owned(),
                    ips: me["TailscaleIPs"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|ip| ip.as_str()?.parse().ok())
                        .collect(),
                }
            }
            _ => Status::Starting,
        })
    }

    /// The address to give clients: `https://<dns_name>` once running.
    pub fn https_url(&self) -> Option<String> {
        match self {
            Status::Running { dns_name, .. } if !dns_name.is_empty() => {
                Some(format!("https://{dns_name}"))
            }
            _ => None,
        }
    }
}

impl WhoIs {
    /// The tailnet device with the address `ip`, from an `ipnstate.Status` with peers.
    pub fn from_ipn_json(json: &str, ip: IpAddr) -> Option<WhoIs> {
        let status: serde_json::Value = serde_json::from_str(json).ok()?;
        let ip = ip.to_canonical().to_string();
        let peer = status["Peer"].as_object()?.values().find(|peer| {
            peer["TailscaleIPs"]
                .as_array()
                .is_some_and(|ips| ips.iter().any(|a| a.as_str() == Some(ip.as_str())))
        })?;
        let user = peer["UserID"]
            .as_u64()
            .and_then(|id| status["User"][id.to_string()]["LoginName"].as_str())
            .map(str::to_owned);
        Some(WhoIs {
            node: peer["HostName"].as_str()?.to_owned(),
            user,
        })
    }
}

/// Who a tailnet address belongs to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WhoIs {
    /// The device's name (`linux-box`).
    pub node: String,
    /// Its owner's login, when the tailnet says.
    pub user: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_node_waiting_for_a_login_gives_its_sign_in_link() {
        let json = r#"{"Version":"1.106.3","BackendState":"NeedsLogin",
            "AuthURL":"https://login.tailscale.com/a/abc123","TailscaleIPs":null,
            "Self":{"HostName":"kiln","DNSName":"","TailscaleIPs":null}}"#;
        assert_eq!(
            Status::from_ipn_json(json),
            Some(Status::NeedsLogin {
                url: Some("https://login.tailscale.com/a/abc123".into())
            })
        );
        let early = r#"{"BackendState":"NeedsLogin","AuthURL":""}"#;
        assert_eq!(
            Status::from_ipn_json(early),
            Some(Status::NeedsLogin { url: None })
        );
    }

    #[test]
    fn a_running_node_gives_its_magicdns_name_and_addresses() {
        let json = r#"{"BackendState":"Running","AuthURL":"",
            "TailscaleIPs":["100.101.102.103","fd7a:115c:a1e0::1"],
            "Self":{"HostName":"kiln","DNSName":"kiln.tail89b665.ts.net.",
                    "TailscaleIPs":["100.101.102.103","fd7a:115c:a1e0::1"]}}"#;
        assert_eq!(
            Status::from_ipn_json(json),
            Some(Status::Running {
                dns_name: "kiln.tail89b665.ts.net".into(),
                ips: vec![
                    "100.101.102.103".parse().unwrap(),
                    "fd7a:115c:a1e0::1".parse().unwrap()
                ],
            })
        );
    }

    #[test]
    fn other_backend_states_read_as_starting_or_awaiting_approval() {
        let state = |s: &str| Status::from_ipn_json(&format!(r#"{{"BackendState":"{s}"}}"#));
        assert_eq!(state("NeedsMachineAuth"), Some(Status::NeedsApproval));
        assert_eq!(state("NoState"), Some(Status::Starting));
        assert_eq!(state("Starting"), Some(Status::Starting));
        assert_eq!(Status::from_ipn_json("not json"), None);
    }

    #[test]
    fn whois_names_the_peer_with_the_address_and_its_owner() {
        let json = r#"{"BackendState":"Running",
            "Peer":{"nodekey:a":{"HostName":"linux-box","UserID":42,
                                 "TailscaleIPs":["100.64.0.5","fd7a:115c:a1e0::5"]},
                    "nodekey:b":{"HostName":"phone","UserID":7,"TailscaleIPs":["100.64.0.9"]}},
            "User":{"42":{"ID":42,"LoginName":"ada@example.com"}}}"#;
        assert_eq!(
            WhoIs::from_ipn_json(json, "fd7a:115c:a1e0::5".parse().unwrap()),
            Some(WhoIs {
                node: "linux-box".into(),
                user: Some("ada@example.com".into())
            })
        );
        assert_eq!(
            WhoIs::from_ipn_json(json, "100.64.0.9".parse().unwrap()),
            Some(WhoIs {
                node: "phone".into(),
                user: None
            })
        );
        assert_eq!(
            WhoIs::from_ipn_json(json, "100.64.0.6".parse().unwrap()),
            None
        );
    }
}
