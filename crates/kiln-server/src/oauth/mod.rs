//! OAuth for outside MCP clients and peer links (`apps/server/src/auth/McpOAuth.ts`,
//! `mcpOAuthHttp.ts`): discovery metadata, stateless signed client registration, the
//! pairing-code decision, and the PKCE token exchange. Every body, status and error string
//! follows upstream; the unit tests hold literal replies captured from `t3 serve` 0.1.13.
//!
//! A client registers (`/oauth/mcp/register`) and gets a signed `client_id` that carries its
//! name and redirect URIs, so registration stores nothing. Approving a sign-in needs a pairing
//! code from this environment (`/oauth/mcp/decision`); the reply is a redirect holding a
//! one-minute authorization code, which `/oauth/mcp/token` exchanges for a 30-day `mcp-client`
//! session once the PKCE verifier matches. A peer link does this over plain HTTP with no
//! browser, because the redirect comes back in the JSON reply.

mod authenticator;
mod page;
pub mod sessions;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Json, Response};
use axum::routing::{get, post};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use hmac::{Hmac, Mac};
use kiln_protocol::auth::format_oauth_scope;
use kiln_protocol::peer::{
    MCP_OAUTH_SCOPES, MCP_PEER_LINK_SOFTWARE_ID, McpApprovalDecision, McpApprovalDecisionRequest,
    McpAuthorizationRequest, McpAuthorizationServerMetadata, McpClientAccess,
    McpClientRegistration, McpProtectedResourceMetadata, McpRegisteredClient, McpTokenResult,
    is_mcp_approval_code,
};
use rand::RngCore;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use url::Url;

pub use authenticator::OAuthAuthenticator;
use sessions::ApprovalCodeError;

use crate::ServerState;
use crate::auth::{AuthError, ClientMetadata, named_secret};

const SIGNING_SECRET_NAME: &str = "mcp-oauth-signing-key";
const AUTHORIZATION_CODE_TTL: Duration = Duration::from_secs(60);
const MAX_CLIENT_NAME_LENGTH: usize = 100;
const MAX_REDIRECT_URIS: usize = 10;
const MAX_REDIRECT_URI_LENGTH: usize = 512;
/// The `client_id` rides in the authorize URL: cap it past the original five-URI limit.
const MAX_UNBOUNDED_CLIENT_ID_REDIRECT_URIS: usize = 5;
const MAX_CLIENT_ID_LENGTH: usize = 10_240;
const DEFAULT_CLIENT_NAME: &str = "MCP client";
pub const APPROVAL_PAGE_PATH: &str = "/connect-agent";

/// The origin this request reached, and the `/mcp` resource under it (`McpOAuthUrls`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Urls {
    pub issuer: String,
    pub resource: String,
}

impl Urls {
    /// Derived from the request, which supports loopback, Tailscale and tunnels; an
    /// `X-Forwarded-Proto: https` from a TLS-terminating proxy is honoured.
    pub fn of(headers: &HeaderMap) -> Urls {
        let host = headers.get(header::HOST).and_then(|h| h.to_str().ok());
        let https = headers
            .get("x-forwarded-proto")
            .and_then(|h| h.to_str().ok())
            == Some("https");
        let issuer = match host {
            Some(host) => format!("{}://{host}", if https { "https" } else { "http" }),
            None => "http://localhost".to_owned(),
        };
        Urls {
            resource: format!("{issuer}/mcp"),
            issuer,
        }
    }
}

pub fn protected_resource_metadata(urls: &Urls) -> McpProtectedResourceMetadata {
    McpProtectedResourceMetadata {
        resource: urls.resource.clone(),
        authorization_servers: vec![urls.issuer.clone()],
        scopes_supported: MCP_OAUTH_SCOPES.to_vec(),
        bearer_methods_supported: vec!["header".into()],
        resource_name: "T3 Code".into(),
    }
}

