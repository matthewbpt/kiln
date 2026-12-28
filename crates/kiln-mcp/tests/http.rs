//! HTTP-level behaviour of the mounted `/mcp` router: transport, auth, sessions and dispatch.
//! Expected values come from probing a real T3 server (`t3 serve`) unless noted.

mod support;

use std::time::Duration;

use kiln_mcp::fake::FakeThread;
use kiln_mcp::{Capability, Modes};
use kiln_protocol::orchestration::{InteractionMode, RuntimeMode};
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
    let ping = || async { h.rpc(&token, &session, "ping", json!({})).await.status() };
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
    assert_eq!(
        ping().await,
        401,
        "touch does not resurrect a revoked token"
    );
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

// --- sessions and transport ---------------------------------------------------------------

#[tokio::test]
async fn delete_ends_the_session() {
    let h = Harness::start().await;
    let token = h.token();
    let session = h.initialize(&token).await;
    let delete = |session: Option<String>, token: Option<String>| {
        let mut request = h.http.delete(h.url());
        if let Some(session) = session {
            request = request.header("mcp-session-id", session);
        }
        if let Some(token) = token {
            request = request.bearer_auth(token);
        }
        async move { request.send().await.unwrap() }
    };
    assert_eq!(delete(Some(session.clone()), None).await.status(), 401);
    assert_eq!(delete(None, Some(token.clone())).await.status(), 400);

    let ended = delete(Some(session.clone()), Some(token.clone())).await;
    assert_eq!(ended.status(), 204);
    // The ended session is gone for requests and for a second DELETE.
    assert_eq!(
        h.rpc(&token, &session, "ping", json!({})).await.status(),
        404
    );
    assert_eq!(
        delete(Some(session), Some(token.clone())).await.status(),
        404
    );
    // Unknown sessions are 404 too.
    assert_eq!(delete(Some("nope".into()), Some(token)).await.status(), 404);
}

#[tokio::test]
async fn other_http_methods_are_405_and_checks_run_in_upstream_order() {
    let h = Harness::start().await;
    let token = h.token();
    for method in ["GET", "PUT", "PATCH", "OPTIONS"] {
        let response = h
            .http
            .request(method.parse().unwrap(), h.url())
            .bearer_auth(&token)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 405, "{method}");
        assert_eq!(response.headers()["allow"], "POST, DELETE", "{method}");
    }
    // Credentials come before the method check.
    assert_eq!(h.http.get(h.url()).send().await.unwrap().status(), 401);

    let no_content_type = h
        .http
        .post(h.url())
        .bearer_auth(&token)
        .header("accept", "application/json, text/event-stream")
        .body("{}")
        .send()
        .await
        .unwrap();
    assert_eq!(no_content_type.status(), 415);
    for accept in [None, Some("application/json"), Some("text/event-stream")] {
        let mut request = h
            .http
            .post(h.url())
            .bearer_auth(&token)
            .header("content-type", "application/json")
            .body("{}");
        if let Some(accept) = accept {
            request = request.header("accept", accept);
        }
        assert_eq!(request.send().await.unwrap().status(), 406, "{accept:?}");
    }
}

