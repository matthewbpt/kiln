//! `t3_pending_request` against a real server: a thread's pending questions listed, read and
//! answered by the agent running in it, through the same command the desktop app sends.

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
        if response.get("error").is_some() {
            return Err(response["error"].clone());
        }
        let result = &response["result"];
        if result["isError"] == true {
            Err(serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap())
        } else {
            Ok(result["structuredContent"].clone())
        }
    }
}

const READ_QUESTION: &str = "The pending user-input request was not found.";

struct Scene {
    fake: FakeProvider,
    harness: Harness,
    _repo: tempfile::TempDir,
    thread: String,
    mcp: Mcp,
}

/// A thread that opens a command approval, then two questions, each held for its answer.
async fn scene() -> Scene {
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
    fake.script(|ctx| {
        let mut steps = approval_then_reply(ctx, "req-approval", "unused");
        steps.truncate(3);
        steps.extend(ask_question(ctx, "req-q1"));
        steps.extend(ask_question(ctx, "req-q2"));
        steps.push(assistant(ctx, "a1", "thanks", false));
        steps.push(terminal(ctx, kiln_providers::events::TurnStatus::Completed));
        steps
    });
    let thread = launch(&mut rpc, "Asker", "full-access", "ask").await;
    let mcp = connect(&fake, 0).await;
    let scene = Scene {
        fake,
        harness,
        _repo: repo,
        thread,
        mcp,
    };
    scene.wait_for_pending("req-q1").await;
    scene
}

async fn launch(rpc: &mut support::Rpc, title: &str, runtime: &str, text: &str) -> String {
    let launched = rpc
        .ok(
            "orchestration.launchThread",
            json!({"commandId": format!("launch-{title}"), "projectId": "project-1", "title": title,
                   "modelSelection": {"instanceId": "claudeAgent", "model": "fake-model"},
                   "runtimeMode": runtime, "interactionMode": "default",
                   "workspaceStrategy": {"type": "root"},
                   "initialMessage": {"text": text, "attachments": []}}),
        )
        .await;
    launched["threadId"].as_str().unwrap().to_owned()
}