pub fn authorization_server_metadata(urls: &Urls) -> McpAuthorizationServerMetadata {
    let issuer = &urls.issuer;
    McpAuthorizationServerMetadata {
        issuer: issuer.clone(),
        authorization_endpoint: format!("{issuer}/oauth/mcp/authorize"),
        token_endpoint: format!("{issuer}/oauth/mcp/token"),
        registration_endpoint: format!("{issuer}/oauth/mcp/register"),
        revocation_endpoint: Some(format!("{issuer}/oauth/mcp/revoke")),
        response_types_supported: vec!["code".into()],
        grant_types_supported: vec!["authorization_code".into()],
        code_challenge_methods_supported: vec!["S256".into()],
        token_endpoint_auth_methods_supported: vec!["none".into()],
        scopes_supported: MCP_OAUTH_SCOPES.to_vec(),
        authorization_response_iss_parameter_supported: true,
    }
}

fn parse_redirect(value: &str) -> Option<Url> {
    // `Url::fragment` misses empty fragments, which RFC 6749 §3.1.2 also forbids.
    if value.len() > MAX_REDIRECT_URI_LENGTH || value.contains('#') {
        return None;
    }
    let url = Url::parse(value).ok()?;
    let loopback = matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
    let allowed = url.scheme() == "https" || (url.scheme() == "http" && loopback);
    (allowed && url.username().is_empty() && url.password().is_none()).then_some(url)
}

/// Loopback redirects ignore the port (RFC 8252 §7.3); HTTPS redirects match exactly.
pub fn redirect_matches(registered: &str, presented: &str) -> bool {
    let (Some(left), Some(right)) = (parse_redirect(registered), parse_redirect(presented)) else {
        return false;
    };
    if left.scheme() == "https" || right.scheme() == "https" {
        return left.as_str() == right.as_str();
    }
    left.host_str() == right.host_str()
        && left.path() == right.path()
        && left.query() == right.query()
}

fn same_resource(urls: &Urls, presented: Option<&str>) -> bool {
    let Some(presented) = presented else {
        return true;
    };
    // RFC 8707 §2 forbids fragments, including empty ones.
    if presented.contains('#') {
        return false;
    }
    match Url::parse(presented) {
        Ok(url) => {
            format!(
                "{}{}",
                url.origin().ascii_serialization(),
                url.path().trim_end_matches('/')
            ) == urls.resource
        }
        Err(_) => false,
    }
}

/// A client as its signed `client_id` names it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpOAuthClient {
    pub client_id: String,
    pub name: String,
    pub redirect_uris: Vec<String>,
    pub peer_link: bool,
}

/// Why an authorization request cannot go on.
#[derive(Debug, PartialEq, Eq)]
pub enum AuthorizationFailure {
    /// An unverified client or redirect is reported to the person, never redirected to.
    Page(String),
    /// Any other problem goes back to the app through its (verified) redirect URI.
    Redirect {
        error: &'static str,
        description: String,
        redirect_uri: String,
        state: Option<String>,
    },
}

#[derive(Debug, Clone)]
pub struct AuthorizationRequest {
    pub client: McpOAuthClient,
    pub redirect_uri: String,
    pub code_challenge: String,
    pub state: Option<String>,
    pub resource: String,
    pub issuer: String,
}

struct PendingCode {
    client_id: String,
    client_name: String,
    peer_link: bool,
    redirect_uri: String,
    code_challenge: String,
    resource: String,
    access: McpClientAccess,
    expires_at: Instant,
}

/// The OAuth server of one environment.
pub struct McpOAuth {
    state: Arc<ServerState>,
    links_enabled: Arc<AtomicBool>,
    signing_key: Vec<u8>,
    codes: Mutex<HashMap<String, PendingCode>>,
}

/// A registration or token error body (`{error, error_description}`).
#[derive(Debug, PartialEq, Eq)]
pub struct OAuthError {
    pub error: &'static str,
    pub description: String,
}

