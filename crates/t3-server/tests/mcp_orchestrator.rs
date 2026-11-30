//! An agent's MCP token, as injected into its provider session, driving the real orchestrator
//! through `/mcp`: launch a thread, read it back, send to it, wait on it, look at worktrees.

mod support;

use std::time::Duration;

use serde_json::{Value, json};
use support::fake_provider::*;
use support::{Harness, init_repo};

struct Mcp {
    http: reqwest::Client,
    endpoint: String,
    authorization: String,
    session: String,
    next: u64,
}

impl Mcp {
    async fn connect(endpoint: &str, authorization: &str) -> Mcp {
        let http = reqwest::Client::new();
        let response = http
            .post(endpoint)
            .header("authorization", authorization)
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream")
            .json(
                &json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
                "protocolVersion": "2025-06-18", "capabilities": {},
                "clientInfo": {"name": "agent", "version": "1"}}}),
            )
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let session = response.headers()["mcp-session-id"]
            .to_str()
            .unwrap()
            .to_owned();
        Mcp {
            http,
            endpoint: endpoint.to_owned(),
            authorization: authorization.to_owned(),
            session,
            next: 2,
        }
    }

    /// A tool call: the structured result, or the failure text.
    async fn tool(&mut self, name: &str, arguments: Value) -> Result<Value, Value> {
        self.next += 1;
        let response: Value = self
            .http
            .post(&self.endpoint)
            .header("authorization", &self.authorization)
            .header("mcp-session-id", &self.session)
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream")
            .json(
                &json!({"jsonrpc": "2.0", "id": self.next, "method": "tools/call",
                "params": {"name": name, "arguments": arguments}}),
            )
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let result = &response["result"];
        if result["isError"] == true {
            Err(serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap())
        } else {
            Ok(result["structuredContent"].clone())
        }
    }
}

