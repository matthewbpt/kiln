//! Differential tests against a real T3 server's `/mcp`. Ignored unless an oracle is given:
//!
//! ```sh
//! REF=$(mktemp -d); ~/.t3/bin/t3 serve --base-dir "$REF" --port 3790 --no-browser &
//! # mint a pairing code (`t3 auth pairing create --base-dir "$REF" --json`), then sign in as an
//! # OAuth MCP client: POST /oauth/mcp/register, /oauth/mcp/decision {pairing-code}, /oauth/mcp/token
//! T3_ORACLE_URL=http://127.0.0.1:3790/mcp T3_ORACLE_TOKEN=<access_token> \
//!   cargo test -p kiln-mcp --test oracle -- --ignored
//! ```
//!
//! The oracle's caller is an outside client (no thread), so ours signs in as one too.
//!
//! An outside client is not shown the tools that act as the calling thread (`delegate_task`,
//! `task_status`, `task_cancel`, `create_threads`, `t3_worktree_*`), and a thread token cannot be
//! minted from outside the server. To diff those definitions too, run a second oracle whose
//! bundle is patched to show every tool to every caller, and point `T3_ORACLE_ALL_URL` /
//! `T3_ORACLE_ALL_TOKEN` at it (the patched test skips itself when they are unset):
//!
//! ```sh
//! npx @electron/asar extract '/Applications/T3 Code (Beta).app/Contents/Resources/app.asar' "$APP"
//! # in $APP/apps/server/dist/runtimeLayer-*.mjs make `hiddenFromOutsideClients` and
//! # `hiddenWithoutBackgroundWait` return true
//! ELECTRON_RUN_AS_NODE=1 '/Applications/T3 Code (Beta).app/Contents/MacOS/T3 Code (Beta)' \
//!   "$APP/apps/server/dist/bin.mjs" serve --base-dir "$REF2" --port 3792 --no-browser
//! ```

mod support;

use std::sync::Arc;

use serde_json::{Value, json};
use support::*;

fn oracle() -> (String, String) {
    (
        std::env::var("T3_ORACLE_URL").expect("T3_ORACLE_URL"),
        std::env::var("T3_ORACLE_TOKEN").expect("T3_ORACLE_TOKEN"),
    )
}

/// A client that talks to one `/mcp` endpoint.
struct Endpoint {
    http: reqwest::Client,
    url: String,
    token: String,
    session: Option<String>,
}

#[derive(Debug, PartialEq)]
struct Reply {
    status: u16,
    body: Value,
}

impl Endpoint {
    async fn send(
        &self,
        session: bool,
        body: Value,
    ) -> (reqwest::StatusCode, Option<String>, String) {
        let mut request = self
            .http
            .post(&self.url)
            .bearer_auth(&self.token)
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream")
            .body(body.to_string());
        if let (true, Some(id)) = (session, &self.session) {
            request = request
                .header("mcp-session-id", id)
                .header("mcp-protocol-version", PROTOCOL);
        }
        let response = request.send().await.unwrap();
        let status = response.status();
        let session = response
            .headers()
            .get("mcp-session-id")
            .map(|v| v.to_str().unwrap().to_owned());
        (status, session, response.text().await.unwrap())
    }

    async fn start(url: String, token: String) -> Self {
        let mut endpoint = Endpoint {
            http: reqwest::Client::new(),
            url,
            token,
            session: None,
        };
        let (status, session, body) = endpoint
            .send(
                false,
                json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
                    "protocolVersion": PROTOCOL, "capabilities": {},
                    "clientInfo": {"name": "diff", "version": "1"}}}),
            )
            .await;
        assert_eq!(status, 200, "{body}");
        endpoint.session = session;
        endpoint
            .send(
                true,
                json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
            )
            .await;
        endpoint
    }

    async fn rpc(&self, method: &str, params: Value) -> Reply {
        let (status, _, body) = self
            .send(
                true,
                json!({"jsonrpc": "2.0", "id": 7, "method": method, "params": params}),
            )
            .await;
        Reply {
            status: status.as_u16(),
            body: serde_json::from_str(&body).unwrap_or(Value::String(body)),
        }
    }
}

