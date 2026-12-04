//! Access requests (Kiln-only): a machine that found this one asks to be linked to it, and the
//! user here approves or denies, instead of carrying a pairing code across by hand.
//!
//! **On B** (the machine asked):
//! - `GET /api/kiln/peer-link/access-requests` → `{kiln: true, acceptsAccessRequests}`, so
//!   discovery can tell Kiln from T3. Unauthenticated, and says nothing else.
//! - `POST /api/kiln/peer-link/access-requests` `{environmentId, label, requestedAccess}` →
//!   `{requestId, pollToken, expiresAt}`. Unauthenticated, so it is fenced: off unless the user
//!   turned on "Allow access requests" (and Linked environments), only from loopback, private-LAN
//!   or Tailscale addresses, rate-limited per address, at most [`MAX_PENDING`] waiting, and each
//!   expires after the TTL. Nothing is ever approved without the user.
//! - `GET /api/kiln/peer-link/access-requests/{id}` with `authorization: Bearer <pollToken>` →
//!   `{status: pending|denied|expired}`, or once approved `{status: "approved", pairingCode,
//!   access}`: a one-use link pairing code B minted at the access the user chose, handed out
//!   once. The poll token never leaves the requester.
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
    pub source_address: String,
    /// Tailscale's name for the source address: the one thing here the network vouches for.
    pub tailscale_node: Option<String>,
    pub created_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
    pub status: RequestStatus,
    #[serde(skip)]
    poll_token: String,
    #[serde(skip)]
    expires: Instant,
    /// Set once approved, until the requester collects it.
    #[serde(skip)]
    code: Option<(String, McpClientAccess)>,
}

