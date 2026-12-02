//! What an environment serves of its threads to the environments linked to it
//! (`apps/server/src/peer/linkThreadHttp.ts`): `/api/links/thread/{stream,history,item}`, read
//! with the link's own session as on `/mcp`. The stream carries the same items the owner's
//! thread subscription does; history pages and item detail are the owner's too.

use std::collections::HashMap;
use std::convert::Infallible;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Json, Response};
use axum::routing::get;
use futures::stream::{BoxStream, StreamExt};
use kiln_protocol::peer::{
    PEER_LINK_THREAD_HISTORY_ROUTE, PEER_LINK_THREAD_ITEM_ROUTE, PEER_LINK_THREAD_STREAM_ROUTE,
};
use kiln_protocol::time::Timestamp;
use serde_json::{Value, json};

use super::LinksFlag;
use crate::ServerState;
use crate::oauth::sessions::McpClientSession;

/// How soon an open stream ends after its link is revoked here or Linked environments is
/// turned off.
const ACCESS_RECHECK_INTERVAL: Duration = Duration::from_secs(30);
const KEEP_ALIVE: Duration = Duration::from_secs(20);
const LINK_EXPIRES_AT_HEADER: &str = "t3-link-expires-at";

/// The owner's thread reads, as the orchestrator serves them. The server's orchestration wiring
/// provides one with [`PeerSupport::set_thread_source`](super::PeerSupport::set_thread_source).
#[async_trait]
pub trait LinkedThreadSource: Send + Sync + 'static {
    /// Whether a live (not deleted) thread exists.
    async fn thread_exists(&self, thread_id: &str) -> Result<bool, String>;
    /// The thread's `OrchestrationV2ThreadStreamItem`s with a bounded snapshot, as JSON.
    async fn subscribe(&self, thread_id: &str) -> Result<BoxStream<'static, Value>, String>;
    /// An `OrchestrationV2ThreadHistoryPage`.
    async fn history_page(&self, thread_id: &str, cursor: &str) -> Result<Value, String>;
    /// An `OrchestrationV2GetTurnItemResult`.
    async fn turn_item(&self, thread_id: &str, item_id: &str) -> Result<Value, String>;
}

#[derive(Clone)]
pub(crate) struct ThreadRoutes {
    pub state: Arc<ServerState>,
    pub enabled: LinksFlag,
    pub source: Arc<OnceLock<Arc<dyn LinkedThreadSource>>>,
}

pub(crate) fn router(routes: ThreadRoutes) -> Router {
    Router::new()
        .route(PEER_LINK_THREAD_STREAM_ROUTE, get(stream))
        .route(PEER_LINK_THREAD_HISTORY_ROUTE, get(history))
        .route(PEER_LINK_THREAD_ITEM_ROUTE, get(item))
        .layer(crate::http::cors())
        .with_state(routes)
}

