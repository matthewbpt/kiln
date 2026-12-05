//! Linking both ways (Kiln-only; T3 has no such route). After A links to B, A asks B over the
//! new link to link back: A mints a link pairing code for itself at the access the user chose for
//! the reverse direction and sends it to B, which links to A as if the user had typed that code
//! on B.
//!
//! - **On A**, `kiln.peerLinks.linkBack {environmentId, access}` (`access:write`, and the caller
//!   must hold the scopes of `access`, as `peerLinks.pairLink`).
//! - **On B**, `POST /api/kiln/peer-link/link-back` admits only the bearer of a link session
//!   (A's own token), with full access (a lower link is fenced from changing B's links), while
//!   Linked environments is on. A lower link is admitted once when B's user approved exactly
//!   this in an access request from A (same environment id and source address, at no more than
//!   the access approved; see `access_requests`). B links to the address the request came from at the port A names,
//!   and keeps only an address that answers as the environment A says it is. A link B already
//!   holds to A is never replaced.
//! - A peer without the route (real T3, or an older Kiln) answers 404: the link stays one-way and
//!   the user is told to link from there.

use std::net::IpAddr;
use std::sync::Arc;

use axum::Router;
use axum::extract::{ConnectInfo, State};
use axum::http::{Extensions, HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Json, Response};
use axum::routing::post;
use chrono::Utc;
use kiln_protocol::peer::{McpClientAccess, PairingPurpose, PeerLinkCreateInput};
use serde::Deserialize;
use serde_json::{Value, json};

use super::links::{LINK_CLIENT_NAME_PREFIX, PeerLinks, probe_timeout};
use super::{LinksFlag, thread_routes};
use crate::ServerState;
use crate::auth::PairingOptions;
use crate::listener::RemoteAddr;

pub const LINK_BACK_ROUTE: &str = "/api/kiln/peer-link/link-back";

// --- the linked side: B links back ----------------------------------------------------------

#[derive(Clone)]
pub(crate) struct LinkBackRoutes {
    pub state: Arc<ServerState>,
    pub enabled: LinksFlag,
    pub links: Arc<PeerLinks>,
    pub requests: Arc<super::AccessRequests>,
}

pub(crate) fn router(routes: LinkBackRoutes) -> Router {
    Router::new()
        .route(LINK_BACK_ROUTE, post(link_back))
        .with_state(routes)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Request {
    environment_id: String,
    port: u16,
    pairing_code: String,
    access: McpClientAccess,
}

/// `http://<ip>:<port>`, with an IPv6 address in brackets and an IPv4-mapped one unwrapped.
fn origin_of(ip: IpAddr, port: u16) -> String {
    match ip.to_canonical() {
        IpAddr::V4(v4) => format!("http://{v4}:{port}"),
        IpAddr::V6(v6) => format!("http://[{v6}]:{port}"),
    }
}

async fn link_back(
    State(routes): State<LinkBackRoutes>,
    headers: HeaderMap,
    extensions: Extensions,
    body: axum::body::Bytes,
) -> Response {
    if headers.contains_key(header::ORIGIN) {
        return thread_routes::refusal(StatusCode::FORBIDDEN, "origin_not_allowed");
    }
    let token = thread_routes::bearer(&headers).unwrap_or_default();
    let Some(client) = routes.state.auth_store.authenticate_mcp_client(token).ok() else {
        return thread_routes::refusal(StatusCode::UNAUTHORIZED, "unauthorized");
    };
    if !client.peer_link {
        return thread_routes::refusal(StatusCode::FORBIDDEN, "not_a_link_session");
    }
    if !routes.enabled.get() {
        return thread_routes::refusal(StatusCode::FORBIDDEN, "linked_environments_off");
    }
    let Ok(request) = serde_json::from_slice::<Request>(&body) else {
        return thread_routes::refusal(StatusCode::BAD_REQUEST, "invalid_request");
    };
    let Some(ConnectInfo(RemoteAddr(peer))) = extensions.get::<ConnectInfo<RemoteAddr>>().cloned()
    else {
        return thread_routes::refusal(StatusCode::BAD_REQUEST, "no_source_address");
    };
    // A link below full access is fenced: its callers may not change this machine's links,
    // unless the user here approved this very link back in an access request.
    let mut approved = None;
    if client.access != McpClientAccess::FullAccess {
        match routes
            .requests
            .link_back_allowance(&request.environment_id, peer.ip())
        {
            Some((id, allowed))
                if super::access_requests::rank(request.access)
                    <= super::access_requests::rank(allowed) =>
            {
                approved = Some(id)
            }
            _ => return thread_routes::refusal(StatusCode::FORBIDDEN, "not_a_full_access_link"),
        }
    }
    let respond = |link: &kiln_protocol::peer::PeerLink| {
        let mut response = Json(json!({"link": link})).into_response();
        response
            .headers_mut()
            .insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
        response
    };
    // A working link is never replaced: that would swap its token for one A chose.
    if let Ok(Some(existing)) = routes.links.get(&request.environment_id)
        && existing.expires_at.as_datetime() > Utc::now()
    {
        return respond(&existing);
    }
    let input = PeerLinkCreateInput {
        url: origin_of(peer.ip(), request.port),
        alternate_urls: None,
        pairing_code: request.pairing_code,
        access: request.access,
        expected_environment_id: Some(request.environment_id),
        expected_label: client
            .label
            .strip_prefix(LINK_CLIENT_NAME_PREFIX)
            .map(str::to_owned),
    };
    match routes.links.link(&input).await {
        Ok(link) => {
            if let Some(id) = approved {
                routes.requests.linked_back(&id);
            }
            respond(&link)
        }
        Err(error) => (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"error": "link_failed", "linkError": error.to_json()})),
        )
            .into_response(),
    }
}

