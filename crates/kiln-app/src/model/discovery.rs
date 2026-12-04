//! Machines found nearby (Kiln-only): Tailscale peers and SSH hosts that answer as T3 or Kiln
//! environments, and access requests: asking a Kiln machine to link this one, and the user's
//! answer to others asking this one.

use serde_json::Value;

use super::links::LinkAccess;

/// A machine discovery found (`kiln_client::discovery::DiscoveredMachine`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AvailableMachine {
    /// Where it answered (`http://host:port`).
    pub url: String,
    pub environment_id: String,
    pub label: String,
    pub kiln: bool,
    /// Kiln only: it takes access requests now.
    pub accepts_access_requests: bool,
    /// Where it was found: "Tailscale · linux-box", "SSH · devbox", "Known host".
    pub found: String,
}

impl AvailableMachine {
    pub fn from_discovered(machine: kiln_client::discovery::DiscoveredMachine) -> Self {
        use kiln_client::discovery::Found;
        AvailableMachine {
            found: match machine.found {
                Found::Tailscale { node } => format!("Tailscale · {node}"),
                Found::SshConfig { alias } => format!("SSH · {alias}"),
                Found::KnownHosts => "Known host".into(),
            },
            url: machine.url,
            environment_id: machine.environment_id,
            label: machine.label,
            kiln: machine.kiln,
            accepts_access_requests: machine.accepts_access_requests,
        }
    }

    /// The row's second line: what it is, where it was found, and its id.
    pub fn detail(&self) -> String {
        let short: String = self.environment_id.chars().take(8).collect();
        format!(
            "{} · {} · {short}",
            if self.kiln { "Kiln" } else { "T3 Code" },
            self.found
        )
    }
}

/// What an access request asks for (or an answer grants), each part at an access; `None` is
/// not asked (or not granted). Named from the **requester's** side.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AccessParts {
    /// Show the approving machine in the requester's app (a client pairing there).
    pub environment: Option<LinkAccess>,
    /// The requester's agents can use the approving machine (a link requester → approver).
    pub link: Option<LinkAccess>,
    /// The approving machine's agents can use the requester (a link approver → requester, made
    /// by linking back once the link is there).
    pub link_back: Option<LinkAccess>,
}

impl AccessParts {
    pub fn is_empty(&self) -> bool {
        self.environment.is_none() && self.link.is_none() && self.link_back.is_none()
    }

    /// The wire form: `{environment?: {access}, link?: {access}, linkBack?: {access}}`.
    pub fn to_wire(self) -> Value {
        let mut parts = serde_json::Map::new();
        for (key, part) in [
            ("environment", self.environment),
            ("link", self.link),
            ("linkBack", self.link_back),
        ] {
            if let Some(access) = part {
                parts.insert(key.into(), serde_json::json!({"access": access.wire()}));
            }
        }
        Value::Object(parts)
    }

    pub fn from_wire(parts: &Value) -> AccessParts {
        let part = |key: &str| {
            parts[key]["access"]
                .as_str()
                .and_then(LinkAccess::from_wire)
        };
        AccessParts {
            environment: part("environment"),
            link: part("link"),
            link_back: part("linkBack"),
        }
    }
}

/// Another machine asking for access to this one, waiting for the user. Its label and id are
/// what it says; the source address and Tailscale name are what the network says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IncomingAccessRequest {
    pub request_id: String,
    pub environment_id: String,
    pub label: String,
    /// The link access an older Kiln asks for (`requestedAccess`); `parts.link` too.
    pub requested_access: LinkAccess,
    /// What it asks for. An older Kiln only asks for the link.
    pub parts: AccessParts,
    pub source_address: String,
    pub tailscale_node: Option<String>,
}

impl IncomingAccessRequest {
    /// Where the request came from, as the network says.
    pub fn source(&self) -> String {
        match &self.tailscale_node {
            Some(node) => format!("{} · Tailscale {node}", self.source_address),
            None => self.source_address.clone(),
        }
    }
}

/// A request this machine sent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutgoingAccessRequest {
    pub request_id: String,
    pub url: String,
    pub environment_id: Option<String>,
    pub label: Option<String>,
    /// `pending`, `approved`, `linked`, `denied`, `expired` or `failed`.
    pub status: String,
    pub message: Option<String>,
    /// How each part asked for went.
    pub parts: OutgoingParts,
}

/// How each part of a sent request went: `None` when it was not asked for; otherwise the
/// server's word (`pending`, `done`, `denied`, `failed`, `unsupported`) and a message.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OutgoingParts {
    pub environment: Option<PartOutcome>,
    pub link: Option<PartOutcome>,
    pub link_back: Option<PartOutcome>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PartOutcome {
    pub status: String,
    pub message: Option<String>,
}

