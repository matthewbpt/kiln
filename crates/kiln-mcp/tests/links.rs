//! Linked environments over real HTTP with the fake `T3Api`: routing by `environmentId`,
//! what a forwarded call carries, link fencing and the link tools.

mod support;

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::http::HeaderMap;
use kiln_mcp::fake::FakeThread;
use kiln_mcp::{
    CallerContext, Capability, ClientAuthenticator, ClientCaller, ForwardedCall, LinkInfo, Modes,
    PeerForwarder, ToolResult,
};
use kiln_protocol::orchestration::{InteractionMode, LinkOrigin, RuntimeMode};
use kiln_protocol::peer::McpClientAccess;
use serde_json::{Value, json};
use support::*;

const PEER: &str = "env-peer";

/// A forwarder that records calls and answers like a peer would.
#[derive(Default)]
struct FakePeer {
    off: bool,
    calls: Mutex<Vec<ForwardedCall>>,
    reply: Mutex<Option<ToolResult>>,
}

impl FakePeer {
    fn calls(&self) -> Vec<ForwardedCall> {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait]
impl PeerForwarder for FakePeer {
    fn enabled(&self) -> bool {
        !self.off
    }

    async fn call(&self, call: ForwardedCall) -> ToolResult {
        self.calls.lock().unwrap().push(call);
        self.reply
            .lock()
            .unwrap()
            .clone()
            .unwrap_or_else(|| Ok(json!({"projects": [], "nextCursor": null, "from": PEER})))
    }

    async fn links(&self, caller: &CallerContext) -> ToolResult {
        Ok(json!({
            "environmentId": caller.environment_id,
            "links": [{"environmentId": PEER, "label": "Peer", "status": "reachable",
                       "access": "auto", "expiresAt": "2030-01-01T00:00:00.000Z", "lastError": null}],
            "notListed": "Not listed: not linked yet.",
        }))
    }

    async fn unlink(&self, environment_id: &str) -> ToolResult {
        Ok(json!({"environmentId": environment_id, "removed": true, "endedThere": true}))
    }

    async fn link_info(&self, environment_id: &str) -> Option<LinkInfo> {
        (environment_id == PEER).then(|| LinkInfo {
            environment_id: PEER.into(),
            label: "Peer".into(),
            access: McpClientAccess::Auto,
            expired: false,
        })
    }
}

/// Signs in outside clients by token name: `link-<access>` is a peer link at that access.
struct Clients {
    links_on: bool,
}

const LINK_TOKENS: [(&str, McpClientAccess); 3] = [
    ("a.link-read-only", McpClientAccess::ReadOnly),
    ("a.link-auto", McpClientAccess::Auto),
    ("a.link-full-access", McpClientAccess::FullAccess),
];

impl ClientAuthenticator for Clients {
    fn authenticate(&self, token: &str, _headers: &HeaderMap) -> Option<CallerContext> {
        let (_, access) = LINK_TOKENS.iter().find(|(t, _)| *t == token)?;
        Some(CallerContext {
            environment_id: ENVIRONMENT_ID.into(),
            thread: None,
            client: Some(ClientCaller {
                session_id: format!("session-{}", access.as_str()),
                label: "T3 Code · laptop".into(),
                access: *access,
                linked: true,
                link_expires_at: Some("2030-06-01T00:00:00.000Z".into()),
                sender_thread: None,
            }),
            link_origin: None,
            links_enabled: false,
            limits: Modes {
                runtime_mode: access.runtime_mode(),
                interaction_mode: InteractionMode::Default,
            },
            capabilities: Capability::defaults(),
            request_namespace: format!("client:session-{}", access.as_str()),
        })
    }