// --- the linking side: A asks ---------------------------------------------------------------

fn unsupported(reason: &str, message: impl Into<String>) -> Value {
    json!({"type": "unsupported", "reason": reason, "message": message.into()})
}

/// Asks the linked environment to link back to this one at `access`. Returns
/// `{type:"linked", link}` (B's link to us, as B stored it) or
/// `{type:"unsupported", reason, message}`; the link this way stands either way.
pub(crate) async fn ask(
    state: &ServerState,
    links: &PeerLinks,
    environment_id: &str,
    access: McpClientAccess,
) -> Value {
    ask_with(state, links, environment_id, access, false).await
}

/// [`ask`]; `approved`: B's user approved this link back in an access request, so B admits it
/// over a link below full access.
pub(crate) async fn ask_with(
    state: &ServerState,
    links: &PeerLinks,
    environment_id: &str,
    access: McpClientAccess,
    approved: bool,
) -> Value {
    if !links.enabled() {
        return unsupported("disabled", kiln_mcp::forward::LINKED_ENVIRONMENTS_OFF);
    }
    let Some(link) = links.get(environment_id).ok().flatten() else {
        return unsupported(
            "unknown_link",
            "This environment is no longer linked to that one.",
        );
    };
    let label = link.label.clone();
    if link.access != McpClientAccess::FullAccess && !approved {
        return unsupported(
            "link_access",
            format!(
                "Linking back needs a Full access link to {label}; link it from there with a pairing code from this machine."
            ),
        );
    }
    let Ok(peer) = links.resolve(environment_id).await else {
        return unsupported("unreachable", format!("{label} does not answer right now."));
    };
    let Some(port) = state
        .orchestrator
        .inner
        .mcp_endpoint
        .get()
        .and_then(|endpoint| url::Url::parse(endpoint).ok())
        .and_then(|url| url.port_or_known_default())
    else {
        return unsupported("unreachable", "This server is not listening yet.");
    };
    // A one-use code for this machine, as Sharing & access would mint it.
    let Ok(code) = state.auth_store.issue_pairing_credential(PairingOptions {
        access: Some(access),
        purpose: Some(PairingPurpose::PeerLink),
        label: Some(format!("Link back · {label}")),
        ..PairingOptions::default()
    }) else {
        return unsupported("storage", "Could not create a pairing code here.");
    };
    let revoke = || {
        let _ = state.auth_store.revoke_pairing_link(&code.id);
    };
    let body = json!({
        "environmentId": state.descriptor.environment_id,
        "label": state.descriptor.label,
        "port": port,
        "pairingCode": code.credential,
        "access": access,
    });
    // B probes and signs in to us before it answers.
    let response = links
        .http()
        .post(format!("{}{LINK_BACK_ROUTE}", peer.url))
        .bearer_auth(&peer.token)
        .timeout(probe_timeout(&peer.url) * 4)
        .json(&body)
        .send()
        .await;
    let Ok(response) = response else {
        revoke();
        return unsupported("unreachable", format!("{label} does not answer right now."));
    };
    let status = response.status();
    let answer: Value = response.json().await.unwrap_or(Value::Null);
    // A code B used is spent already; one it did not use (it kept its link, or failed) must not
    // linger.
    revoke();
    if status.is_success() && answer["link"].is_object() {
        return json!({"type": "linked", "link": answer["link"]});
    }
    match (status.as_u16(), answer["error"].as_str()) {
        (404 | 405, _) => unsupported(
            "version",
            "The other machine doesn't support linking back; link it from there.",
        ),
        (_, Some("linked_environments_off")) => unsupported(
            "disabled",
            format!(
                "Linked environments is off on {label}; turn it on there, or link it from there."
            ),
        ),
        (_, Some("not_a_full_access_link")) => unsupported(
            "link_access",
            format!("Linking back needs a Full access link to {label}; link it from there."),
        ),
        (_, Some("link_failed")) => unsupported(
            "refused",
            format!(
                "{label} could not link back: {}",
                answer["linkError"]["message"]
                    .as_str()
                    .unwrap_or("the link was refused")
            ),
        ),
        _ => unsupported("refused", format!("{label} refused to link back.")),
    }
}
