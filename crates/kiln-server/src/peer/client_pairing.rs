//! Pairing a client through a link (`PeerClientPairing.ts`).
//!
//! A client of environment A that sees B's thread read-only can "connect to interact" without
//! typing a code: A asks B, over A's full-access link, for a one-time pairing credential for
//! that client (`peerLinks.pairClient`), or for a link pairing code at some access
//! (`peerLinks.pairLink`) to link a third environment. B mints it at `POST
//! /api/peer-link/client-pairing`, which only a full-access link's own session may call.

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Json, Response};
use axum::routing::post;
use kiln_protocol::auth::AuthScope;
use kiln_protocol::peer::{
    McpClientAccess, PEER_LINK_CLIENT_PAIRING_ROUTE, PairingPurpose, PeerLinkError, PeerLinkFailure,
};
use serde::Deserialize;
use serde_json::{Value, json};

use super::links::{LINK_CLIENT_NAME_PREFIX, PeerLinks, probe_timeout};
use super::{LinksFlag, thread_routes};
use crate::ServerState;
use crate::auth::PairingOptions;

/// Long enough for the client to reach the linked environment and redeem it, and no longer.
const CLIENT_PAIRING_TTL: Duration = Duration::from_secs(3 * 60);
const CLIENT_LABEL_MAX_LENGTH: usize = 80;

// --- the linked side: B mints ---------------------------------------------------------------

#[derive(Clone)]
pub(crate) struct ClientPairingRoutes {
    pub state: Arc<ServerState>,
    pub enabled: LinksFlag,
}