    fn links_enabled(&self) -> bool {
        self.links_on
    }
}

async fn start(peer: FakePeer, links_on: bool) -> (Harness, Arc<FakePeer>) {
    let peer = Arc::new(peer);
    let forwarder = peer.clone();
    let harness = Harness::start_with(move |server| {
        server
            .with_forwarder(forwarder)
            .with_client_authenticator(Arc::new(Clients { links_on }))
    })
    .await;
    harness.api.add_thread(FakeThread {
        id: "thr-1".into(),
        project_id: "proj-1".into(),
        title: "Parent thread".into(),
        modes: Modes::FULL,
    });
    (harness, peer)
}

fn structured(body: &Value) -> &Value {
    assert_eq!(body["result"]["isError"], false, "{body}");
    &body["result"]["structuredContent"]
}

fn failure(body: &Value) -> Value {
    assert_eq!(body["result"]["isError"], true, "{body}");
    serde_json::from_str(body["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
}

#[tokio::test]
async fn a_call_naming_a_linked_environment_is_forwarded_with_the_callers_limits_and_thread() {
    let (h, peer) = start(FakePeer::default(), true).await;
    // An agent at `auto`, in a thread titled "Parent thread".
    let token = h
        .tokens
        .issue(grant("thr-1", "proj-1", RuntimeMode::Auto))
        .token;
    let session = h.initialize(&token).await;
    let body = h
        .call(
            &token,
            &session,
            "t3_project_list",
            json!({"environmentId": PEER, "limit": 5}),
        )
        .await;
    // The peer's answer is passed through unchanged.
    assert_eq!(
        structured(&body),
        &json!({"projects": [], "nextCursor": null, "from": PEER})
    );
    assert_eq!(
        body["result"]["content"][0]["text"],
        r#"{"projects":[],"nextCursor":null,"from":"env-peer"}"#
    );
    let calls = peer.calls();
    assert_eq!(calls.len(), 1);
    let call = &calls[0];
    assert_eq!(call.environment_id, PEER);
    assert_eq!(call.tool, "t3_project_list");
    // `environmentId` is routing: the peer sees the other arguments only.
    assert_eq!(Value::Object(call.arguments.clone()), json!({"limit": 5}));
    assert_eq!(call.limits.runtime_mode, RuntimeMode::Auto);
    let sender = call.sender.as_ref().unwrap();
    assert_eq!(
        (
            sender.environment_id.as_str(),
            sender.thread_id.as_str(),
            sender.title.as_str()
        ),
        (ENVIRONMENT_ID, "thr-1", "Parent thread")
    );
    // The local API never saw it.
    assert!(h.api.calls().is_empty());
}

#[tokio::test]
async fn naming_this_environment_runs_the_tool_here() {
    let (h, peer) = start(FakePeer::default(), true).await;
    let token = h.token();
    let session = h.initialize(&token).await;
    h.call(
        &token,
        &session,
        "t3_project_list",
        json!({"environmentId": ENVIRONMENT_ID}),
    )
    .await;
    assert!(peer.calls().is_empty());
    assert_eq!(h.api.last_call().tool, "t3_project_list");
}

#[tokio::test]
async fn forwarded_retry_keys_are_scoped_and_waits_are_bounded() {
    let (h, peer) = start(FakePeer::default(), true).await;
    let token = h.token();
    let session = h.initialize(&token).await;
    h.call(
        &token,
        &session,
        "t3_thread_wait",
        json!({"environmentId": PEER, "threadId": "t-9", "timeoutMs": 600000}),
    )
    .await;
    h.call(
        &token,
        &session,
        "t3_thread_launch",
        json!({"environmentId": PEER, "title": "x", "projectId": "p", "clientRequestId": "k1"}),
    )
    .await;
    let calls = peer.calls();
    assert_eq!(calls[0].arguments["timeoutMs"], 45_000);
    let key = calls[1].arguments["clientRequestId"].as_str().unwrap();
    assert_eq!(
        key,
        kiln_mcp::forward::scoped_request_id("session-thr-1", "k1")
    );
    assert!(key.starts_with("fwd:"));
}

#[tokio::test]
async fn a_launch_above_the_callers_modes_is_refused_before_it_leaves() {
    let (h, peer) = start(FakePeer::default(), true).await;
    let token = h
        .tokens
        .issue(grant("thr-1", "proj-1", RuntimeMode::Auto))
        .token;
    let session = h.initialize(&token).await;
    let body = h
        .call(
            &token,
            &session,
            "t3_thread_launch",
            json!({"environmentId": PEER, "title": "x", "projectId": "p", "runtimeMode": "full-access"}),
        )
        .await;
    let refused = failure(&body);
    assert_eq!(refused["code"], "runtime_mode_escalation_denied");
    assert!(peer.calls().is_empty());
}

#[tokio::test]
async fn a_launch_above_the_links_access_is_refused_by_name() {
    let (h, peer) = start(FakePeer::default(), true).await;
    let token = h.token();
    let session = h.initialize(&token).await;
    let body = h
        .call(
            &token,
            &session,
            "t3_thread_launch",
            json!({"environmentId": PEER, "title": "x", "projectId": "p", "runtimeMode": "full-access"}),
        )
        .await;
    let refused = failure(&body);
    assert_eq!(refused["code"], "runtime_mode_escalation_denied");
    assert_eq!(
        refused["message"],
        "Linked environment \"Peer\" was linked with auto access, so work there cannot run in full-access. Omit runtimeMode to run it at a mode up to auto, or link it again with broader access."
    );
    assert!(peer.calls().is_empty());
}

#[tokio::test]
async fn attachments_cannot_travel_and_a_peers_refusal_keeps_its_code() {
    let (h, peer) = start(FakePeer::default(), true).await;
    let token = h.token();
    let session = h.initialize(&token).await;
    let body = h
        .call(
            &token,
            &session,
            "t3_thread_launch",
            json!({"environmentId": PEER, "title": "x", "attachments": [{"type": "image", "name": "a", "mimeType": "image/png", "sizeBytes": 1}]}),
        )
        .await;
    // Attachments are validated by the schema first; whichever refuses, nothing is forwarded.
    assert!(peer.calls().is_empty(), "{body}");

    *peer.reply.lock().unwrap() = Some(Err(kiln_mcp::McpFailure::thread_not_found(
        "Thread nope was not found.",
    )));
    let body = h
        .call(
            &token,
            &session,
            "t3_thread_send",
            json!({"environmentId": PEER, "threadId": "nope", "message": "hi"}),
        )
        .await;
    let refused = failure(&body);
    assert_eq!(refused["code"], "thread_not_found");
    assert_eq!(refused["message"], "Thread nope was not found.");
}

#[tokio::test]
async fn with_links_off_no_tool_can_act_on_another_machine() {
    let (h, peer) = start(
        FakePeer {
            off: true,
            ..Default::default()
        },
        true,
    )
    .await;
    let token = h.token();
    let session = h.initialize(&token).await;
    let body = h
        .call(
            &token,
            &session,
            "t3_project_list",
            json!({"environmentId": PEER}),
        )
        .await;
    let refused = failure(&body);
    assert_eq!(refused["code"], "capability_denied");
    assert!(
        refused["message"]
            .as_str()
            .unwrap()
            .starts_with("Linked environments is off on this machine")
    );
    assert!(peer.calls().is_empty());
    // And the link tools are not offered.
    let listed = h.rpc(&token, &session, "tools/list", json!({})).await;
    let listed: Value = listed.json().await.unwrap();
    let names: Vec<&str> = listed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert!(!names.contains(&"t3_environment_links"), "{names:?}");
}

#[tokio::test]
async fn the_link_tools_list_link_and_unlink() {
    let (h, _peer) = start(FakePeer::default(), true).await;
    let token = h.token();
    let session = h.initialize(&token).await;
    let listed: Value = h
        .rpc(&token, &session, "tools/list", json!({}))
        .await
        .json()
        .await
        .unwrap();
    let names: Vec<&str> = listed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    for tool in [
        "t3_environment_links",
        "t3_environment_link",
        "t3_environment_unlink",
    ] {
        assert!(names.contains(&tool), "{tool} in {names:?}");
    }
    let links = h
        .call(&token, &session, "t3_environment_links", json!({}))
        .await;
    assert_eq!(structured(&links)["links"][0]["environmentId"], PEER);

    // An agent in a full-access thread may forget a link.
    let unlinked = h
        .call(
            &token,
            &session,
            "t3_environment_unlink",
            json!({"environmentId": PEER}),
        )
        .await;
    assert_eq!(
        structured(&unlinked),
        &json!({"environmentId": PEER, "removed": true, "endedThere": true})
    );
    // `environmentId` names the machine, so it is not routing: nothing was forwarded or run here.
    assert!(h.api.calls().is_empty());

    // A machine that is already linked needs no card.
    let linked = h
        .call(
            &token,
            &session,
            "t3_environment_link",
            json!({"environmentId": PEER}),
        )
        .await;
    assert_eq!(
        structured(&linked),
        &json!({"status": "linked", "environmentId": PEER, "label": "Peer", "access": "auto"})
    );
}

#[tokio::test]
async fn a_peer_link_is_known_by_its_session_and_the_modes_it_asks_for() {
    let (h, _peer) = start(FakePeer::default(), true).await;
    let token = "a.link-auto";
    let session = h.initialize(token).await;
    let response = h
        .post(token)
        .header("mcp-session-id", &session)
        .header("mcp-protocol-version", PROTOCOL)
        .header("t3-mode-limit", "approval-required/plan")
        .header("t3-sender-thread", "env-a/thr-9/Fix%20%E2%9C%93")
        .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                      "params": {"name": "t3_project_list", "arguments": {}}}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    // Using a link renews it; the response says when it now ends.
    assert_eq!(
        response.headers()["t3-link-expires-at"],
        "2030-06-01T00:00:00.000Z"
    );
    let call = h.api.last_call();
    let client = call.caller.client.unwrap();
    assert!(client.linked);
    assert_eq!(client.access, McpClientAccess::Auto);
    // The link's own access, narrowed to the agent's modes on that machine.
    assert_eq!(
        call.caller.limits.runtime_mode,
        RuntimeMode::ApprovalRequired
    );
    assert_eq!(call.caller.limits.interaction_mode, InteractionMode::Plan);
    let sender = client.sender_thread.unwrap();
    assert_eq!(
        (
            sender.environment_id.as_str(),
            sender.thread_id.as_str(),
            sender.title.as_str()
        ),
        ("env-a", "thr-9", "Fix ✓")
    );
}

#[tokio::test]
async fn a_link_cannot_ask_for_broader_modes_than_it_was_approved_for() {
    let (h, _peer) = start(FakePeer::default(), true).await;
    let token = "a.link-auto";
    let session = h.initialize(token).await;
    let response = h
        .post(token)
        .header("mcp-session-id", &session)
        .header("mcp-protocol-version", PROTOCOL)
        .header("t3-mode-limit", "full-access/default")
        .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                      "params": {"name": "t3_project_list", "arguments": {}}}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(
        h.api.last_call().caller.limits.runtime_mode,
        RuntimeMode::Auto
    );
}

#[tokio::test]
async fn links_are_refused_while_linked_environments_is_off() {
    let (h, _peer) = start(FakePeer::default(), false).await;
    let response = h
        .post("a.link-auto")
        .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "protocolVersion": PROTOCOL, "capabilities": {}, "clientInfo": {"name": "t", "version": "1"}}}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 403);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["error"], "linked_environments_off");
}