impl OAuthError {
    fn new(error: &'static str, description: impl Into<String>) -> Self {
        OAuthError {
            error,
            description: description.into(),
        }
    }
}

fn is_code_challenge(value: &str) -> bool {
    value.len() == 43
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn is_code_verifier(value: &str) -> bool {
    (43..=128).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~'))
}

fn constant_time_eq(left: &str, right: &str) -> bool {
    let (a, b) = (left.as_bytes(), right.as_bytes());
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

impl McpOAuth {
    pub(crate) fn new(
        state: Arc<ServerState>,
        links_enabled: Arc<AtomicBool>,
    ) -> Result<Self, AuthError> {
        let signing_key = named_secret(&state.auth_store.db, SIGNING_SECRET_NAME)?;
        Ok(McpOAuth {
            state,
            links_enabled,
            signing_key,
            codes: Mutex::new(HashMap::new()),
        })
    }

    fn sign(&self, domain: &str, payload: &str) -> String {
        let mut mac = Hmac::<Sha256>::new_from_slice(&self.signing_key).expect("any key length");
        mac.update(format!("{domain}.{payload}").as_bytes());
        URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes())
    }

    fn sign_client_id(&self, name: &str, redirect_uris: &[String], peer_link: bool) -> String {
        let mut payload = json!({"v": 1, "n": name, "r": redirect_uris});
        if peer_link {
            payload["p"] = json!(1);
        }
        let body = URL_SAFE_NO_PAD.encode(payload.to_string());
        let signature = self.sign("mcp-client-id", &body);
        format!("{body}.{signature}")
    }

    fn parse_client_id(&self, client_id: &str) -> Option<McpOAuthClient> {
        let mut parts = client_id.split('.');
        let (body, signature, extra) = (parts.next()?, parts.next()?, parts.next());
        if body.is_empty() || signature.is_empty() || extra.is_some() {
            return None;
        }
        if !constant_time_eq(&self.sign("mcp-client-id", body), signature) {
            return None;
        }
        let payload: Value = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(body).ok()?).ok()?;
        let object = payload.as_object()?;
        if object.get("v") != Some(&json!(1)) {
            return None;
        }
        Some(McpOAuthClient {
            client_id: client_id.to_owned(),
            name: object.get("n")?.as_str()?.to_owned(),
            redirect_uris: object
                .get("r")?
                .as_array()?
                .iter()
                .map(|u| u.as_str().map(str::to_owned))
                .collect::<Option<_>>()?,
            peer_link: object.get("p") == Some(&json!(1)),
        })
    }

    /// Registers a client: its `client_id` is a signed record of what it asked for.
    pub fn register(&self, metadata: McpClientRegistration) -> Result<McpOAuthClient, OAuthError> {
        let raw_name = metadata.client_name.as_deref().map(str::trim).unwrap_or("");
        let name: String = if raw_name.is_empty() {
            DEFAULT_CLIENT_NAME
        } else {
            raw_name
        }
        .chars()
        .take(MAX_CLIENT_NAME_LENGTH)
        .collect();
        let redirect_uris = metadata.redirect_uris.unwrap_or_default();
        if redirect_uris.is_empty() || redirect_uris.len() > MAX_REDIRECT_URIS {
            return Err(OAuthError::new(
                "invalid_redirect_uri",
                format!("Register between 1 and {MAX_REDIRECT_URIS} redirect URIs."),
            ));
        }
        if !redirect_uris
            .iter()
            .all(|uri| parse_redirect(uri).is_some())
        {
            return Err(OAuthError::new(
                "invalid_redirect_uri",
                "Redirect URIs must be https, or http on localhost, 127.0.0.1 or [::1].",
            ));
        }
        // RFC 7591 allows ignoring unsupported registration options; all clients use public PKCE.
        let peer_link = metadata.software_id.as_deref() == Some(MCP_PEER_LINK_SOFTWARE_ID);
        if peer_link && !self.links_enabled.load(Ordering::SeqCst) {
            return Err(OAuthError::new(
                "invalid_client_metadata",
                "Linked environments is off on that machine. Turn it on in its Settings → Labs, or without a desktop, set \"linkedEnvironmentsEnabled\": true in userdata/settings.json in its T3 home (~/.t3 by default).",
            ));
        }
        let client_id = self.sign_client_id(&name, &redirect_uris, peer_link);
        if redirect_uris.len() > MAX_UNBOUNDED_CLIENT_ID_REDIRECT_URIS
            && client_id.len() > MAX_CLIENT_ID_LENGTH
        {
            return Err(OAuthError::new(
                "invalid_redirect_uri",
                "Redirect URIs are too long to fit in an authorization request.",
            ));
        }
        Ok(McpOAuthClient {
            client_id,
            name,
            redirect_uris,
            peer_link,
        })
    }

    pub fn validate_authorization(
        &self,
        urls: &Urls,
        request: &McpAuthorizationRequest,
    ) -> Result<AuthorizationRequest, AuthorizationFailure> {
        let client = request
            .client_id
            .as_deref()
            .and_then(|id| self.parse_client_id(id))
            .ok_or_else(|| {
                AuthorizationFailure::Page(
                    "This sign-in link names an unknown app. Start the sign-in again from it."
                        .into(),
                )
            })?;
        let redirect_uri = request
            .redirect_uri
            .clone()
            .filter(|presented| {
                client
                    .redirect_uris
                    .iter()
                    .any(|registered| redirect_matches(registered, presented))
            })
            .ok_or_else(|| {
                AuthorizationFailure::Page(
                    "This sign-in link sends you to an address the app did not register.".into(),
                )
            })?;
        let fail = |error: &'static str, description: String| AuthorizationFailure::Redirect {
            error,
            description,
            redirect_uri: redirect_uri.clone(),
            state: request.state.clone(),
        };
        if request.response_type.as_deref() != Some("code") {
            return Err(fail(
                "unsupported_response_type",
                "Only response_type=code is supported.".into(),
            ));
        }
        let challenge = request
            .code_challenge
            .as_deref()
            .filter(|c| is_code_challenge(c));
        let (true, Some(code_challenge)) = (
            request.code_challenge_method.as_deref() == Some("S256"),
            challenge,
        ) else {
            return Err(fail(
                "invalid_request",
                "PKCE with code_challenge_method=S256 is required.".into(),
            ));
        };
        if !same_resource(urls, request.resource.as_deref()) {
            return Err(fail(
                "invalid_target",
                format!("This server only issues tokens for {}.", urls.resource),
            ));
        }
        Ok(AuthorizationRequest {
            client,
            redirect_uri: redirect_uri.clone(),
            code_challenge: code_challenge.to_owned(),
            state: request.state.clone(),
            resource: urls.resource.clone(),
            issuer: urls.issuer.clone(),
        })
    }

    fn mint_code(&self, authorization: &AuthorizationRequest, access: McpClientAccess) -> String {
        let mut secret = [0u8; 32];
        rand::rng().fill_bytes(&mut secret);
        let code = URL_SAFE_NO_PAD.encode(secret);
        let now = Instant::now();
        let mut codes = self.codes.lock().unwrap();
        codes.retain(|_, pending| pending.expires_at > now);
        codes.insert(
            code.clone(),
            PendingCode {
                client_id: authorization.client.client_id.clone(),
                client_name: authorization.client.name.clone(),
                peer_link: authorization.client.peer_link,
                redirect_uri: authorization.redirect_uri.clone(),
                code_challenge: authorization.code_challenge.clone(),
                resource: authorization.resource.clone(),
                access,
                expires_at: now + AUTHORIZATION_CODE_TTL,
            },
        );
        code
    }

    /// Approves a sign-in with a pairing code from this environment. Returns the redirect that
    /// carries the authorization code.
    pub fn approve(
        &self,
        authorization: &AuthorizationRequest,
        decision: &McpApprovalDecision,
    ) -> Result<String, String> {
        let access = match decision {
            McpApprovalDecision::PairingCode { access, code } => {
                // An approval code is for one app's sign-in, never for linking an environment.
                if authorization.client.peer_link && is_mcp_approval_code(code) {
                    return Err(
                        "Linking needs a plain pairing code, not an app approval code.".into(),
                    );
                }
                match self.state.auth_store.consume_mcp_approval_code(
                    code,
                    *access,
                    authorization.client.peer_link,
                ) {
                    Ok(access) => access,
                    Err(ApprovalCodeError::Internal(error)) => {
                        tracing::error!(%error, "MCP approval code check failed");
                        return Err("The code could not be checked. Try again.".into());
                    }
                    Err(error) => return Err(error.to_string()),
                }
            }
            // Browser cookie sessions are not offered; the page takes a pairing code.
            _ => {
                return Err(
                    "Your session cannot approve this request. Enter a pairing code instead."
                        .into(),
                );
            }
        };
        tracing::info!(client = %authorization.client.name, access = access.as_str(), "approved an MCP client sign-in");
        let code = self.mint_code(authorization, access);
        Ok(redirect_with(
            &authorization.redirect_uri,
            &[
                ("code", Some(code)),
                ("state", authorization.state.clone()),
                ("iss", Some(authorization.issuer.clone())),
            ],
        ))
    }

    pub fn deny(&self, authorization: &AuthorizationRequest) -> String {
        redirect_with(
            &authorization.redirect_uri,
            &[
                ("error", Some("access_denied".into())),
                ("state", authorization.state.clone()),
                ("iss", Some(authorization.issuer.clone())),
            ],
        )
    }

    /// Exchanges an authorization code for a session (`exchangeCode`).
    pub fn exchange_code(
        &self,
        urls: &Urls,
        client: ClientMetadata,
        form: &TokenForm,
    ) -> Result<McpTokenResult, OAuthError> {
        if form.grant_type.as_deref() != Some("authorization_code") {
            return Err(OAuthError::new(
                "unsupported_grant_type",
                "Only authorization_code is supported.",
            ));
        }
        let (Some(code), Some(redirect_uri), Some(client_id), Some(verifier)) = (
            form.code.as_deref().filter(|v| !v.is_empty()),
            form.redirect_uri.as_deref().filter(|v| !v.is_empty()),
            form.client_id.as_deref().filter(|v| !v.is_empty()),
            form.code_verifier.as_deref().filter(|v| !v.is_empty()),
        ) else {
            return Err(OAuthError::new(
                "invalid_request",
                "code, redirect_uri, client_id and code_verifier are required.",
            ));
        };
        if self.parse_client_id(client_id).is_none() {
            return Err(OAuthError::new("invalid_client", "The client is unknown."));
        }
        // A presented code is spent even when a later check fails (RFC 6749 §4.1.2).
        let pending = self.codes.lock().unwrap().remove(code);
        let invalid = || {
            OAuthError::new(
                "invalid_grant",
                "The authorization code is invalid or expired.",
            )
        };
        let pending = pending.ok_or_else(invalid)?;
        let pkce_ok = is_code_verifier(verifier)
            && constant_time_eq(
                &URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes())),
                &pending.code_challenge,
            );
        if pending.expires_at <= Instant::now()
            || pending.client_id != client_id
            || pending.redirect_uri != redirect_uri
            || pending.resource != urls.resource
            || !same_resource(urls, form.resource.as_deref())
            || !pkce_ok
        {
            return Err(invalid());
        }
        let issued = self
            .state
            .auth_store
            .issue_mcp_client_session(
                &pending.client_name,
                pending.access,
                pending.peer_link,
                client,
            )
            .map_err(|error| {
                tracing::error!(%error, "could not issue an MCP client session");
                OAuthError::new("invalid_grant", "The session could not be issued.")
            })?;
        let expires_in = (issued.expires_at - chrono::Utc::now())
            .num_seconds()
            .max(0) as u64;
        Ok(McpTokenResult {
            access_token: issued.token,
            token_type: "Bearer".into(),
            expires_in,
            scope: format_oauth_scope(pending.access.scopes()),
        })
    }
}

