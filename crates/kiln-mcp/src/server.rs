//! The `/mcp` endpoint: Streamable HTTP, protocol `2025-06-18`, stateful sessions.
//!
//! Hand-rolled instead of `rmcp`: every request needs its own headers (`T3-Mode-Limit`, the
//! bearer token), its own caller context and upstream's exact status codes and error bodies, all
//! of which sit below the SDK's abstractions. The protocol subset is small: `initialize`,
//! `notifications/*`, `ping`, `tools/list`, `tools/call`, plus the empty answers upstream gives
//! `logging/setLevel`, `resources/list`, `prompts/list`.
//!
//! Behaviour was checked against `t3 serve` 0.1.13 (Effect's `McpServer` plus T3's middleware):
//! `POST` carries JSON-RPC, `DELETE` ends a session (`204`), every other method is `405` with
//! `Allow: POST, DELETE`. Responses are always plain `application/json`; no tool streams.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use serde_json::{Value, json};

use crate::api::T3Api;
use crate::caller::{CallerContext, Modes};
use crate::forward::PeerForwarder;
use crate::tokens::McpTokens;
use crate::tools::{InvalidParams, Registry, tool_result};

pub const MCP_PATH: &str = "/mcp";
pub const PROTOCOL_VERSION: &str = "2025-06-18";
const SERVER_NAME: &str = "T3 Code";

const SESSION_HEADER: &str = "mcp-session-id";
const PROTOCOL_HEADER: &str = "mcp-protocol-version";
const MODE_LIMIT_HEADER: &str = "t3-mode-limit";
const SENDER_THREAD_HEADER: &str = "t3-sender-thread";
/// Answers a peer link's request with when its session now ends.
pub const LINK_EXPIRES_AT_HEADER: &str = "t3-link-expires-at";

/// A way to sign in other than a per-thread provider token: OAuth sessions of outside clients
/// and peer links. The next ticket implements it; the endpoint only needs to ask.
pub trait ClientAuthenticator: Send + Sync + 'static {
    /// The caller behind a bearer `token` that is not a provider token. A peer link's use renews
    /// its session; the new end is the caller's `link_expires_at`.
    fn authenticate(&self, token: &str, headers: &HeaderMap) -> Option<CallerContext>;

    /// Whether Linked environments is on here. While it is off, a linked environment's session
    /// is refused with `403 linked_environments_off` until it is turned on again.
    fn links_enabled(&self) -> bool {
        true
    }
}

struct Inner {
    api: Arc<dyn T3Api>,
    tokens: McpTokens,
    clients: Option<Arc<dyn ClientAuthenticator>>,
    forwarder: Option<Arc<dyn PeerForwarder>>,
    html: Option<Arc<kiln_html::HtmlRender>>,
    sessions: Mutex<Sessions>,
    version: String,
}

/// Live sessions, oldest first. Upstream keeps them for the process lifetime; a cap keeps a
/// misbehaving client that never sends `DELETE` from growing the map without bound.
#[derive(Default)]
struct Sessions {
    ids: VecDeque<String>,
}

const MAX_SESSIONS: usize = 4096;

impl Sessions {
    fn insert(&mut self, id: String) {
        if self.ids.len() >= MAX_SESSIONS {
            self.ids.pop_front();
        }
        self.ids.push_back(id);
    }

    fn contains(&self, id: &str) -> bool {
        self.ids.iter().any(|s| s == id)
    }

    fn remove(&mut self, id: &str) -> bool {
        match self.ids.iter().position(|s| s == id) {
            Some(index) => {
                self.ids.remove(index);
                true
            }
            None => false,
        }
    }
}

/// The MCP server. Clones share sessions, tokens and the API.
#[derive(Clone)]
pub struct McpServer {
    inner: Arc<Inner>,
}

impl McpServer {
    pub fn new(api: Arc<dyn T3Api>, tokens: McpTokens) -> Self {
        McpServer {
            inner: Arc::new(Inner {
                api,
                tokens,
                clients: None,
                forwarder: None,
                html: None,
                sessions: Mutex::new(Sessions::default()),
                version: env!("CARGO_PKG_VERSION").into(),
            }),
        }
    }

