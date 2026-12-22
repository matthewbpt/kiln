//! `t3_queue` at the tool layer: argument errors, nulls, required fields, the per-call access
//! level and forwarding. What the tool does to a thread is tested in `kiln-server`.

mod support;

use kiln_mcp::Capability;
use kiln_protocol::orchestration::RuntimeMode;
use serde_json::{Value, json};
use support::*;

const TOOL: &str = "t3_queue";

async fn client() -> (Harness, String, String) {
    let h = Harness::start().await;
    let token = h.token();
    let session = h.initialize(&token).await;
    (h, token, session)
}

async fn call(h: &Harness, token: &str, session: &str, arguments: Value) -> Value {
    h.call(token, session, TOOL, arguments).await
}

#[tokio::test]
async fn bad_arguments_are_refused_in_the_wording_of_t3() {
    let (h, token, session) = client().await;
    for (arguments, reason) in [
        (
            json!({"action": "bogus"}),
            "Expected \"list\" | \"read\" | \"edit\" | \"cancel\" | \"reorder\" | \"promote_to_steer\"\n  at [\"action\"]",
        ),
        (
            json!({"action": "list", "extra": 1}),
            "Unknown argument \"extra\". Accepted arguments: action, environmentId, threadId, queuedRunId, text, beforeRunId, targetRunId, cursor, limit.",
        ),
        (
            json!({"action": "list", "cursor": -1}),
            "Expected a value greater than or equal to 0\n  at [\"cursor\"]",
        ),
        (
            json!({"action": "list", "limit": 0}),
            "Expected a value greater than or equal to 1\n  at [\"limit\"]",
        ),
        (
            json!({"action": "list", "limit": 1.5}),
            "Expected an integer\n  at [\"limit\"]",
        ),
        (
            json!({"action": "edit", "text": 5}),
            "Expected string | null\n  at [\"text\"]",
        ),
        (
            json!({"action": "reorder", "beforeRunId": 5}),
            "Expected string | null | null\n  at [\"beforeRunId\"]",
        ),
    ] {
        let body = call(&h, &token, &session, arguments).await;
        assert_eq!(body["error"]["code"], -32602, "{body}");
        assert_eq!(
            body["error"]["message"],
            format!("Invalid parameters for tool 't3_queue': {reason}")
        );
    }
    assert!(h.api.calls().is_empty());
}

#[tokio::test]
async fn the_shared_wording_fixes_reach_other_tools() {
    let (h, token, session) = client().await;
    let body = h
        .call(&token, &session, "t3_thread_list", json!({"limit": 0}))
        .await;
    assert_eq!(
        body["error"]["message"],
        "Invalid parameters for tool 't3_thread_list': Expected a value greater than or equal to 1\n  at [\"limit\"]"
    );
    let body = h
        .call(&token, &session, "t3_thread_list", json!({"limit": 1.5}))
        .await;
    assert_eq!(
        body["error"]["message"],
        "Invalid parameters for tool 't3_thread_list': Expected an integer\n  at [\"limit\"]"
    );
}

#[tokio::test]
async fn a_page_is_twenty_unless_asked_and_at_most_a_hundred() {
    let (h, token, session) = client().await;
    for (limit, reaches) in [(None, 20), (Some(7), 7), (Some(500), 100)] {
        let mut arguments = json!({"action": "list"});
        if let Some(limit) = limit {
            arguments["limit"] = json!(limit);
        }
        let listed = call(&h, &token, &session, arguments).await;
        assert_eq!(
            listed["result"]["structuredContent"],
            json!({"items": [], "nextCursor": null})
        );
        let input = h.api.last_call().input;
        assert_eq!(input["limit"], reaches);
        assert_eq!(input["cursor"], 0);
    }
}