async fn ours() -> (Harness, Endpoint) {
    let h = Harness::start_with(|s| s.with_client_authenticator(Arc::new(Outsider))).await;
    let endpoint = Endpoint::start(h.url(), OUTSIDE_TOKEN.into()).await;
    (h, endpoint)
}

#[tokio::test]
#[ignore = "needs a running `t3 serve` oracle (see the module docs)"]
async fn tools_list_matches_the_real_server_for_every_tool_we_serve() {
    let (url, token) = oracle();
    let theirs = Endpoint::start(url, token).await;
    let (_h, ours) = ours().await;

    let list =
        |reply: Reply| -> Vec<Value> { reply.body["result"]["tools"].as_array().unwrap().clone() };
    let theirs = list(theirs.rpc("tools/list", json!({})).await);
    let ours = list(ours.rpc("tools/list", json!({})).await);
    assert!(!ours.is_empty());

    let mut last_index = 0;
    for tool in &ours {
        let name = tool["name"].as_str().unwrap();
        // Newer than the 0.1.13 oracles; its definition comes from the reference source.
        if name == "t3_thread_interrupt" {
            continue;
        }
        let (index, upstream) = theirs
            .iter()
            .enumerate()
            .find(|(_, t)| t["name"] == name)
            .unwrap_or_else(|| panic!("{name} is not advertised upstream"));
        assert_eq!(tool, upstream, "{name} differs from upstream");
        assert!(
            index >= last_index,
            "{name} is listed out of upstream's order"
        );
        last_index = index;
    }
}

#[tokio::test]
#[ignore = "needs a running `t3 serve` oracle (see the module docs)"]
async fn protocol_replies_match_the_real_server() {
    let (url, token) = oracle();
    let theirs = Endpoint::start(url, token).await;
    let (_h, ours) = ours().await;

    for (method, params) in [
        ("ping", json!({})),
        ("logging/setLevel", json!({"level": "info"})),
        ("resources/list", json!({})),
        ("prompts/list", json!({})),
        ("foo/bar", json!({})),
        ("tools/call", json!({"name": "nope", "arguments": {}})),
        (
            "tools/call",
            json!({"name": "t3_worktree_status", "arguments": {}}),
        ),
        (
            "tools/call",
            json!({"name": "t3_project_list", "arguments": {"bogus": 1}}),
        ),
        (
            "tools/call",
            json!({"name": "t3_project_list", "arguments": [1]}),
        ),
        (
            "tools/call",
            json!({"name": "t3_thread_launch", "arguments": {"title": "x"}}),
        ),
        (
            "tools/call",
            json!({"name": "t3_thread_wait", "arguments": {"threadId": "nonexistent"}}),
        ),
        (
            "tools/call",
            json!({"name": "t3_thread_send", "arguments": {"threadId": "nonexistent", "message": "m"}}),
        ),
        (
            "tools/call",
            json!({"name": "t3_project_list", "arguments": {}}),
        ),
        (
            "tools/call",
            json!({"name": "t3_project_list", "arguments": {"environmentId": "x"}}),
        ),
    ] {
        let want = theirs.rpc(method, params.clone()).await;
        let got = ours.rpc(method, params.clone()).await;
        // Linked-environment routing is answered differently on purpose while links are off.
        if params["arguments"]["environmentId"].is_string() {
            assert_eq!(got.status, want.status);
            assert_eq!(got.body["result"]["isError"], true);
            continue;
        }
        assert_eq!(got, want, "{method} {params}");
    }
}

