//! `t3_pending_request` at the tool layer: argument errors, required fields, the per-call access
//! level and forwarding. What the tool does to a thread is tested in `kiln-server`.

mod support;

use kiln_mcp::Capability;
use kiln_protocol::orchestration::RuntimeMode;
use serde_json::{Value, json};
use support::*;

const TOOL: &str = "t3_pending_request";
const READ_ONLY_TOKEN: &str = "a.read-only";

/// An outside client approved for read-only access.
struct ReadOnly;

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

async fn invalid_params(h: &Harness, arguments: Value) -> String {
    let token = h.token();
    let session = h.initialize(&token).await;
    let body = h.call(&token, &session, TOOL, arguments).await;
    assert_eq!(body["error"]["code"], -32602, "{body}");
    body["error"]["message"].as_str().unwrap().to_owned()
}

fn failure(body: &Value) -> Value {
    assert_eq!(body["result"]["isError"], true, "{body}");
    serde_json::from_str(body["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
}

#[tokio::test]
async fn bad_arguments_are_refused_in_the_wording_of_t3() {
    let h = Harness::start().await;
    assert_eq!(
        invalid_params(&h, json!({"action": "bogus"})).await,
        "Invalid parameters for tool 't3_pending_request': Expected \"list\" | \"read\" | \"respond\"\n  at [\"action\"]"
    );
    assert_eq!(
        invalid_params(&h, json!({"action": "respond", "answers": "x"})).await,
        "Invalid parameters for tool 't3_pending_request': Expected object | null\n  at [\"answers\"]"
    );
    assert_eq!(
        invalid_params(&h, json!({"action": "list", "extra": 1})).await,
        "Invalid parameters for tool 't3_pending_request': Unknown argument \"extra\". Accepted arguments: action, environmentId, threadId, requestId, answers."
    );
    assert!(h.api.calls().is_empty());
}

#[tokio::test]
async fn read_and_respond_name_what_they_need_before_anything_is_looked_up() {
    let h = Harness::start().await;
    let token = h.token();
    let session = h.initialize(&token).await;
    for (arguments, needs) in [
        (json!({"action": "read"}), "requestId"),
        (json!({"action": "read", "threadId": "nope"}), "requestId"),
        (json!({"action": "respond"}), "requestId"),
        (json!({"action": "respond", "requestId": "rr"}), "answers"),
    ] {
        let refused = failure(&h.call(&token, &session, TOOL, arguments).await);
        assert_eq!(refused["code"], "invalid_request");
        assert_eq!(refused["message"], format!("This action needs `{needs}`."));
    }
    assert!(h.api.calls().is_empty());
}

#[tokio::test]
async fn a_thread_lists_reads_and_responds_through_the_api() {
    let h = Harness::start().await;
    let token = h.token();
    let session = h.initialize(&token).await;
    let listed = h
        .call(&token, &session, TOOL, json!({"action": "list"}))
        .await;
    assert_eq!(
        listed["result"]["structuredContent"],
        json!({"requestIds": []})
    );
    let sent = h
        .call(
            &token,
            &session,
            TOOL,
            json!({"action": "respond", "requestId": "rr-1", "answers": {"q": "A"}}),
        )
        .await;
    assert_eq!(sent["result"]["isError"], false, "{sent}");
    assert_eq!(
        h.api.last_call().input,
        json!({"action": "respond", "threadId": null, "requestId": "rr-1", "answers": {"q": "A"}})
    );
}

#[tokio::test]
async fn a_read_only_client_may_look_but_not_answer() {
    let h =
        Harness::start_with(|s| s.with_client_authenticator(std::sync::Arc::new(ReadOnly))).await;
    let session = h.initialize(READ_ONLY_TOKEN).await;
    for arguments in [
        json!({"action": "list", "threadId": "t"}),
        json!({"action": "read", "threadId": "t", "requestId": "rr"}),
    ] {
        let body = h.call(READ_ONLY_TOKEN, &session, TOOL, arguments).await;
        assert_eq!(body["result"]["isError"], false, "{body}");
    }
    let denied = failure(
        &h.call(
            READ_ONLY_TOKEN,
            &session,
            TOOL,
            json!({"action": "respond", "threadId": "t", "requestId": "rr", "answers": {}}),
        )
        .await,
    );
    assert_eq!(denied["code"], "capability_denied");
    assert_eq!(
        denied["message"],
        "This tool changes the environment, and this MCP client was approved for read-only access."
    );
    assert_eq!(h.api.calls().len(), 2);
}

#[tokio::test]
async fn without_the_orchestration_capability_every_action_is_refused() {
    let h = Harness::start().await;
    let mut limited = grant("thr-1", "proj-1", RuntimeMode::Auto);
    limited.capabilities.remove(&Capability::Orchestration);
    let token = h.tokens.issue(limited).token;
    let session = h.initialize(&token).await;
    for arguments in [
        json!({"action": "list"}),
        json!({"action": "read", "requestId": "rr"}),
        json!({"action": "respond", "requestId": "rr", "answers": {}}),
    ] {
        let denied = failure(&h.call(&token, &session, TOOL, arguments).await);
        assert_eq!(denied["code"], "capability_denied");
        assert_eq!(denied["message"], "This credential cannot control threads.");
    }
    assert!(h.api.calls().is_empty());
}

#[tokio::test]
async fn another_environment_is_refused_while_links_are_off() {
    let h = Harness::start().await;
    let token = h.token();
    let session = h.initialize(&token).await;
    for arguments in [
        json!({"action": "list", "environmentId": "elsewhere"}),
        json!({"action": "respond", "environmentId": "elsewhere", "requestId": "rr", "answers": {}}),
    ] {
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
