//! Environment auth: scopes, token exchange, WS tickets, pairing (`packages/contracts/src/auth.ts`).
//! See `fa800c2:docs/reference/protocol.md` §4.

use serde::{Deserialize, Serialize};

use crate::time::Timestamp;

/// A permission an environment session can hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum AuthScope {
    #[serde(rename = "orchestration:read")]
    OrchestrationRead,
    #[serde(rename = "orchestration:operate")]
    OrchestrationOperate,
    #[serde(rename = "settings:write")]
    SettingsWrite,
    #[serde(rename = "providers:manage")]
    ProvidersManage,
    #[serde(rename = "environment:maintain")]
    EnvironmentMaintain,
    #[serde(rename = "preview:operate")]
    PreviewOperate,
    #[serde(rename = "diagnostics:read")]
    DiagnosticsRead,
    #[serde(rename = "terminal:read")]
    TerminalRead,
    #[serde(rename = "terminal:operate")]
    TerminalOperate,
    #[serde(rename = "filesystem:read")]
    FilesystemRead,
    #[serde(rename = "filesystem:write")]
    FilesystemWrite,
    /// Retired: decodes, grants nothing, is never granted.
    #[serde(rename = "review:write")]
    ReviewWrite,
    #[serde(rename = "source-control:write")]
    SourceControlWrite,
    #[serde(rename = "access:read")]
    AccessRead,
    #[serde(rename = "access:write")]
    AccessWrite,
    #[serde(rename = "relay:read")]
    RelayRead,
    #[serde(rename = "relay:write")]
    RelayWrite,
    #[serde(rename = "relay:configure")]
    RelayConfigure,
}

impl AuthScope {
    /// `AuthStandardClientScopes`, in the TS order: what a pairing link delegates by default.
    pub const STANDARD: &'static [AuthScope] = &[
        AuthScope::OrchestrationRead,
        AuthScope::OrchestrationOperate,
        AuthScope::SettingsWrite,
        AuthScope::ProvidersManage,
        AuthScope::EnvironmentMaintain,
        AuthScope::PreviewOperate,
        AuthScope::DiagnosticsRead,
        AuthScope::TerminalRead,
        AuthScope::TerminalOperate,
        AuthScope::SourceControlWrite,
        AuthScope::FilesystemRead,
        AuthScope::FilesystemWrite,
        AuthScope::RelayRead,
        AuthScope::AccessRead,
        AuthScope::AccessWrite,
        AuthScope::RelayWrite,
    ];

    /// The wire literal, e.g. `orchestration:read`.
    pub fn as_str(self) -> &'static str {
        match self {
            AuthScope::OrchestrationRead => "orchestration:read",
            AuthScope::OrchestrationOperate => "orchestration:operate",
            AuthScope::SettingsWrite => "settings:write",
            AuthScope::ProvidersManage => "providers:manage",
            AuthScope::EnvironmentMaintain => "environment:maintain",
            AuthScope::PreviewOperate => "preview:operate",
            AuthScope::DiagnosticsRead => "diagnostics:read",
            AuthScope::TerminalRead => "terminal:read",
            AuthScope::TerminalOperate => "terminal:operate",
            AuthScope::FilesystemRead => "filesystem:read",
            AuthScope::FilesystemWrite => "filesystem:write",
            AuthScope::ReviewWrite => "review:write",
            AuthScope::SourceControlWrite => "source-control:write",
            AuthScope::AccessRead => "access:read",
            AuthScope::AccessWrite => "access:write",
            AuthScope::RelayRead => "relay:read",
            AuthScope::RelayWrite => "relay:write",
            AuthScope::RelayConfigure => "relay:configure",
        }
    }

    /// Parses a wire literal. Unknown literals are `None`.
    pub fn parse(literal: &str) -> Option<AuthScope> {
        serde_json::from_value(serde_json::Value::String(literal.to_owned())).ok()
    }

    /// Whether a token can be granted this scope (`AuthGrantScope`): everything but `review:write`.
    pub fn is_grantable(self) -> bool {
        self != AuthScope::ReviewWrite
    }

    fn is_legacy(self) -> bool {
        matches!(
            self,
            AuthScope::OrchestrationRead
                | AuthScope::OrchestrationOperate
                | AuthScope::TerminalOperate
                | AuthScope::ReviewWrite
                | AuthScope::AccessRead
                | AuthScope::AccessWrite
                | AuthScope::RelayRead
                | AuthScope::RelayWrite
        )
    }

    /// The parent old clients know this scope by (`authScopeRequiredResponse`).
    pub fn legacy_parent(self) -> AuthScope {
        match self {
            AuthScope::FilesystemRead | AuthScope::DiagnosticsRead => AuthScope::OrchestrationRead,
            AuthScope::SettingsWrite
            | AuthScope::ProvidersManage
            | AuthScope::EnvironmentMaintain
            | AuthScope::PreviewOperate
            | AuthScope::SourceControlWrite
            | AuthScope::FilesystemWrite => AuthScope::OrchestrationOperate,
            AuthScope::TerminalRead => AuthScope::TerminalOperate,
            AuthScope::RelayConfigure => AuthScope::RelayWrite,
            other => other,
        }
    }
}

