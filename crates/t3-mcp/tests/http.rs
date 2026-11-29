//! HTTP-level behaviour of the mounted `/mcp` router: transport, auth, sessions and dispatch.
//! Expected values come from probing a real T3 server (`t3 serve`) unless noted.

mod support;

use std::time::Duration;

use serde_json::{Value, json};
use support::*;

#[tokio::test]
async fn initialize_returns_session_id_and_server_info() {
    let h = Harness::start().await;
    let response = h
        .post(&h.token())
        .json(&json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": {"protocolVersion": PROTOCOL, "capabilities": {},
                       "clientInfo": {"name": "probe", "version": "1"}}
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers()["mcp-protocol-version"], PROTOCOL);
    assert_eq!(response.headers()["content-type"], "application/json");
    assert!(!response.headers()["mcp-session-id"].is_empty());
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["jsonrpc"], "2.0");
    assert_eq!(body["id"], 1);
    assert_eq!(body["result"]["protocolVersion"], PROTOCOL);
    assert_eq!(
        body["result"]["capabilities"],
        json!({"logging": {}, "tools": {"listChanged": true}, "completions": {}})
    );
    assert_eq!(body["result"]["serverInfo"]["name"], "T3 Code");
}

#[tokio::test]
async fn initialize_falls_back_to_the_supported_protocol_version() {
    let h = Harness::start().await;
    for requested in ["2024-11-05", "9999-01-01"] {
        let body: Value = h
            .post(&h.token())
            .json(&json!({
                "jsonrpc": "2.0", "id": 1, "method": "initialize",
                "params": {"protocolVersion": requested, "capabilities": {},
                           "clientInfo": {"name": "probe", "version": "1"}}
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(body["result"]["protocolVersion"], PROTOCOL);
    }
}

#[tokio::test]
async fn missing_or_unknown_token_is_401_with_the_upstream_body() {
    let h = Harness::start().await;
    let expected = json!({
        "error": "invalid_mcp_credential",
        "message": "A valid T3 Code MCP credential is required."
    });

    let none = h
        .http
        .post(h.url())
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .body("{}")
        .send()
        .await
        .unwrap();
    assert_eq!(none.status(), 401);
    assert_eq!(none.headers()["cache-control"], "no-store");
    // No OAuth authenticator is registered, so no `resource_metadata` hint is offered.
    assert_eq!(none.headers()["www-authenticate"], "Bearer");
    assert_eq!(none.json::<Value>().await.unwrap(), expected);

    let bad = h.post("not-a-token").body("{}").send().await.unwrap();
    assert_eq!(bad.status(), 401);
    assert_eq!(
        bad.headers()["www-authenticate"],
        r#"Bearer error="invalid_token""#
    );
    assert_eq!(bad.json::<Value>().await.unwrap(), expected);
}

#[tokio::test]
async fn idle_token_expires_after_24_hours_and_use_keeps_it_alive() {
    let h = Harness::start().await;
    let token = h.token();
    let session = h.initialize(&token).await;
    let ping = || async {
        h.rpc(&token, &session, "ping", json!({})).await.status()
    };
    // Each use refreshes the idle clock, so 23 h gaps never expire the token.
    h.clock.advance(Duration::from_secs(23 * 3600));
    assert_eq!(ping().await, 200);
    h.clock.advance(Duration::from_secs(23 * 3600));
    assert_eq!(ping().await, 200);
    // A gap past 24 h does.
    h.clock.advance(Duration::from_secs(24 * 3600 + 1));
    assert_eq!(ping().await, 401);
    assert_eq!(ping().await, 401, "an expired token stays expired");
    // A live provider turn revives it (`McpSessionRegistry.touch`).
    h.tokens.touch_thread(&"thr-1".into());
    assert_eq!(ping().await, 200);
    // Revoking the thread ends it for good.
    h.tokens.revoke_thread(&"thr-1".into());
    assert_eq!(ping().await, 401);
    h.tokens.touch_thread(&"thr-1".into());
    assert_eq!(ping().await, 401, "touch does not resurrect a revoked token");
}

#[tokio::test]
async fn browser_origin_is_refused_before_credentials() {
    let h = Harness::start().await;
    let response = h
        .post(&h.token())
        .header("origin", "http://evil.example")
        .body("{}")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 403);
    let response = h
        .http
        .post(h.url())
        .header("origin", "http://evil.example")
        .body("{}")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 403, "even without a token");
}