#[tokio::test]
async fn a_fenced_link_changes_only_what_it_started_and_never_the_environment() {
    let (h, peer) = start(FakePeer::default(), true).await;
    let token = "a.link-auto";
    let session = h.initialize(token).await;

    // It starts a thread: stamped with the link, which it may then change.
    let launched = h
        .call(
            token,
            &session,
            "t3_thread_launch",
            json!({"title": "From laptop", "projectId": "proj-1"}),
        )
        .await;
    let thread = structured(&launched)["threadId"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        h.api.link_origin(&thread),
        Some(LinkOrigin {
            session_id: "session-auto".into(),
            label: "T3 Code · laptop".into(),
            access: Some("auto".into()),
        })
    );
    h.api.add_thread(FakeThread {
        id: thread.as_str().into(),
        project_id: "proj-1".into(),
        title: "From laptop".into(),
        modes: Modes {
            runtime_mode: RuntimeMode::Auto,
            interaction_mode: InteractionMode::Default,
        },
    });
    let sent = h
        .call(
            token,
            &session,
            "t3_thread_send",
            json!({"threadId": thread, "message": "go"}),
        )
        .await;
    assert_eq!(structured(&sent)["delivery"], "started");

    // The user's own thread is out of reach, even one within the link's modes.
    h.api.add_thread(FakeThread {
        id: "thr-own".into(),
        project_id: "proj-1".into(),
        title: "Mine".into(),
        modes: Modes {
            runtime_mode: RuntimeMode::ApprovalRequired,
            interaction_mode: InteractionMode::Default,
        },
    });
    let denied = failure(
        &h.call(
            token,
            &session,
            "t3_thread_send",
            json!({"threadId": "thr-own", "message": "hi"}),
        )
        .await,
    );
    assert_eq!(denied["code"], "capability_denied");
    assert_eq!(
        denied["message"],
        "This work was started from T3 Code · laptop through a linked environment, so it may change only threads that link started. A link paired with full access is not limited this way."
    );

    // Neither the environment nor this environment's links.
    let unlink = failure(
        &h.call(
            token,
            &session,
            "t3_environment_unlink",
            json!({"environmentId": PEER}),
        )
        .await,
    );
    assert_eq!(
        unlink["message"],
        "This work was started from T3 Code · laptop through a linked environment, so it cannot change projects or environment settings. A link paired with full access is not limited this way."
    );
    for call in [
        ("t3_environment_links", json!({})),
        ("t3_project_list", json!({"environmentId": PEER})),
    ] {
        let denied = failure(&h.call(token, &session, call.0, call.1).await);
        assert_eq!(
            denied["message"],
            "This work was started from T3 Code · laptop through a linked environment, so it cannot use this environment's links. A link paired with full access is not limited this way."
        );
    }
    assert!(peer.calls().is_empty(), "links never chain");
    // Reads are not fenced.
    let read = h.call(token, &session, "t3_project_list", json!({})).await;
    assert_eq!(read["result"]["isError"], false);
}