    /// Accepts tokens other than provider tokens (OAuth clients, peer links).
    pub fn with_client_authenticator(mut self, clients: Arc<dyn ClientAuthenticator>) -> Self {
        Arc::get_mut(&mut self.inner)
            .expect("configure the server before cloning it")
            .clients = Some(clients);
        self
    }

    /// Routes tool calls that name a linked environment (`environmentId`) to it.
    pub fn with_forwarder(mut self, forwarder: Arc<dyn PeerForwarder>) -> Self {
        Arc::get_mut(&mut self.inner)
            .expect("configure the server before cloning it")
            .forwarder = Some(forwarder);
        self
    }

    /// Serves `html_preview` and `html_render` (without it they fail as unsupported).
    pub fn with_html(mut self, html: Arc<kiln_html::HtmlRender>) -> Self {
        Arc::get_mut(&mut self.inner)
            .expect("configure the server before cloning it")
            .html = Some(html);
        self
    }

    /// `serverInfo.version` in `initialize`.
    pub fn with_version(mut self, version: impl Into<String>) -> Self {
        Arc::get_mut(&mut self.inner)
            .expect("configure the server before cloning it")
            .version = version.into();
        self
    }

    /// The tokens this server accepts.
    pub fn tokens(&self) -> &McpTokens {
        &self.inner.tokens
    }

    /// A router serving [`MCP_PATH`]. Merge it into the server's app.
    pub fn router(&self) -> Router {
        Router::new()
            .route(MCP_PATH, any(handle))
            .with_state(self.clone())
    }
}

async fn handle(
    State(server): State<McpServer>,
    method: Method,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    server.inner.handle(method, headers, body).await
}

fn empty(status: StatusCode) -> Response {
    status.into_response()
}

fn json_response(status: StatusCode, body: Value) -> Response {
    let mut response = (status, body.to_string()).into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    response
}

/// A JSON-RPC response with the protocol header.
fn rpc_response(status: StatusCode, body: Value) -> Response {
    let mut response = json_response(status, body);
    response.headers_mut().insert(
        HeaderName::from_static(PROTOCOL_HEADER),
        HeaderValue::from_static(PROTOCOL_VERSION),
    );
    response
}

fn rpc_error(id: &Value, code: i32, message: impl Into<String>) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message.into()}})
}

/// An error Effect tags (`_tag`), as for a malformed envelope.
fn tagged_error(id: &Value, code: i32, message: &str, tag: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message, "_tag": tag}})
}

fn bearer_token(headers: &HeaderMap) -> Option<&str> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, token) = value.split_once(' ')?;
    scheme
        .eq_ignore_ascii_case("bearer")
        .then_some(token.trim())
}

/// Session tokens of OAuth clients are `<payload>.<signature>`; provider tokens contain no dot.
fn looks_like_provider_token(token: &str) -> bool {
    !token.is_empty() && !token.contains('.')
}

impl Inner {
    async fn handle(&self, method: Method, headers: HeaderMap, body: Bytes) -> Response {
        // The transport allows no browser Origin; refused before credentials.
        if headers.contains_key(header::ORIGIN) {
            return empty(StatusCode::FORBIDDEN);
        }
        let caller = match self.authenticate(&headers) {
            Ok(caller) => caller,
            Err(response) => return *response,
        };
        let mut response = match method {
            Method::POST => self.post(&headers, &body, &caller).await,
            Method::DELETE => self.delete(&headers),
            _ => {
                let mut response = empty(StatusCode::METHOD_NOT_ALLOWED);
                response
                    .headers_mut()
                    .insert(header::ALLOW, HeaderValue::from_static("POST, DELETE"));
                response
            }
        };
        // A peer link's use renews its session; the linking side keeps the new end.
        if let Some(expires_at) = caller
            .client
            .as_ref()
            .and_then(|c| c.link_expires_at.as_deref())
            && let Ok(value) = HeaderValue::from_str(expires_at)
        {
            response
                .headers_mut()
                .insert(HeaderName::from_static(LINK_EXPIRES_AT_HEADER), value);
        }
        response
    }