#[tokio::test]
async fn envelope_errors_match_upstream() {
    let h = Harness::start().await;
    let token = h.token();
    let session = h.initialize(&token).await;
    let post = |body: &'static str| {
        h.post(&token)
            .header("mcp-session-id", &session)
            .body(body)
            .send()
    };

    let parse_error = post("{bad").await.unwrap();
    assert_eq!(parse_error.status(), 200);
    assert_eq!(
        parse_error.json::<Value>().await.unwrap(),
        json!({"jsonrpc": "2.0", "id": null,
               "error": {"code": -32700, "message": "Parse error", "_tag": "ParseError"}})
    );

    let batch = post(r#"[{"jsonrpc":"2.0","id":1,"method":"ping"}]"#)
        .await
        .unwrap();
    assert_eq!(batch.status(), 400, "batches ended with 2025-06-18");

    let invalid = post(r#"{"id":8,"method":"ping"}"#).await.unwrap();
    assert_eq!(invalid.status(), 200);
    assert_eq!(
        invalid.json::<Value>().await.unwrap(),
        json!({"jsonrpc": "2.0", "id": 8,
               "error": {"code": -32600, "message": "Invalid Request", "_tag": "InvalidRequest"}})
    );

    // A client answering a server request, and notifications, get an empty 202.
    for body in [
        r#"{"jsonrpc":"2.0","id":99,"result":{}}"#,
        r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":1}}"#,
    ] {
        let accepted = post(body).await.unwrap();
        assert_eq!(accepted.status(), 202);
        assert!(accepted.bytes().await.unwrap().is_empty());
    }

    let unknown = post(r#"{"jsonrpc":"2.0","id":3,"method":"foo/bar"}"#)
        .await
        .unwrap();
    assert_eq!(
        unknown.json::<Value>().await.unwrap(),
        json!({"jsonrpc": "2.0", "id": 3,
               "error": {"code": -32601, "message": "Method not found: foo/bar"}})
    );
}

#[tokio::test]
async fn session_rules_match_upstream() {
    let h = Harness::start().await;
    let token = h.token();

    // A request outside any session.
    let no_session = h
        .post(&token)
        .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}))
        .send()
        .await
        .unwrap();
    assert_eq!(no_session.status(), 400);
    assert_eq!(
        no_session.json::<Value>().await.unwrap(),
        json!({"jsonrpc": "2.0", "id": 1, "error": {
            "code": -32600,
            "message": "MCP-Session-Id header is required; send initialize to start a session",
            "_tag": "InvalidRequest"}})
    );

    // An unknown session.
    assert_eq!(h.rpc(&token, "nope", "ping", json!({})).await.status(), 404);

    // initialize may not carry a session.
    let session = h.initialize(&token).await;
    let again = h
        .post(&token)
        .header("mcp-session-id", &session)
        .json(&json!({"jsonrpc": "2.0", "id": 11, "method": "initialize", "params": {
            "protocolVersion": PROTOCOL, "capabilities": {}, "clientInfo": {"name": "p", "version": "1"}}}))
        .send()
        .await
        .unwrap();
    assert_eq!(again.status(), 400);
    assert_eq!(
        again.json::<Value>().await.unwrap(),
        json!({"jsonrpc": "2.0", "id": 11, "error": {
            "code": -32600,
            "message": "initialize must not include an MCP-Session-Id header",
            "_tag": "InvalidRequest"}})
    );

    // A protocol version other than the one negotiated.
    let wrong = h
        .post(&token)
        .header("mcp-session-id", &session)
        .header("mcp-protocol-version", "1999")
        .json(&json!({"jsonrpc": "2.0", "id": 12, "method": "ping"}))
        .send()
        .await
        .unwrap();
    assert_eq!(wrong.status(), 400);
    assert_eq!(
        wrong.json::<Value>().await.unwrap(),
        json!({"jsonrpc": "2.0", "id": 12, "error": {
            "code": -32022, "message": "Unsupported protocol version '1999'",
            "data": {"supported": [PROTOCOL], "requested": "1999"}}})
    );
}

#[tokio::test]
async fn small_methods_answer_like_upstream() {
    let h = Harness::start().await;
    let token = h.token();
    let session = h.initialize(&token).await;
    for (method, params, result) in [
        ("ping", json!({}), json!({})),
        ("logging/setLevel", json!({"level": "info"}), json!({})),
        ("resources/list", json!({}), json!({"resources": []})),
        ("prompts/list", json!({}), json!({"prompts": []})),
    ] {
        let response = h.rpc(&token, &session, method, params).await;
        assert_eq!(
            response.headers()["mcp-protocol-version"],
            PROTOCOL,
            "{method}"
        );
        let body: Value = response.json().await.unwrap();
        assert_eq!(
            body,
            json!({"jsonrpc": "2.0", "id": 7, "result": result}),
            "{method}"
        );
    }
}

// --- tools/list ---------------------------------------------------------------------------

async fn tools_list(h: &Harness, token: &str) -> Vec<Value> {
    let session = h.initialize(token).await;
    let body: Value = h
        .rpc(token, &session, "tools/list", json!({}))
        .await
        .json()
        .await
        .unwrap();
    body["result"]["tools"].as_array().unwrap().clone()
}