#[tokio::test]
async fn a_read_only_link_changes_nothing() {
    let (h, _peer) = start(FakePeer::default(), true).await;
    let token = "a.link-read-only";
    let session = h.initialize(token).await;
    for (tool, args) in [
        ("t3_thread_launch", json!({"title": "x", "projectId": "p"})),
        (
            "t3_thread_send",
            json!({"threadId": "thr-1", "message": "hi"}),
        ),
        ("t3_environment_unlink", json!({"environmentId": PEER})),
    ] {
        let denied = failure(&h.call(token, &session, tool, args).await);
        assert_eq!(denied["code"], "capability_denied", "{tool}");
        assert_eq!(
            denied["message"],
            "This tool changes the environment, and this MCP client was approved for read-only access."
        );
    }
    let read = h.call(token, &session, "t3_project_list", json!({})).await;
    assert_eq!(read["result"]["isError"], false);
}

#[tokio::test]
async fn a_full_access_link_is_not_fenced() {
    let (h, _peer) = start(FakePeer::default(), true).await;
    let token = "a.link-full-access";
    let session = h.initialize(token).await;
    // It may change the user's own thread and this environment's links.
    let sent = h
        .call(
            token,
            &session,
            "t3_thread_send",
            json!({"threadId": "thr-1", "message": "hi"}),
        )
        .await;
    assert_eq!(structured(&sent)["delivery"], "started");
    let links = h
        .call(token, &session, "t3_environment_links", json!({}))
        .await;
    assert_eq!(structured(&links)["links"][0]["environmentId"], PEER);
    let unlinked = h
        .call(
            token,
            &session,
            "t3_environment_unlink",
            json!({"environmentId": PEER}),
        )
        .await;
    assert_eq!(structured(&unlinked)["removed"], true);
}