    fn authenticate(&self, headers: &HeaderMap) -> Result<CallerContext, Box<Response>> {
        let token = bearer_token(headers).unwrap_or("");
        let caller = self.tokens.resolve(token).or_else(|| {
            let clients = self.clients.as_ref()?;
            if token.is_empty() {
                return None;
            }
            clients.authenticate(token, headers)
        });
        let Some(mut caller) = caller else {
            tracing::warn!(
                reason = if headers.get(header::AUTHORIZATION).is_none() {
                    "missing_authorization_header"
                } else if token.is_empty() {
                    "missing_bearer_token"
                } else {
                    "unknown_or_expired_token"
                },
                "rejected MCP request with an unusable credential"
            );
            return Err(Box::new(self.unauthorized(headers, token)));
        };
        caller.links_enabled = self.forwarder.as_ref().is_some_and(|f| f.enabled());
        // The thread a linked environment makes this request for. A malformed header only
        // loses the name.
        if let Some(client) = caller.client.as_mut()
            && client.linked
            && let Some(value) = headers
                .get(SENDER_THREAD_HEADER)
                .and_then(|v| v.to_str().ok())
        {
            client.sender_thread = parse_sender_thread(value);
        }
        // `T3-Mode-Limit` caps this request's modes. It can only narrow. Upstream reads it for
        // outside clients only; applying it to provider tokens too is a harmless extension.
        if let Some(value) = headers.get(MODE_LIMIT_HEADER) {
            let Some(limit) = value.to_str().ok().and_then(Modes::parse_limit) else {
                return Err(Box::new(no_store(json_response(
                    StatusCode::BAD_REQUEST,
                    json!({
                        "error": "invalid_mode_limit",
                        "message": "T3-Mode-Limit must be <runtimeMode>/<interactionMode>, e.g. auto/default.",
                    }),
                ))));
            };
            caller.limits = caller.limits.narrowed_to(limit);
        }
        if caller.client.as_ref().is_some_and(|c| c.linked)
            && !self.clients.as_ref().is_some_and(|c| c.links_enabled())
        {
            return Err(Box::new(no_store(json_response(
                StatusCode::FORBIDDEN,
                json!({
                    "error": "linked_environments_off",
                    "message": "Linked environments is off on this machine. Turn it on in its Settings → Labs.",
                }),
            ))));
        }
        Ok(caller)
    }

    fn unauthorized(&self, headers: &HeaderMap, token: &str) -> Response {
        let offer_oauth = self.clients.is_some() && !looks_like_provider_token(token);
        let mut parts = Vec::new();
        if offer_oauth && let Some(host) = headers.get(header::HOST).and_then(|h| h.to_str().ok()) {
            let scheme = match headers
                .get("x-forwarded-proto")
                .and_then(|h| h.to_str().ok())
            {
                Some("https") => "https",
                _ => "http",
            };
            parts.push(format!(
                "resource_metadata=\"{scheme}://{host}/.well-known/oauth-protected-resource/mcp\""
            ));
        }
        if !token.is_empty() {
            parts.push("error=\"invalid_token\"".to_owned());
        }
        let challenge = if parts.is_empty() {
            "Bearer".to_owned()
        } else {
            format!("Bearer {}", parts.join(", "))
        };
        let mut response = no_store(json_response(
            StatusCode::UNAUTHORIZED,
            json!({
                "error": "invalid_mcp_credential",
                "message": "A valid T3 Code MCP credential is required.",
            }),
        ));
        if let Ok(value) = HeaderValue::from_str(&challenge) {
            response
                .headers_mut()
                .insert(header::WWW_AUTHENTICATE, value);
        }
        response
    }

    fn delete(&self, headers: &HeaderMap) -> Response {
        let Some(session) = headers.get(SESSION_HEADER).and_then(|v| v.to_str().ok()) else {
            return empty(StatusCode::BAD_REQUEST);
        };
        if self.sessions.lock().unwrap().remove(session) {
            empty(StatusCode::NO_CONTENT)
        } else {
            empty(StatusCode::NOT_FOUND)
        }
    }