/// `URL.searchParams.set` for each present param, in order.
fn redirect_with(redirect_uri: &str, params: &[(&str, Option<String>)]) -> String {
    let mut url = Url::parse(redirect_uri).expect("a verified redirect URI parses");
    for (name, value) in params {
        let Some(value) = value else { continue };
        let kept: Vec<(String, String)> = url
            .query_pairs()
            .filter(|(k, _)| k != name)
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        let mut pairs = url.query_pairs_mut();
        pairs.clear();
        pairs.extend_pairs(kept);
        pairs.append_pair(name, value);
    }
    url.to_string()
}

/// The `/oauth/mcp/token` form.
#[derive(Debug, Default, serde::Deserialize)]
pub struct TokenForm {
    pub grant_type: Option<String>,
    pub code: Option<String>,
    pub redirect_uri: Option<String>,
    pub client_id: Option<String>,
    pub code_verifier: Option<String>,
    pub resource: Option<String>,
}

// --- HTTP ---------------------------------------------------------------------------------

/// Routes of the OAuth server, with upstream's wildcard CORS.
pub(crate) fn router(oauth: Arc<McpOAuth>) -> Router {
    Router::new()
        .route(
            "/.well-known/oauth-protected-resource",
            get(protected_resource),
        )
        .route(
            "/.well-known/oauth-protected-resource/mcp",
            get(protected_resource),
        )
        .route(
            "/.well-known/oauth-authorization-server",
            get(authorization_server),
        )
        .route("/oauth/mcp/register", post(register))
        .route("/oauth/mcp/authorize", get(authorize))
        .route("/oauth/mcp/approval", post(approval))
        .route("/oauth/mcp/decision", post(decision))
        .route("/oauth/mcp/token", post(token))
        .route("/oauth/mcp/revoke", post(revoke))
        .route(APPROVAL_PAGE_PATH, get(page::approval_page))
        .layer(crate::http::cors())
        .with_state(oauth)
}