#[tokio::test]
#[ignore = "needs a running `t3 serve` oracle (see the module docs)"]
async fn http_level_replies_match_the_real_server() {
    let (url, token) = oracle();
    let (h, _) = ours().await;
    let http = reqwest::Client::new();
    let probe = |base: String,
                 token: Option<String>,
                 method: reqwest::Method,
                 headers: Vec<(&'static str, &'static str)>| {
        let http = http.clone();
        async move {
            let mut request = http.request(method, base);
            if let Some(token) = token {
                request = request.bearer_auth(token);
            }
            for (k, v) in headers {
                request = request.header(k, v);
            }
            let response = request.body("{}").send().await.unwrap();
            let status = response.status().as_u16();
            let allow = response
                .headers()
                .get("allow")
                .map(|v| v.to_str().unwrap().to_owned());
            (status, allow)
        }
    };
    let json_headers = vec![
        ("content-type", "application/json"),
        ("accept", "application/json, text/event-stream"),
    ];
    for (method, headers, authed) in [
        (reqwest::Method::GET, vec![], true),
        (reqwest::Method::PUT, vec![], true),
        (reqwest::Method::OPTIONS, vec![], true),
        (
            reqwest::Method::POST,
            vec![("accept", "application/json, text/event-stream")],
            true,
        ),
        (
            reqwest::Method::POST,
            vec![("content-type", "application/json")],
            true,
        ),
        (
            reqwest::Method::POST,
            vec![
                ("content-type", "application/json"),
                ("accept", "application/json"),
            ],
            true,
        ),
        (
            reqwest::Method::POST,
            vec![("origin", "http://evil.example")],
            true,
        ),
        (reqwest::Method::POST, json_headers.clone(), false),
        (
            reqwest::Method::DELETE,
            vec![("mcp-session-id", "nope")],
            true,
        ),
        (
            reqwest::Method::POST,
            [json_headers.clone(), vec![("t3-mode-limit", "bogus")]].concat(),
            true,
        ),
    ] {
        let want = probe(
            url.clone(),
            authed.then(|| token.clone()),
            method.clone(),
            headers.clone(),
        )
        .await;
        let got = probe(
            h.url(),
            authed.then(|| OUTSIDE_TOKEN.to_owned()),
            method.clone(),
            headers.clone(),
        )
        .await;
        assert_eq!(got, want, "{method} {headers:?} authed={authed}");
    }
}

/// Our tools/list for an agent running in a thread, against an oracle that lists every tool.
#[tokio::test]
#[ignore = "needs a patched `t3 serve` oracle (see the module docs)"]
async fn thread_only_tool_definitions_match_the_real_server() {
    let (Ok(url), Ok(token)) = (
        std::env::var("T3_ORACLE_ALL_URL"),
        std::env::var("T3_ORACLE_ALL_TOKEN"),
    ) else {
        eprintln!("T3_ORACLE_ALL_URL / T3_ORACLE_ALL_TOKEN unset: skipped");
        return;
    };
    let theirs = Endpoint::start(url, token).await;
    let h = Harness::start().await;
    let ours = Endpoint::start(h.url(), h.token()).await;

    let list =
        |reply: Reply| -> Vec<Value> { reply.body["result"]["tools"].as_array().unwrap().clone() };
    let theirs = list(theirs.rpc("tools/list", json!({})).await);
    let ours = list(ours.rpc("tools/list", json!({})).await);

    let mut last_index = 0;
    for tool in &ours {
        let name = tool["name"].as_str().unwrap();
        // Newer than the 0.1.13 oracles; its definition comes from the reference source.
        if name == "t3_thread_interrupt" {
            continue;
        }
        let (index, upstream) = theirs
            .iter()
            .enumerate()
            .find(|(_, t)| t["name"] == name)
            .unwrap_or_else(|| panic!("{name} is not advertised upstream"));
        assert_eq!(tool, upstream, "{name} differs from upstream");
        assert!(
            index >= last_index,
            "{name} is listed out of upstream's order"
        );
        last_index = index;
    }
    for name in [
        "delegate_task",
        "task_status",
        "task_cancel",
        "create_threads",
        "t3_worktree_handoff",
        "t3_worktree_status",
        "t3_thread_organize",
        "t3_thread_update",
    ] {
        assert!(
            ours.iter().any(|t| t["name"] == name),
            "{name} is not served"
        );
    }
}