impl std::fmt::Display for AuthScope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Parses an OAuth `scope` string (space separated) into known grantable scopes.
/// `None` when the string holds no grantable scope at all.
pub fn parse_oauth_scope(scope: &str) -> Option<Vec<AuthScope>> {
    let mut scopes: Vec<AuthScope> = Vec::new();
    for scope in scope
        .split_ascii_whitespace()
        .filter_map(AuthScope::parse)
        .filter(|s| s.is_grantable())
    {
        if !scopes.contains(&scope) {
            scopes.push(scope);
        }
    }
    (!scopes.is_empty()).then_some(scopes)
}

/// Formats scopes as an OAuth `scope` string.
pub fn format_oauth_scope(scopes: &[AuthScope]) -> String {
    scopes
        .iter()
        .map(|s| s.as_str())
        .collect::<Vec<_>>()
        .join(" ")
}

/// The `scopes` + `permissions` pair every auth response carries (`authScopeResponse`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScopeResponse {
    /// Only the legacy scopes, for old clients.
    pub scopes: Vec<AuthScope>,
    /// The exact grant.
    pub permissions: Vec<AuthScope>,
}

pub fn scope_response(scopes: &[AuthScope]) -> ScopeResponse {
    ScopeResponse {
        scopes: scopes.iter().copied().filter(|s| s.is_legacy()).collect(),
        permissions: scopes.to_vec(),
    }
}

/// `requiredScope` (legacy parent) and `requiredPermission` (exact) of a scope denial.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScopeRequired {
    pub required_scope: AuthScope,
    pub required_permission: AuthScope,
}

pub fn scope_required(permission: AuthScope) -> ScopeRequired {
    ScopeRequired {
        required_scope: permission.legacy_parent(),
        required_permission: permission,
    }
}

/// The RPC failure every method can return when its scope is missing.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "_tag", rename = "EnvironmentAuthorizationError")]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentAuthorizationError {
    pub message: String,
    pub required_scope: AuthScope,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub required_permission: Option<AuthScope>,
}