type Oauth = State<Arc<McpOAuth>>;

/// OAuth responses contain credentials and must not be cached.
fn no_store(mut response: Response) -> Response {
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(header::PRAGMA, HeaderValue::from_static("no-cache"));
    response
}

fn oauth_error(status: StatusCode, error: OAuthError) -> Response {
    (
        status,
        Json(json!({"error": error.error, "error_description": error.description})),
    )
        .into_response()
}

async fn protected_resource(headers: HeaderMap) -> Response {
    Json(protected_resource_metadata(&Urls::of(&headers))).into_response()
}

async fn authorization_server(headers: HeaderMap) -> Response {
    Json(authorization_server_metadata(&Urls::of(&headers))).into_response()
}

/// Effect Schema's wording for the registration body's type errors.
fn registration_schema_error(value: &Value) -> Option<String> {
    let object = value.as_object()?;
    for field in ["client_name", "software_id", "token_endpoint_auth_method"] {
        if let Some(found) = object.get(field)
            && !found.is_string()
        {
            return Some(format!("Expected string\n  at [\"{field}\"]"));
        }
    }
    match object.get("redirect_uris") {
        Some(Value::Array(items)) => items
            .iter()
            .position(|item| !item.is_string())
            .map(|i| format!("Expected string\n  at [\"redirect_uris\"][{i}]")),
        Some(_) => Some("Expected array\n  at [\"redirect_uris\"]".into()),
        None => None,
    }
}

