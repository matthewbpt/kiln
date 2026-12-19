//! MCP client access levels, OAuth sign-in for outside MCP clients, and peer links
//! (`packages/contracts/src/{auth,peerLink}.ts`). See `fa800c2:docs/reference/mcp-and-peers.md` §1–§3.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::auth::{AuthScope, PAIRING_CODE_ALPHABET, PAIRING_CODE_LENGTH};
use crate::orchestration::RuntimeMode;
use crate::time::Timestamp;

/// `software_id` an environment registers with when it links to another one. Its session is then
/// a peer link: the work it starts stays within that link.
pub const MCP_PEER_LINK_SOFTWARE_ID: &str = "t3code-peer-link";

/// `PEER_LINK_THREAD_*_ROUTE`: where a link's session reads a thread.
pub const PEER_LINK_THREAD_STREAM_ROUTE: &str = "/api/links/thread/stream";
pub const PEER_LINK_THREAD_HISTORY_ROUTE: &str = "/api/links/thread/history";
pub const PEER_LINK_THREAD_ITEM_ROUTE: &str = "/api/links/thread/item";
/// Where a full-access link asks for a pairing credential for one of its clients.
pub const PEER_LINK_CLIENT_PAIRING_ROUTE: &str = "/api/peer-link/client-pairing";

/// What an MCP client may do: `AuthMcpClientAccess`. Ordered from least to most.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, Default,
)]
#[serde(rename_all = "kebab-case")]
pub enum McpClientAccess {
    ReadOnly,
    #[default]
    ApprovalRequired,
    AutoAcceptEdits,
    Auto,
    FullAccess,
}

impl McpClientAccess {
    pub const ALL: [McpClientAccess; 5] = [
        McpClientAccess::ReadOnly,
        McpClientAccess::ApprovalRequired,
        McpClientAccess::AutoAcceptEdits,
        McpClientAccess::Auto,
        McpClientAccess::FullAccess,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            McpClientAccess::ReadOnly => "read-only",
            McpClientAccess::ApprovalRequired => "approval-required",
            McpClientAccess::AutoAcceptEdits => "auto-accept-edits",
            McpClientAccess::Auto => "auto",
            McpClientAccess::FullAccess => "full-access",
        }
    }

    pub fn parse(literal: &str) -> Option<McpClientAccess> {
        Self::ALL.into_iter().find(|a| a.as_str() == literal)
    }

    /// `mcpClientScopes`: what a session at this level holds, and a pairing code must carry.
    pub fn scopes(self) -> &'static [AuthScope] {
        match self {
            McpClientAccess::ReadOnly => &[AuthScope::OrchestrationRead],
            McpClientAccess::FullAccess => &[
                AuthScope::OrchestrationRead,
                AuthScope::OrchestrationOperate,
                AuthScope::SettingsWrite,
                AuthScope::SourceControlWrite,
            ],
            _ => &[
                AuthScope::OrchestrationRead,
                AuthScope::OrchestrationOperate,
            ],
        }
    }

    /// The broadest runtime mode this level may start work in. `read-only` maps to the lowest
    /// mode rather than to nothing: it never reaches a write.
    pub fn runtime_mode(self) -> RuntimeMode {
        match self {
            McpClientAccess::ReadOnly | McpClientAccess::ApprovalRequired => {
                RuntimeMode::ApprovalRequired
            }
            McpClientAccess::AutoAcceptEdits => RuntimeMode::AutoAcceptEdits,
            McpClientAccess::Auto => RuntimeMode::Auto,
            McpClientAccess::FullAccess => RuntimeMode::FullAccess,
        }
    }

    /// The prefix of an app-approval code at this level (`AUTO-Q8RZ3NWD5KTC`).
    pub fn approval_code_prefix(self) -> &'static str {
        match self {
            McpClientAccess::ReadOnly => "READ",
            McpClientAccess::ApprovalRequired => "SUPERVISED",
            McpClientAccess::AutoAcceptEdits => "EDITS",
            McpClientAccess::Auto => "AUTO",
            McpClientAccess::FullAccess => "FULL",
        }
    }
}