    async fn post(&self, headers: &HeaderMap, body: &[u8], caller: &CallerContext) -> Response {
        let content_type_ok = headers
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| {
                v.split(';')
                    .next()
                    .is_some_and(|m| m.trim().eq_ignore_ascii_case("application/json"))
            });
        if !content_type_ok {
            return empty(StatusCode::UNSUPPORTED_MEDIA_TYPE);
        }
        let accept = headers
            .get(header::ACCEPT)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();
        if !(accept.contains("application/json") && accept.contains("text/event-stream")) {
            return empty(StatusCode::NOT_ACCEPTABLE);
        }
        let message: Value = match serde_json::from_slice(body) {
            Ok(message) => message,
            Err(_) => {
                return rpc_response(
                    StatusCode::OK,
                    tagged_error(&Value::Null, -32700, "Parse error", "ParseError"),
                );
            }
        };
        // Batches were removed in 2025-06-18.
        let Some(object) = message.as_object() else {
            return empty(StatusCode::BAD_REQUEST);
        };
        let id = object.get("id").cloned();
        let method = object.get("method").and_then(Value::as_str);
        let session = headers.get(SESSION_HEADER).and_then(|v| v.to_str().ok());

        // A client's answer to a server request: nothing to say back.
        if method.is_none() && (object.contains_key("result") || object.contains_key("error")) {
            return empty(StatusCode::ACCEPTED);
        }
        let id_or_null = id.clone().unwrap_or(Value::Null);
        let (Some(method), true) = (method, object.get("jsonrpc") == Some(&json!("2.0"))) else {
            return rpc_response(
                StatusCode::OK,
                tagged_error(&id_or_null, -32600, "Invalid Request", "InvalidRequest"),
            );
        };
        let params = object.get("params").cloned().unwrap_or(Value::Null);

        if method == "initialize" && id.is_some() {
            return self.initialize(session, &id_or_null);
        }
        if let Some(session) = session
            && !self.sessions.lock().unwrap().contains(session)
        {
            return empty(StatusCode::NOT_FOUND);
        }
        let Some(id) = id else {
            // A notification.
            let mut accepted = empty(StatusCode::ACCEPTED);
            accepted.headers_mut().insert(
                HeaderName::from_static(PROTOCOL_HEADER),
                HeaderValue::from_static(PROTOCOL_VERSION),
            );
            return accepted;
        };
        if session.is_none() {
            return rpc_response(
                StatusCode::BAD_REQUEST,
                tagged_error(
                    &id,
                    -32600,
                    "MCP-Session-Id header is required; send initialize to start a session",
                    "InvalidRequest",
                ),
            );
        }
        if let Some(requested) = headers.get(PROTOCOL_HEADER).and_then(|v| v.to_str().ok())
            && requested != PROTOCOL_VERSION
        {
            return rpc_response(
                StatusCode::BAD_REQUEST,
                json!({
                    "jsonrpc": "2.0", "id": id,
                    "error": {
                        "code": -32022,
                        "message": format!("Unsupported protocol version '{requested}'"),
                        "data": {"supported": [PROTOCOL_VERSION], "requested": requested},
                    },
                }),
            );
        }
        rpc_response(
            StatusCode::OK,
            self.request(method, &id, params, caller).await,
        )
    }

    fn initialize(&self, session: Option<&str>, id: &Value) -> Response {
        if session.is_some() {
            return rpc_response(
                StatusCode::BAD_REQUEST,
                tagged_error(
                    id,
                    -32600,
                    "initialize must not include an MCP-Session-Id header",
                    "InvalidRequest",
                ),
            );
        }
        let session_id = uuid::Uuid::new_v4().to_string();
        self.sessions.lock().unwrap().insert(session_id.clone());
        // Any other requested version is answered with ours; the client decides to continue.
        let mut response = rpc_response(
            StatusCode::OK,
            json!({
                "jsonrpc": "2.0", "id": id,
                "result": {
                    "protocolVersion": PROTOCOL_VERSION,
                    "capabilities": {"logging": {}, "tools": {"listChanged": true}, "completions": {}},
                    "serverInfo": {"name": SERVER_NAME, "version": self.version},
                },
            }),
        );
        response.headers_mut().insert(
            HeaderName::from_static(SESSION_HEADER),
            HeaderValue::from_str(&session_id).expect("a uuid is a header value"),
        );
        response
    }

    /// Answers one JSON-RPC request inside a session.
    async fn request(
        &self,
        method: &str,
        id: &Value,
        params: Value,
        caller: &CallerContext,
    ) -> Value {
        let ok = |result: Value| json!({"jsonrpc": "2.0", "id": id, "result": result});
        match method {
            "ping" | "logging/setLevel" => ok(json!({})),
            "resources/list" => ok(json!({"resources": []})),
            "resources/templates/list" => ok(json!({"resourceTemplates": []})),
            "prompts/list" => ok(json!({"prompts": []})),
            "completion/complete" => {
                rpc_error(id, -32602, "Unknown completion reference or argument")
            }
            "tools/list" => ok(json!({
                "tools": Registry::builtin()
                    .list(caller)
                    .map(|t| t.definition.clone())
                    .collect::<Vec<_>>()
            })),
            "tools/call" => self.tools_call(id, &params, caller).await,
            _ => rpc_error(id, -32601, format!("Method not found: {method}")),
        }
    }
}