#[tokio::test]
async fn tools_list_offers_the_upstream_tools_to_a_thread() {
    let h = Harness::start().await;
    let tools = tools_list(&h, &h.token()).await;
    let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(
        names,
        [
            "orchestrator_capabilities",
            "delegate_task",
            "task_status",
            "task_cancel",
            "request_secret",
            "create_threads",
            "t3_thread_list",
            "t3_thread_read",
            "t3_thread_update",
            "t3_thread_send",
            "t3_thread_wait",
            "t3_thread_interrupt",
            "t3_thread_search",
            "t3_thread_configure",
            "t3_thread_transfer",
            "t3_thread_organize",
            "t3_pending_request",
            "t3_queue",
            "t3_thread_launch",
            "t3_project_list",
            "t3_project_read",
            "t3_project_create",
            "t3_project_update",
            "t3_project_delete",
            "t3_project_clone",
            "t3_environment_read",
            "t3_worktree_handoff",
            "t3_worktree_status",
            "t3_worktree_list",
            "link_pull_request",
            "link_pull_requests",
            "unlink_pull_request",
            "unlink_pull_requests",
            "list_thread_pull_requests",
            "watch_pull_request",
            "unwatch_pull_request",
            "list_issues",
            "read_issue",
            "create_issue",
            "comment_on_issue",
            "set_issue_state",
            "link_issue",
            "unlink_issue",
            "list_thread_issues",
            "send_to_user",
            "html_render",
            "html_preview",
        ]
    );
    let wait = tools
        .iter()
        .find(|t| t["name"] == "t3_thread_wait")
        .unwrap();
    // Copied from `t3 serve` 0.1.13.
    assert_eq!(
        wait["description"],
        "Wait for a thread's run to finish. No `runId`: latest. Idle: at once. On timeout, with `next` end your turn; without, call again."
    );
    assert_eq!(wait["title"], "Wait for a T3 thread");
    assert_eq!(wait["inputSchema"]["required"], json!(["threadId"]));
    assert_eq!(
        wait["inputSchema"]["properties"]["timeoutMs"],
        json!({"type": "number"})
    );
    assert_eq!(
        wait["annotations"],
        json!({"title": "Wait for a T3 thread", "readOnlyHint": true, "destructiveHint": false,
               "idempotentHint": true, "openWorldHint": true})
    );
    // A tool without parameters still advertises a top-level object schema.
    let status = tools
        .iter()
        .find(|t| t["name"] == "t3_worktree_status")
        .unwrap();
    assert_eq!(
        status["inputSchema"],
        json!({"type": "object", "additionalProperties": false})
    );
}

#[tokio::test]
async fn tools_that_act_as_the_thread_are_hidden_from_outside_clients() {
    let h =
        Harness::start_with(|s| s.with_client_authenticator(std::sync::Arc::new(Outsider))).await;
    let tools = tools_list(&h, OUTSIDE_TOKEN).await;
    let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    for hidden in [
        "t3_worktree_status",
        "t3_worktree_handoff",
        "delegate_task",
        "task_status",
        "task_cancel",
        "create_threads",
        "t3_background_wait",
        "request_secret",
        "send_to_user",
        "html_preview",
        "html_render",
    ] {
        assert!(!names.contains(&hidden), "{hidden}");
    }
    assert!(names.contains(&"t3_thread_organize") && names.contains(&"t3_thread_update"));
    assert_eq!(names.len(), 37);

    // Hidden is absent, not forbidden (as upstream answers).
    let session = h.initialize(OUTSIDE_TOKEN).await;
    let body = h
        .call(OUTSIDE_TOKEN, &session, "t3_worktree_status", json!({}))
        .await;
    assert_eq!(
        body["error"],
        json!({"code": -32602, "message": "Tool 't3_worktree_status' not found"})
    );
}