#[tokio::test]
async fn an_agent_launches_reads_and_messages_threads_through_mcp() {
    let fake = FakeProvider::new();
    let harness = Harness::start_fake(&fake).await;
    let repo = init_repo();
    let mut rpc = harness.rpc().await;
    rpc.ok(
        "projects.mutate",
        json!({"type": "project.create", "commandId": "p", "projectId": "project-1",
               "title": "Demo", "workspaceRoot": repo.path().display().to_string()}),
    )
    .await;
    fake.script(|ctx| reply(ctx, "parent reply"));
    let launched = rpc
        .ok(
            "orchestration.launchThread",
            json!({"commandId": "l", "projectId": "project-1", "title": "Parent",
                   "modelSelection": {"instanceId": "claudeAgent", "model": "fake-model"},
                   "runtimeMode": "full-access", "interactionMode": "default",
                   "workspaceStrategy": {"type": "root"},
                   "initialMessage": {"text": "parent task", "attachments": []}}),
        )
        .await;
    let parent = launched["threadId"].as_str().unwrap().to_owned();

    // The session the orchestrator opened carries the thread's own MCP credential.
    for _ in 0..100 {
        if !fake.opened().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let opened = fake.opened();
    let config = opened[0]
        .mcp
        .clone()
        .expect("the T3 MCP server is injected");
    assert!(config.endpoint.ends_with("/mcp"), "{}", config.endpoint);
    let mut mcp = Mcp::connect(&config.endpoint, &config.authorization_header).await;

    fake.script(|ctx| reply(ctx, "child reply"));
    let child = mcp
        .tool(
            "t3_thread_launch",
            json!({"title": "Child", "message": "child task"}),
        )
        .await
        .expect("launch");
    let child_id = child["threadId"].as_str().unwrap().to_owned();
    assert_eq!(child["projectId"], "project-1");
    assert!(child["runId"].is_string());

    let waited = mcp
        .tool(
            "t3_thread_wait",
            json!({"threadId": child_id, "timeoutMs": 10000}),
        )
        .await
        .expect("wait");
    assert_eq!(waited["status"], "completed");
    assert_eq!(waited["timedOut"], false);

    let read = mcp
        .tool("t3_thread_read", json!({"threadId": child_id}))
        .await
        .expect("read");
    let texts: Vec<&str> = read["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["text"].as_str().unwrap())
        .collect();
    assert_eq!(texts, ["child task", "child reply"]);
    assert_eq!(read["thread"]["creationSource"], "mcp");
    assert_eq!(read["thread"]["createdBy"], "agent");

    let listed = mcp.tool("t3_thread_list", json!({})).await.expect("list");
    assert_eq!(listed["currentThreadId"], parent);
    assert!(listed["total"].as_u64().unwrap() >= 2);

    fake.script(|ctx| reply(ctx, "follow-up reply"));
    let sent = mcp
        .tool(
            "t3_thread_send",
            json!({"threadId": child_id, "message": "again"}),
        )
        .await
        .expect("send");
    assert_eq!(sent["delivery"], "started");
    mcp.tool(
        "t3_thread_wait",
        json!({"threadId": child_id, "timeoutMs": 10000}),
    )
    .await
    .expect("wait again");
    assert_eq!(fake.turns().last().unwrap().text, "again");

    let projects = mcp
        .tool("t3_project_list", json!({}))
        .await
        .expect("projects");
    assert_eq!(projects["projects"][0]["id"], "project-1");
    let status = mcp
        .tool("t3_worktree_status", json!({}))
        .await
        .expect("status");
    assert_eq!(status["attached"], false);
    let refs = mcp
        .tool("t3_worktree_list", json!({}))
        .await
        .expect("worktrees");
    assert_eq!(refs["isRepo"], true);
    assert_eq!(refs["refs"][0]["name"], "main");
    let caps = mcp
        .tool("orchestrator_capabilities", json!({}))
        .await
        .expect("caps");
    assert_eq!(caps["providers"][0]["providerInstanceId"], "claudeAgent");

    // Another thread's token cannot be forged: a wrong bearer is refused.
    let bad = reqwest::Client::new()
        .post(&config.endpoint)
        .header("authorization", "Bearer nope")
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}))
        .send()
        .await
        .unwrap();
    assert_eq!(bad.status(), 401);
}

