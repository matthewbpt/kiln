//! Linked environments: the other machines this computer's server holds a link to, as Settings
//! lists them (`peerLinks.list`), and the access a new link is made with.

use serde_json::Value;

/// How a link answers now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkStatus {
    Reachable,
    Unreachable,
    /// The link's session ended; it needs a new link code.
    Expired,
}

impl LinkStatus {
    pub fn label(self) -> &'static str {
        match self {
            LinkStatus::Reachable => "Reachable",
            LinkStatus::Unreachable => "Unreachable",
            LinkStatus::Expired => "Expired",
        }
    }
}

/// What the linked machine's agents may do on this one, and so what a link here is made at:
/// `AuthMcpClientAccess`. Ordered from least to most.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Default)]
pub enum LinkAccess {
    ReadOnly,
    #[default]
    ApprovalRequired,
    AutoAcceptEdits,
    Auto,
    FullAccess,
}

impl LinkAccess {
    pub const ALL: [LinkAccess; 5] = [
        LinkAccess::ReadOnly,
        LinkAccess::ApprovalRequired,
        LinkAccess::AutoAcceptEdits,
        LinkAccess::Auto,
        LinkAccess::FullAccess,
    ];

    pub fn wire(self) -> &'static str {
        match self {
            LinkAccess::ReadOnly => "read-only",
            LinkAccess::ApprovalRequired => "approval-required",
            LinkAccess::AutoAcceptEdits => "auto-accept-edits",
            LinkAccess::Auto => "auto",
            LinkAccess::FullAccess => "full-access",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            LinkAccess::ReadOnly => "Read only",
            LinkAccess::ApprovalRequired => "Approval required",
            LinkAccess::AutoAcceptEdits => "Auto-accept edits",
            LinkAccess::Auto => "Auto",
            LinkAccess::FullAccess => "Full access",
        }
    }

    pub fn from_wire(wire: &str) -> Option<LinkAccess> {
        Self::ALL.into_iter().find(|access| access.wire() == wire)
    }
}

/// One link, as `peerLinks.list` reports it.
#[derive(Clone, Debug, PartialEq)]
pub struct LinkedEnvironment {
    pub environment_id: String,
    pub label: String,
    /// The addresses the machine was linked at.
    pub urls: Vec<String>,
    pub access: LinkAccess,
    pub status: LinkStatus,
    pub expires_at: Option<String>,
    pub last_error: Option<String>,
}

impl LinkedEnvironment {
    /// The row's second line: what it may do, how it answers, and what went wrong.
    pub fn detail(&self) -> String {
        let mut detail = format!("{} · {}", self.access.label(), self.status.label());
        if let Some(error) = &self.last_error {
            detail.push_str(" · ");
            detail.push_str(error);
        }
        detail
    }
}

/// The links in a `peerLinks.list` result (`{links: [PeerLinkSummary]}`). A link this build
/// cannot read (an access level it does not know) is left out, not guessed at.
pub fn parse_links(result: &Value) -> Vec<LinkedEnvironment> {
    result["links"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|link| {
            Some(LinkedEnvironment {
                environment_id: link["environmentId"].as_str()?.to_owned(),
                label: link["label"].as_str()?.to_owned(),
                urls: link["urls"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|url| url.as_str().map(str::to_owned))
                    .collect(),
                access: LinkAccess::from_wire(link["access"].as_str()?)?,
                status: match link["status"].as_str()? {
                    "reachable" => LinkStatus::Reachable,
                    "expired" => LinkStatus::Expired,
                    _ => LinkStatus::Unreachable,
                },
                expires_at: link["expiresAt"].as_str().map(str::to_owned),
                last_error: link["lastError"].as_str().map(str::to_owned),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_peer_links_list_reads_into_rows_for_settings() {
        let result = json!({"links": [
            {"environmentId": "env-b", "label": "Yoga", "urls": ["http://100.64.0.5:3774"],
             "access": "auto", "linkedAt": "2026-11-30T09:00:00.000Z",
             "expiresAt": "2026-12-30T09:00:00.000Z", "lastReachedAt": null,
             "lastError": null, "status": "reachable"},
            {"environmentId": "env-c", "label": "Box", "urls": [],
             "access": "read-only", "expiresAt": "2026-12-01T00:00:00.000Z",
             "lastError": "did not answer", "status": "unreachable"},
            {"environmentId": "env-d", "label": "Old", "urls": [], "access": "from-the-future",
             "status": "reachable"},
        ]});
        let links = parse_links(&result);
        assert_eq!(links.len(), 2, "a link at an unknown access is left out");
        assert_eq!(links[0].label, "Yoga");
        assert_eq!(links[0].access, LinkAccess::Auto);
        assert_eq!(links[0].status, LinkStatus::Reachable);
        assert_eq!(links[0].urls, ["http://100.64.0.5:3774"]);
        assert_eq!(links[0].detail(), "Auto · Reachable");
        assert_eq!(
            links[1].detail(),
            "Read only · Unreachable · did not answer"
        );
        assert_eq!(parse_links(&json!({})), vec![]);
    }

    #[test]
    fn every_access_level_round_trips_through_its_wire_name() {
        for access in LinkAccess::ALL {
            assert_eq!(LinkAccess::from_wire(access.wire()), Some(access));
        }
        assert_eq!(LinkAccess::default(), LinkAccess::ApprovalRequired);
        assert_eq!(LinkAccess::from_wire("nope"), None);
    }
}