#[tokio::test]
async fn a_thread_a_fenced_link_started_is_fenced_too() {
    let (h, peer) = start(FakePeer::default(), true).await;
    // An agent running in a thread the link started.
    let token = h
        .tokens
        .issue(
            grant("thr-1", "proj-1", RuntimeMode::Auto).with_link_origin(LinkOrigin {
                session_id: "session-auto".into(),
                label: "T3 Code · laptop".into(),
                access: Some("auto".into()),
            }),
        )
        .token;
    let session = h.initialize(&token).await;
    let denied = failure(
        &h.call(
            &token,
            &session,
            "t3_project_list",
            json!({"environmentId": PEER}),
        )
        .await,
    );
    assert!(
        denied["message"]
            .as_str()
            .unwrap()
            .ends_with("so it cannot use this environment's links. A link paired with full access is not limited this way.")
    );
    assert!(peer.calls().is_empty());
}

#[tokio::test]
async fn forwarding_does_not_widen_what_the_credential_may_do_here() {
    let (h, peer) = start(FakePeer::default(), true).await;
    let mut restricted = grant("thr-1", "proj-1", RuntimeMode::FullAccess);
    restricted.capabilities.remove(&Capability::Worktree);
    let token = h.tokens.issue(restricted).token;
    let session = h.initialize(&token).await;
    let denied = failure(
        &h.call(
            &token,
            &session,
            "t3_worktree_list",
            json!({"environmentId": PEER}),
        )
        .await,
    );
    assert_eq!(denied["code"], "capability_denied");
    assert!(peer.calls().is_empty());
}

#[tokio::test]
async fn asking_for_a_link_needs_a_full_access_caller() {
    let (h, _peer) = start(FakePeer::default(), true).await;
    let token = h
        .tokens
        .issue(grant("thr-1", "proj-1", RuntimeMode::Auto))
        .token;
    let session = h.initialize(&token).await;
    let denied = failure(
        &h.call(
            &token,
            &session,
            "t3_environment_link",
            json!({"hint": "vps"}),
        )
        .await,
    );
    assert_eq!(denied["code"], "capability_denied");
    assert!(
        denied["message"]
            .as_str()
            .unwrap()
            .starts_with("Changing projects or environment settings needs")
    );
}
