//! Two real servers: A links to B with a link code, then A's agent works on B through
//! `environmentId` — forwarded with the agent's modes, fenced by the link's access.

mod support;

use std::time::Duration;

use kiln_protocol::auth::AuthScope;
use kiln_protocol::peer::McpClientAccess;
use serde_json::{Value, json};
use support::Rpc;
use support::fake_provider::*;
use support::peers::*;

#[tokio::test]
async fn an_agent_in_a_links_environment_works_on_the_other_within_the_links_access() {
    let mut a = Env::start("project-a").await;
    let mut b = Env::start("project-b").await;
    let mut agent = a.agent("project-a", "full-access").await;

    // Before linking, nothing is listed and the other machine is unknown.
    let links = agent.tool("t3_environment_links", json!({})).await.unwrap();
    assert_eq!(links["links"], json!([]));
    let b_id = b.harness.base.clone();
    let unknown = agent
        .tool("t3_project_list", json!({"environmentId": "nope"}))
        .await
        .unwrap_err();
    assert_eq!(unknown["code"], "invalid_request");
    assert_eq!(
        unknown["message"],
        "This environment is not linked to nope. t3_environment_links lists the linked ones."
    );

    // Linking: A signs in to B with a link code. The result is the stored link.
    let linked = link(&mut a, &b, McpClientAccess::Auto).await;
    let b_env = linked["environmentId"].as_str().unwrap().to_owned();
    assert_eq!(linked["access"], "auto");
    assert_eq!(linked["urls"], json!([b_id]));
    let link_names = a.rpc.ok("peerLinks.names", json!({})).await;
    assert_eq!(link_names["links"][0]["environmentId"], b_env);

    let links = agent.tool("t3_environment_links", json!({})).await.unwrap();
    assert_eq!(links["links"][0]["environmentId"], b_env);
    assert_eq!(links["links"][0]["status"], "reachable");
    assert_eq!(links["links"][0]["access"], "auto");
    assert_eq!(links["links"][0]["lastError"], Value::Null);

    // A read, forwarded.
    let projects = agent
        .tool("t3_project_list", json!({"environmentId": b_env}))
        .await
        .unwrap();
    assert_eq!(projects["projects"][0]["id"], "project-b");

    // A launch, forwarded: B runs it at the link's access, though the agent here is full-access,
    // and stamps it with the link.
    b.fake.script(|ctx| reply(ctx, "remote reply"));
    let launched = agent
        .tool(
            "t3_thread_launch",
            json!({"environmentId": b_env, "projectId": "project-b", "title": "Remote",
                   "message": "do it", "clientRequestId": "k1"}),
        )
        .await
        .unwrap();
    let remote = launched["threadId"].as_str().unwrap().to_owned();
    let thread = b.thread(&remote).await;
    assert_eq!(
        thread["runtimeMode"], "auto",
        "the link's access caps the agent's"
    );
    assert_eq!(thread["creationSource"], "mcp");
    assert_eq!(thread["linkOrigin"]["access"], "auto");
    assert!(
        thread["linkOrigin"]["label"]
            .as_str()
            .unwrap()
            .starts_with("T3 Code · "),
        "{thread}"
    );
    // The retry key travels namespaced, so the same call is the same launch.
    let again = agent
        .tool(
            "t3_thread_launch",
            json!({"environmentId": b_env, "projectId": "project-b", "title": "Remote",
                   "message": "do it", "clientRequestId": "k1"}),
        )
        .await
        .unwrap();
    assert_eq!(again["threadId"], remote);

    let waited = agent
        .tool(
            "t3_thread_wait",
            json!({"environmentId": b_env, "threadId": remote, "timeoutMs": 10000}),
        )
        .await
        .unwrap();
    assert_eq!(waited["status"], "completed");
    // It may keep working on what it started.
    b.fake.script(|ctx| reply(ctx, "again"));
    let sent = agent
        .tool(
            "t3_thread_send",
            json!({"environmentId": b_env, "threadId": remote, "message": "more"}),
        )
        .await
        .unwrap();
    assert_eq!(sent["delivery"], "started");

    // The agent's own modes narrow the call: an approval-required agent launches there at
    // approval-required, below the link's auto.
    let mut careful = a.agent("project-a", "approval-required").await;
    b.fake.script(|ctx| reply(ctx, "careful"));
    let launched = careful
        .tool(
            "t3_thread_launch",
            json!({"environmentId": b_env, "projectId": "project-b", "title": "Careful", "message": "x"}),
        )
        .await
        .unwrap();
    let thread = b.thread(launched["threadId"].as_str().unwrap()).await;
    assert_eq!(thread["runtimeMode"], "approval-required");

    // It cannot ask for more than the link allows.
    let refused = agent
        .tool(
            "t3_thread_launch",
            json!({"environmentId": b_env, "projectId": "project-b", "title": "Too much",
                   "runtimeMode": "full-access"}),
        )
        .await
        .unwrap_err();
    assert_eq!(refused["code"], "runtime_mode_escalation_denied");

    // The link is fenced: the user's own thread on B is out of reach.
    b.rpc
        .ok(
            "orchestration.dispatchCommand",
            json!({"type": "thread.create", "createdBy": "user", "creationSource": "mobile",
                   "commandId": "own", "threadId": "own-thread", "projectId": "project-b", "title": "Mine",
                   "modelSelection": {"instanceId": "claudeAgent", "model": "fake-model"},
                   "runtimeMode": "approval-required", "interactionMode": "default",
                   "branch": null, "worktreePath": null}),
        )
        .await;
    let fenced = agent
        .tool(
            "t3_thread_send",
            json!({"environmentId": b_env, "threadId": "own-thread", "message": "hi"}),
        )
        .await
        .unwrap_err();
    assert_eq!(fenced["code"], "capability_denied");
    assert!(
        fenced["message"]
            .as_str()
            .unwrap()
            .contains("it may change only threads that link started."),
        "{fenced}"
    );

    // Unlinking forgets it here and ends its session there.
    let token_file = std::fs::read_dir(a.harness.home.path().join("secrets"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let token = std::fs::read_to_string(&token_file).unwrap();
    let b_mcp = |token: String| {
        let url = b.harness.url("/mcp");
        async move {
            reqwest::Client::new()
                .post(url)
                .bearer_auth(token)
                .header("content-type", "application/json")
                .header("accept", "application/json, text/event-stream")
                .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
                    "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "t", "version": "1"}}}))
                .send()
                .await
                .unwrap()
                .status()
                .as_u16()
        }
    };
    assert_eq!(b_mcp(token.clone()).await, 200);
    let unlinked = agent
        .tool("t3_environment_unlink", json!({"environmentId": b_env}))
        .await
        .unwrap();
    assert_eq!(
        unlinked,
        json!({"environmentId": b_env, "removed": true, "endedThere": true})
    );
    assert_eq!(b_mcp(token).await, 401, "the session ended there");
    assert!(!token_file.exists(), "and its token is gone here");
    let after = agent
        .tool("t3_project_list", json!({"environmentId": b_env}))
        .await
        .unwrap_err();
    assert_eq!(after["code"], "invalid_request");
    let again = agent
        .tool("t3_environment_unlink", json!({"environmentId": b_env}))
        .await
        .unwrap();
    assert_eq!(again["removed"], false);
}

#[tokio::test]
async fn a_full_access_link_is_not_fenced() {
    let mut a = Env::start("project-a").await;
    let mut b = Env::start("project-b").await;
    let mut agent = a.agent("project-a", "full-access").await;
    let linked = link(&mut a, &b, McpClientAccess::FullAccess).await;
    let b_env = linked["environmentId"].as_str().unwrap().to_owned();
    b.rpc
        .ok(
            "orchestration.dispatchCommand",
            json!({"type": "thread.create", "createdBy": "user", "creationSource": "mobile",
                   "commandId": "own", "threadId": "own-thread", "projectId": "project-b", "title": "Mine",
                   "modelSelection": {"instanceId": "claudeAgent", "model": "fake-model"},
                   "runtimeMode": "full-access", "interactionMode": "default",
                   "branch": null, "worktreePath": null}),
        )
        .await;
    b.fake.script(|ctx| reply(ctx, "hello"));
    let sent = agent
        .tool(
            "t3_thread_send",
            json!({"environmentId": b_env, "threadId": "own-thread", "message": "hi"}),
        )
        .await
        .unwrap();
    assert_eq!(sent["delivery"], "started");
}

#[tokio::test]
async fn a_read_only_link_reads_and_changes_nothing() {
    let mut a = Env::start("project-a").await;
    let b = Env::start("project-b").await;
    let mut agent = a.agent("project-a", "full-access").await;
    let linked = link(&mut a, &b, McpClientAccess::ReadOnly).await;
    let b_env = linked["environmentId"].as_str().unwrap().to_owned();
    let projects = agent
        .tool("t3_project_list", json!({"environmentId": b_env}))
        .await
        .unwrap();
    assert_eq!(projects["projects"][0]["id"], "project-b");
    let refused = agent
        .tool(
            "t3_thread_launch",
            json!({"environmentId": b_env, "projectId": "project-b", "title": "x"}),
        )
        .await
        .unwrap_err();
    assert_eq!(refused["code"], "capability_denied");
    assert_eq!(
        refused["message"],
        "This tool changes the environment, and this MCP client was approved for read-only access."
    );
}

#[tokio::test]
async fn linking_fails_in_words_the_user_can_act_on() {
    let mut a = Env::start("project-a").await;
    let b = Env::start("project-b").await;
    let bad = a
        .rpc
        .call(
            "peerLinks.link",
            json!({"url": b.harness.base, "pairingCode": "NOPE", "access": "auto"}),
        )
        .await
        .unwrap_err();
    let error = &bad["cause"][0]["error"];
    assert_eq!(error["_tag"], "PeerLinkError");
    assert_eq!(error["reason"], "pairing_rejected");
    assert_eq!(
        error["message"],
        "That pairing code is unknown, expired, or already used."
    );

    // This environment cannot link to itself.
    let own = a
        .rpc
        .call(
            "peerLinks.link",
            json!({"url": a.harness.base, "pairingCode": a.link_code(McpClientAccess::Auto), "access": "auto"}),
        )
        .await
        .unwrap_err();
    assert_eq!(own["cause"][0]["error"]["reason"], "self");
    assert_eq!(
        own["cause"][0]["error"]["message"],
        "That address is this environment."
    );

    // Nothing answers there.
    let nowhere = a
        .rpc
        .call(
            "peerLinks.link",
            json!({"url": "http://127.0.0.1:9", "pairingCode": "X", "access": "auto"}),
        )
        .await
        .unwrap_err();
    assert_eq!(nowhere["cause"][0]["error"]["reason"], "unreachable");

    // Plain http to another machine would expose the code.
    let plain = a
        .rpc
        .call(
            "peerLinks.link",
            json!({"url": "http://192.168.1.50:3774", "pairingCode": "X", "access": "auto"}),
        )
        .await
        .unwrap_err();
    assert!(
        plain["cause"][0]["error"]["message"]
            .as_str()
            .unwrap()
            .contains("is plain http")
    );
    assert_eq!(
        a.rpc.ok("peerLinks.list", json!({})).await["links"],
        json!([])
    );
}

#[tokio::test]
async fn links_list_with_their_status_and_link_codes_are_single_use() {
    let mut a = Env::start("project-a").await;
    let b = Env::start("project-b").await;
    let linked = link(&mut a, &b, McpClientAccess::Auto).await;
    let listed = a.rpc.ok("peerLinks.list", json!({})).await;
    assert_eq!(listed["links"][0]["status"], "reachable");
    assert_eq!(listed["links"][0]["environmentId"], linked["environmentId"]);

    // A link code is single-use.
    let code = b.link_code(McpClientAccess::Auto);
    let first = a
        .rpc
        .call(
            "peerLinks.link",
            json!({"url": b.harness.base, "pairingCode": code, "access": "auto"}),
        )
        .await;
    assert!(first.is_ok());
    let second = a
        .rpc
        .call(
            "peerLinks.link",
            json!({"url": b.harness.base, "pairingCode": code, "access": "auto"}),
        )
        .await
        .unwrap_err();
    assert_eq!(second["cause"][0]["error"]["reason"], "pairing_rejected");

    // Links are managed with `access:write`; names only need thread read access.
    let removed = a
        .rpc
        .ok(
            "peerLinks.unlink",
            json!({"environmentId": linked["environmentId"]}),
        )
        .await;
    assert_eq!(removed, json!({"removed": true, "endedThere": true}));
}

#[tokio::test]
async fn a_link_reads_our_threads_read_only_through_the_link_routes() {
    let mut a = Env::start("project-a").await;
    let mut b = Env::start("project-b").await;
    let mut agent = a.agent("project-a", "full-access").await;
    let linked = link(&mut a, &b, McpClientAccess::ReadOnly).await;
    let b_env = linked["environmentId"].as_str().unwrap().to_owned();
    let token = std::fs::read_to_string(
        std::fs::read_dir(a.harness.home.path().join("secrets"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path(),
    )
    .unwrap();

    // A thread on B, which even a read-only link may read.
    b.fake.script(|ctx| reply(ctx, "b reply"));
    let launched = b
        .rpc
        .ok(
            "orchestration.launchThread",
            json!({"commandId": "bl", "projectId": "project-b", "title": "B thread",
                   "modelSelection": {"instanceId": "claudeAgent", "model": "fake-model"},
                   "runtimeMode": "full-access", "interactionMode": "default",
                   "workspaceStrategy": {"type": "root"},
                   "initialMessage": {"text": "hello b", "attachments": []}}),
        )
        .await;
    let thread = launched["threadId"].as_str().unwrap().to_owned();
    agent
        .tool(
            "t3_thread_wait",
            json!({"environmentId": b_env, "threadId": thread, "timeoutMs": 10000}),
        )
        .await
        .unwrap();

    let http = reqwest::Client::new();
    let get = |path: String, token: Option<String>| {
        let url = b.harness.url(&path);
        let http = http.clone();
        async move {
            let mut request = http.get(url);
            if let Some(token) = token {
                request = request.bearer_auth(token);
            }
            request.send().await.unwrap()
        }
    };

    // The stream: server-sent events carrying the thread's items, snapshot first.
    let mut stream = get(
        format!("/api/links/thread/stream?thread={thread}"),
        Some(token.clone()),
    )
    .await;
    assert_eq!(stream.status(), 200);
    assert!(
        stream.headers()["content-type"]
            .to_str()
            .unwrap()
            .starts_with("text/event-stream")
    );
    assert!(stream.headers().contains_key("t3-link-expires-at"));
    let mut seen = String::new();
    while !seen.contains("\n\n") {
        let chunk = tokio::time::timeout(Duration::from_secs(5), stream.chunk())
            .await
            .expect("the snapshot arrives")
            .unwrap()
            .expect("the stream is open");
        seen.push_str(&String::from_utf8_lossy(&chunk));
    }
    let first: Value = serde_json::from_str(
        seen.lines()
            .find_map(|l| l.strip_prefix("data:"))
            .unwrap()
            .trim(),
    )
    .unwrap();
    assert_eq!(first["kind"], "snapshot", "{first}");
    assert_eq!(first["projection"]["thread"]["title"], "B thread");
    // What the relay passes on is a thread stream item a client reduces as any thread's.
    let decoded: kiln_protocol::orchestration::ThreadStreamItem =
        serde_json::from_value(first.clone()).expect("a relayed snapshot decodes");
    assert!(matches!(
        decoded,
        kiln_protocol::orchestration::ThreadStreamItem::Snapshot(_)
    ));
    drop(stream);

    // History: threads here are sent whole, so a stray cursor reads an empty last page.
    let history = get(
        format!("/api/links/thread/history?thread={thread}&cursor=older"),
        Some(token.clone()),
    )
    .await;
    assert_eq!(history.status(), 200);
    let page: Value = history.json().await.unwrap();
    assert_eq!(page["items"], json!([]));
    assert_eq!(page["nextCursor"], Value::Null);
    assert_eq!(page["hasMoreHistory"], false);
    assert!(page["snapshotSequence"].is_u64(), "{page}");
    let missing = get(
        "/api/links/thread/history?thread=nope&cursor=older".into(),
        Some(token.clone()),
    )
    .await;
    assert_eq!(missing.status(), 404);

    // Refusals, with upstream's bodies.
    let refusal = |response: reqwest::Response| async move {
        (response.status().as_u16(), response.text().await.unwrap())
    };
    assert_eq!(
        refusal(get(format!("/api/links/thread/stream?thread={thread}"), None).await).await,
        (401, r#"{"error":"unauthorized"}"#.into())
    );
    assert_eq!(
        refusal(get("/api/links/thread/stream".into(), Some(token.clone())).await).await,
        (400, r#"{"error":"invalid_request"}"#.into())
    );
    assert_eq!(
        refusal(
            get(
                "/api/links/thread/stream?thread=nope".into(),
                Some(token.clone())
            )
            .await
        )
        .await,
        (404, r#"{"error":"thread_not_found"}"#.into())
    );
    let with_origin = http
        .get(
            b.harness
                .url(&format!("/api/links/thread/stream?thread={thread}")),
        )
        .bearer_auth(&token)
        .header("origin", "http://evil.example")
        .send()
        .await
        .unwrap();
    assert_eq!(
        refusal(with_origin).await,
        (403, r#"{"error":"origin_not_allowed"}"#.into())
    );
    // Only a link's session reads here: an ordinary OAuth client does not.
    let code = b.harness.pair(None);
    let client = reqwest::Client::new();
    let registered: Value = client
        .post(b.harness.url("/oauth/mcp/register"))
        .json(&json!({"redirect_uris": ["http://127.0.0.1/cb"]}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let verifier = "v".repeat(43);
    let challenge = {
        use base64::Engine;
        use sha2::{Digest, Sha256};
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
    };
    let resource = format!("{}/mcp", b.harness.base);
    let decided: Value = client
        .post(b.harness.url("/oauth/mcp/decision"))
        .json(
            &json!({"authorization": {"response_type": "code", "client_id": registered["client_id"],
            "redirect_uri": "http://127.0.0.1/cb", "code_challenge": challenge,
            "code_challenge_method": "S256", "resource": resource},
            "decision": {"_tag": "pairing-code", "access": "read-only", "code": code}}),
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let redirect = url::Url::parse(decided["redirectTo"].as_str().unwrap()).unwrap();
    let auth_code = redirect
        .query_pairs()
        .find(|(k, _)| k == "code")
        .unwrap()
        .1
        .into_owned();
    let issued: Value = client
        .post(b.harness.url("/oauth/mcp/token"))
        .form(&[
            ("grant_type", "authorization_code"),
            ("code", &auth_code),
            ("redirect_uri", "http://127.0.0.1/cb"),
            ("client_id", registered["client_id"].as_str().unwrap()),
            ("code_verifier", &verifier),
            ("resource", &resource),
        ])
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        refusal(
            get(
                format!("/api/links/thread/stream?thread={thread}"),
                Some(issued["access_token"].as_str().unwrap().to_owned())
            )
            .await
        )
        .await,
        (403, r#"{"error":"not_a_link_session"}"#.into())
    );
}

/// What a real T3 decodes of our answers: they must fit upstream's `outputSchema`, or a linked
/// T3 refuses them ("answer did not match this version").
#[tokio::test]
async fn what_we_answer_a_linked_environment_fits_the_tools_output_schemas() {
    let definitions: Vec<Value> =
        serde_json::from_str(include_str!("../../kiln-mcp/src/definitions.json")).unwrap();
    let mut env = Env::start("project-b").await;
    let mut agent = env.agent("project-b", "full-access").await;
    let tools = [
        ("t3_project_list", json!({})),
        ("t3_project_read", json!({"projectId": "project-b"})),
        ("t3_thread_list", json!({})),
        ("t3_environment_read", json!({})),
        ("t3_environment_links", json!({})),
        ("orchestrator_capabilities", json!({})),
    ];
    for (tool, arguments) in tools {
        let result = agent.tool(tool, arguments).await.unwrap();
        let schema =
            definitions.iter().find(|d| d["name"] == tool).unwrap()["outputSchema"].clone();
        let validator = jsonschema::validator_for(&schema).unwrap();
        let errors: Vec<String> = validator
            .iter_errors(&result)
            .map(|e| format!("{e} at {}", e.instance_path()))
            .collect();
        assert!(errors.is_empty(), "{tool}: {errors:?}\n{result}");
    }
}

#[tokio::test]
async fn a_client_of_ours_watches_a_linked_environments_thread_through_the_relay() {
    let mut a = Env::start("project-a").await;
    let mut b = Env::start("project-b").await;
    let linked = link(&mut a, &b, McpClientAccess::ReadOnly).await;
    let b_env = linked["environmentId"].as_str().unwrap().to_owned();
    b.fake.script(|ctx| reply(ctx, "b reply"));
    let launched = b
        .rpc
        .ok(
            "orchestration.launchThread",
            json!({"commandId": "bl", "projectId": "project-b", "title": "B thread",
                   "modelSelection": {"instanceId": "claudeAgent", "model": "fake-model"},
                   "runtimeMode": "full-access", "interactionMode": "default",
                   "workspaceStrategy": {"type": "root"},
                   "initialMessage": {"text": "hello b", "attachments": []}}),
        )
        .await;
    let thread = launched["threadId"].as_str().unwrap().to_owned();

    // The stream: B's own thread subscription, relayed. Snapshot first.
    let stream = a
        .rpc
        .subscribe(
            "peerLinks.subscribeThread",
            json!({"environmentId": b_env, "threadId": thread}),
        )
        .await;
    let first = a.rpc.next(stream).await;
    assert_eq!(first["kind"], "snapshot");
    assert_eq!(first["projection"]["thread"]["title"], "B thread");

    // One item in full.
    let item_id = first["projection"]["turnItems"][0]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let item = a
        .rpc
        .ok(
            "peerLinks.threadItem",
            json!({"environmentId": b_env, "threadId": thread, "itemId": item_id}),
        )
        .await;
    assert_eq!(item["item"]["id"], item_id.as_str());

    // Failures say what is wrong and with which machine.
    let gone = a
        .rpc
        .call(
            "peerLinks.threadItem",
            json!({"environmentId": b_env, "threadId": "nope", "itemId": "x"}),
        )
        .await
        .unwrap_err();
    let error = &gone["cause"][0]["error"];
    assert_eq!(error["_tag"], "PeerLinkThreadReadError");
    assert_eq!(error["reason"], "thread_not_found");
    assert_eq!(
        error["message"],
        format!(
            "That thread is no longer on {}.",
            linked["label"].as_str().unwrap()
        )
    );
    let unlinked = a
        .rpc
        .call(
            "peerLinks.threadItem",
            json!({"environmentId": "nobody", "threadId": thread, "itemId": "x"}),
        )
        .await
        .unwrap_err();
    assert_eq!(unlinked["cause"][0]["error"]["reason"], "unknown_link");
}

#[tokio::test]
async fn a_full_access_link_pairs_a_client_and_links_a_third_environment() {
    let mut a = Env::start("project-a").await;
    let b = Env::start("project-b").await;
    let mut c = Env::start("project-c").await;
    let linked = link(&mut a, &b, McpClientAccess::FullAccess).await;
    let b_env = linked["environmentId"].as_str().unwrap().to_owned();

    // A client of A gets a one-time credential for B over the link, and redeems it there.
    let paired = a
        .rpc
        .ok("peerLinks.pairClient", json!({"environmentId": b_env}))
        .await;
    assert_eq!(paired["type"], "credential", "{paired}");
    assert_eq!(paired["environmentId"], b_env);
    assert_eq!(paired["urls"], json!([b.harness.base]));
    assert!(paired["expiresAt"].is_string());
    let code = paired["credential"].as_str().unwrap();
    assert!(
        !b.harness
            .exchange_raw(code)
            .await
            .status()
            .is_client_error()
    );
    assert!(
        b.harness
            .exchange_raw(code)
            .await
            .status()
            .is_client_error(),
        "single use"
    );

    // A pairing code at a chosen access links a third environment to B.
    let for_link = a
        .rpc
        .ok(
            "peerLinks.pairLink",
            json!({"environmentId": b_env, "access": "read-only"}),
        )
        .await;
    assert_eq!(for_link["type"], "credential", "{for_link}");
    let third = c
        .rpc
        .ok(
            "peerLinks.link",
            json!({"url": b.harness.base, "pairingCode": for_link["credential"], "access": "read-only"}),
        )
        .await;
    assert_eq!(third["access"], "read-only");

    // Below full access, B would hand out more than the link holds: nothing is asked.
    let mut a2 = Env::start("project-a2").await;
    let low = link(&mut a2, &b, McpClientAccess::Auto).await["environmentId"]
        .as_str()
        .unwrap()
        .to_owned();
    let refused = a2
        .rpc
        .ok("peerLinks.pairClient", json!({"environmentId": low}))
        .await;
    assert_eq!(refused["type"], "unsupported");
    assert_eq!(refused["reason"], "link_access");

    // An unknown link is an error of the RPC.
    let unknown = a
        .rpc
        .call("peerLinks.pairClient", json!({"environmentId": "nope"}))
        .await
        .unwrap_err();
    assert_eq!(
        unknown["cause"][0]["error"]["reason"], "unknown_link",
        "{unknown}"
    );
}

#[tokio::test]
async fn pair_link_hands_out_only_the_access_the_caller_holds() {
    let mut a = Env::start("project-a").await;
    let b = Env::start("project-b").await;
    let linked = link(&mut a, &b, McpClientAccess::FullAccess).await;
    let b_env = linked["environmentId"].as_str().unwrap().to_owned();

    // A session that manages access and operates threads, but cannot write settings.
    let code = a.harness.pair(Some(vec![
        AuthScope::AccessWrite,
        AuthScope::OrchestrationRead,
        AuthScope::OrchestrationOperate,
        AuthScope::SourceControlWrite,
    ]));
    let token = a.harness.exchange(&code).await;
    let ticket = a.harness.ticket(&token).await;
    let mut limited = Rpc::new(a.harness.connect(&ticket, "").await);

    // Full access includes settings:write, which this session lacks.
    let denied = limited
        .call(
            "peerLinks.pairLink",
            json!({"environmentId": b_env, "access": "full-access"}),
        )
        .await
        .unwrap_err();
    let error = &denied["cause"][0]["error"];
    assert_eq!(error["_tag"], "EnvironmentAuthorizationError", "{denied}");
    assert_eq!(error["requiredPermission"], "settings:write", "{denied}");
    assert_eq!(
        error["message"],
        "The authenticated token is missing required scope: settings:write."
    );

    // An access level within what it holds is handed out.
    let granted = limited
        .ok(
            "peerLinks.pairLink",
            json!({"environmentId": b_env, "access": "auto"}),
        )
        .await;
    assert_eq!(granted["type"], "credential", "{granted}");
}

#[tokio::test]
async fn a_message_to_a_terminal_thread_there_is_refused_in_its_words_and_sent_once() {
    let mut a = Env::start("project-a").await;
    let mut b = Env::start("project-b").await;
    let mut agent = a.agent("project-a", "full-access").await;
    let linked = link(&mut a, &b, McpClientAccess::FullAccess).await;
    let b_env = linked["environmentId"].as_str().unwrap().to_owned();
    let terminal = b
        .rpc
        .ok(
            "kiln.terminalThreads.launch",
            json!({"commandId": "own", "projectId": "project-b", "title": "Mine",
                   "modelSelection": {"instanceId": "claudeAgent", "model": "fake-model"},
                   "runtimeMode": "full-access", "interactionMode": "default",
                   "workspaceStrategy": {"type": "root"}}),
        )
        .await["threadId"]
        .clone();
    for mode in ["auto", "queue", "steer"] {
        let refused = agent
            .tool(
                "t3_thread_send",
                json!({"environmentId": b_env, "threadId": terminal, "message": "hi",
                       "mode": mode}),
            )
            .await
            .unwrap_err();
        assert_eq!(refused["code"], "orchestration_error");
        assert_eq!(
            refused["message"],
            "This thread runs in the terminal. Open its terminal to reply."
        );
    }
    // The link itself is fine, and nothing waits there to be sent later.
    let links = agent.tool("t3_environment_links", json!({})).await.unwrap();
    assert_eq!(links["links"][0]["lastError"], Value::Null);
    let there = b.projection(terminal.as_str().unwrap()).await;
    assert_eq!(
        (&there["messages"], &there["runs"]),
        (&json!([]), &json!([]))
    );
}