/// A request this machine sent, as its user sees it.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OutgoingRequest {
    pub request_id: String,
    pub url: String,
    pub environment_id: Option<String>,
    pub label: Option<String>,
    /// `pending`, `linked`, `denied`, `expired` or `failed`.
    pub status: String,
    pub message: Option<String>,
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
    pub fn new(home: &std::path::Path, ttl: Duration, tailscale: Option<TailscaleStatus>) -> Self {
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

    fn set_outgoing(&self, id: &str, status: &str, message: Option<String>, label: Option<String>) {
        {
            let mut inner = self.inner.lock().unwrap();
            if let Some(o) = inner.outgoing.iter_mut().find(|o| o.request_id == id) {
                o.status = status.to_owned();
                o.message = message;
                if label.is_some() {
                    o.label = label;
                }
            }
        }
        self.touch();
    }

    /// The user's answer to a waiting request. Approving mints the code the requester collects.
    fn answer(
        &self,
        state: &ServerState,
        request_id: &str,
        approve: bool,
        access: Option<McpClientAccess>,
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
        if approve {
            let access = access.unwrap_or(request.requested_access);
            let code = state
                .auth_store
                .issue_pairing_credential(PairingOptions {
                    access: Some(access),
                    purpose: Some(PairingPurpose::PeerLink),
                    label: Some(format!("Access request · {}", request.label)),
                    ttl: Some(self.ttl),
                    ..PairingOptions::default()
                })
                .map_err(|_| fail("storage"))?;
            request.code = Some((code.credential, access));
            request.status = RequestStatus::Approved;
        } else {
            request.status = RequestStatus::Denied;
        }
        drop(inner);
        self.touch();
        Ok(Value::Null)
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
    }))
    .into_response()
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CreateRequest {
    environment_id: String,
    label: String,
    requested_access: McpClientAccess,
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
            source_address: ip.to_string(),
            tailscale_node: None,
            created_at: Utc::now(),
            expires_at: Utc::now() + requests.ttl,
            status: RequestStatus::Pending,
            poll_token: random_hex(32),
            expires: now + requests.ttl,
            code: None,
        };
        inner.incoming.push(created.clone());
        created
    };
    // Who the tailnet says it is, looked up off the request's path.
    if let Some(tailscale) = requests.tailscale.clone() {
        let requests = requests.clone();
        let id = created.request_id.clone();
        tokio::task::spawn_blocking(move || {
            if let Some(node) = (tailscale.0)().and_then(|status| tailscale_node(&status, ip)) {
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
        match (request.status, request.code.take()) {
            (RequestStatus::Approved, Some((code, access))) => {
                json!({"status": "approved", "pairingCode": code, "access": access})
            }
            // Handed out once.
            (RequestStatus::Approved, None) => json!({"status": "collected"}),
            (status, _) => json!({"status": status}),
        }
    };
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
    access: McpClientAccess,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AnswerInput {
    request_id: String,
    approve: bool,
    access: Option<McpClientAccess>,
}

#[derive(Deserialize)]
struct EnabledInput {
    enabled: bool,
}

#[derive(Deserialize)]
struct Empty(#[allow(dead_code)] Value);

/// Sends a request to `url` and follows it to a link, in the background.
async fn request(
    requests: Arc<AccessRequests>,
    state: Arc<ServerState>,
    links: Arc<PeerLinks>,
    input: RequestInput,
) -> Result<Value, RpcError> {
    let fail = |reason: &str, message: String| {
        RpcError::Fail(json!({"_tag": "AccessRequestError", "reason": reason, "message": message}))
    };
    let url =
        super::links::peer_origin(&input.url).map_err(|e| fail("invalid_address", e.message))?;
    let http = links.http().clone();
    let response = http
        .post(format!("{url}{ACCESS_REQUEST_ROUTE}"))
        .timeout(Duration::from_secs(10))
        .json(&json!({
            "environmentId": state.descriptor.environment_id,
            "label": state.descriptor.label,
            "requestedAccess": input.access,
        }))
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
        });
    requests.touch();
    let id = request_id.clone();
    let follow = requests.clone();
    tokio::spawn(async move {
        let deadline = Instant::now() + follow.ttl + Duration::from_secs(30);
        loop {
            tokio::time::sleep(POLL_EVERY.min(follow.ttl / 4)).await;
            if Instant::now() > deadline {
                follow.set_outgoing(&id, "expired", None, None);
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
                    let (Some(code), Ok(access)) = (
                        answer["pairingCode"].as_str(),
                        serde_json::from_value::<McpClientAccess>(answer["access"].clone()),
                    ) else {
                        follow.set_outgoing(
                            &id,
                            "failed",
                            Some("The answer could not be read.".into()),
                            None,
                        );
                        return;
                    };
                    let linked = links
                        .link(&PeerLinkCreateInput {
                            url: url.clone(),
                            alternate_urls: None,
                            pairing_code: code.to_owned(),
                            access,
                            expected_environment_id: input.environment_id.clone(),
                            expected_label: None,
                        })
                        .await;
                    match linked {
                        Ok(link) => follow.set_outgoing(&id, "linked", None, Some(link.label)),
                        Err(error) => follow.set_outgoing(&id, "failed", Some(error.message), None),
                    }
                    return;
                }
                Some(status @ ("denied" | "expired")) => {
                    follow.set_outgoing(&id, status, None, None);
                    return;
                }
                _ => {
                    follow.set_outgoing(&id, "failed", Some("The request is gone.".into()), None);
                    return;
                }
            }
        }
    });
    Ok(json!({"requestId": request_id}))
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
                // Handing out access takes holding it.
                if input.approve
                    && let Some(access) = input.access
                {
                    ctx.require_scopes(access.scopes())?;
                }
                requests.answer(&state, &input.request_id, input.approve, input.access)
            }
        },
    );
    registry.register_unary(
        "kiln.accessRequests.request",
        AuthScope::AccessWrite,
        move |ctx, input: RequestInput| {
            let (requests, state, links) = (requests.clone(), state.clone(), links.clone());
            async move {
                ctx.require_scopes(input.access.scopes())?;
                request(requests, state, links, input).await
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