pub(crate) fn router(routes: ClientPairingRoutes) -> Router {
    Router::new()
        .route(PEER_LINK_CLIENT_PAIRING_ROUTE, post(issue))
        .with_state(routes)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Request {
    #[serde(default)]
    scopes: Vec<AuthScope>,
    #[serde(default)]
    client_label: String,
    #[serde(default)]
    link: Option<RequestedLink>,
}

#[derive(Deserialize)]
struct RequestedLink {
    access: McpClientAccess,
}

async fn issue(
    State(routes): State<ClientPairingRoutes>,
    headers: HeaderMap,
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
    // A full-access link's agents already run as this machine's user and could mint a pairing
    // themselves, so this adds no power. Any lower link would gain more than it holds.
    if client.access != McpClientAccess::FullAccess {
        return thread_routes::refusal(StatusCode::FORBIDDEN, "not_a_full_access_link");
    }
    let Ok(request) = serde_json::from_slice::<Request>(&body) else {
        return thread_routes::refusal(StatusCode::BAD_REQUEST, "invalid_request");
    };
    let via = client
        .label
        .strip_prefix(LINK_CLIENT_NAME_PREFIX)
        .unwrap_or(&client.label)
        .to_owned();
    let issued = match request.link {
        // A link pairing code, as this machine's own Sharing & access would mint.
        Some(link) => routes
            .state
            .auth_store
            .issue_pairing_credential(PairingOptions {
                access: Some(link.access),
                purpose: Some(PairingPurpose::PeerLink),
                label: Some(format!("Link · via {via}")),
                ..PairingOptions::default()
            }),
        None => {
            // Never more than the client holds where it asked, nor more than a pairing grants.
            let scopes: Vec<AuthScope> = AuthScope::STANDARD
                .iter()
                .copied()
                .filter(|scope| request.scopes.contains(scope))
                .collect();
            if scopes.is_empty() {
                return thread_routes::refusal(StatusCode::FORBIDDEN, "no_scopes");
            }
            let label: String = request
                .client_label
                .chars()
                .take(CLIENT_LABEL_MAX_LENGTH)
                .collect();
            routes
                .state
                .auth_store
                .issue_pairing_credential(PairingOptions {
                    label: Some(format!("{label} · via {via}")),
                    scopes: Some(scopes),
                    ttl: Some(CLIENT_PAIRING_TTL),
                    ..PairingOptions::default()
                })
        }
    };
    match issued {
        Ok(issued) => {
            let mut response = Json(json!({
                "credential": issued.credential,
                "expiresAt": kiln_protocol::time::Timestamp::from(issued.expires_at).to_string(),
            }))
            .into_response();
            response
                .headers_mut()
                .insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
            response
        }
        Err(_) => thread_routes::refusal(StatusCode::FORBIDDEN, "policy"),
    }
}

// --- the linking side: A asks ---------------------------------------------------------------

/// What a client of this environment asks for.
pub(crate) enum PairingFor {
    /// A credential for the client itself, carrying at most these scopes.
    Client { scopes: Vec<AuthScope> },
    /// A pairing code at `access` for linking another environment from there.
    Link { access: McpClientAccess },
}

impl PeerLinks {
    /// Asks the linked environment, over the link, for a pairing credential
    /// (`PeerClientPairing.ask`). A link that cannot get one answers `type: "unsupported"` with
    /// the reason, so the user pairs there with a code of their own.
    pub(crate) async fn request_pairing(
        &self,
        environment_id: &str,
        client_label: &str,
        wanted: PairingFor,
    ) -> Result<Value, PeerLinkError> {
        if !self.enabled() {
            return Err(PeerLinkError::new(
                PeerLinkFailure::Disabled,
                kiln_mcp::forward::LINKED_ENVIRONMENTS_OFF,
            ));
        }
        let stored = self.stored(environment_id)?.ok_or_else(|| {
            PeerLinkError::new(
                PeerLinkFailure::UnknownLink,
                "This environment is no longer linked to that one.",
            )
        })?;
        let link = stored.link;
        if link.expires_at.as_datetime() <= chrono::Utc::now() {
            return Err(PeerLinkError::new(
                PeerLinkFailure::Expired,
                format!(
                    "The link to {0} expired. Link it again with a new pairing code from {0}.",
                    link.label
                ),
            ));
        }
        let unsupported = |reason: &str, label: &str| {
            json!({
                "type": "unsupported",
                "environmentId": link.environment_id,
                "label": label,
                "urls": link.urls,
                "reason": reason,
            })
        };
        // The linked environment refuses this too; asking would only spend a round trip.
        if link.access != McpClientAccess::FullAccess {
            return Ok(unsupported("link_access", &link.label));
        }
        let Ok(peer) = self.resolve(environment_id).await else {
            return Ok(unsupported("unreachable", &link.label));
        };
        let for_link = matches!(wanted, PairingFor::Link { .. });
        if !peer.client_pairing || (for_link && !peer.pairing_for_link) {
            return Ok(unsupported("version", &peer.link.label));
        }
        let body = match wanted {
            PairingFor::Client { scopes } => json!({"scopes": scopes, "clientLabel": client_label}),
            PairingFor::Link { access } => {
                json!({"scopes": [], "clientLabel": client_label, "link": {"access": access}})
            }
        };
        let response = self
            .http()
            .post(format!("{}{PEER_LINK_CLIENT_PAIRING_ROUTE}", peer.url))
            .bearer_auth(&peer.token)
            .timeout(probe_timeout(&peer.url))
            .json(&body)
            .send()
            .await;
        // No cause is logged or returned: a response this version cannot read may hold the
        // credential.
        let response = match response {
            Ok(response) => response,
            Err(_) => return Ok(unsupported("unreachable", &peer.link.label)),
        };
        if !response.status().is_success() {
            return Ok(unsupported("refused", &peer.link.label));
        }
        let Ok(issued) = response.json::<Value>().await else {
            return Ok(unsupported("refused", &peer.link.label));
        };
        let (Some(credential), Some(expires_at)) =
            (issued["credential"].as_str(), issued["expiresAt"].as_str())
        else {
            return Ok(unsupported("refused", &peer.link.label));
        };
        Ok(json!({
            "type": "credential",
            "environmentId": link.environment_id,
            "label": peer.link.label,
            "urls": link.urls,
            "credential": credential,
            "expiresAt": expires_at,
        }))
    }
}