/// Malformed calls to the thread-only tools are answered identically (they fail before the
/// credential check upstream, so an outside caller sees the same `-32602`s).
#[tokio::test]
#[ignore = "needs a patched `t3 serve` oracle (see the module docs)"]
async fn malformed_thread_tool_calls_are_refused_like_the_real_server() {
    let (Ok(url), Ok(token)) = (
        std::env::var("T3_ORACLE_ALL_URL"),
        std::env::var("T3_ORACLE_ALL_TOKEN"),
    ) else {
        eprintln!("T3_ORACLE_ALL_URL / T3_ORACLE_ALL_TOKEN unset: skipped");
        return;
    };
    let theirs = Endpoint::start(url, token).await;
    let h = Harness::start().await;
    let ours = Endpoint::start(h.url(), h.token()).await;
    for (tool, arguments) in [
        ("delegate_task", json!({})),
        ("delegate_task", json!({"task": "x", "role": "boss"})),
        ("delegate_task", json!({"task": "x", "bogus": 1})),
        ("delegate_task", json!({"task": "x", "mode": "later"})),
        ("delegate_task", json!({"task": 5})),
        ("delegate_task", json!({"task": "x", "timeoutMs": "a"})),
        (
            "delegate_task",
            json!({"task": "x", "target": {"model": 3}}),
        ),
        (
            "delegate_task",
            json!({"task": "x", "mode": "later", "role": "boss"}),
        ),
        (
            "task_cancel",
            json!({"taskId": "a", "reason": "z".repeat(2001)}),
        ),
        ("create_threads", json!({"threads": vec![json!({}); 21]})),
        ("task_status", json!({})),
        ("task_cancel", json!({})),
        ("create_threads", json!({"threads": []})),
        ("t3_worktree_handoff", json!({})),
        ("t3_thread_organize", json!({"action": "explode"})),
        ("t3_pending_request", json!({"action": "bogus"})),
        (
            "t3_pending_request",
            json!({"action": "respond", "answers": "x"}),
        ),
        ("t3_pending_request", json!({"action": "list", "extra": 1})),
        ("t3_queue", json!({"action": "bogus"})),
        ("t3_queue", json!({"action": "list", "extra": 1})),
        ("t3_queue", json!({"action": "list", "cursor": -1})),
        ("t3_queue", json!({"action": "list", "limit": 0})),
        ("t3_queue", json!({"action": "list", "limit": 1.5})),
        ("t3_queue", json!({"action": "edit", "text": 5})),
        ("t3_queue", json!({"action": "reorder", "beforeRunId": 5})),
        ("t3_thread_update", json!({"action": "rename"})),
        (
            "t3_thread_update",
            json!({"action": "regenerate_title", "title": "x"}),
        ),
        ("send_to_user", json!({})),
        ("send_to_user", json!({"message": ""})),
        ("send_to_user", json!({"message": "z".repeat(4001)})),
        ("request_secret", json!({})),
        ("request_secret", json!({"label": "Token"})),
        (
            "request_secret",
            json!({"label": "Token", "reason": "r", "delivery": "env"}),
        ),
        (
            "request_secret",
            json!({"label": "Token", "reason": "r", "fields": []}),
        ),
        (
            "request_secret",
            json!({"label": "Token", "reason": "r", "timeoutMs": 10}),
        ),
    ] {
        let params = json!({"name": tool, "arguments": arguments});
        let want = theirs.rpc("tools/call", params.clone()).await;
        let got = ours.rpc("tools/call", params.clone()).await;
        assert_eq!(got, want, "{params}");
    }
}
