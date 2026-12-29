//! Access requests (Kiln-only): a machine that found this one asks for access to it, and the
//! user here approves or denies, instead of carrying a pairing code across by hand.
//!
//! A request asks for up to three **parts** (version 2; version 1 only knew the link), each at
//! an access, named from the requester A's side:
//! - `environment`: show B in A's app. Approving mints a one-use **client** pairing credential
//!   at [`client_scopes`] of the access, which A's app collects (`kiln.accessRequests.collect`)
//!   and pairs with, as T3's `peerLinks.pairClient` hands one over.
//! - `link`: A's agents can use B (a link A → B), as in version 1.
//! - `linkBack`: B's agents can use A (a link B → A). B's approval leaves a one-use allowance:
//!   once A's link to B is there, A links back over it (`link_back::ask`) and B accepts that
//!   link session even below full access, at no more than the access approved.
//!
//! B's user sees every part and can untick or lower each; nothing is granted beyond what was
//! asked.
//!
//! **On B** (the machine asked):
//! - `GET /api/kiln/peer-link/access-requests` → `{kiln: true, acceptsAccessRequests}`, so
//!   discovery can tell Kiln from T3. Unauthenticated, and says nothing else.
//! - `POST /api/kiln/peer-link/access-requests` `{environmentId, label, requestedAccess,
//!   version?, parts?}` →
//!   `{requestId, pollToken, expiresAt}`. Unauthenticated, so it is fenced: off unless the user
//!   turned on "Allow access requests" (and Linked environments), only from loopback, private-LAN
//!   or Tailscale addresses, rate-limited per address, at most [`MAX_PENDING`] waiting, and each
//!   expires after the TTL. Nothing is ever approved without the user.
//! - `GET /api/kiln/peer-link/access-requests/{id}` with `authorization: Bearer <pollToken>` →
//!   `{status: pending|denied|expired|collected}`, or once approved `{status: "approved",
//!   parts, pairingCode?, access?, client?: {credential, access, expiresAt}, linkBack?:
//!   {access}}`: what B's user granted, handed out once. The poll token never leaves the
//!   requester.
//! - WebSocket RPCs for B's client: `kiln.accessRequests.subscribe` (the setting, waiting
//!   requests and this machine's own outgoing ones), `kiln.accessRequests.setEnabled`,
//!   `kiln.accessRequests.answer`.
//!
//! **On A** (the machine asking), `kiln.accessRequests.request {url, environmentId?, access}`
//! sends the request and polls; once approved it links with the code exactly as
//! `peerLinks.link` would, keeping only an address that answers as the machine discovered.
//!
//! Polling rather than a callback: B never has to reach A, A exposes nothing new, and only the
//! holder of the poll token can collect the code.

use std::collections::HashMap;
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::Router;
use axum::extract::{ConnectInfo, Path, State};
use axum::http::{Extensions, HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Json, Response};
use axum::routing::get;
use chrono::{DateTime, Utc};
use kiln_protocol::auth::AuthScope;
use kiln_protocol::peer::{McpClientAccess, PairingPurpose, PeerLinkCreateInput};
use rand::Rng as _;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::watch;

use super::links::PeerLinks;
use super::{LinksFlag, thread_routes};
use crate::ServerState;
use crate::auth::PairingOptions;
use crate::listener::RemoteAddr;
use crate::rpc::{Registry, RpcError};

pub const ACCESS_REQUEST_ROUTE: &str = "/api/kiln/peer-link/access-requests";
/// Requests waiting for the user at once.
pub const MAX_PENDING: usize = 5;
/// Requests one address may send in [`RATE_WINDOW`].
pub const RATE_LIMIT: usize = 5;
pub const RATE_WINDOW: Duration = Duration::from_secs(10 * 60);
pub const DEFAULT_TTL: Duration = Duration::from_secs(5 * 60);
const LABEL_MAX: usize = 80;
const POLL_EVERY: Duration = Duration::from_secs(2);
/// The request format this server speaks: 2 adds `parts`.
pub const VERSION: u64 = 2;

/// The scopes a client paired through an access request gets at `access`: read-only looks,
/// full access is everything a pairing link grants, and anything between may use the machine
/// (threads, terminals, files, git) but not its settings or who may use it.
pub fn client_scopes(access: McpClientAccess) -> Vec<AuthScope> {
    use AuthScope::*;
    let look = [
        OrchestrationRead,
        DiagnosticsRead,
        TerminalRead,
        FilesystemRead,
    ];
    match access {
        McpClientAccess::ReadOnly => look.to_vec(),
        McpClientAccess::FullAccess => AuthScope::STANDARD.to_vec(),
        _ => look
            .into_iter()
            .chain([
                OrchestrationOperate,
                TerminalOperate,
                FilesystemWrite,
                PreviewOperate,
                SourceControlWrite,
            ])
            .collect(),
    }
}

/// One part of a request, at an access.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Part {
    pub access: McpClientAccess,
}

/// What a request asks for, or an answer grants.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Parts {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment: Option<Part>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<Part>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link_back: Option<Part>,
}

impl Parts {
    fn is_empty(&self) -> bool {
        self.environment.is_none() && self.link.is_none() && self.link_back.is_none()
    }

    /// `chosen`, but never a part not asked for, nor above the access asked.
    fn narrowed(&self, chosen: &Parts) -> Parts {
        let narrow = |asked: Option<Part>, chosen: Option<Part>| {
            let (asked, chosen) = (asked?, chosen?);
            Some(Part {
                access: if rank(chosen.access) <= rank(asked.access) {
                    chosen.access
                } else {
                    asked.access
                },
            })
        };
        Parts {
            environment: narrow(self.environment, chosen.environment),
            link: narrow(self.link, chosen.link),
            link_back: narrow(self.link_back, chosen.link_back),
        }
    }
}