async fn register(State(oauth): Oauth, body: Bytes) -> Response {
    let invalid = |reason: String| {
        oauth_error(
            StatusCode::BAD_REQUEST,
            OAuthError::new(
                "invalid_client_metadata",
                format!("Invalid client metadata: {reason}"),
            ),
        )
    };
    let Ok(value) = serde_json::from_slice::<Value>(&body) else {
        return invalid("Expected a valid JSON string".into());
    };
    if !value.is_object() {
        return invalid("Expected object".into());
    }
    if let Some(reason) = registration_schema_error(&value) {
        return invalid(reason);
    }
    let Ok(metadata) = serde_json::from_value::<McpClientRegistration>(value) else {
        return invalid("Expected a client registration".into());
    };
    match oauth.register(metadata) {
        Ok(client) => no_store(
            (
                StatusCode::CREATED,
                Json(McpRegisteredClient {
                    client_id: client.client_id,
                    client_name: client.name,
                    redirect_uris: client.redirect_uris,
                    grant_types: vec!["authorization_code".into()],
                    response_types: vec!["code".into()],
                    token_endpoint_auth_method: "none".into(),
                }),
            )
                .into_response(),
        ),
        Err(error) => oauth_error(StatusCode::BAD_REQUEST, error),
    }
}

/// The page-level failure body (`AuthMcpApprovalError`).
fn approval_error(message: impl Into<String>) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({"_tag": "AuthMcpApprovalError", "message": message.into()})),
    )
        .into_response()
}