#[tokio::test]
async fn a_null_is_an_absent_argument_except_for_before_run_id() {
    let (h, token, session) = client().await;
    let refused = failure(
        &call(
            &h,
            &token,
            &session,
            json!({"action": "cancel", "queuedRunId": null}),
        )
        .await,
    );
    assert_eq!(refused["message"], "This action needs `queuedRunId`.");
    call(
        &h,
        &token,
        &session,
        json!({"action": "list", "threadId": null, "cursor": null, "environmentId": null}),
    )
    .await;
    assert_eq!(h.api.last_call().input["threadId"], Value::Null);

    let moved = call(
        &h,
        &token,
        &session,
        json!({"action": "reorder", "queuedRunId": "r", "beforeRunId": null}),
    )
    .await;
    assert_eq!(moved["result"]["isError"], false, "{moved}");
    let input = h.api.last_call().input;
    assert_eq!(input.get("beforeRunId"), Some(&Value::Null));
}

#[tokio::test]
async fn a_write_names_what_it_needs_before_anything_is_looked_up() {
    let (h, token, session) = client().await;
    for (arguments, needs) in [
        (json!({"action": "edit"}), "queuedRunId"),
        (json!({"action": "edit", "queuedRunId": "r"}), "text"),
        (json!({"action": "cancel"}), "queuedRunId"),
        (
            json!({"action": "reorder", "queuedRunId": "r"}),
            "beforeRunId",
        ),
        (
            json!({"action": "promote_to_steer", "queuedRunId": "r"}),
            "targetRunId",
        ),
    ] {
        let refused = failure(&call(&h, &token, &session, arguments).await);
        assert_eq!(refused["code"], "invalid_request");
        assert_eq!(refused["message"], format!("This action needs `{needs}`."));
    }
    assert!(h.api.calls().is_empty());

    // `read` looks the thread up first, so its check is the server's.
    call(&h, &token, &session, json!({"action": "read"})).await;
    assert_eq!(h.api.calls().len(), 1);
}

#[tokio::test]
async fn a_read_only_client_may_look_but_not_change() {
    let h =
        Harness::start_with(|s| s.with_client_authenticator(std::sync::Arc::new(ReadOnly))).await;
    let session = h.initialize(READ_ONLY_TOKEN).await;
    for action in ["list", "read"] {
        let body = call(
            &h,
            READ_ONLY_TOKEN,
            &session,
            json!({"action": action, "threadId": "t", "queuedRunId": "r"}),
        )
        .await;
        assert_eq!(body["result"]["isError"], false, "{body}");
    }
    // Refused before the missing `queuedRunId` is noticed.
    for action in ["edit", "cancel", "reorder", "promote_to_steer"] {
        let denied = failure(&call(&h, READ_ONLY_TOKEN, &session, json!({"action": action})).await);
        assert_eq!(denied["code"], "capability_denied");
        assert_eq!(
            denied["message"],
            "This tool changes the environment, and this MCP client was approved for read-only access."
        );
    }
    assert_eq!(h.api.calls().len(), 2);
}

#[tokio::test]
async fn without_the_orchestration_capability_every_action_is_refused() {
    let h = Harness::start().await;
    let mut limited = grant("thr-1", "proj-1", RuntimeMode::Auto);
    limited.capabilities.remove(&Capability::Orchestration);
    let token = h.tokens.issue(limited).token;
    let session = h.initialize(&token).await;
    for action in [
        "list",
        "read",
        "edit",
        "cancel",
        "reorder",
        "promote_to_steer",
    ] {
        let denied = failure(&call(&h, &token, &session, json!({"action": action})).await);
        assert_eq!(denied["code"], "capability_denied");
        assert_eq!(denied["message"], "This credential cannot control threads.");
    }
    assert!(h.api.calls().is_empty());
}

#[tokio::test]
async fn another_environment_is_refused_while_links_are_off() {
    let (h, token, session) = client().await;
    for action in ["list", "cancel"] {
        let refused = failure(
            &call(
                &h,
                &token,
                &session,
                json!({"action": action, "environmentId": "elsewhere"}),
            )
            .await,
        );
        assert_eq!(refused["code"], "capability_denied");
        assert!(
            refused["message"]
                .as_str()
                .unwrap()
                .starts_with("Linked environments is off on this machine")
        );
    }
    assert!(h.api.calls().is_empty());
}