/// Least to most.
pub fn rank(access: McpClientAccess) -> usize {
    McpClientAccess::ALL
        .iter()
        .position(|a| *a == access)
        .unwrap_or(0)
}

/// Reads `tailscale status --json`; `None` when Tailscale is not installed or not up.
#[derive(Clone)]
pub struct TailscaleStatus(pub Arc<dyn Fn() -> Option<String> + Send + Sync>);

impl std::fmt::Debug for TailscaleStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TailscaleStatus")
    }
}

/// Runs `tailscale status --json` (the macOS app bundles the CLI), or `None`.
pub fn system_tailscale_status() -> Option<String> {
    [
        "tailscale",
        "/Applications/Tailscale.app/Contents/MacOS/Tailscale",
    ]
    .iter()
    .find_map(|cli| {
        let output = std::process::Command::new(cli)
            .args(["status", "--json"])
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output()
            .ok()?;
        output
            .status
            .success()
            .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
    })
}

/// Whether an unauthenticated request may come from `ip`: this machine, a private LAN, or the
/// tailnet (`100.64.0.0/10`, `fd7a:115c:a1e0::/48`). Never the open internet.
pub fn source_allowed(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || (a == 100 && (64..128).contains(&b))
        }
        IpAddr::V6(v6) => {
            let s = v6.segments();
            v6.is_loopback()
                || (s[0] & 0xfe00) == 0xfc00
                || (s[0] & 0xffc0) == 0xfe80
                || (s[0] == 0xfd7a && s[1] == 0x115c && s[2] == 0xa1e0)
        }
    }
}

/// The Tailscale node name of `ip`, from `tailscale status --json`.
pub fn tailscale_node(status: &str, ip: IpAddr) -> Option<String> {
    let status: Value = serde_json::from_str(status).ok()?;
    let ip = ip.to_canonical().to_string();
    status["Peer"].as_object()?.values().find_map(|peer| {
        peer["TailscaleIPs"]
            .as_array()?
            .iter()
            .any(|a| a.as_str() == Some(ip.as_str()))
            .then(|| peer["HostName"].as_str().map(str::to_owned))?
    })
}

fn random_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    rand::rng().fill(&mut buf[..]);
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum RequestStatus {
    Pending,
    Approved,
    Denied,
    Expired,
}

/// A request waiting here, as B's user sees it. What it says about itself is unverified.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IncomingRequest {
    pub request_id: String,
    pub environment_id: String,
    pub label: String,
    pub requested_access: McpClientAccess,
    /// What it asks for (a version 1 request asks for the link only).
    pub parts: Parts,
    /// What the user here granted, once approved.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub granted: Option<Parts>,
    /// The requester has collected what was granted.
    pub collected: bool,
    /// This machine linked back to the requester under the approval.
    pub linked_back: bool,
    pub source_address: String,
    /// Tailscale's name for the source address: the one thing here the network vouches for.
    /// Through the server's own tailnet device, also its owner (`linux-box (ada@example.com)`).
    pub tailscale_node: Option<String>,
    pub created_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
    pub status: RequestStatus,
    #[serde(skip)]
    poll_token: String,
    #[serde(skip)]
    expires: Instant,
    /// Set once approved, until the requester collects it: the answer's body.
    #[serde(skip)]
    answer: Option<Value>,
    /// Set once a link back was approved, until it is used or the request expires.
    #[serde(skip)]
    link_back_allowance: Option<McpClientAccess>,
    #[serde(skip)]
    source_ip: Option<IpAddr>,
}

/// A request this machine sent, as its user sees it.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OutgoingRequest {
    pub request_id: String,
    pub url: String,
    pub environment_id: Option<String>,
    pub label: Option<String>,
    /// `pending`, `linked` (the link is made), `approved` (something else was granted),
    /// `denied`, `expired` or `failed`.
    pub status: String,
    pub message: Option<String>,
    /// How each part asked for went: `{status: pending|done|ready|collected|denied|failed|
    /// unsupported, message?}`.
    pub parts: serde_json::Map<String, Value>,
    /// A client pairing for the requesting app, until it collects it.
    #[serde(skip)]
    client: Option<Value>,
    /// The session that asked: only it may collect the client pairing.
    #[serde(skip)]
    session_id: String,
}

#[derive(Default)]
struct Inner {
    enabled: bool,
    incoming: Vec<IncomingRequest>,
    outgoing: Vec<OutgoingRequest>,
    sent: HashMap<IpAddr, Vec<Instant>>,
}

pub struct AccessRequests {
    inner: Mutex<Inner>,
    changed: watch::Sender<u64>,
    file: PathBuf,
    ttl: Duration,
    tailscale: Option<TailscaleStatus>,
    tailnet: crate::tailnet::NodeSlot,
}

#[derive(Serialize, Deserialize, Default)]
struct Saved {
    #[serde(default)]
    enabled: bool,
}

fn refusal(status: StatusCode, error: &str) -> Response {
    thread_routes::refusal(status, error)
}

impl AccessRequests {
    pub(crate) fn new(
        home: &std::path::Path,
        ttl: Duration,
        tailscale: Option<TailscaleStatus>,
        tailnet: crate::tailnet::NodeSlot,
    ) -> Self {
        let file = home.join("access-requests.json");
        let saved: Saved = std::fs::read_to_string(&file)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        AccessRequests {
            inner: Mutex::new(Inner {
                enabled: saved.enabled,
                ..Inner::default()
            }),
            changed: watch::channel(0).0,
            file,
            ttl,
            tailscale,
            tailnet,
        }
    }