fn redirect_for_error(
    error: &'static str,
    description: &str,
    redirect_uri: &str,
    state: &Option<String>,
    issuer: &str,
) -> String {
    redirect_with(
        redirect_uri,
        &[
            ("error", Some(error.to_owned())),
            ("error_description", Some(description.to_owned())),
            ("state", state.clone()),
            ("iss", Some(issuer.to_owned())),
        ],
    )
}

/// `302 Found`, as upstream redirects.
fn found(location: &str) -> Response {
    (StatusCode::FOUND, [(header::LOCATION, location.to_owned())]).into_response()
}

async fn authorize(
    State(oauth): Oauth,
    headers: HeaderMap,
    axum::extract::RawQuery(query): axum::extract::RawQuery,
) -> Response {
    let urls = Urls::of(&headers);
    let query = query.unwrap_or_default();
    let params: HashMap<String, String> = serde_urlencoded::from_str(&query).unwrap_or_default();
    let request = McpAuthorizationRequest {
        response_type: params.get("response_type").cloned(),
        client_id: params.get("client_id").cloned(),
        redirect_uri: params.get("redirect_uri").cloned(),
        code_challenge: params.get("code_challenge").cloned(),
        code_challenge_method: params.get("code_challenge_method").cloned(),
        state: params.get("state").cloned(),
        resource: params.get("resource").cloned(),
    };
    let mut response = match oauth.validate_authorization(&urls, &request) {
        Ok(_) => found(&format!("{APPROVAL_PAGE_PATH}?{query}")),
        Err(AuthorizationFailure::Page(description)) => {
            let mut page = (
                StatusCode::BAD_REQUEST,
                axum::response::Html(page::error_page(&description)),
            )
                .into_response();
            page::page_headers(page.headers_mut());
            page
        }
        Err(AuthorizationFailure::Redirect {
            error,
            description,
            redirect_uri,
            state,
        }) => found(&redirect_for_error(
            error,
            &description,
            &redirect_uri,
            &state,
            &urls.issuer,
        )),
    };
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

/// An authorization the person may act on, or the reply that ends it.
enum Resolved {
    Ready(AuthorizationRequest),
    Reply(Response),
}

fn resolve(oauth: &McpOAuth, urls: &Urls, request: &McpAuthorizationRequest) -> Resolved {
    match oauth.validate_authorization(urls, request) {
        Ok(authorization) => Resolved::Ready(authorization),
        Err(AuthorizationFailure::Page(message)) => Resolved::Reply(approval_error(message)),
        Err(AuthorizationFailure::Redirect {
            error,
            description,
            redirect_uri,
            state,
        }) => Resolved::Reply(
            Json(json!({
                "redirectTo": redirect_for_error(error, &description, &redirect_uri, &state, &urls.issuer)
            }))
            .into_response(),
        ),
    }
}

async fn approval(State(oauth): Oauth, headers: HeaderMap, body: Bytes) -> Response {
    let Ok(request) = serde_json::from_slice::<McpAuthorizationRequest>(&body) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let urls = Urls::of(&headers);
    let authorization = match resolve(&oauth, &urls, &request) {
        Resolved::Ready(authorization) => authorization,
        Resolved::Reply(reply) => return reply,
    };
    let host = |url: &str| {
        Url::parse(url)
            .ok()
            .map(|u| match u.port() {
                Some(port) => format!("{}:{port}", u.host_str().unwrap_or_default()),
                None => u.host_str().unwrap_or_default().to_owned(),
            })
            .unwrap_or_default()
    };
    no_store(
        Json(json!({
            "clientName": authorization.client.name,
            "redirectHost": host(&authorization.redirect_uri),
            "environmentHost": host(&urls.issuer),
        }))
        .into_response(),
    )
}

async fn decision(State(oauth): Oauth, headers: HeaderMap, body: Bytes) -> Response {
    let Ok(request) = serde_json::from_slice::<McpApprovalDecisionRequest>(&body) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let urls = Urls::of(&headers);
    let authorization = match resolve(&oauth, &urls, &request.authorization) {
        Resolved::Ready(authorization) => authorization,
        Resolved::Reply(reply) => return reply,
    };
    let redirect_to = match &request.decision {
        McpApprovalDecision::Deny {} => Ok(oauth.deny(&authorization)),
        decision => oauth.approve(&authorization, decision),
    };
    no_store(match redirect_to {
        Ok(redirect_to) => Json(json!({"redirectTo": redirect_to})).into_response(),
        Err(message) => approval_error(message),
    })
}

fn is_form(headers: &HeaderMap) -> bool {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("application/x-www-form-urlencoded"))
}