impl Inner {
    async fn tools_call(&self, id: &Value, params: &Value, caller: &CallerContext) -> Value {
        let Some(name) = params.get("name").and_then(Value::as_str) else {
            return rpc_error(id, -32602, "Invalid method parameters");
        };
        let Some(tool) = Registry::builtin().find(name, caller) else {
            return rpc_error(id, -32602, format!("Tool '{name}' not found"));
        };
        let arguments = params.get("arguments").cloned().unwrap_or(Value::Null);
        match tool
            .call(
                &*self.api,
                self.forwarder.as_deref(),
                self.html.as_deref(),
                caller,
                arguments,
            )
            .await
        {
            // A screenshot reaches the model as an image (`registerImageTool`).
            Ok(result) if name == "html_preview" => json!({
                "jsonrpc": "2.0", "id": id,
                "result": crate::html_tools::image_tool_result(result, "preview"),
            }),
            Ok(Err(failure)) if tool.writes_project() => json!({
                "jsonrpc": "2.0", "id": id,
                "result": {
                    "_meta": {"website.effect/toolError": {"kind": "failure", "tag": "OrchestratorMcpFailure"}},
                    "content": [{"type": "text", "text": failure.to_json().to_string()}],
                    "isError": true,
                },
            }),
            Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": tool_result(result)}),
            Err(InvalidParams(message)) => rpc_error(id, -32602, message),
        }
    }
}

/// `T3-Sender-Thread: <environmentId>/<threadId>/<title>`, each part URI-encoded.
fn parse_sender_thread(value: &str) -> Option<kiln_protocol::peer::LinkedSender> {
    let mut parts = value.trim().split('/');
    let (environment_id, thread_id, title) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some() {
        return None;
    }
    let (environment_id, thread_id) = (percent_decode(environment_id)?, percent_decode(thread_id)?);
    if environment_id.is_empty() || thread_id.is_empty() {
        return None;
    }
    Some(kiln_protocol::peer::LinkedSender {
        environment_id,
        thread_id,
        title: percent_decode(title)?,
    })
}

fn percent_decode(part: &str) -> Option<String> {
    let bytes = part.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = part.get(i + 1..i + 3)?;
            if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                return None;
            }
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn no_store(mut response: Response) -> Response {
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sender_threads_are_decoded_from_their_header() {
        let sender = parse_sender_thread("env%2D1/thr-9/Fix%20the%20%E2%9C%93%2Fbug").unwrap();
        assert_eq!(sender.environment_id, "env-1");
        assert_eq!(sender.thread_id, "thr-9");
        assert_eq!(sender.title, "Fix the ✓/bug");
        assert!(parse_sender_thread("env/thr").is_none());
        assert!(parse_sender_thread("env/thr/title/extra").is_none());
        assert!(parse_sender_thread("env/thr/%ZZ").is_none());
    }

    #[test]
    fn sessions_are_capped_and_the_oldest_goes_first() {
        let mut sessions = Sessions::default();
        for i in 0..MAX_SESSIONS + 1 {
            sessions.insert(format!("s{i}"));
        }
        assert!(!sessions.contains("s0"));
        assert!(sessions.contains("s1"));
        assert!(sessions.contains(&format!("s{MAX_SESSIONS}")));
        assert!(sessions.remove("s1"));
        assert!(!sessions.remove("s1"));
    }
}