    fn touch(&self) {
        self.changed.send_modify(|n| *n += 1);
    }

    /// Marks requests whose time ran out.
    fn expire(inner: &mut Inner) {
        let now = Instant::now();
        for request in &mut inner.incoming {
            if request.status == RequestStatus::Pending && request.expires <= now {
                request.status = RequestStatus::Expired;
            }
        }
        // Answered and expired ones are kept only until their TTL has passed twice.
        inner.incoming.retain(|r| {
            r.status == RequestStatus::Pending || r.expires + Duration::from_secs(300) > now
        });
    }

    pub fn enabled(&self) -> bool {
        self.inner.lock().unwrap().enabled
    }

    pub fn set_enabled(&self, on: bool) {
        {
            let mut inner = self.inner.lock().unwrap();
            inner.enabled = on;
            if !on {
                // Turning it off ends what is waiting.
                for r in &mut inner.incoming {
                    if r.status == RequestStatus::Pending {
                        r.status = RequestStatus::Denied;
                    }
                }
            }
        }
        if let Ok(text) = serde_json::to_string(&Saved { enabled: on }) {
            let _ = std::fs::write(&self.file, text);
        }
        self.touch();
    }

    pub fn snapshot(&self) -> Value {
        let mut inner = self.inner.lock().unwrap();
        Self::expire(&mut inner);
        json!({
            "enabled": inner.enabled,
            "incoming": inner.incoming,
            "outgoing": inner.outgoing,
        })
    }

    /// The user's answer to a waiting request. Approving mints what the requester collects:
    /// a link code, a client pairing, and an allowance to link back, for each part granted.
    /// `chosen` is what the user ticked (`None`: a version 1 answer, the link at `access`);
    /// nothing is granted beyond what was asked. `holds` checks the answering session holds
    /// the scopes it hands out.
    fn answer(
        &self,
        state: &ServerState,
        request_id: &str,
        approve: bool,
        chosen: Option<Parts>,
        access: Option<McpClientAccess>,
        holds: &dyn Fn(&[AuthScope]) -> Result<(), RpcError>,
    ) -> Result<Value, RpcError> {
        let fail =
            |reason: &str| RpcError::Fail(json!({"_tag": "AccessRequestError", "reason": reason}));
        let mut inner = self.inner.lock().unwrap();
        Self::expire(&mut inner);
        let request = inner
            .incoming
            .iter_mut()
            .find(|r| r.request_id == request_id)
            .ok_or_else(|| fail("not_found"))?;
        match request.status {
            RequestStatus::Pending => {}
            RequestStatus::Expired => return Err(fail("expired")),
            _ => return Err(fail("already_answered")),
        }
        let granted = approve
            .then(|| {
                let chosen = chosen.unwrap_or(Parts {
                    link: Some(Part {
                        access: access.unwrap_or(request.requested_access),
                    }),
                    ..Parts::default()
                });
                request.parts.narrowed(&chosen)
            })
            .filter(|granted| !granted.is_empty());
        let Some(granted) = granted else {
            request.status = RequestStatus::Denied;
            drop(inner);
            self.touch();
            return Ok(Value::Null);
        };
        // Handing out access takes holding it.
        if let Some(link) = granted.link {
            holds(link.access.scopes())?;
        }
        if let Some(environment) = granted.environment {
            holds(&client_scopes(environment.access))?;
        }
        let mut answer = json!({"status": "approved", "parts": granted});
        if let Some(link) = granted.link {
            let code = state
                .auth_store
                .issue_pairing_credential(PairingOptions {
                    access: Some(link.access),
                    purpose: Some(PairingPurpose::PeerLink),
                    label: Some(format!("Access request · {}", request.label)),
                    ttl: Some(self.ttl),
                    ..PairingOptions::default()
                })
                .map_err(|_| fail("storage"))?;
            answer["pairingCode"] = json!(code.credential);
            answer["access"] = json!(link.access);
        }
        if let Some(environment) = granted.environment {
            let client = state
                .auth_store
                .issue_pairing_credential(PairingOptions {
                    label: Some(format!("{} · access request", request.label)),
                    scopes: Some(client_scopes(environment.access)),
                    ttl: Some(self.ttl),
                    ..PairingOptions::default()
                })
                .map_err(|_| fail("storage"))?;
            answer["client"] = json!({
                "credential": client.credential,
                "access": environment.access,
                "expiresAt": kiln_protocol::time::Timestamp::from(client.expires_at).to_string(),
            });
        }
        if let Some(back) = granted.link_back {
            request.link_back_allowance = Some(back.access);
            answer["linkBack"] = json!({"access": back.access});
        }
        request.answer = Some(answer);
        request.granted = Some(granted);
        request.status = RequestStatus::Approved;
        drop(inner);
        self.touch();
        Ok(Value::Null)
    }

    /// The approved link back waiting for `environment_id` from `ip`, if any: its request and
    /// the most access approved. Good until the request's time has passed twice.
    pub(crate) fn link_back_allowance(
        &self,
        environment_id: &str,
        ip: IpAddr,
    ) -> Option<(String, McpClientAccess)> {
        let mut inner = self.inner.lock().unwrap();
        Self::expire(&mut inner);
        let now = Instant::now();
        let ip = ip.to_canonical();
        inner.incoming.iter().find_map(|r| {
            (r.status == RequestStatus::Approved
                && r.environment_id == environment_id
                && r.source_ip == Some(ip)
                && r.expires + self.ttl > now)
                .then_some(())?;
            Some((r.request_id.clone(), r.link_back_allowance?))
        })
    }