#[tokio::test]
async fn oauth_hint_is_offered_only_when_an_authenticator_exists() {
    let h =
        Harness::start_with(|s| s.with_client_authenticator(std::sync::Arc::new(Outsider))).await;
    let host = h.base.trim_start_matches("http://").to_owned();
    let challenge = |token: Option<&'static str>| {
        let mut request = h
            .http
            .post(h.url())
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream")
            .body("{}");
        if let Some(token) = token {
            request = request.bearer_auth(token);
        }
        async move {
            request.send().await.unwrap().headers()["www-authenticate"]
                .to_str()
                .unwrap()
                .to_owned()
        }
    };
    let hint =
        format!(r#"resource_metadata="http://{host}/.well-known/oauth-protected-resource/mcp""#);
    assert_eq!(challenge(None).await, format!("Bearer {hint}"));
    assert_eq!(
        challenge(Some("a.b")).await,
        format!(r#"Bearer {hint}, error="invalid_token""#)
    );
    // A token shaped like a provider token never starts a browser flow.
    assert_eq!(
        challenge(Some("abc")).await,
        r#"Bearer error="invalid_token""#
    );
}

/// `t3_background_wait` shows only to a thread whose provider can hold for background work
/// (`hiddenWithoutBackgroundWait`); its definition is the one a real T3 server advertises.
#[tokio::test]
async fn background_wait_is_offered_to_threads_whose_provider_can_wait() {
    let h = Harness::start().await;
    let issued = h.tokens.issue(
        grant("thr-1", "proj-1", RuntimeMode::FullAccess)
            .with_capability(kiln_mcp::Capability::BackgroundWait),
    );
    let token = issued
        .authorization_header
        .trim_start_matches("Bearer ")
        .to_owned();
    let tools = tools_list(&h, &token).await;
    let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(names[4..6], ["t3_background_wait", "request_secret"]);
    let wait = tools
        .iter()
        .find(|t| t["name"] == "t3_background_wait")
        .unwrap();
    assert_eq!(
        wait["description"],
        "Keep this thread in Working while background work runs. Pass its task ID once started. Not for work left running (dev server, watcher). `waiting=false` clears. Doesn't stop tasks."
    );
    assert_eq!(
        wait["inputSchema"]["properties"]["taskIds"],
        json!({"type": "array", "items": {"type": "string"}, "minItems": 1, "maxItems": 20})
    );
    let secret = tools
        .iter()
        .find(|t| t["name"] == "request_secret")
        .unwrap();
    assert_eq!(secret["_meta"], json!({"anthropic/alwaysLoad": true}));
    assert!(secret.get("outputSchema").is_none());
}

/// `send_to_user` answers as T3's `MessageToolkit` does; the message itself is the call's
/// input, which clients render as the agent's words.
#[tokio::test]
async fn send_to_user_answers_like_t3() {
    let h = Harness::start().await;
    let token = h.token();
    let session = h.initialize(&token).await;
    let body = h
        .call(
            &token,
            &session,
            "send_to_user",
            json!({"message": "**Draft**"}),
        )
        .await;
    assert_eq!(body["result"]["isError"], false);
    assert_eq!(
        body["result"]["structuredContent"],
        json!({"sentMessage": "**Draft**", "message": "Shown to the user. Don't repeat it."})
    );
    let empty = h
        .call(&token, &session, "send_to_user", json!({"message": ""}))
        .await;
    assert_eq!(empty["error"]["code"], -32602, "{empty}");
}

// --- tools/call ---------------------------------------------------------------------------

#[tokio::test]
async fn tools_call_dispatches_to_the_api_with_the_callers_context() {
    let h = Harness::start().await;
    let token = h.token();
    let session = h.initialize(&token).await;
    let body = h
        .call(
            &token,
            &session,
            "t3_thread_list",
            json!({"limit": 500, "titleContains": "x"}),
        )
        .await;

    let result = &body["result"];
    assert_eq!(result["isError"], false);
    assert_eq!(result["structuredContent"]["currentThreadId"], "thr-1");
    assert_eq!(
        result["content"][0]["text"].as_str().unwrap(),
        result["structuredContent"].to_string(),
        "the text is the JSON of structuredContent"
    );

    let call = h.api.last_call();
    assert_eq!(call.tool, "t3_thread_list");
    let thread = call.caller.thread.unwrap();
    assert_eq!(thread.thread_id.as_str(), "thr-1");
    assert_eq!(thread.project_id.as_str(), "proj-1");
    assert_eq!(call.caller.environment_id.as_str(), ENVIRONMENT_ID);
    assert_eq!(call.caller.limits.runtime_mode, RuntimeMode::FullAccess);
    assert_eq!(call.input["titleContains"], "x");
    assert_eq!(call.input["limit"], 100, "limit is clamped to 100");
}

#[tokio::test]
async fn environment_id_is_routing_and_never_reaches_the_handler() {
    let h = Harness::start().await;
    let token = h.token();
    let session = h.initialize(&token).await;
    let own = h
        .call(
            &token,
            &session,
            "t3_project_list",
            json!({"environmentId": ENVIRONMENT_ID}),
        )
        .await;
    assert_eq!(own["result"]["isError"], false);
    assert!(h.api.last_call().input.get("environmentId").is_none());

    let before = h.api.calls().len();
    let other = h
        .call(
            &token,
            &session,
            "t3_project_list",
            json!({"environmentId": "someone-else"}),
        )
        .await;
    assert_eq!(other["result"]["isError"], true);
    let failure: Value =
        serde_json::from_str(other["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(failure["code"], "capability_denied");
    assert_eq!(
        h.api.calls().len(),
        before,
        "a remote target never runs locally"
    );
}

#[tokio::test]
async fn thread_wait_timeout_is_defaulted_and_capped() {
    let h = Harness::start().await;
    let token = h.token();
    let session = h.initialize(&token).await;
    h.api.add_thread(thread("thr-2", Modes::FULL));
    for (arguments, expected_ms) in [
        (json!({"threadId": "thr-2"}), 30_000),
        (json!({"threadId": "thr-2", "timeoutMs": 120_000}), 45_000),
        (json!({"threadId": "thr-2", "timeoutMs": 2_500}), 2_500),
    ] {
        h.call(&token, &session, "t3_thread_wait", arguments).await;
        let timeout = &h.api.last_call().input["timeout"];
        let total_ms = timeout["secs"].as_u64().unwrap() * 1000
            + timeout["nanos"].as_u64().unwrap() / 1_000_000;
        assert_eq!(total_ms, expected_ms);
    }
}

fn thread(id: &str, modes: Modes) -> FakeThread {
    FakeThread {
        id: id.into(),
        project_id: "proj-1".into(),
        title: id.into(),
        modes,
    }
}

#[tokio::test]
async fn thread_launch_resolves_modes_against_the_callers_limits() {
    let h = Harness::start().await;
    let token = h
        .tokens
        .issue(grant("thr-1", "proj-1", RuntimeMode::Auto))
        .token;
    let session = h.initialize(&token).await;

    // Nothing requested: inherit the caller's.
    let inherited = h
        .call(
            &token,
            &session,
            "t3_thread_launch",
            json!({"title": "child"}),
        )
        .await;
    assert_eq!(inherited["result"]["isError"], false);
    let modes = h.api.last_call().modes.unwrap();
    assert_eq!(modes.runtime_mode, RuntimeMode::Auto);
    assert_eq!(modes.interaction_mode, InteractionMode::Default);

    // Narrower is fine.
    h.call(
        &token,
        &session,
        "t3_thread_launch",
        json!({"title": "child", "runtimeMode": "approval-required", "interactionMode": "plan"}),
    )
    .await;
    let modes = h.api.last_call().modes.unwrap();
    assert_eq!(modes.runtime_mode, RuntimeMode::ApprovalRequired);
    assert_eq!(modes.interaction_mode, InteractionMode::Plan);

    // Broader is refused before the API is called.
    let before = h.api.calls().len();
    let denied = h
        .call(
            &token,
            &session,
            "t3_thread_launch",
            json!({"title": "c", "runtimeMode": "full-access"}),
        )
        .await;
    assert_eq!(denied["result"]["isError"], true);
    let failure: Value =
        serde_json::from_str(denied["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(failure["code"], "runtime_mode_escalation_denied");
    assert_eq!(
        failure["message"],
        "Child runtime mode full-access is broader than parent mode auto."
    );
    assert_eq!(h.api.calls().len(), before);
}

#[tokio::test]
async fn mode_limit_header_narrows_and_never_widens() {
    let h = Harness::start().await;
    let token = h
        .tokens
        .issue(grant("thr-1", "proj-1", RuntimeMode::Auto))
        .token;
    let session = h.initialize(&token).await;
    let list_with = |limit: &'static str| {
        h.post(&token)
            .header("mcp-session-id", &session)
            .header("t3-mode-limit", limit)
            .json(&json!({"jsonrpc": "2.0", "id": 5, "method": "tools/call",
                          "params": {"name": "t3_project_list", "arguments": {}}}))
            .send()
    };

    let narrowed = list_with("approval-required/plan").await.unwrap();
    assert_eq!(narrowed.status(), 200);
    let limits = h.api.last_call().caller.limits;
    assert_eq!(limits.runtime_mode, RuntimeMode::ApprovalRequired);
    assert_eq!(limits.interaction_mode, InteractionMode::Plan);

    // Asking for more than the token's ceiling changes nothing.
    list_with("full-access/default").await.unwrap();
    let limits = h.api.last_call().caller.limits;
    assert_eq!(limits.runtime_mode, RuntimeMode::Auto);
    assert_eq!(limits.interaction_mode, InteractionMode::Default);

    // The header applies to one request, not the session.
    h.call(&token, &session, "t3_project_list", json!({})).await;
    assert_eq!(
        h.api.last_call().caller.limits.runtime_mode,
        RuntimeMode::Auto
    );

    // A malformed value is a 400 with upstream's body, even before the session is checked.
    let malformed = h
        .post(&token)
        .header("t3-mode-limit", "bogus")
        .body("{}")
        .send()
        .await
        .unwrap();
    assert_eq!(malformed.status(), 400);
    assert_eq!(malformed.headers()["cache-control"], "no-store");
    assert_eq!(
        malformed.json::<Value>().await.unwrap(),
        json!({"error": "invalid_mode_limit",
               "message": "T3-Mode-Limit must be <runtimeMode>/<interactionMode>, e.g. auto/default."})
    );
}

#[tokio::test]
async fn thread_send_refuses_a_target_above_the_callers_modes() {
    let h = Harness::start().await;
    let token = h
        .tokens
        .issue(grant("thr-1", "proj-1", RuntimeMode::Auto))
        .token;
    let session = h.initialize(&token).await;
    h.api.add_thread(thread("high", Modes::FULL));
    h.api.add_thread(thread(
        "low",
        Modes {
            runtime_mode: RuntimeMode::ApprovalRequired,
            interaction_mode: InteractionMode::Default,
        },
    ));

    let ok = h
        .call(
            &token,
            &session,
            "t3_thread_send",
            json!({"threadId": "low", "message": "hi"}),
        )
        .await;
    assert_eq!(ok["result"]["isError"], false);
    assert_eq!(ok["result"]["structuredContent"]["delivery"], "started");

    let denied = h
        .call(
            &token,
            &session,
            "t3_thread_send",
            json!({"threadId": "high", "message": "hi"}),
        )
        .await;
    let failure: Value =
        serde_json::from_str(denied["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(failure["code"], "runtime_mode_escalation_denied");
}

#[tokio::test]
async fn capabilities_gate_tools() {
    let h = Harness::start().await;
    let mut limited = grant("thr-1", "proj-1", RuntimeMode::Auto);
    limited.capabilities.remove(&Capability::Worktree);
    limited.capabilities.remove(&Capability::Orchestration);
    let token = h.tokens.issue(limited).token;
    let session = h.initialize(&token).await;
    let failure = |body: Value| -> Value {
        serde_json::from_str(body["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
    };
    let worktrees = h
        .call(&token, &session, "t3_worktree_list", json!({}))
        .await;
    assert_eq!(
        failure(worktrees)["message"],
        "This credential cannot inspect worktrees."
    );
    let threads = h.call(&token, &session, "t3_thread_list", json!({})).await;
    assert_eq!(
        failure(threads)["message"],
        "This credential cannot control threads."
    );
    assert!(h.api.calls().is_empty());
    // Tools without a capability requirement still work.
    let projects = h.call(&token, &session, "t3_project_list", json!({})).await;
    assert_eq!(projects["result"]["isError"], false);
}

#[tokio::test]
async fn every_tool_result_matches_its_upstream_output_schema() {
    let h = Harness::start().await;
    let token = h.token();
    let session = h.initialize(&token).await;
    h.api.add_thread(thread("thr-2", Modes::FULL));
    let tools = tools_list(&h, &token).await;
    let calls = [
        ("orchestrator_capabilities", json!({})),
        ("t3_thread_list", json!({"allProjects": true})),
        ("t3_thread_read", json!({"threadId": "thr-2"})),
        (
            "t3_thread_send",
            json!({"threadId": "thr-2", "message": "hi"}),
        ),
        ("t3_thread_wait", json!({"threadId": "thr-2"})),
        ("t3_thread_launch", json!({"title": "t", "message": "go"})),
        ("t3_project_list", json!({})),
        ("t3_environment_read", json!({})),
        ("t3_worktree_status", json!({})),
        ("t3_worktree_list", json!({})),
    ];
    for (name, arguments) in calls {
        let body = h.call(&token, &session, name, arguments).await;
        assert_eq!(body["result"]["isError"], false, "{name}: {body}");
        let schema = tools.iter().find(|t| t["name"] == name).unwrap()["outputSchema"].clone();
        let validator = jsonschema::validator_for(&schema).unwrap();
        let errors: Vec<String> = validator
            .iter_errors(&body["result"]["structuredContent"])
            .map(|e| format!("{e} at {}", e.instance_path()))
            .collect();
        assert!(errors.is_empty(), "{name}: {errors:?}");
    }
}
