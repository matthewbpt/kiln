//! Byte-exact response bodies. Every expected string below was captured from `t3 serve`
//! 0.1.13's `/mcp` (see `fa800c2:docs/reference/mcp-and-peers.md` §1.1), except where a test says so.
//! The comparison is on raw text, so key order matters as it does on the wire.

mod support;

use std::sync::Arc;

use serde_json::{Value, json};
use support::*;

/// `tools/call` and the raw response text (the request id is 7).
async fn call_raw(h: &Harness, token: &str, session: &str, name: &str, arguments: Value) -> String {
    h.rpc(
        token,
        session,
        "tools/call",
        json!({"name": name, "arguments": arguments}),
    )
    .await
    .text()
    .await
    .unwrap()
}

#[tokio::test]
async fn a_declared_failure_is_an_error_result_whose_text_is_the_failure_json() {
    let h = Harness::start().await;
    let token = h.token();
    let session = h.initialize(&token).await;
    let body = call_raw(
        &h,
        &token,
        &session,
        "t3_thread_read",
        json!({"threadId": "nonexistent"}),
    )
    .await;
    assert_eq!(
        body,
        r#"{"jsonrpc":"2.0","id":7,"result":{"content":[{"type":"text","text":"{\"_tag\":\"OrchestratorMcpFailure\",\"code\":\"thread_not_found\",\"message\":\"Thread nonexistent was not found.\"}"}],"isError":true}}"#
    );
}

#[tokio::test]
async fn a_success_carries_structured_content_and_its_json_text() {
    let h = Harness::start().await;
    let token = h.token();
    let session = h.initialize(&token).await;
    let body = call_raw(&h, &token, &session, "t3_project_list", json!({})).await;
    assert_eq!(
        body,
        r#"{"jsonrpc":"2.0","id":7,"result":{"content":[{"type":"text","text":"{\"projects\":[],\"nextCursor\":null}"}],"structuredContent":{"projects":[],"nextCursor":null},"isError":false}}"#
    );
}

#[tokio::test]
async fn an_outside_client_must_name_its_target() {
    let h = Harness::start_with(|s| s.with_client_authenticator(Arc::new(Outsider))).await;
    let session = h.initialize(OUTSIDE_TOKEN).await;
    let body = call_raw(
        &h,
        OUTSIDE_TOKEN,
        &session,
        "t3_thread_launch",
        json!({"title": "x"}),
    )
    .await;
    assert_eq!(
        body,
        r#"{"jsonrpc":"2.0","id":7,"result":{"content":[{"type":"text","text":"{\"_tag\":\"OrchestratorMcpFailure\",\"code\":\"target_required\",\"message\":\"Pass projectId: this MCP client is not running inside a T3 thread.\"}"}],"isError":true}}"#
    );
}

