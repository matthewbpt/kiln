//! `t3_thread_configure` at the tool layer: the definition, the argument rows captured from T3,
//! the per-call access level and forwarding. What it does to a thread is tested in `kiln-server`.

mod support;

use kiln_mcp::Capability;
use kiln_protocol::orchestration::RuntimeMode;
use serde_json::{Value, json};
use support::*;

const TOOL: &str = "t3_thread_configure";
const READ_ONLY_TOKEN: &str = "a.read-only";
const PREFIX: &str = "Invalid parameters for tool 't3_thread_configure': ";

/// An outside client approved for read-only access.
struct ReadOnly;

impl kiln_mcp::ClientAuthenticator for ReadOnly {
    fn authenticate(
        &self,
        token: &str,
        headers: &axum::http::HeaderMap,
    ) -> Option<kiln_mcp::CallerContext> {
        let mut caller = Outsider.authenticate(OUTSIDE_TOKEN, headers)?;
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

fn failure(body: &Value) -> Value {
    assert_eq!(body["result"]["isError"], true, "{body}");
    serde_json::from_str(body["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
}

#[tokio::test]
async fn the_definition_is_listed_between_search_and_organize() {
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
    assert_eq!(tools[position - 1]["name"], "t3_thread_search");
    assert_eq!(tools[position + 1]["name"], "t3_thread_organize");
    let tool = &tools[position];
    assert!(tool.get("title").is_none() && tool.get("outputSchema").is_none());
    assert_eq!(
        tool["inputSchema"]["properties"]["modelSelection"]["required"],
        json!(["model"])
    );
    assert_eq!(
        tool["annotations"],
        json!({"readOnlyHint": false, "destructiveHint": true,
               "idempotentHint": false, "openWorldHint": true})
    );
}

#[tokio::test]
async fn accepted_argument_forms_reach_the_api_as_t3_decodes_them() {
    let h = Harness::start().await;
    let token = h.token();
    let session = h.initialize(&token).await;
    let selection = |options: Value| {
        let mut selection = json!({"instanceId": "codex", "model": "m"});
        if !options.is_null() {
            selection["options"] = options;
        }
        selection
    };
    let set = |options: Value| json!({"modelSelection": selection(options)});
    let array = json!([{"id": "effort", "value": "high"}, {"id": "fast", "value": true}]);
    for (arguments, expected) in [
        (json!({"threadId": null}), Value::Null),
        (json!({"modelSelection": null}), Value::Null),
        (set(Value::Null), selection(Value::Null)),
        (
            json!({"modelSelection": {"instanceId": "codex", "model": "m", "options": null}}),
            selection(Value::Null),
        ),
        (
            set(json!({"reasoningEffort": "high"})),
            selection(json!([{"id": "reasoningEffort", "value": "high"}])),
        ),
        (
            set(json!({"a": "  x ", "b": true, "c": 3, "d": "  "})),
            selection(json!([{"id": "a", "value": "x"}, {"id": "b", "value": true}])),
        ),
        (set(array.clone()), selection(array.clone())),
        (
            json!({"modelSelection": {"provider": "codex", "model": "  m ", "extra": 1}}),
            selection(Value::Null),
        ),
    ] {
        let body = h.call(&token, &session, TOOL, arguments.clone()).await;
        assert_eq!(body["result"]["isError"], false, "{arguments}: {body}");
        assert_eq!(
            h.api.last_call().input,
            json!({"threadId": null, "modelSelection": expected}),
            "{arguments}"
        );
    }
}

#[tokio::test]
async fn bad_arguments_are_refused_in_the_wording_of_t3() {
    let h = Harness::start().await;
    let token = h.token();
    let session = h.initialize(&token).await;
    let selection = |selection: Value| json!({"modelSelection": selection});
    for (arguments, expected) in [
        (
            selection(json!({"instanceId": "codex"})),
            "Missing key\n  at [\"modelSelection\"][\"model\"]",
        ),
        (
            selection(json!({"instanceId": "codex", "model": "  "})),
            "Expected a non-blank string\n  at [\"modelSelection\"][\"model\"]",
        ),
        (
            selection(json!({"model": "m"})),
            "Expected string\n  at [\"modelSelection\"][\"instanceId\"]",
        ),
        (
            selection(json!({"instanceId": 3, "model": "m"})),
            "Expected string\n  at [\"modelSelection\"][\"instanceId\"]",
        ),
        (
            selection(json!({"instanceId": "bad id!", "model": "m"})),
            "Expected a string matching the RegExp ^[a-zA-Z][a-zA-Z0-9_-]*$\n  at [\"modelSelection\"][\"instanceId\"]",
        ),
        (
            selection(json!("x")),
            "Expected object | null\n  at [\"modelSelection\"]",
        ),
        (
            selection(json!({"instanceId": "codex", "model": "m", "options": "x"})),
            "Expected array | object | null | null\n  at [\"modelSelection\"][\"options\"]",
        ),
        (
            selection(json!({"instanceId": "codex", "model": "m",
                             "options": [{"id": "a", "value": 3}]})),
            "Expected string | boolean\n  at [\"modelSelection\"][\"options\"][0][\"value\"]",
        ),
        (
            json!({"extra": 1}),
            "Unknown argument \"extra\". Accepted arguments: environmentId, threadId, modelSelection.",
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
async fn a_read_only_client_may_read_but_not_set() {
    let h =
        Harness::start_with(|s| s.with_client_authenticator(std::sync::Arc::new(ReadOnly))).await;
    let session = h.initialize(READ_ONLY_TOKEN).await;
    let read = h
        .call(READ_ONLY_TOKEN, &session, TOOL, json!({"threadId": "t"}))
        .await;
    assert_eq!(read["result"]["isError"], false, "{read}");
    let denied = failure(
        &h.call(
            READ_ONLY_TOKEN,
            &session,
            TOOL,
            json!({"threadId": "t", "modelSelection": {"instanceId": "codex", "model": "m"}}),
        )
        .await,
    );
    assert_eq!(denied["code"], "capability_denied");
    assert_eq!(
        denied["message"],
        "This tool changes the environment, and this MCP client was approved for read-only access."
    );
    assert_eq!(h.api.calls().len(), 1);
}

#[tokio::test]
async fn without_the_orchestration_capability_both_are_refused() {
    let h = Harness::start().await;
    let mut limited = grant("thr-1", "proj-1", RuntimeMode::Auto);
    limited.capabilities.remove(&Capability::Orchestration);
    let token = h.tokens.issue(limited).token;
    let session = h.initialize(&token).await;
    for arguments in [
        json!({}),
        json!({"modelSelection": {"instanceId": "codex", "model": "m"}}),
    ] {
        let denied = failure(&h.call(&token, &session, TOOL, arguments).await);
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
        json!({"environmentId": "elsewhere"}),
        json!({"environmentId": "elsewhere",
               "modelSelection": {"instanceId": "codex", "model": "m"}}),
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