pub(super) fn refusal(status: StatusCode, error: &str) -> Response {
    let mut response = (status, Json(json!({"error": error}))).into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

struct Admitted {
    thread_id: String,
    params: HashMap<String, String>,
    token: String,
    link_expires_at: Option<String>,
    source: Arc<dyn LinkedThreadSource>,
}

pub(super) fn bearer(headers: &HeaderMap) -> Option<&str> {
    let (scheme, token) = headers
        .get(header::AUTHORIZATION)?
        .to_str()
        .ok()?
        .split_once(' ')?;
    scheme
        .eq_ignore_ascii_case("bearer")
        .then_some(token.trim())
}

fn verify(state: &ServerState, token: &str) -> Option<McpClientSession> {
    state.auth_store.authenticate_mcp_client(token).ok()
}

/// Admits a peer link's session, as `/mcp` does: no browser origin, the link's own bearer, and
/// Linked environments on here. Every access level may read, as each reads through `/mcp`.
async fn admit(
    routes: &ThreadRoutes,
    headers: &HeaderMap,
    params: HashMap<String, String>,
) -> Result<Admitted, Box<Response>> {
    if headers.contains_key(header::ORIGIN) {
        return Err(Box::new(refusal(
            StatusCode::FORBIDDEN,
            "origin_not_allowed",
        )));
    }
    // Verifying renews the link's session, as each `/mcp` call does.
    let token = bearer(headers).unwrap_or_default().to_owned();
    let Some(client) = verify(&routes.state, &token) else {
        return Err(Box::new(refusal(StatusCode::UNAUTHORIZED, "unauthorized")));
    };
    if !client.peer_link {
        return Err(Box::new(refusal(
            StatusCode::FORBIDDEN,
            "not_a_link_session",
        )));
    }
    if !routes.enabled.get() {
        return Err(Box::new(refusal(
            StatusCode::FORBIDDEN,
            "linked_environments_off",
        )));
    }
    let Some(thread_id) = params.get("thread").filter(|t| !t.is_empty()).cloned() else {
        return Err(Box::new(refusal(
            StatusCode::BAD_REQUEST,
            "invalid_request",
        )));
    };
    let Some(source) = routes.source.get().cloned() else {
        return Err(Box::new(refusal(
            StatusCode::INTERNAL_SERVER_ERROR,
            "thread_read_failed",
        )));
    };
    match source.thread_exists(&thread_id).await {
        Ok(true) => {}
        Ok(false) => {
            return Err(Box::new(refusal(StatusCode::NOT_FOUND, "thread_not_found")));
        }
        Err(_) => {
            return Err(Box::new(refusal(
                StatusCode::INTERNAL_SERVER_ERROR,
                "thread_read_failed",
            )));
        }
    }
    Ok(Admitted {
        thread_id,
        params,
        token,
        link_expires_at: client
            .link_expires_at
            .map(|at| Timestamp::from(at).to_string()),
        source,
    })
}

fn with_link_expiry(mut response: Response, expires_at: &Option<String>) -> Response {
    if let Some(value) = expires_at
        .as_deref()
        .and_then(|v| HeaderValue::from_str(v).ok())
    {
        response
            .headers_mut()
            .insert(HeaderName::from_static(LINK_EXPIRES_AT_HEADER), value);
    }
    response
}

fn json_response(value: Value, expires_at: &Option<String>) -> Response {
    let mut response = Json(value).into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    with_link_expiry(response, expires_at)
}

type Routes = State<ThreadRoutes>;
type Params = Query<HashMap<String, String>>;

async fn stream(State(routes): Routes, Query(params): Params, headers: HeaderMap) -> Response {
    let admitted = match admit(&routes, &headers, params).await {
        Ok(admitted) => admitted,
        Err(response) => return *response,
    };
    let items = match admitted.source.subscribe(&admitted.thread_id).await {
        Ok(items) => items,
        Err(_) => return refusal(StatusCode::INTERNAL_SERVER_ERROR, "thread_read_failed"),
    };
    // Ends when the link's session or Linked environments no longer admits it.
    let (state, enabled, token) = (routes.state.clone(), routes.enabled.clone(), admitted.token);
    let revoked = async move {
        let mut tick = tokio::time::interval(ACCESS_RECHECK_INTERVAL);
        tick.tick().await;
        loop {
            tick.tick().await;
            if verify(&state, &token).is_none() || !enabled.get() {
                return;
            }
        }
    };
    let events = items
        .take_until(revoked)
        .map(|item| Ok::<Event, Infallible>(Event::default().data(item.to_string())));
    let response = Sse::new(events)
        .keep_alive(KeepAlive::new().interval(KEEP_ALIVE).text("ping"))
        .into_response();
    with_link_expiry(response, &admitted.link_expires_at)
}

async fn history(State(routes): Routes, Query(params): Params, headers: HeaderMap) -> Response {
    let admitted = match admit(&routes, &headers, params).await {
        Ok(admitted) => admitted,
        Err(response) => return *response,
    };
    let Some(cursor) = admitted.params.get("cursor").filter(|c| !c.is_empty()) else {
        return refusal(StatusCode::BAD_REQUEST, "invalid_request");
    };
    match admitted
        .source
        .history_page(&admitted.thread_id, cursor)
        .await
    {
        Ok(page) => json_response(page, &admitted.link_expires_at),
        Err(_) => refusal(StatusCode::INTERNAL_SERVER_ERROR, "thread_read_failed"),
    }
}

async fn item(State(routes): Routes, Query(params): Params, headers: HeaderMap) -> Response {
    let admitted = match admit(&routes, &headers, params).await {
        Ok(admitted) => admitted,
        Err(response) => return *response,
    };
    let Some(item_id) = admitted.params.get("item").filter(|c| !c.is_empty()) else {
        return refusal(StatusCode::BAD_REQUEST, "invalid_request");
    };
    match admitted
        .source
        .turn_item(&admitted.thread_id, item_id)
        .await
    {
        Ok(item) => json_response(item, &admitted.link_expires_at),
        Err(_) => refusal(StatusCode::INTERNAL_SERVER_ERROR, "thread_read_failed"),
    }
}