async fn until(mut ready: impl AsyncFnMut() -> bool) {
    for _ in 0..200 {
        if ready().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("timed out");
}

#[tokio::test]
async fn a_delegated_task_runs_in_a_child_thread_and_wakes_the_parent_with_its_result() {
    let fake = FakeProvider::new();
    let harness = Harness::start_fake(&fake).await;
    let repo = init_repo();
    let mut rpc = harness.rpc().await;
    rpc.ok(
        "projects.mutate",
        json!({"type": "project.create", "commandId": "p", "projectId": "project-1",
               "title": "Demo", "workspaceRoot": repo.path().display().to_string()}),
    )
    .await;
    fake.script(|ctx| hold_at(ctx, "parent", "parent done"));
    let launched = rpc
        .ok(
            "orchestration.launchThread",
            json!({"commandId": "l", "projectId": "project-1", "title": "Parent",
                   "modelSelection": {"instanceId": "claudeAgent", "model": "fake-model"},
                   "runtimeMode": "full-access", "interactionMode": "default",
                   "workspaceStrategy": {"type": "root"},
                   "initialMessage": {"text": "parent task", "attachments": []}}),
        )
        .await;
    let parent = launched["threadId"].as_str().unwrap().to_owned();
    until(async || !fake.opened().is_empty()).await;
    let config = fake.opened()[0].mcp.clone().unwrap();
    let mut mcp = Mcp::connect(&config.endpoint, &config.authorization_header).await;
    until(async || {
        rpc.ok(
            "orchestration.getThreadProjection",
            json!({"threadId": parent}),
        )
        .await["runs"][0]["status"]
            == "running"
    })
    .await;

    fake.script(|ctx| reply(ctx, "child result"));
    let task = mcp
        .tool(
            "delegate_task",
            json!({"task": "do the child work", "mode": "async"}),
        )
        .await
        .expect("delegate");
    let child = task["childThreadId"].as_str().unwrap().to_owned();
    assert_eq!(
        task["status"]
            .as_str()
            .map(|s| ["starting", "running"].contains(&s)),
        Some(true)
    );

    // The child runs to completion while the parent is still busy.
    until(async || {
        rpc.ok(
            "orchestration.getThreadProjection",
            json!({"threadId": child}),
        )
        .await["runs"][0]["checkpointId"]
            .is_string()
    })
    .await;
    fake.script(|ctx| reply(ctx, "noted"));
    fake.release("parent");

    // The parent's turn ends, and the result arrives as a wake message that starts a new turn.
    until(async || {
        let projection = rpc
            .ok(
                "orchestration.getThreadProjection",
                json!({"threadId": parent}),
            )
            .await;
        projection["runs"][1]["status"] == "completed"
    })
    .await;
    let turns = fake.turns();
    let wake = turns.last().unwrap();
    assert!(wake.text.contains("child result"), "{}", wake.text);
    assert!(wake.text.contains("Delegated task"), "{}", wake.text);

    // The task reads as completed, with the child's reply as its result.
    let status = mcp
        .tool("task_status", json!({"taskId": task["taskId"]}))
        .await
        .expect("status");
    assert_eq!(status["status"], "completed");
    assert_eq!(status["summary"], "child result");
}

#[tokio::test]
async fn a_task_delegated_to_another_provider_is_recorded_under_that_providers_driver() {
    let fake = FakeProvider::new();
    let harness =
        Harness::start_fakes(&fake, &[("claudeAgent", "claudeAgent"), ("codex", "codex")]).await;
    let repo = init_repo();
    let mut rpc = harness.rpc().await;
    rpc.ok(
        "projects.mutate",
        json!({"type": "project.create", "commandId": "p", "projectId": "project-1",
               "title": "Demo", "workspaceRoot": repo.path().display().to_string()}),
    )
    .await;
    fake.script(|ctx| hold_at(ctx, "parent", "parent done"));
    let launched = rpc
        .ok(
            "orchestration.launchThread",
            json!({"commandId": "l", "projectId": "project-1", "title": "Parent",
                   "modelSelection": {"instanceId": "claudeAgent", "model": "fake-model"},
                   "runtimeMode": "full-access", "interactionMode": "default",
                   "workspaceStrategy": {"type": "root"},
                   "initialMessage": {"text": "parent task", "attachments": []}}),
        )
        .await;
    let parent = launched["threadId"].as_str().unwrap().to_owned();
    until(async || !fake.opened().is_empty()).await;
    let config = fake.opened()[0].mcp.clone().unwrap();
    let mut mcp = Mcp::connect(&config.endpoint, &config.authorization_header).await;
    until(async || {
        rpc.ok(
            "orchestration.getThreadProjection",
            json!({"threadId": parent}),
        )
        .await["runs"][0]["status"]
            == "running"
    })
    .await;
    fake.script(|ctx| reply(ctx, "child result"));
    let task = mcp
        .tool(
            "delegate_task",
            json!({"task": "work", "mode": "async", "target": {"providerInstanceId": "codex"}}),
        )
        .await
        .expect("delegate");
    let child = task["childThreadId"].as_str().unwrap().to_owned();
    let projection = rpc
        .ok(
            "orchestration.getThreadProjection",
            json!({"threadId": child}),
        )
        .await;
    assert_eq!(projection["thread"]["providerInstanceId"], "codex");
    let drivers: Vec<&Value> = projection["providerThreads"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| &t["driver"])
        .collect();
    assert!(
        !drivers.is_empty() && drivers.iter().all(|d| **d == "codex"),
        "{drivers:?}"
    );
    fake.release("parent");
}
