//! Real `/mcp` server on an ephemeral port, driven over real HTTP with the fake `T3Api`.

#![allow(dead_code)]

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use kiln_mcp::fake::FakeT3Api;
use kiln_mcp::{Clock, McpServer, McpTokens, Modes, ThreadCaller, TokenGrant};
use kiln_protocol::orchestration::{InteractionMode, RuntimeMode};
use serde_json::{Value, json};

pub const ENVIRONMENT_ID: &str = "env-test";
pub const PROTOCOL: &str = "2025-06-18";

/// A clock the test moves by hand.
#[derive(Default)]
pub struct ManualClock(AtomicU64);

impl ManualClock {
    pub fn advance(&self, by: Duration) {
        self.0.fetch_add(by.as_millis() as u64, Ordering::SeqCst);
    }
}

impl Clock for ManualClock {
    fn now_ms(&self) -> u64 {
        self.0.load(Ordering::SeqCst)
    }
}

pub struct Harness {
    pub base: String,
    pub tokens: McpTokens,
    pub api: Arc<FakeT3Api>,
    pub clock: Arc<ManualClock>,
    pub http: reqwest::Client,
}

pub fn grant(thread: &str, project: &str, runtime: RuntimeMode) -> TokenGrant {
    TokenGrant::new(
        ENVIRONMENT_ID,
        ThreadCaller {
            thread_id: thread.into(),
            project_id: project.into(),
            provider_session_id: format!("session-{thread}"),
        },
        Modes {
            runtime_mode: runtime,
            interaction_mode: InteractionMode::Default,
        },
    )
}

impl Harness {
    pub async fn start() -> Self {
        Self::start_with(|server| server).await
    }

    /// Starts with a server the test configures first.
    pub async fn start_with(configure: impl FnOnce(McpServer) -> McpServer) -> Self {
        let clock = Arc::new(ManualClock::default());
        let tokens = McpTokens::with_clock(clock.clone());
        let api = Arc::new(FakeT3Api::new(ENVIRONMENT_ID));
        let server = configure(McpServer::new(api.clone(), tokens.clone()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let router = server.router();
        tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        Harness {
            base: format!("http://{addr}"),
            tokens,
            api,
            clock,
            http: reqwest::Client::new(),
        }
    }

    /// A bearer token for a full-access agent in thread `thr-1` of project `proj-1`.
    pub fn token(&self) -> String {
        self.tokens
            .issue(grant("thr-1", "proj-1", RuntimeMode::FullAccess))
            .token
    }

    pub fn url(&self) -> String {
        format!("{}/mcp", self.base)
    }

    /// A POST with the headers every MCP client sends.
    pub fn post(&self, token: &str) -> reqwest::RequestBuilder {
        self.http
            .post(self.url())
            .bearer_auth(token)
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream")
    }

    /// Runs `initialize` and returns the session id.
    pub async fn initialize(&self, token: &str) -> String {
        let response = self
            .post(token)
            .json(&json!({
                "jsonrpc": "2.0", "id": 1, "method": "initialize",
                "params": {
                    "protocolVersion": PROTOCOL,
                    "capabilities": {},
                    "clientInfo": {"name": "test", "version": "1"}
                }
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let session = response
            .headers()
            .get("mcp-session-id")
            .expect("initialize returns a session id")
            .to_str()
            .unwrap()
            .to_owned();
        let initialized = self
            .post(token)
            .header("mcp-session-id", &session)
            .json(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
            .send()
            .await
            .unwrap();
        assert_eq!(initialized.status(), 202);
        session
    }

    /// A JSON-RPC request inside `session`; returns the HTTP response.
    pub async fn rpc(
        &self,
        token: &str,
        session: &str,
        method: &str,
        params: Value,
    ) -> reqwest::Response {
        self.post(token)
            .header("mcp-session-id", session)
            .header("mcp-protocol-version", PROTOCOL)
            .json(&json!({"jsonrpc": "2.0", "id": 7, "method": method, "params": params}))
            .send()
            .await
            .unwrap()
    }

    /// `tools/call`, returning the JSON-RPC body.
    pub async fn call(&self, token: &str, session: &str, name: &str, arguments: Value) -> Value {
        let response = self
            .rpc(
                token,
                session,
                "tools/call",
                json!({"name": name, "arguments": arguments}),
            )
            .await;
        assert_eq!(response.status(), 200);
        response.json().await.unwrap()
    }
}

/// Signs in an "outside client": a caller that runs in no thread (the OAuth seam).
pub struct Outsider;

pub const OUTSIDE_TOKEN: &str = "payload.signature";

impl kiln_mcp::ClientAuthenticator for Outsider {
    fn authenticate(
        &self,
        token: &str,
        _headers: &axum::http::HeaderMap,
    ) -> Option<kiln_mcp::CallerContext> {
        (token == OUTSIDE_TOKEN).then(|| kiln_mcp::CallerContext {
            environment_id: ENVIRONMENT_ID.into(),
            thread: None,
            client: None,
            link_origin: None,
            links_enabled: false,
            limits: Modes::FULL,
            capabilities: kiln_mcp::Capability::defaults(),
            request_namespace: "outside".into(),
        })
    }
}

pub const READ_ONLY_TOKEN: &str = "a.read-only";

/// An outside client approved for read-only access.
pub struct ReadOnly;

impl kiln_mcp::ClientAuthenticator for ReadOnly {
    fn authenticate(
        &self,
        token: &str,
        _headers: &axum::http::HeaderMap,
    ) -> Option<kiln_mcp::CallerContext> {
        let mut caller = Outsider.authenticate(OUTSIDE_TOKEN, _headers)?;
        (token == READ_ONLY_TOKEN).then(|| {
            caller.client = Some(kiln_mcp::ClientCaller {
                session_id: "session-read-only".into(),
                label: "Reader".into(),
                access: kiln_protocol::peer::McpClientAccess::ReadOnly,
                linked: false,
                link_expires_at: None,
                sender_thread: None,
            });
            caller
        })
    }
}

/// The declared failure of a `tools/call` reply.
pub fn failure(body: &Value) -> Value {
    assert_eq!(body["result"]["isError"], true, "{body}");
    serde_json::from_str(body["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
}