/// Whether `code` is an app-approval code (`<LEVEL>-<12 pairing characters>`), which approves one
/// agent sign-in and may never link an environment (`parseMcpApprovalCode`).
pub fn is_mcp_approval_code(code: &str) -> bool {
    let code = code.trim();
    let Some((prefix, rest)) = code.split_once('-') else {
        return false;
    };
    McpClientAccess::ALL
        .iter()
        .any(|a| a.approval_code_prefix().eq_ignore_ascii_case(prefix))
        && rest.chars().count() == PAIRING_CODE_LENGTH
        && rest
            .chars()
            .all(|c| PAIRING_CODE_ALPHABET.contains(c.to_ascii_uppercase()))
}

/// `MCP_OAUTH_SCOPES`: what the OAuth metadata advertises.
pub const MCP_OAUTH_SCOPES: [AuthScope; 2] = [
    AuthScope::OrchestrationRead,
    AuthScope::OrchestrationOperate,
];

/// The purpose a pairing code is bound to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PairingPurpose {
    PeerLink,
}

/// `GET /.well-known/oauth-protected-resource[/mcp]`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct McpProtectedResourceMetadata {
    pub resource: String,
    pub authorization_servers: Vec<String>,
    pub scopes_supported: Vec<AuthScope>,
    pub bearer_methods_supported: Vec<String>,
    pub resource_name: String,
}

/// `GET /.well-known/oauth-authorization-server` (RFC 8414).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct McpAuthorizationServerMetadata {
    pub issuer: String,
    pub authorization_endpoint: String,
    pub token_endpoint: String,
    pub registration_endpoint: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revocation_endpoint: Option<String>,
    pub response_types_supported: Vec<String>,
    pub grant_types_supported: Vec<String>,
    pub code_challenge_methods_supported: Vec<String>,
    pub token_endpoint_auth_methods_supported: Vec<String>,
    pub scopes_supported: Vec<AuthScope>,
    pub authorization_response_iss_parameter_supported: bool,
}

/// `POST /oauth/mcp/register` body (RFC 7591); every field is optional on the wire.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct McpClientRegistration {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub software_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub redirect_uris: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_endpoint_auth_method: Option<String>,
}

/// `POST /oauth/mcp/register` success (201).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct McpRegisteredClient {
    pub client_id: String,
    pub client_name: String,
    pub redirect_uris: Vec<String>,
    pub grant_types: Vec<String>,
    pub response_types: Vec<String>,
    pub token_endpoint_auth_method: String,
}

/// An authorization request: every field optional because the server validates them.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct McpAuthorizationRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub redirect_uri: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code_challenge: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code_challenge_method: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource: Option<String>,
}

/// `POST /oauth/mcp/decision` decision.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "_tag")]
pub enum McpApprovalDecision {
    #[serde(rename = "deny")]
    Deny {},
    #[serde(rename = "pairing-code")]
    PairingCode {
        access: McpClientAccess,
        code: String,
    },
    #[serde(rename = "browser-session")]
    BrowserSession {
        access: McpClientAccess,
        #[serde(rename = "csrfToken")]
        csrf_token: String,
    },
}

/// `POST /oauth/mcp/decision` body.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct McpApprovalDecisionRequest {
    pub authorization: McpAuthorizationRequest,
    pub decision: McpApprovalDecision,
}

/// `POST /oauth/mcp/token` success.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct McpTokenResult {
    pub access_token: String,
    pub token_type: String,
    pub expires_in: u64,
    pub scope: String,
}

// --- peer links ---------------------------------------------------------------------------

/// `PeerLink`: a stored link from this environment to another (the peer).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PeerLink {
    pub environment_id: String,
    pub label: String,
    /// Addresses the peer was linked at, tried in order.
    pub urls: Vec<String>,
    pub access: McpClientAccess,
    pub linked_at: Timestamp,
    pub expires_at: Timestamp,
    pub last_reached_at: Option<Timestamp>,
    pub last_error: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PeerLinkStatus {
    Reachable,
    Unreachable,
    Expired,
}

/// `PeerLinkSummary`: a link with its status worked out when listed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PeerLinkSummary {
    #[serde(flatten)]
    pub link: PeerLink,
    pub status: PeerLinkStatus,
}

/// `PeerLinkName`: a link's name only.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PeerLinkName {
    pub environment_id: String,
    pub label: String,
}

/// `PeerLinkCreateInput` (`peerLinks.link`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PeerLinkCreateInput {
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alternate_urls: Option<Vec<String>>,
    pub pairing_code: String,
    pub access: McpClientAccess,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_environment_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_label: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PeerLinkRemoveInput {
    pub environment_id: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PeerLinkRemoveResult {
    pub removed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_there: Option<bool>,
}

/// Why linking or calling a peer failed (`PeerLinkError.reason`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PeerLinkFailure {
    Unreachable,
    NotAT3Environment,
    Incompatible,
    #[serde(rename = "self")]
    SelfLink,
    PairingRejected,
    Expired,
    UnknownLink,
    Storage,
    Disabled,
}