#[tokio::test]
async fn malformed_calls_are_jsonrpc_invalid_params_not_tool_results() {
    let h = Harness::start().await;
    let token = h.token();
    let session = h.initialize(&token).await;
    let expect = |message: &str| {
        format!(
            r#"{{"jsonrpc":"2.0","id":7,"error":{{"code":-32602,"message":{}}}}}"#,
            Value::from(message)
        )
    };

    assert_eq!(
        call_raw(&h, &token, &session, "nope", json!({})).await,
        expect("Tool 'nope' not found")
    );
    assert_eq!(
        call_raw(&h, &token, &session, "t3_project_list", json!({"bogus": 1})).await,
        expect(
            "Invalid parameters for tool 't3_project_list': Unknown argument \"bogus\". Accepted arguments: environmentId, cursor, limit."
        )
    );
    assert_eq!(
        call_raw(&h, &token, &session, "t3_project_list", json!([1])).await,
        expect("Invalid method parameters")
    );
    // No `name`.
    let nameless = h
        .rpc(&token, &session, "tools/call", json!({"arguments": {}}))
        .await
        .text()
        .await
        .unwrap();
    assert_eq!(nameless, expect("Invalid method parameters"));
    // No `arguments` at all is the same as `{}`.
    let no_arguments = h
        .rpc(
            &token,
            &session,
            "tools/call",
            json!({"name": "t3_project_list"}),
        )
        .await
        .text()
        .await
        .unwrap();
    assert!(no_arguments.contains(r#""isError":false"#));
}

#[tokio::test]
async fn schema_violations_name_the_tool_and_the_argument() {
    // Only the prefix and the argument are compared here; `tests/oracle.rs` diffs the whole
    // reason against a real server.
    let h = Harness::start().await;
    let token = h.token();
    let session = h.initialize(&token).await;
    for (tool, arguments, argument) in [
        ("t3_thread_read", json!({}), "threadId"),
        ("t3_thread_list", json!({"limit": "x"}), "limit"),
        ("t3_project_list", json!({"limit": 0}), "limit"),
        (
            "t3_thread_search",
            json!({"query": "x", "limit": 51}),
            "limit",
        ),
        (
            "t3_thread_send",
            json!({"threadId": "t", "message": "m", "mode": "later"}),
            "mode",
        ),
    ] {
        let body: Value =
            serde_json::from_str(&call_raw(&h, &token, &session, tool, arguments).await).unwrap();
        assert_eq!(body["error"]["code"], -32602, "{tool}");
        let message = body["error"]["message"].as_str().unwrap();
        assert!(
            message.starts_with(&format!("Invalid parameters for tool '{tool}': ")),
            "{message}"
        );
        assert!(message.contains(argument), "{message}");
    }
    assert!(
        h.api.calls().is_empty(),
        "invalid calls never reach the API"
    );
}

#[tokio::test]
async fn a_thread_only_tool_without_a_thread_is_refused() {
    // Reachable by no caller today (outside clients do not see the tool), so test the check.
    let outside = kiln_mcp::CallerContext {
        environment_id: ENVIRONMENT_ID.into(),
        thread: None,
        client: None,
        link_origin: None,
        links_enabled: false,
        limits: kiln_mcp::Modes::FULL,
        capabilities: kiln_mcp::Capability::defaults(),
        request_namespace: "n".into(),
    };
    let refused =
        kiln_mcp::access::check(&outside, kiln_mcp::Access::ReadsAsCaller, None).unwrap_err();
    assert_eq!(
        serde_json::to_string(&refused.to_json()).unwrap(),
        r#"{"_tag":"OrchestratorMcpFailure","code":"thread_credential_required","message":"This tool acts as the calling T3 thread, so it needs an agent running inside T3 Code. This MCP client signed in from outside a thread."}"#
    );
}

#[tokio::test]
async fn project_validation_catches_constraints_omitted_from_the_advertised_schema() {
    let h = Harness::start().await;
    let token = h.token();
    let session = h.initialize(&token).await;
    // Captured from t3 serve 0.1.14.
    for (tool, arguments, reason) in [
        (
            "t3_project_update",
            json!({"projectId": "p", "projectIcon": {"kind": "emoji"}}),
            "Missing key\n  at [\"projectIcon\"][\"emoji\"]",
        ),
        (
            "t3_project_clone",
            json!({"destinationPath": "/clone", "provider": "HERE"}),
            "Expected a string matching the RegExp ^[a-z][a-z0-9-]*$\n  at [\"provider\"]",
        ),
        (
            "t3_project_delete",
            json!({"projectId": "p", "force": null}),
            "Expected boolean\n  at [\"force\"]",
        ),
        (
            "t3_project_create",
            json!({"title": " "}),
            "Expected a non-blank string\n  at [\"title\"]",
        ),
    ] {
        let wire: Value =
            serde_json::from_str(&call_raw(&h, &token, &session, tool, arguments).await).unwrap();
        assert_eq!(
            wire["error"],
            json!({
                "code": -32602, "message": format!("Invalid parameters for tool '{tool}': {reason}")
            })
        );
    }
}