impl EnvironmentAuthorizationError {
    pub fn missing(permission: AuthScope) -> Self {
        let required = scope_required(permission);
        EnvironmentAuthorizationError {
            message: format!(
                "The authenticated token is missing required scope: {}.",
                permission
            ),
            required_scope: required.required_scope,
            required_permission: Some(required.required_permission),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ServerAuthPolicy {
    DesktopManagedLocal,
    LoopbackBrowser,
    RemoteReachable,
    UnsafeNoAuth,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ServerAuthBootstrapMethod {
    DesktopBootstrap,
    OneTimeToken,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ServerAuthSessionMethod {
    BrowserSessionCookie,
    BearerAccessToken,
    DpopAccessToken,
}

/// `ServerAuthDescriptor`: in `ServerConfig.auth` and `/api/auth/session`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerAuthDescriptor {
    pub policy: ServerAuthPolicy,
    pub bootstrap_methods: Vec<ServerAuthBootstrapMethod>,
    pub session_methods: Vec<ServerAuthSessionMethod>,
    pub session_cookie_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_update_scope: Option<AuthScope>,
}

/// `GET /api/auth/session`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthSessionState {
    pub authenticated: bool,
    pub auth: ServerAuthDescriptor,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scopes: Option<Vec<AuthScope>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permissions: Option<Vec<AuthScope>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_method: Option<ServerAuthSessionMethod>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<Timestamp>,
}

pub const TOKEN_EXCHANGE_GRANT_TYPE: &str = "urn:ietf:params:oauth:grant-type:token-exchange";
pub const ACCESS_TOKEN_TYPE: &str = "urn:ietf:params:oauth:token-type:access_token";
pub const ENVIRONMENT_BOOTSTRAP_TOKEN_TYPE: &str =
    "urn:t3:params:oauth:token-type:environment-bootstrap";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum BootstrapTokenType {
    /// A pairing code.
    #[serde(rename = "urn:t3:params:oauth:token-type:environment-bootstrap")]
    EnvironmentBootstrap,
    /// A current access token (DPoP renewal).
    #[serde(rename = "urn:ietf:params:oauth:token-type:access_token")]
    AccessToken,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ClientDeviceType {
    Desktop,
    Mobile,
    Tablet,
    Bot,
    Unknown,
}

impl ClientDeviceType {
    pub fn as_str(self) -> &'static str {
        match self {
            ClientDeviceType::Desktop => "desktop",
            ClientDeviceType::Mobile => "mobile",
            ClientDeviceType::Tablet => "tablet",
            ClientDeviceType::Bot => "bot",
            ClientDeviceType::Unknown => "unknown",
        }
    }
}

/// `POST /oauth/token` form body (RFC 8693 token exchange).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AuthTokenExchangeRequest {
    pub grant_type: String,
    pub subject_token: String,
    pub subject_token_type: BootstrapTokenType,
    pub requested_token_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_device_type: Option<ClientDeviceType>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_os: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AccessTokenKind {
    Bearer,
    DPoP,
}

/// `POST /oauth/token` success.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AuthAccessTokenResult {
    pub access_token: String,
    pub issued_token_type: String,
    pub token_type: AccessTokenKind,
    /// Seconds.
    pub expires_in: u64,
    /// Space-separated granted scopes.
    pub scope: String,
}

/// `POST /api/auth/websocket-ticket[/:use]` success.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthWebSocketTicketResult {
    pub ticket: String,
    pub expires_at: Timestamp,
}

/// What a WS ticket may be used for. Legacy tickets (bare path) carry none and work for both.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WebSocketTicketUse {
    Rpc,
    Media,
}

/// `POST /api/auth/pairing-token` body.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AuthPairingCredentialRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scopes: Option<Vec<AuthScope>>,
    /// Mints a code that approves one agent sign-in at this level (`AUTO-…`), or, with
    /// `purpose: "peer-link"`, links another environment at exactly this level.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access: Option<crate::peer::McpClientAccess>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub purpose: Option<crate::peer::PairingPurpose>,
}

/// `POST /api/auth/pairing-token` success.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthPairingCredentialResult {
    pub id: String,
    pub credential: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub expires_at: Timestamp,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub purpose: Option<crate::peer::PairingPurpose>,
    /// Set when the code approves one agent sign-in at this level.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access: Option<crate::peer::McpClientAccess>,
}

/// Who a client session says it is (`AuthClientMetadata`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthClientMetadata {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ip_address: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_agent: Option<String>,
    pub device_type: ClientDeviceType,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub os: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub browser: Option<String>,
}

/// A pairing code that has not been used yet (`AuthPairingLink`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthPairingLink {
    pub id: String,
    pub scopes: Vec<AuthScope>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permissions: Option<Vec<AuthScope>>,
    pub subject: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub created_at: Timestamp,
    pub expires_at: Timestamp,
}