/// An MCP client holding the credential of the `index`th provider session opened.
async fn connect(fake: &FakeProvider, index: usize) -> Mcp {
    for _ in 0..100 {
        if fake.opened().len() > index {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let config = fake.opened()[index]
        .mcp
        .clone()
        .expect("the T3 MCP server is injected");
    Mcp::connect(&config.endpoint, &config.authorization_header).await
}

impl Scene {
    async fn projection(&self) -> Value {
        let mut rpc = self.harness.rpc().await;
        rpc.ok(
            "orchestration.getThreadProjection",
            json!({"threadId": self.thread}),
        )
        .await
    }

    async fn wait_for_pending(&self, request: &str) {
        for _ in 0..200 {
            let p = self.projection().await;
            if p["runtimeRequests"].as_array().is_some_and(|rs| {
                rs.iter()
                    .any(|r| r["id"] == request && r["status"] == "pending")
            }) && p["turnItems"]
                .as_array()
                .is_some_and(|items| items.iter().any(|i| i["requestId"] == request))
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("{request} never opened");
    }
}

fn message(failure: &Value) -> &str {
    failure["message"].as_str().unwrap()
}

#[tokio::test]
async fn list_names_the_pending_questions_and_never_an_approval() {
    let mut scene = scene().await;
    let listed = scene
        .mcp
        .tool("t3_pending_request", json!({"action": "list"}))
        .await
        .expect("list");
    assert_eq!(listed, json!({"requestIds": ["req-q1"]}));
    let projection = scene.projection().await;
    assert!(
        projection["runtimeRequests"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["id"] == "req-approval" && r["status"] == "pending"),
        "the approval is pending too"
    );
}

#[tokio::test]
async fn read_returns_the_questions_with_their_previews() {
    let mut scene = scene().await;
    let read = scene
        .mcp
        .tool(
            "t3_pending_request",
            json!({"action": "read", "requestId": "req-q1"}),
        )
        .await
        .expect("read");
    assert_eq!(read["requestId"], "req-q1");
    let question = &read["questions"][0];
    assert_eq!(question["id"], "post");
    assert_eq!(question["header"], "Review");
    assert_eq!(question["question"], "Post it?");
    assert_eq!(
        question["options"],
        json!([{"label": "Post", "description": "Publish the draft", "preview": "Full proposed text"}])
    );
}

#[tokio::test]
async fn an_approval_is_not_found_to_read_and_respond_and_stays_pending() {
    let mut scene = scene().await;
    let before = scene.fake.responses().len();
    let read = scene
        .mcp
        .tool(
            "t3_pending_request",
            json!({"action": "read", "requestId": "req-approval"}),
        )
        .await
        .unwrap_err();
    assert_eq!(message(&read), READ_QUESTION);
    let respond = scene
        .mcp
        .tool(
            "t3_pending_request",
            json!({"action": "respond", "requestId": "req-approval", "answers": {"x": "y"}}),
        )
        .await
        .unwrap_err();
    assert_eq!(respond["code"], "invalid_request");
    assert_eq!(message(&respond), READ_QUESTION);
    assert_eq!(scene.fake.responses().len(), before);
    let projection = scene.projection().await;
    let approval = projection["runtimeRequests"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == "req-approval")
        .unwrap();
    assert_eq!(approval["status"], "pending");
}

#[tokio::test]
async fn respond_sends_the_answer_the_app_would_and_the_turn_continues() {
    let mut scene = scene().await;
    let sent = scene
        .mcp
        .tool(
            "t3_pending_request",
            json!({"action": "respond", "requestId": "req-q1", "answers": {"post": "Post"}}),
        )
        .await
        .expect("respond");
    assert!(sent["sequence"].as_u64().unwrap() > 0);
    scene.wait_for_pending("req-q2").await;
    let responses = scene.fake.responses();
    assert_eq!(responses.len(), 1);
    assert_eq!(responses[0].request_id, "req-q1");
    assert_eq!(responses[0].decision, None);
    assert_eq!(
        serde_json::to_value(&responses[0].answers).unwrap(),
        json!({"post": "Post"})
    );
    let projection = scene.projection().await;
    let item = projection["turnItems"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["requestId"] == "req-q1")
        .unwrap();
    assert_eq!(item["questionAnswer"]["answers"], json!({"post": "Post"}));
    assert_eq!(item["questionAnswer"]["requestId"], "req-q1");

    // Answered: no longer listed, and it cannot be answered twice.
    let listed = scene
        .mcp
        .tool("t3_pending_request", json!({"action": "list"}))
        .await
        .unwrap();
    assert_eq!(listed, json!({"requestIds": ["req-q2"]}));
    for arguments in [
        json!({"action": "read", "requestId": "req-q1"}),
        json!({"action": "respond", "requestId": "req-q1", "answers": {"post": "Post"}}),
    ] {
        let again = scene
            .mcp
            .tool("t3_pending_request", arguments)
            .await
            .unwrap_err();
        assert_eq!(
            message(&again),
            "The user-input request was already answered."
        );
    }
    assert_eq!(scene.fake.responses().len(), 1);
    let unknown = scene
        .mcp
        .tool(
            "t3_pending_request",
            json!({"action": "respond", "requestId": "nope", "answers": {"size": "large"}}),
        )
        .await
        .unwrap_err();
    assert_eq!(message(&unknown), READ_QUESTION);
    assert_eq!(scene.fake.responses().len(), 1);
}

#[tokio::test]
async fn a_native_answers_object_reaches_the_provider_as_the_bare_list() {
    let mut scene = scene().await;
    scene
        .mcp
        .tool(
            "t3_pending_request",
            json!({"action": "respond", "requestId": "req-q1",
                   "answers": {"post": {"answers": ["Post", "Other"]}}}),
        )
        .await
        .expect("respond");
    scene.wait_for_pending("req-q2").await;
    assert_eq!(
        serde_json::to_value(&scene.fake.responses()[0].answers).unwrap(),
        json!({"post": ["Post", "Other"]})
    );
    // Anything else is refused and dispatches nothing.
    let refused = scene
        .mcp
        .tool(
            "t3_pending_request",
            json!({"action": "respond", "requestId": "req-q2", "answers": {"post": 3}}),
        )
        .await
        .unwrap_err();
    assert_eq!(refused["code"], "orchestration_error");
    assert_eq!(message(&refused), "The operation could not be completed.");
    assert_eq!(scene.fake.responses().len(), 1);
}

#[tokio::test]
async fn an_unknown_thread_is_not_found() {
    let mut scene = scene().await;
    for arguments in [
        json!({"action": "list", "threadId": "nope"}),
        json!({"action": "read", "threadId": "nope", "requestId": "req-q1"}),
        json!({"action": "respond", "threadId": "nope", "requestId": "req-q1", "answers": {}}),
    ] {
        let missing = scene
            .mcp
            .tool("t3_pending_request", arguments)
            .await
            .unwrap_err();
        assert_eq!(missing["code"], "thread_not_found");
        assert_eq!(message(&missing), "The thread was not found.");
    }
}

#[tokio::test]
async fn a_caller_may_read_a_thread_above_its_limits_but_not_answer_in_it() {
    let scene = scene().await;
    // A second, lower-access thread that stays running.
    scene.fake.script(|ctx| hold_at(ctx, "never", "done"));
    let mut rpc = scene.harness.rpc().await;
    launch(&mut rpc, "Low", "auto", "wait").await;
    let mut low = connect(&scene.fake, 1).await;
    let target = scene.thread.as_str();
    let listed = low
        .tool(
            "t3_pending_request",
            json!({"action": "list", "threadId": target}),
        )
        .await
        .expect("list");
    assert_eq!(listed, json!({"requestIds": ["req-q1"]}));
    low.tool(
        "t3_pending_request",
        json!({"action": "read", "threadId": target, "requestId": "req-q1"}),
    )
    .await
    .expect("read");
    let denied = low
        .tool(
            "t3_pending_request",
            json!({"action": "respond", "threadId": target, "requestId": "req-q1",
                   "answers": {"post": "Post"}}),
        )
        .await
        .unwrap_err();
    assert_eq!(denied["code"], "runtime_mode_escalation_denied");
    assert!(scene.fake.responses().is_empty());
}