impl OutgoingAccessRequest {
    pub fn line(&self) -> String {
        let target = self.label.clone().unwrap_or_else(|| self.url.clone());
        match self.status.as_str() {
            "pending" => format!("Waiting for {target} to approve…"),
            "linked" => format!("{target} approved: linked."),
            "denied" => format!("{target} denied the request."),
            "expired" => format!("The request to {target} expired."),
            _ => format!(
                "The request to {target} failed{}",
                self.message
                    .as_deref()
                    .map(|m| format!(": {m}"))
                    .unwrap_or_default()
            ),
        }
    }
}

/// `kiln.accessRequests.subscribe`'s snapshot.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AccessRequests {
    /// "Allow access requests".
    pub enabled: bool,
    /// Waiting for the user, oldest first.
    pub incoming: Vec<IncomingAccessRequest>,
    pub outgoing: Vec<OutgoingAccessRequest>,
    /// The requests here that are no longer waiting, one word each (`id:status[:collected]
    /// [:linkedBack]`): when one changes, who may use this machine changed.
    pub settled: Vec<String>,
}

impl AccessRequests {
    /// Whether going from `self` to `next` settled something: a sent request was answered or
    /// finished, or one here was answered, collected or linked back. Links and devices are
    /// read again then.
    pub fn settled_since(&self, next: &AccessRequests) -> bool {
        let words = |r: &AccessRequests| {
            r.outgoing
                .iter()
                .filter(|o| o.status != "pending")
                .map(|o| format!("{}:{}:{:?}", o.request_id, o.status, o.parts))
                .collect::<Vec<_>>()
        };
        self.settled != next.settled || words(self) != words(next)
    }
}

pub fn parse_access_requests(snapshot: &Value) -> AccessRequests {
    let str_of = |v: &Value, k: &str| v[k].as_str().map(str::to_owned);
    AccessRequests {
        enabled: snapshot["enabled"].as_bool().unwrap_or(false),
        incoming: snapshot["incoming"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|r| r["status"] == "pending")
            .filter_map(|r| {
                let requested_access = LinkAccess::from_wire(r["requestedAccess"].as_str()?)?;
                let parts = match r.get("parts") {
                    Some(parts) if parts.is_object() => AccessParts::from_wire(parts),
                    _ => AccessParts {
                        link: Some(requested_access),
                        ..AccessParts::default()
                    },
                };
                Some(IncomingAccessRequest {
                    request_id: str_of(r, "requestId")?,
                    environment_id: str_of(r, "environmentId")?,
                    label: str_of(r, "label")?,
                    requested_access,
                    parts,
                    source_address: str_of(r, "sourceAddress").unwrap_or_default(),
                    tailscale_node: str_of(r, "tailscaleNode"),
                })
            })
            .collect(),
        outgoing: snapshot["outgoing"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|r| {
                Some(OutgoingAccessRequest {
                    request_id: str_of(r, "requestId")?,
                    url: str_of(r, "url").unwrap_or_default(),
                    environment_id: str_of(r, "environmentId"),
                    label: str_of(r, "label"),
                    status: str_of(r, "status")?,
                    message: str_of(r, "message"),
                    parts: {
                        let part = |key: &str| {
                            let part = &r["parts"][key];
                            Some(PartOutcome {
                                status: part["status"].as_str()?.to_owned(),
                                message: str_of(part, "message"),
                            })
                        };
                        OutgoingParts {
                            environment: part("environment"),
                            link: part("link"),
                            link_back: part("linkBack"),
                        }
                    },
                })
            })
            .collect(),
        settled: snapshot["incoming"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|r| r["status"] != "pending")
            .filter_map(|r| {
                let mut word = format!("{}:{}", r["requestId"].as_str()?, r["status"].as_str()?);
                if r["collected"] == true {
                    word.push_str(":collected");
                }
                if r["linkedBack"] == true {
                    word.push_str(":linkedBack");
                }
                Some(word)
            })
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_snapshot_lists_waiting_requests_with_where_they_came_from() {
        let parsed = parse_access_requests(&json!({
            "enabled": true,
            "incoming": [
                {"requestId": "r1", "environmentId": "env-a", "label": "Mac", "requestedAccess": "auto",
                 "sourceAddress": "100.64.0.1", "tailscaleNode": "macbook", "status": "pending"},
                {"requestId": "r0", "environmentId": "env-z", "label": "Old", "requestedAccess": "auto",
                 "sourceAddress": "10.0.0.2", "status": "denied"}
            ],
            "outgoing": [{"requestId": "o1", "url": "http://100.64.0.5:3774", "status": "denied"}]
        }));
        assert!(parsed.enabled);
        assert_eq!(parsed.incoming.len(), 1);
        assert_eq!(
            parsed.incoming[0].source(),
            "100.64.0.1 · Tailscale macbook"
        );
        assert_eq!(parsed.incoming[0].requested_access, LinkAccess::Auto);
        assert_eq!(
            parsed.outgoing[0].line(),
            "http://100.64.0.5:3774 denied the request."
        );
    }
}