fn unsupported_content_type(headers: &HeaderMap) -> Response {
    let received = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    (
        StatusCode::UNSUPPORTED_MEDIA_TYPE,
        [(header::CONTENT_TYPE, "text/plain")],
        format!("Unsupported content-type: {received}"),
    )
        .into_response()
}

async fn token(State(oauth): Oauth, headers: HeaderMap, body: Bytes) -> Response {
    if !is_form(&headers) {
        return unsupported_content_type(&headers);
    }
    let form: TokenForm = serde_urlencoded::from_bytes(&body).unwrap_or_default();
    let urls = Urls::of(&headers);
    let client = ClientMetadata {
        label: None,
        device_type: None,
        os: headers
            .get(header::USER_AGENT)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned),
    };
    no_store(match oauth.exchange_code(&urls, client, &form) {
        Ok(result) => Json(result).into_response(),
        Err(error) => oauth_error(StatusCode::BAD_REQUEST, error),
    })
}

async fn revoke(State(oauth): Oauth, headers: HeaderMap, body: Bytes) -> Response {
    if !is_form(&headers) {
        return unsupported_content_type(&headers);
    }
    #[derive(serde::Deserialize, Default)]
    struct Revoke {
        token: Option<String>,
    }
    let revoke: Revoke = serde_urlencoded::from_bytes(&body).unwrap_or_default();
    // RFC 7009 §2.2: an unknown or already revoked token gets the same 200 as a revoked one.
    if let Some(token) = revoke.token {
        let _ = oauth.state.auth_store.revoke_mcp_client_token(&token);
    }
    no_store(StatusCode::OK.into_response())
}