impl PeerLinkFailure {
    pub fn as_str(self) -> &'static str {
        match self {
            PeerLinkFailure::Unreachable => "unreachable",
            PeerLinkFailure::NotAT3Environment => "not_a_t3_environment",
            PeerLinkFailure::Incompatible => "incompatible",
            PeerLinkFailure::SelfLink => "self",
            PeerLinkFailure::PairingRejected => "pairing_rejected",
            PeerLinkFailure::Expired => "expired",
            PeerLinkFailure::UnknownLink => "unknown_link",
            PeerLinkFailure::Storage => "storage",
            PeerLinkFailure::Disabled => "disabled",
        }
    }
}

/// The RPC error of the `peerLinks.*` methods: `{_tag:"PeerLinkError", reason, message}`.
#[derive(Debug, Clone, PartialEq)]
pub struct PeerLinkError {
    pub reason: PeerLinkFailure,
    pub message: String,
    pub answered_as: Option<String>,
}

impl PeerLinkError {
    pub fn new(reason: PeerLinkFailure, message: impl Into<String>) -> Self {
        PeerLinkError {
            reason,
            message: message.into(),
            answered_as: None,
        }
    }

    /// The encoded error as an RPC `Fail` carries it.
    pub fn to_json(&self) -> Value {
        let mut error = serde_json::json!({
            "_tag": "PeerLinkError",
            "reason": self.reason,
            "message": self.message,
        });
        if let Some(label) = &self.answered_as {
            error["answeredAs"] = Value::String(label.clone());
        }
        error
    }
}

impl std::fmt::Display for PeerLinkError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for PeerLinkError {}

/// `OrchestrationV2LinkedSender`: the thread in a linked environment a call is made for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LinkedSender {
    pub environment_id: String,
    pub thread_id: String,
    pub title: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn access_levels_map_to_upstreams_scopes() {
        assert_eq!(
            McpClientAccess::ReadOnly.scopes(),
            [AuthScope::OrchestrationRead]
        );
        assert_eq!(McpClientAccess::Auto.scopes().len(), 2);
        assert_eq!(McpClientAccess::FullAccess.scopes().len(), 4);
        assert!(McpClientAccess::ReadOnly < McpClientAccess::FullAccess);
        assert_eq!(
            serde_json::to_value(McpClientAccess::AutoAcceptEdits).unwrap(),
            "auto-accept-edits"
        );
        assert_eq!(
            McpClientAccess::ReadOnly.runtime_mode(),
            RuntimeMode::ApprovalRequired
        );
    }

    #[test]
    fn approval_codes_are_recognised_by_their_level_prefix() {
        assert!(is_mcp_approval_code("AUTO-Q8RZ3NWD5KTC"));
        assert!(is_mcp_approval_code(" full-q8rz3nwd5ktc "));
        assert!(!is_mcp_approval_code("Q8RZ3NWD5KTC"));
        assert!(!is_mcp_approval_code("AUTO-SHORT"));
        assert!(!is_mcp_approval_code("NOPE-Q8RZ3NWD5KTC"));
    }

    #[test]
    fn decisions_decode_as_upstream_sends_them() {
        let decision: McpApprovalDecisionRequest = serde_json::from_value(serde_json::json!({
            "authorization": {"response_type": "code", "client_id": "c", "state": "s"},
            "decision": {"_tag": "pairing-code", "access": "full-access", "code": "X"}
        }))
        .unwrap();
        assert_eq!(
            decision.decision,
            McpApprovalDecision::PairingCode {
                access: McpClientAccess::FullAccess,
                code: "X".into()
            }
        );
        let deny: McpApprovalDecision =
            serde_json::from_value(serde_json::json!({"_tag": "deny"})).unwrap();
        assert_eq!(deny, McpApprovalDecision::Deny {});
    }

    #[test]
    fn link_errors_encode_with_their_tag() {
        let error = PeerLinkError::new(
            PeerLinkFailure::SelfLink,
            "That address is this environment.",
        );
        assert_eq!(
            error.to_json().to_string(),
            r#"{"_tag":"PeerLinkError","reason":"self","message":"That address is this environment."}"#
        );
    }
}
