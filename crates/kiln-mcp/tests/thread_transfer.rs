//! `t3_thread_transfer` at the tool layer: the definition, the argument rows captured from T3,
//! the per-action access level and forwarding. What it does to a thread is tested in
//! `kiln-server`.

mod support;

use kiln_protocol::orchestration::RuntimeMode;
use serde_json::{Value, json};
use support::*;

const TOOL: &str = "t3_thread_transfer";
const PREFIX: &str = "Invalid parameters for tool 't3_thread_transfer': ";

/// An outside client approved for read-only access.
struct ReadOnly;

impl kiln_mcp::ClientAuthenticator for ReadOnly {
    fn authenticate(
        &self,
        _token: &str,
        headers: &axum::http::HeaderMap,
    ) -> Option<kiln_mcp::CallerContext> {
        let mut caller = Outsider.authenticate(OUTSIDE_TOKEN, headers)?;
        caller.client = Some(kiln_mcp::ClientCaller {
            session_id: "session-read-only".into(),
            label: "Reader".into(),
            access: kiln_protocol::peer::McpClientAccess::ReadOnly,
            linked: false,
            link_expires_at: None,
            sender_thread: None,
        });
        Some(caller)
    }
}

fn failure(body: &Value) -> Value {
    assert_eq!(body["result"]["isError"], true, "{body}");
    serde_json::from_str(body["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
}

#[tokio::test]
async fn the_definition_is_listed_just_before_organize() {
    let h = Harness::start().await;
    let token = h.token();
    let session = h.initialize(&token).await;
    let body: Value = h
        .rpc(&token, &session, "tools/list", json!({}))
        .await
        .json()
        .await
        .unwrap();
    let tools = body["result"]["tools"].as_array().unwrap();
    let position = tools.iter().position(|t| t["name"] == TOOL).unwrap();
    assert_eq!(tools[position + 1]["name"], "t3_thread_organize");
    let tool = &tools[position];
    assert!(tool.get("title").is_none() && tool.get("outputSchema").is_none());
    assert_eq!(
        tool["description"],
        "Move context between threads. Omit `threadId` for this thread. fork: copy it from `sourcePoint` (default latest stable run) into a new thread with the same setup; no turn runs yet. merge_back: merge it from `sourcePoint` into a related `targetThreadId` in the same project. status: its context transfers."
    );
    assert_eq!(
        tool["annotations"],
        json!({"readOnlyHint": false, "destructiveHint": true,
               "idempotentHint": false, "openWorldHint": true})
    );
}

#[tokio::test]
async fn accepted_arguments_reach_the_api() {
    let h = Harness::start().await;
    let token = h.token();
    let session = h.initialize(&token).await;
    for (arguments, expected) in [
        (
            json!({"action": "status"}),
            json!({"action": "status", "threadId": null, "sourcePoint": null,
                   "targetThreadId": null, "title": null}),
        ),
        (
            json!({"action": "fork", "threadId": "t", "title": "Other",
                   "sourcePoint": {"type": "run", "runId": "r", "extra": 1}}),
            json!({"action": "fork", "threadId": "t", "title": "Other",
                   "sourcePoint": {"type": "run", "runId": "r"}, "targetThreadId": null}),
        ),
        (
            json!({"action": "merge_back", "targetThreadId": "u",
                   "sourcePoint": {"type": "latest_stable"}}),
            json!({"action": "merge_back", "threadId": null, "title": null,
                   "sourcePoint": {"type": "latest_stable"}, "targetThreadId": "u"}),
        ),
    ] {
        let body = h.call(&token, &session, TOOL, arguments.clone()).await;
        assert_eq!(body["result"]["isError"], false, "{arguments}: {body}");
        assert_eq!(h.api.last_call().input, expected, "{arguments}");
    }
}

#[tokio::test]
async fn bad_arguments_are_refused_in_the_wording_of_t3() {
    let h = Harness::start().await;
    let token = h.token();
    let session = h.initialize(&token).await;
    let point = |point: Value| json!({"action": "fork", "sourcePoint": point});
    for (arguments, expected) in [
        (
            json!({"action": "bogus"}),
            "Expected \"fork\" | \"merge_back\" | \"status\"\n  at [\"action\"]",
        ),
        (
            json!({"action": "fork", "extra": 1}),
            "Unknown argument \"extra\". Accepted arguments: action, environmentId, threadId, sourcePoint, targetThreadId, title.",
        ),
        (
            point(json!({"type": "run"})),
            "Missing key\n  at [\"sourcePoint\"][\"runId\"]",
        ),
        (
            point(json!({"type": "checkpoint"})),
            "Missing key\n  at [\"sourcePoint\"][\"checkpointId\"]",
        ),
        (
            point(json!({"type": "nope"})),
            "Expected { readonly \"type\": \"latest_stable\", ... } | { readonly \"type\": \"run\", ... } | { readonly \"type\": \"checkpoint\", ... }\n  at [\"sourcePoint\"]",
        ),
        (
            json!({"action": "fork", "title": ""}),
            "Expected a non-blank string\n  at [\"title\"]",
        ),
        (
            json!({"action": "fork", "title": "   "}),
            "Expected a non-blank string\n  at [\"title\"]",
        ),
    ] {
        let body = h.call(&token, &session, TOOL, arguments.clone()).await;
        assert_eq!(body["error"]["code"], -32602, "{arguments}: {body}");
        assert_eq!(
            body["error"]["message"],
            format!("{PREFIX}{expected}"),
            "{arguments}"
        );
    }
    assert!(h.api.calls().is_empty());
}

#[tokio::test]
async fn a_read_only_client_may_ask_for_status_only() {
    let h =
        Harness::start_with(|s| s.with_client_authenticator(std::sync::Arc::new(ReadOnly))).await;
    let session = h.initialize("a.token").await;
    let read = h
        .call(
            "a.token",
            &session,
            TOOL,
            json!({"action": "status", "threadId": "t"}),
        )
        .await;
    assert_eq!(read["result"]["isError"], false, "{read}");
    for action in ["fork", "merge_back"] {
        let arguments = json!({"action": action, "threadId": "t"});
        let denied = failure(&h.call("a.token", &session, TOOL, arguments).await);
        assert_eq!(denied["code"], "capability_denied");
    }
    assert_eq!(h.api.calls().len(), 1);
}

#[tokio::test]
async fn another_environment_is_refused_while_links_are_off() {
    let h = Harness::start().await;
    let token = h
        .tokens
        .issue(grant("thr-1", "proj-1", RuntimeMode::Auto))
        .token;
    let session = h.initialize(&token).await;
    for action in ["fork", "merge_back", "status"] {
        let arguments = json!({"environmentId": "elsewhere", "action": action});
        let refused = failure(&h.call(&token, &session, TOOL, arguments).await);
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