/// A paired device's session (`AuthClientSession`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthClientSession {
    pub session_id: String,
    pub subject: String,
    pub scopes: Vec<AuthScope>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permissions: Option<Vec<AuthScope>>,
    pub method: ServerAuthSessionMethod,
    pub client: AuthClientMetadata,
    pub issued_at: Timestamp,
    pub expires_at: Timestamp,
    pub last_connected_at: Option<Timestamp>,
    /// Has a socket open right now.
    pub connected: bool,
    /// This is the session asking.
    pub current: bool,
}

/// Everything `subscribeAuthAccess` starts with (`AuthAccessSnapshot`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthAccessSnapshot {
    pub pairing_links: Vec<AuthPairingLink>,
    pub client_sessions: Vec<AuthClientSession>,
}

/// One item of `subscribeAuthAccess` (`AuthAccessStreamEvent`). Servers may send a fresh
/// `snapshot` instead of the incremental kinds.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum AuthAccessStreamEvent {
    Snapshot {
        version: u8,
        revision: u64,
        payload: AuthAccessSnapshot,
    },
    PairingLinkUpserted {
        version: u8,
        revision: u64,
        payload: AuthPairingLink,
    },
    PairingLinkRemoved {
        version: u8,
        revision: u64,
        payload: AuthPairingLinkRemoved,
    },
    ClientUpserted {
        version: u8,
        revision: u64,
        payload: AuthClientSession,
    },
    ClientRemoved {
        version: u8,
        revision: u64,
        payload: AuthClientRemoved,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AuthPairingLinkRemoved {
    pub id: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthClientRemoved {
    pub session_id: String,
}

/// `POST /api/auth/pairing-links/revoke` body.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AuthRevokePairingLinkInput {
    pub id: String,
}

/// `POST /api/auth/clients/revoke` body.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthRevokeClientSessionInput {
    pub session_id: String,
}

/// Success of the two revoke routes above.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthRevokeResult {
    pub revoked: bool,
}

/// Success of `POST /api/auth/clients/revoke-others`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthRevokeOthersResult {
    pub revoked_count: u64,
}

/// The characters of a pairing code (no 0/1/I/O).
pub const PAIRING_CODE_ALPHABET: &str = "23456789ABCDEFGHJKLMNPQRSTUVWXYZ";
pub const PAIRING_CODE_LENGTH: usize = 12;

/// Normalizes a typed pairing code the way the TS server does: codes in the issued format are
/// case-insensitive and may be typed in groups (`XXXX-XXXX-XXXX`). Anything else is left as is.
pub fn normalize_pairing_code(credential: &str) -> String {
    let compact: String = credential
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '-')
        .collect();
    let upper = compact.to_ascii_uppercase();
    if upper.len() == PAIRING_CODE_LENGTH
        && upper.chars().all(|c| PAIRING_CODE_ALPHABET.contains(c))
    {
        upper
    } else {
        credential.to_owned()
    }
}

/// `https://host:port/pair#token=CODE` (`apps/server/src/startupAccess.ts` `buildPairingUrl`).
pub fn build_pairing_url(base_url: &url::Url, code: &str) -> String {
    let mut url = base_url.clone();
    url.set_path("/pair");
    let query: Vec<(String, String)> = url
        .query_pairs()
        .filter(|(k, _)| k != "token")
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    if query.is_empty() {
        url.set_query(None);
    } else {
        url.query_pairs_mut().clear().extend_pairs(query);
    }
    let fragment: String = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("token", code)
        .finish();
    url.set_fragment(Some(&fragment));
    url.to_string()
}

/// `t3code://pair?pairingUrl=<encoded>` (`packages/shared/src/remote.ts` `buildPairingAppLink`).
pub fn build_pairing_app_link(pairing_url: &str) -> String {
    let query: String = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("pairingUrl", pairing_url)
        .finish();
    format!("t3code://pair?{query}")
}
