//! `kiln-mcp`'s router mounted into the real server app at `/mcp`, served by the real orchestrator.

mod support;

use kiln_mcp::{Modes, ThreadCaller, TokenGrant, mcp_endpoint};
use kiln_server::App;
use serde_json::{Value, json};

#[tokio::test]
async fn the_mcp_router_serves_beside_the_built_in_routes() {
    let home = tempfile::tempdir().unwrap();
    let app = App::open(support::options(home.path())).unwrap();
    let environment_id = app.environment().environment_id.clone();
    let tokens = app.orchestrator().mcp_tokens().clone();
    let registry = app.default_registry();
    let server = app.serve(registry).await.unwrap();
    let addr = server.local_addr();

    // What the server hands to a provider session for a thread.
    let issued = tokens.issue(TokenGrant::new(
        environment_id.as_str(),
        ThreadCaller {
            thread_id: "thr".into(),
            project_id: "proj".into(),
            provider_session_id: "session".into(),
        },
        Modes::FULL,
    ));
    let endpoint = mcp_endpoint(addr);
    assert_eq!(endpoint, format!("http://127.0.0.1:{}/mcp", addr.port()));

    let http = reqwest::Client::new();
    let initialize = http
        .post(&endpoint)
        .header("authorization", &issued.authorization_header)
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .json(
            &json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "protocolVersion": "2025-06-18", "capabilities": {},
            "clientInfo": {"name": "t", "version": "1"}}}),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(initialize.status(), 200);
    let session = initialize.headers()["mcp-session-id"]
        .to_str()
        .unwrap()
        .to_owned();
    let tools: Value = http
        .post(&endpoint)
        .header("authorization", &issued.authorization_header)
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .header("mcp-session-id", session)
        .json(&json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    // 20 orchestration tools, the three link tools (Linked environments is on), the seven pull
    // request tools, the eight issue tools, `request_secret`, `send_to_user`, `html_render` and
    // `html_preview`.
    // `t3_background_wait` shows only to sessions whose provider can wait (this grant has no
    // `background-wait`).
    let names: Vec<&str> = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(names.len(), 42);
    assert!(names.contains(&"request_secret") && names.contains(&"send_to_user"));
    assert!(names.contains(&"html_render") && names.contains(&"html_preview"));
    assert!(!names.contains(&"t3_background_wait"));

    // The environment's own auth does not apply to `/mcp`, and `/mcp` tokens do not apply to it.
    let descriptor = http
        .get(format!("http://{addr}/.well-known/t3/environment"))
        .send()
        .await
        .unwrap();
    assert_eq!(descriptor.status(), 200);
    let session_state: Value = http
        .get(format!("http://{addr}/api/auth/session"))
        .bearer_auth(&issued.token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(session_state["authenticated"], false);

    server.shutdown().await;
}