    /// The approved link back was made: the allowance is spent.
    pub(crate) fn linked_back(&self, request_id: &str) {
        if let Some(r) = self
            .inner
            .lock()
            .unwrap()
            .incoming
            .iter_mut()
            .find(|r| r.request_id == request_id)
        {
            r.link_back_allowance = None;
            r.linked_back = true;
        }
        self.touch();
    }
}

// --- B: the routes ----------------------------------------------------------------------------

#[derive(Clone)]
pub(crate) struct AccessRequestRoutes {
    pub requests: Arc<AccessRequests>,
    pub enabled: LinksFlag,
}

pub(crate) fn router(routes: AccessRequestRoutes) -> Router {
    Router::new()
        .route(ACCESS_REQUEST_ROUTE, get(info).post(create))
        .route(&format!("{ACCESS_REQUEST_ROUTE}/{{id}}"), get(poll))
        .with_state(routes)
}

async fn info(State(routes): State<AccessRequestRoutes>) -> Response {
    Json(json!({
        "kiln": true,
        "acceptsAccessRequests": routes.requests.enabled() && routes.enabled.get(),
        "version": VERSION,
    }))
    .into_response()
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CreateRequest {
    environment_id: String,
    label: String,
    requested_access: McpClientAccess,
    /// 2 with `parts`; absent from a version 1 requester, which asks for the link only.
    #[serde(default)]
    version: Option<u64>,
    #[serde(default)]
    parts: Option<Parts>,
}

async fn create(
    State(routes): State<AccessRequestRoutes>,
    headers: HeaderMap,
    extensions: Extensions,
    body: axum::body::Bytes,
) -> Response {
    // Pages in a browser never ask.
    if headers.contains_key(header::ORIGIN) {
        return refusal(StatusCode::FORBIDDEN, "origin_not_allowed");
    }
    let Some(ConnectInfo(RemoteAddr(source))) =
        extensions.get::<ConnectInfo<RemoteAddr>>().cloned()
    else {
        return refusal(StatusCode::FORBIDDEN, "source_not_allowed");
    };
    let ip = source.ip().to_canonical();
    let requests = &routes.requests;
    if !requests.enabled() || !routes.enabled.get() {
        return refusal(StatusCode::FORBIDDEN, "access_requests_off");
    }
    if !source_allowed(ip) {
        return refusal(StatusCode::FORBIDDEN, "source_not_allowed");
    }
    let Ok(request) = serde_json::from_slice::<CreateRequest>(&body) else {
        return refusal(StatusCode::BAD_REQUEST, "invalid_request");
    };
    let label: String = request.label.trim().chars().take(LABEL_MAX).collect();
    let environment_id: String = request
        .environment_id
        .trim()
        .chars()
        .take(LABEL_MAX)
        .collect();
    if label.is_empty() || environment_id.is_empty() {
        return refusal(StatusCode::BAD_REQUEST, "invalid_request");
    }
    let parts = match (request.version, request.parts) {
        (Some(version), Some(parts)) if version >= 2 => parts,
        _ => Parts {
            link: Some(Part {
                access: request.requested_access,
            }),
            ..Parts::default()
        },
    };
    if parts.is_empty() {
        return refusal(StatusCode::BAD_REQUEST, "invalid_request");
    }
    let now = Instant::now();
    let created = {
        let mut inner = requests.inner.lock().unwrap();
        AccessRequests::expire(&mut inner);
        let sent = inner.sent.entry(ip).or_default();
        sent.retain(|at| now.duration_since(*at) < RATE_WINDOW);
        if sent.len() >= RATE_LIMIT {
            return refusal(StatusCode::TOO_MANY_REQUESTS, "rate_limited");
        }
        sent.push(now);
        let pending = inner
            .incoming
            .iter()
            .filter(|r| r.status == RequestStatus::Pending)
            .count();
        if pending >= MAX_PENDING {
            return refusal(StatusCode::TOO_MANY_REQUESTS, "too_many_pending");
        }
        let created = IncomingRequest {
            request_id: random_hex(16),
            environment_id,
            label,
            requested_access: request.requested_access,
            parts,
            granted: None,
            collected: false,
            linked_back: false,
            source_address: ip.to_string(),
            tailscale_node: None,
            created_at: Utc::now(),
            expires_at: Utc::now() + requests.ttl,
            status: RequestStatus::Pending,
            poll_token: random_hex(32),
            expires: now + requests.ttl,
            answer: None,
            link_back_allowance: None,
            source_ip: Some(ip),
        };
        inner.incoming.push(created.clone());
        created
    };
    // Who the tailnet says it is, looked up off the request's path: by the server's own tailnet
    // device when it runs, else by the Tailscale installed here.
    let device = requests.tailnet.read().unwrap().clone();
    let tailscale = requests.tailscale.clone();
    if device.is_some() || tailscale.is_some() {
        let requests = requests.clone();
        let id = created.request_id.clone();
        tokio::task::spawn_blocking(move || {
            let named = device
                .and_then(|device| device.whois(ip))
                .map(|whois| match whois.user {
                    Some(user) => format!("{} ({user})", whois.node),
                    None => whois.node,
                })
                .or_else(|| {
                    tailscale
                        .and_then(|tailscale| (tailscale.0)())
                        .and_then(|status| tailscale_node(&status, ip))
                });
            if let Some(node) = named {
                if let Some(r) = requests
                    .inner
                    .lock()
                    .unwrap()
                    .incoming
                    .iter_mut()
                    .find(|r| r.request_id == id)
                {
                    r.tailscale_node = Some(node);
                }
                requests.touch();
            }
        });
    }
    requests.touch();
    let mut response = Json(json!({
        "requestId": created.request_id,
        "pollToken": created.poll_token,
        "expiresAt": created.expires_at,
    }))
    .into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
    response
}

async fn poll(
    State(routes): State<AccessRequestRoutes>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    let token = thread_routes::bearer(&headers)
        .unwrap_or_default()
        .to_owned();
    let mut collected = false;
    let answer = {
        let mut inner = routes.requests.inner.lock().unwrap();
        AccessRequests::expire(&mut inner);
        let Some(request) = inner
            .incoming
            .iter_mut()
            .find(|r| r.request_id == id && constant_time_eq(&r.poll_token, &token))
        else {
            return refusal(StatusCode::NOT_FOUND, "not_found");
        };
        match (request.status, request.answer.take()) {
            (RequestStatus::Approved, Some(answer)) => {
                request.collected = true;
                collected = true;
                answer
            }
            // Handed out once.
            (RequestStatus::Approved, None) => json!({"status": "collected"}),
            (status, _) => json!({"status": status}),
        }
    };
    if collected {
        routes.requests.touch();
    }
    let mut response = Json(answer).into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
    response
}

fn constant_time_eq(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && a.bytes()
            .zip(b.bytes())
            .fold(0u8, |acc, (x, y)| acc | (x ^ y))
            == 0
}

// --- A: asking --------------------------------------------------------------------------------

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RequestInput {
    url: String,
    environment_id: Option<String>,
    /// Version 1: the link at this access.
    #[serde(default)]
    access: Option<McpClientAccess>,
    /// What to ask for; wins over `access`.
    #[serde(default)]
    parts: Option<Parts>,
}

impl RequestInput {
    fn parts(&self) -> Parts {
        self.parts.unwrap_or(Parts {
            link: self.access.map(|access| Part { access }),
            ..Parts::default()
        })
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AnswerInput {
    request_id: String,
    approve: bool,
    access: Option<McpClientAccess>,
    #[serde(default)]
    parts: Option<Parts>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CollectInput {
    request_id: String,
}

#[derive(Deserialize)]
struct EnabledInput {
    enabled: bool,
}

#[derive(Deserialize)]
struct Empty(#[allow(dead_code)] Value);

/// What to send a machine that answered `info` (`GET` on the route): the body, and the parts it
/// cannot take. A version 1 Kiln takes the link only: the other parts are left out (and
/// reported `unsupported`), and with no link asked for there is nothing it can take.
pub fn plan_request(
    info: &Value,
    environment_id: &str,
    label: &str,
    parts: Parts,
) -> Result<(Value, Vec<&'static str>), &'static str> {
    let version = info["version"].as_u64().unwrap_or(1);
    if version >= 2 {
        let requested = parts
            .link
            .or(parts.environment)
            .or(parts.link_back)
            .map_or(McpClientAccess::ReadOnly, |p| p.access);
        return Ok((
            json!({"environmentId": environment_id, "label": label,
                   "requestedAccess": requested, "version": VERSION, "parts": parts}),
            Vec::new(),
        ));
    }
    let Some(link) = parts.link else {
        return Err("older_version");
    };
    let mut unsupported = Vec::new();
    if parts.environment.is_some() {
        unsupported.push("environment");
    }
    if parts.link_back.is_some() {
        unsupported.push("linkBack");
    }
    Ok((
        json!({"environmentId": environment_id, "label": label, "requestedAccess": link.access}),
        unsupported,
    ))
}

fn part_outcome(status: &str, message: Option<String>) -> Value {
    match message {
        Some(message) => json!({"status": status, "message": message}),
        None => json!({"status": status}),
    }
}

/// Sends a request to `url` and follows it, in the background: the link, the link back and the
/// client pairing, each as granted.
async fn request(
    requests: Arc<AccessRequests>,
    state: Arc<ServerState>,
    links: Arc<PeerLinks>,
    input: RequestInput,
    session_id: String,
) -> Result<Value, RpcError> {
    let fail = |reason: &str, message: String| {
        RpcError::Fail(json!({"_tag": "AccessRequestError", "reason": reason, "message": message}))
    };
    let parts = input.parts();
    if parts.is_empty() {
        return Err(fail("invalid_request", "Nothing was asked for.".into()));
    }
    let url =
        super::links::peer_origin(&input.url).map_err(|e| fail("invalid_address", e.message))?;
    let http = links.http().clone();
    // Which version it speaks: an older Kiln only takes the link.
    let info: Value = match http
        .get(format!("{url}{ACCESS_REQUEST_ROUTE}"))
        .timeout(Duration::from_secs(10))
        .send()
        .await
    {
        Ok(response) if response.status().is_success() => {
            response.json().await.unwrap_or(Value::Null)
        }
        _ => Value::Null,
    };
    let (body, unsupported) = plan_request(
        &info,
        &state.descriptor.environment_id,
        &state.descriptor.label,
        parts,
    )
    .map_err(|_| {
        fail(
            "older_version",
            "The other machine runs an older Kiln: it can only grant \"Agents here can use it\". Ask for that, or add it with a pairing code.".into(),
        )
    })?;
    let waiting = state.orchestrator.inner.work_gate.access_request();
    let waiting = waiting.ok_or_else(|| fail("refused", crate::work::CLOSED.into()))?;
    let response = http
        .post(format!("{url}{ACCESS_REQUEST_ROUTE}"))
        .timeout(Duration::from_secs(10))
        .json(&body)
        .send()
        .await
        .map_err(|_| fail("unreachable", "The other machine does not answer.".into()))?;
    let status = response.status();
    let body: Value = response.json().await.unwrap_or(Value::Null);
    if !status.is_success() {
        let message = match (status.as_u16(), body["error"].as_str()) {
            (404 | 405, _) => "The other machine doesn't take access requests (it may be T3 Code). Link it with a pairing code.".to_owned(),
            (_, Some("access_requests_off")) => "The other machine doesn't allow access requests. Turn on \"Allow access requests\" there, or use a pairing code.".to_owned(),
            (_, Some("source_not_allowed")) => "The other machine only takes access requests from its own network or tailnet.".to_owned(),
            (_, Some("rate_limited" | "too_many_pending")) => "The other machine has too many access requests right now. Try again later.".to_owned(),
            _ => "The other machine refused the access request.".to_owned(),
        };
        return Err(fail(body["error"].as_str().unwrap_or("refused"), message));
    }
    let (Some(request_id), Some(poll_token)) = (
        body["requestId"].as_str().map(str::to_owned),
        body["pollToken"].as_str().map(str::to_owned),
    ) else {
        return Err(fail("refused", "The other machine answered oddly.".into()));
    };
    let mut outcomes = serde_json::Map::new();
    for (key, part) in [
        ("environment", parts.environment),
        ("link", parts.link),
        ("linkBack", parts.link_back),
    ] {
        if part.is_some() {
            let outcome = if unsupported.contains(&key) {
                part_outcome(
                    "unsupported",
                    Some("The other machine runs an older Kiln that can't grant this.".into()),
                )
            } else {
                part_outcome("pending", None)
            };
            outcomes.insert(key.into(), outcome);
        }
    }
    requests
        .inner
        .lock()
        .unwrap()
        .outgoing
        .push(OutgoingRequest {
            request_id: request_id.clone(),
            url: url.clone(),
            environment_id: input.environment_id.clone(),
            label: None,
            status: "pending".into(),
            message: None,
            parts: outcomes,
            client: None,
            session_id,
        });
    requests.touch();
    let id = request_id.clone();
    let follow = requests.clone();
    tokio::spawn(async move {
        let _waiting = waiting;
        let deadline = Instant::now() + follow.ttl + Duration::from_secs(30);
        loop {
            tokio::time::sleep(POLL_EVERY.min(follow.ttl / 4)).await;
            if Instant::now() > deadline {
                follow.settle(&id, "expired", None, None, &[]);
                return;
            }
            let Ok(answer) = http
                .get(format!("{url}{ACCESS_REQUEST_ROUTE}/{id}"))
                .bearer_auth(&poll_token)
                .timeout(Duration::from_secs(10))
                .send()
                .await
            else {
                continue;
            };
            let Ok(answer) = answer.json::<Value>().await else {
                continue;
            };
            match answer["status"].as_str() {
                Some("pending") => continue,
                Some("approved") => {
                    follow
                        .collect_answer(
                            &state,
                            &links,
                            &id,
                            &url,
                            input.environment_id.as_deref(),
                            parts,
                            &answer,
                        )
                        .await;
                    return;
                }
                Some(status @ ("denied" | "expired")) => {
                    follow.settle(&id, status, None, None, &[]);
                    return;
                }
                _ => {
                    follow.settle(
                        &id,
                        "failed",
                        Some("The request is gone.".into()),
                        None,
                        &[],
                    );
                    return;
                }
            }
        }
    });
    Ok(json!({"requestId": request_id}))
}

impl AccessRequests {
    /// Ends a sent request: its status, and each part still pending as `parts_to` says (by
    /// default as the status).
    fn settle(
        &self,
        id: &str,
        status: &str,
        message: Option<String>,
        label: Option<String>,
        parts_to: &[(&str, Value)],
    ) {
        {
            let mut inner = self.inner.lock().unwrap();
            if let Some(o) = inner.outgoing.iter_mut().find(|o| o.request_id == id) {
                for (key, outcome) in parts_to {
                    o.parts.insert((*key).to_owned(), outcome.clone());
                }
                let fallback = match status {
                    "linked" | "approved" => "denied",
                    other => other,
                };
                for outcome in o.parts.values_mut() {
                    if outcome["status"] == "pending" {
                        *outcome = part_outcome(fallback, None);
                    }
                }
                o.status = status.to_owned();
                o.message = message;
                if label.is_some() {
                    o.label = label;
                }
            }
        }
        self.touch();
    }

    fn set_part(&self, id: &str, key: &str, outcome: Value) {
        if let Some(o) = self
            .inner
            .lock()
            .unwrap()
            .outgoing
            .iter_mut()
            .find(|o| o.request_id == id)
        {
            o.parts.insert(key.to_owned(), outcome);
        }
        self.touch();
    }

    /// Carries out an approval: the link, then the link back over it, and the client pairing
    /// kept for the app to collect. An answer without `parts` is a version 1 Kiln's: the link
    /// only.
    #[allow(clippy::too_many_arguments)]
    async fn collect_answer(
        &self,
        state: &ServerState,
        links: &PeerLinks,
        id: &str,
        url: &str,
        expected: Option<&str>,
        asked: Parts,
        answer: &Value,
    ) {
        let v2 = answer.get("parts").is_some();
        let mut label = None;
        let mut linked_environment = None;
        // The link this way.
        if asked.link.is_some() {
            let outcome = match (
                answer["pairingCode"].as_str(),
                serde_json::from_value::<McpClientAccess>(answer["access"].clone()),
            ) {
                (Some(code), Ok(access)) => {
                    let linked = links
                        .link(&PeerLinkCreateInput {
                            url: url.to_owned(),
                            alternate_urls: None,
                            pairing_code: code.to_owned(),
                            access,
                            expected_environment_id: expected.map(str::to_owned),
                            expected_label: None,
                        })
                        .await;
                    match linked {
                        Ok(link) => {
                            label = Some(link.label.clone());
                            linked_environment = Some((link.environment_id.clone(), link.access));
                            part_outcome("done", None)
                        }
                        Err(error) => part_outcome("failed", Some(error.message)),
                    }
                }
                _ => part_outcome("denied", None),
            };
            self.set_part(id, "link", outcome);
        }
        // The client pairing, for the app that asked.
        if asked.environment.is_some() {
            let outcome = if answer["client"]["credential"].is_string() {
                let client = json!({
                    "environmentId": expected,
                    "label": label,
                    "url": url,
                    "credential": answer["client"]["credential"],
                    "access": answer["client"]["access"],
                    "expiresAt": answer["client"]["expiresAt"],
                });
                if let Some(o) = self
                    .inner
                    .lock()
                    .unwrap()
                    .outgoing
                    .iter_mut()
                    .find(|o| o.request_id == id)
                {
                    o.client = Some(client);
                }
                part_outcome("ready", None)
            } else if v2 {
                part_outcome("denied", None)
            } else {
                part_outcome(
                    "unsupported",
                    Some("The other machine runs an older Kiln that can't grant this.".into()),
                )
            };
            self.set_part(id, "environment", outcome);
        }
        // The link back, over the link this way (made now, or already there).
        if let Some(back) = asked.link_back {
            let existing = expected
                .and_then(|e| links.get(e).ok().flatten())
                .map(|l| (l.environment_id, l.access));
            let over = linked_environment.clone().or(existing);
            let granted =
                serde_json::from_value::<McpClientAccess>(answer["linkBack"]["access"].clone())
                    .ok();
            let outcome = match (over, granted) {
                (_, None) if v2 => part_outcome("denied", None),
                (None, _) => part_outcome(
                    "failed",
                    Some("Linking back needs the link to that machine, which wasn't made.".into()),
                ),
                (Some((environment_id, _)), Some(granted)) => {
                    let access = if rank(granted) <= rank(back.access) {
                        granted
                    } else {
                        back.access
                    };
                    let result =
                        super::link_back::ask_with(state, links, &environment_id, access, true)
                            .await;
                    if result["type"] == "linked" {
                        part_outcome("done", None)
                    } else {
                        part_outcome("failed", result["message"].as_str().map(str::to_owned))
                    }
                }
                // A version 1 Kiln never grants it, but a full-access link may still link back.
                (Some((environment_id, McpClientAccess::FullAccess)), None) if !v2 => {
                    let result =
                        super::link_back::ask(state, links, &environment_id, back.access).await;
                    if result["type"] == "linked" {
                        part_outcome("done", None)
                    } else {
                        part_outcome("unsupported", result["message"].as_str().map(str::to_owned))
                    }
                }
                (Some(_), None) => part_outcome(
                    "unsupported",
                    Some("The other machine runs an older Kiln that can't grant this.".into()),
                ),
            };
            self.set_part(id, "linkBack", outcome);
        }
        let status = if linked_environment.is_some() {
            "linked"
        } else {
            let inner = self.inner.lock().unwrap();
            let any_granted = inner
                .outgoing
                .iter()
                .find(|o| o.request_id == id)
                .is_some_and(|o| {
                    o.parts
                        .values()
                        .any(|p| matches!(p["status"].as_str(), Some("done" | "ready")))
                });
            if any_granted { "approved" } else { "failed" }
        };
        self.settle(id, status, None, label, &[]);
    }

    /// Hands the client pairing an approval brought to the session that asked for it, once.
    fn collect(&self, request_id: &str, session_id: &str) -> Option<Value> {
        let client = {
            let mut inner = self.inner.lock().unwrap();
            let o = inner
                .outgoing
                .iter_mut()
                .find(|o| o.request_id == request_id && o.session_id == session_id)?;
            let client = o.client.take()?;
            o.parts
                .insert("environment".into(), part_outcome("collected", None));
            client
        };
        self.touch();
        Some(client)
    }
}

/// The `kiln.accessRequests.*` RPCs.
pub(crate) fn register(
    registry: &mut Registry,
    requests: Arc<AccessRequests>,
    state: Arc<ServerState>,
    links: Arc<PeerLinks>,
) {
    let r = requests.clone();
    registry.register_stream(
        "kiln.accessRequests.subscribe",
        AuthScope::AccessRead,
        move |_, _: Empty| {
            let requests = r.clone();
            let changes = requests.changed.subscribe();
            futures::stream::unfold(
                (requests, changes, true),
                |(requests, mut changes, first)| async move {
                    if !first {
                        // Expiry changes the list without news, so look again now and then.
                        let _ =
                            tokio::time::timeout(Duration::from_secs(5), changes.changed()).await;
                    }
                    let snapshot = requests.snapshot();
                    Some((Ok::<_, RpcError>(snapshot), (requests, changes, false)))
                },
            )
        },
    );
    let r = requests.clone();
    registry.register_unary(
        "kiln.accessRequests.setEnabled",
        AuthScope::AccessWrite,
        move |_, input: EnabledInput| {
            let requests = r.clone();
            async move {
                requests.set_enabled(input.enabled);
                Ok(Value::Null)
            }
        },
    );
    let (r, s) = (requests.clone(), state.clone());
    registry.register_unary(
        "kiln.accessRequests.answer",
        AuthScope::AccessWrite,
        move |ctx, input: AnswerInput| {
            let (requests, state) = (r.clone(), s.clone());
            async move {
                requests.answer(
                    &state,
                    &input.request_id,
                    input.approve,
                    input.parts,
                    input.access,
                    &|scopes| ctx.require_scopes(scopes),
                )
            }
        },
    );
    let r = requests.clone();
    registry.register_unary(
        "kiln.accessRequests.collect",
        AuthScope::AccessWrite,
        move |ctx, input: CollectInput| {
            let requests = r.clone();
            async move {
                requests
                    .collect(&input.request_id, &ctx.session.id)
                    .ok_or_else(|| {
                        RpcError::Fail(json!({"_tag": "AccessRequestError", "reason": "not_found"}))
                    })
            }
        },
    );
    registry.register_unary(
        "kiln.accessRequests.request",
        AuthScope::AccessWrite,
        move |ctx, input: RequestInput| {
            let (requests, state, links) = (requests.clone(), state.clone(), links.clone());
            async move {
                let parts = input.parts();
                if let Some(link) = parts.link {
                    ctx.require_scopes(link.access.scopes())?;
                }
                // Linking back hands out access to this machine: the caller must hold it.
                if let Some(back) = parts.link_back {
                    ctx.require_scopes(back.access.scopes())?;
                }
                request(requests, state, links, input, ctx.session.id.clone()).await
            }
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_this_machine_a_private_lan_or_the_tailnet_may_ask() {
        for allowed in [
            "127.0.0.1",
            "::1",
            "10.1.2.3",
            "172.16.0.9",
            "192.168.1.5",
            "100.64.0.5",
            "100.127.255.1",
            "fd7a:115c:a1e0::5",
            "fd00::1",
            "fe80::1",
            "::ffff:192.168.1.5",
        ] {
            assert!(source_allowed(allowed.parse().unwrap()), "{allowed}");
        }
        for refused in [
            "8.8.8.8",
            "100.128.0.1",
            "203.0.113.7",
            "2001:db8::1",
            "::ffff:8.8.8.8",
        ] {
            assert!(!source_allowed(refused.parse().unwrap()), "{refused}");
        }
    }

    fn part(access: McpClientAccess) -> Option<Part> {
        Some(Part { access })
    }

    #[test]
    fn an_older_kiln_is_asked_for_the_link_only_and_the_rest_is_reported_unsupported() {
        let all = Parts {
            environment: part(McpClientAccess::Auto),
            link: part(McpClientAccess::FullAccess),
            link_back: part(McpClientAccess::ReadOnly),
        };
        let old = json!({"kiln": true, "acceptsAccessRequests": true});
        let (body, unsupported) = plan_request(&old, "env-a", "Mac", all).unwrap();
        assert_eq!(
            body,
            json!({"environmentId": "env-a", "label": "Mac", "requestedAccess": "full-access"})
        );
        assert_eq!(unsupported, ["environment", "linkBack"]);
        // With no link asked for, an older Kiln can grant nothing.
        let no_link = Parts { link: None, ..all };
        assert_eq!(
            plan_request(&old, "env-a", "Mac", no_link),
            Err("older_version")
        );
        // A current one gets every part.
        let new = json!({"kiln": true, "acceptsAccessRequests": true, "version": 2});
        let (body, unsupported) = plan_request(&new, "env-a", "Mac", all).unwrap();
        assert_eq!(body["version"], 2);
        assert_eq!(body["parts"]["linkBack"], json!({"access": "read-only"}));
        assert!(unsupported.is_empty());
    }

    #[test]
    fn an_answer_never_grants_a_part_not_asked_for_nor_more_access_than_asked() {
        let asked = Parts {
            environment: part(McpClientAccess::ReadOnly),
            link: part(McpClientAccess::Auto),
            link_back: None,
        };
        let chosen = Parts {
            environment: part(McpClientAccess::FullAccess),
            link: part(McpClientAccess::ReadOnly),
            link_back: part(McpClientAccess::FullAccess),
        };
        assert_eq!(
            asked.narrowed(&chosen),
            Parts {
                environment: part(McpClientAccess::ReadOnly),
                link: part(McpClientAccess::ReadOnly),
                link_back: None,
            }
        );
    }

    #[test]
    fn a_client_paired_through_a_request_gets_scopes_by_access() {
        assert!(
            !client_scopes(McpClientAccess::ReadOnly).contains(&AuthScope::OrchestrationOperate)
        );
        let auto = client_scopes(McpClientAccess::Auto);
        assert!(auto.contains(&AuthScope::OrchestrationOperate));
        assert!(
            !auto.contains(&AuthScope::AccessWrite) && !auto.contains(&AuthScope::SettingsWrite)
        );
        assert!(client_scopes(McpClientAccess::FullAccess).contains(&AuthScope::AccessWrite));
    }

    #[test]
    fn the_tailnet_names_a_source_address() {
        let status =
            r#"{"Peer": {"k": {"HostName": "linux-box", "TailscaleIPs": ["100.64.0.5"]}}}"#;
        assert_eq!(
            tailscale_node(status, "100.64.0.5".parse().unwrap()),
            Some("linux-box".into())
        );
        assert_eq!(tailscale_node(status, "100.64.0.6".parse().unwrap()), None);
    }
}
