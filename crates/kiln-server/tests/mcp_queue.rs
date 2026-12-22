//! `t3_queue` against a real server: queued messages listed, read and changed by an agent, over
//! the same commands the desktop app sends.

mod support;

use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use support::fake_provider::*;
use support::mcp::Mcp;
use support::{Harness, init_repo};

const TOOL: &str = "t3_queue";
const NOT_FOUND: &str = "The queued message was not found.";

struct Scene {
    fake: FakeProvider,
    harness: Harness,
    _repo: tempfile::TempDir,
    thread: String,
    mcp: Mcp,
    next: u32,
}

/// A full-access thread whose first turn is running until the test releases `first`.
async fn scene() -> Scene {
    let fake = FakeProvider::new();
    let harness = Harness::start_fake(&fake).await;
    let repo = init_repo();
    harness
        .rpc()
        .await
        .ok(
            "projects.mutate",
            json!({"type": "project.create", "commandId": "p", "projectId": "project-1",
                   "title": "Demo", "workspaceRoot": repo.path().display().to_string()}),
        )
        .await;
    fake.script(|ctx| hold_at(ctx, "first", "done"));
    let thread = launch(&harness, "Busy", "full-access", "first").await;
    let mcp = connect(&fake, 0).await;
    let scene = Scene {
        fake,
        harness,
        _repo: repo,
        thread,
        mcp,
        next: 0,
    };
    scene
        .wait(|p| p["providerTurns"][0]["status"] == "running")
        .await;
    scene
}

async fn launch(harness: &Harness, title: &str, runtime: &str, text: &str) -> String {
    let launched = harness
        .rpc()
        .await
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
        self.harness
            .rpc()
            .await
            .ok(
                "orchestration.getThreadProjection",
                json!({"threadId": self.thread}),
            )
            .await
    }

    async fn wait(&self, ready: impl Fn(&Value) -> bool) -> Value {
        for _ in 0..200 {
            let projection = self.projection().await;
            if ready(&projection) {
                return projection;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("the thread never got there");
    }

    async fn dispatch(&self, command: Value) {
        self.harness
            .rpc()
            .await
            .ok("orchestration.dispatchCommand", command)
            .await;
    }

    /// Queues a message behind the running turn and returns its run id.
    async fn queue_with(&mut self, text: &str, attachments: Value) -> String {
        self.next += 1;
        let id = format!("q{}", self.next);
        self.dispatch(json!({
            "type": "message.dispatch", "createdBy": "user", "creationSource": "web",
            "commandId": id, "threadId": self.thread, "messageId": id, "text": text,
            "attachments": attachments, "dispatchMode": {"type": "queue_after_active"},
        }))
        .await;
        let projection = self.projection().await;
        run_of(&projection, &id)["id"].as_str().unwrap().to_owned()
    }

    async fn queue(&mut self, text: &str) -> String {
        self.queue_with(text, json!([])).await
    }

    async fn image(&self) -> Value {
        const PNG: &[u8] = b"\x89PNG\r\n\x1a\nnot really";
        let minted = self
            .harness
            .rpc()
            .await
            .ok(
                "attachments.createUploadUrl",
                json!({"type": "image", "name": "p.png", "mimeType": "image/png",
                       "sizeBytes": PNG.len()}),
            )
            .await;
        self.harness
            .http
            .post(self.harness.url(minted["relativeUrl"].as_str().unwrap()))
            .header("content-type", "image/png")
            .body(PNG.to_vec())
            .send()
            .await
            .unwrap();
        json!({"type": "image", "id": minted["attachmentId"], "name": "p.png",
               "mimeType": "image/png", "sizeBytes": PNG.len()})
    }

    async fn call(&mut self, mut arguments: Value) -> Result<Value, Value> {
        if arguments.get("threadId").is_none() {
            arguments["threadId"] = json!(self.thread);
        }
        self.mcp.tool(TOOL, arguments).await
    }

    async fn texts(&mut self) -> Vec<String> {
        let listed = self.call(json!({"action": "list"})).await.expect("list");
        listed["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["text"].as_str().unwrap().to_owned())
            .collect()
    }
}

fn run_of<'a>(projection: &'a Value, message: &str) -> &'a Value {
    projection["runs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|run| run["userMessageId"] == message)
        .unwrap()
}

fn run<'a>(projection: &'a Value, id: &str) -> &'a Value {
    projection["runs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|run| run["id"] == id)
        .unwrap()
}

fn refusal(result: Result<Value, Value>) -> (String, String) {
    let failure = result.expect_err("refused");
    (
        failure["code"].as_str().unwrap().to_owned(),
        failure["message"].as_str().unwrap().to_owned(),
    )
}

fn sequence(result: Result<Value, Value>) {
    let reply = result.expect("accepted");
    assert!(reply["sequence"].as_u64().unwrap() > 0, "{reply}");
    assert_eq!(reply.as_object().unwrap().len(), 1, "{reply}");
}

#[tokio::test]
async fn list_pages_the_queue_in_send_order() {
    let mut scene = scene().await;
    assert_eq!(
        scene.call(json!({"action": "list"})).await.unwrap(),
        json!({"items": [], "nextCursor": null})
    );
    let first = scene.queue("one").await;
    scene.queue("two").await;
    scene.queue("three").await;

    let page = scene
        .call(json!({"action": "list", "limit": 2}))
        .await
        .unwrap();
    assert_eq!(
        page["items"][0],
        json!({"queuedRunId": first, "text": "one", "truncated": false})
    );
    assert_eq!(page["items"][1]["text"], "two");
    assert_eq!(page["nextCursor"], 2);
    let rest = scene
        .call(json!({"action": "list", "limit": 2, "cursor": 2}))
        .await
        .unwrap();
    assert_eq!(rest["items"].as_array().unwrap().len(), 1);
    assert_eq!(rest["items"][0]["text"], "three");
    assert_eq!(rest["nextCursor"], Value::Null);

    // An omitted thread is the caller's own.
    let own = scene.mcp.tool(TOOL, json!({"action": "list"})).await;
    assert_eq!(own.unwrap()["items"].as_array().unwrap().len(), 3);
}

#[tokio::test]
async fn long_messages_are_cut_by_code_points() {
    let mut scene = scene().await;
    // Two bytes and two UTF-16 units each side of the boundary would give other counts.
    let medium = format!("{}{}", "a".repeat(999), "😀".repeat(501));
    let long = format!("{}{}", "a".repeat(15_999), "😀".repeat(4001));
    let medium_run = scene.queue(&medium).await;
    let long_run = scene.queue(&long).await;

    let listed = scene.call(json!({"action": "list"})).await.unwrap();
    let cut = format!("{}😀", "a".repeat(999));
    assert_eq!(listed["items"][0]["text"], cut);
    assert_eq!(listed["items"][0]["truncated"], true);

    let whole = scene
        .call(json!({"action": "read", "queuedRunId": medium_run}))
        .await
        .unwrap();
    assert_eq!(
        whole,
        json!({"queuedRunId": medium_run, "text": medium, "truncated": false})
    );
    let read = scene
        .call(json!({"action": "read", "queuedRunId": long_run}))
        .await
        .unwrap();
    assert_eq!(read["text"], format!("{}😀", "a".repeat(15_999)));
    assert_eq!(read["truncated"], true);
}

#[tokio::test]
async fn read_looks_the_thread_up_before_the_message() {
    let mut scene = scene().await;
    assert_eq!(
        refusal(
            scene
                .call(json!({"action": "read", "threadId": "nope"}))
                .await
        ),
        (
            "thread_not_found".into(),
            "The thread was not found.".into()
        )
    );
    assert_eq!(
        refusal(scene.call(json!({"action": "read"})).await),
        (
            "invalid_request".into(),
            "This action needs `queuedRunId`.".into()
        )
    );
    let running = scene.projection().await["runs"][0]["id"].clone();
    for id in [json!("nope"), running] {
        let read = scene
            .call(json!({"action": "read", "queuedRunId": id}))
            .await;
        assert_eq!(refusal(read).1, NOT_FOUND);
    }
    let cancel = scene
        .call(json!({"action": "cancel", "queuedRunId": "r", "threadId": "nope"}))
        .await;
    assert_eq!(refusal(cancel).0, "thread_not_found");
}

#[tokio::test]
async fn edit_replaces_the_text_and_keeps_the_attachments() {
    let mut scene = scene().await;
    let image = scene.image().await;
    let pictured = scene.queue_with("look", json!([image])).await;
    let plain = scene.queue("plain").await;

    sequence(
        scene
            .call(json!({"action": "edit", "queuedRunId": pictured, "text": "Edited"}))
            .await,
    );
    let projection = scene.projection().await;
    let message = projection["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["id"] == "q1")
        .unwrap();
    assert_eq!(message["text"], "Edited");
    assert_eq!(message["attachments"].as_array().unwrap().len(), 1);

    let refused = scene
        .call(json!({"action": "edit", "queuedRunId": plain, "text": " /LOGOUT "}))
        .await;
    assert_eq!(
        refusal(refused),
        (
            "invalid_request".into(),
            "A queued message cannot be edited into a provider sign-out.".into()
        )
    );
    sequence(
        scene
            .call(json!({"action": "edit", "queuedRunId": pictured, "text": " /LOGOUT "}))
            .await,
    );
}

#[tokio::test]
async fn cancel_ends_the_run_once() {
    let mut scene = scene().await;
    let queued = scene.queue("one").await;
    sequence(
        scene
            .call(json!({"action": "cancel", "queuedRunId": queued}))
            .await,
    );
    let projection = scene.projection().await;
    let cancelled = run(&projection, &queued);
    assert_eq!(cancelled["status"], "cancelled");
    for (list, key) in [("attempts", "activeAttemptId"), ("nodes", "rootNodeId")] {
        let entity = projection[list]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["id"] == cancelled[key])
            .unwrap();
        assert_eq!(entity["status"], "cancelled", "{list}");
    }
    let again = scene
        .call(json!({"action": "cancel", "queuedRunId": queued}))
        .await;
    assert_eq!(
        refusal(again),
        (
            "orchestration_error".into(),
            format!("Run {queued} is not queued.")
        )
    );
}

#[tokio::test]
async fn reorder_moves_a_message_and_leaves_a_held_queue_held() {
    let mut scene = scene().await;
    let one = scene.queue("one").await;
    scene.queue("two").await;
    let three = scene.queue("three").await;

    sequence(
        scene
            .call(json!({"action": "reorder", "queuedRunId": three, "beforeRunId": one}))
            .await,
    );
    assert_eq!(scene.texts().await, ["three", "one", "two"]);
    sequence(
        scene
            .call(json!({"action": "reorder", "queuedRunId": three, "beforeRunId": null}))
            .await,
    );
    assert_eq!(scene.texts().await, ["one", "two", "three"]);
    // A move to where it already is still succeeds.
    sequence(
        scene
            .call(json!({"action": "reorder", "queuedRunId": three, "beforeRunId": null}))
            .await,
    );

    let active = scene.projection().await["runs"][0]["id"].clone();
    scene
        .dispatch(
            json!({"type": "run.interrupt", "commandId": "stop", "threadId": scene.thread,
                   "runId": active, "holdQueue": true}),
        )
        .await;
    scene
        .wait(|p| p["runs"][0]["status"] == "interrupted")
        .await;
    // The thread's own agent stopped with its run, so another thread's does the moving.
    scene.fake.script(|ctx| hold_at(ctx, "never", "done"));
    launch(&scene.harness, "Helper", "full-access", "wait").await;
    let mut helper = connect(&scene.fake, 1).await;
    sequence(
        helper
            .tool(
                TOOL,
                json!({"action": "reorder", "threadId": scene.thread, "queuedRunId": three,
                       "beforeRunId": one}),
            )
            .await,
    );
    let projection = scene.projection().await;
    assert_eq!(run(&projection, &three)["status"], "queued");
    assert_eq!(run(&projection, &three)["queueHeld"], true);

    scene
        .dispatch(json!({"type": "queue.resume", "commandId": "go", "threadId": scene.thread}))
        .await;
    scene.wait(|_| scene.fake.turns().len() > 2).await;
    assert_eq!(scene.fake.turns()[2].text, "three");
}

#[tokio::test]
async fn promote_to_steer_sends_the_queued_text_into_the_running_turn() {
    let mut scene = scene().await;
    let queued = scene.queue("also this").await;
    let target = scene.projection().await["runs"][0]["id"].clone();
    sequence(
        scene
            .call(json!({"action": "promote_to_steer", "queuedRunId": queued,
                         "targetRunId": target}))
            .await,
    );
    scene.wait(|_| !scene.fake.steers().is_empty()).await;
    let steers = scene.fake.steers();
    assert_eq!(steers.len(), 1);
    assert_eq!(steers[0].1, "also this");

    let projection = scene.projection().await;
    assert_eq!(run(&projection, &queued)["status"], "cancelled");
    let item = projection["turnItems"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["messageId"] == "q1")
        .unwrap();
    assert_eq!(item["type"], "user_message");
    assert_eq!(item["runId"], target);
    assert_eq!(item["inputIntent"], "promoted_queued_to_steer");
    assert!(scene.texts().await.is_empty());
}

#[tokio::test]
async fn a_stopped_turn_takes_no_promote_and_the_message_stays() {
    let mut scene = scene().await;
    let queued = scene.queue("later").await;
    let target = scene.projection().await["runs"][0]["id"].clone();
    scene
        .dispatch(
            json!({"type": "run.interrupt", "commandId": "stop", "threadId": scene.thread,
                   "runId": target, "holdQueue": true}),
        )
        .await;
    let refused = scene
        .call(json!({"action": "promote_to_steer", "queuedRunId": queued, "targetRunId": target}))
        .await;
    assert_eq!(refusal(refused).0, "orchestration_error");
    assert!(scene.fake.steers().is_empty());
    let projection = scene.projection().await;
    assert_eq!(run(&projection, &queued)["status"], "queued");
    assert_eq!(run(&projection, &queued)["queueHeld"], true);
}

#[tokio::test]
async fn a_queued_command_moves_first_and_steers_nothing() {
    let mut scene = scene().await;
    scene.queue("queued").await;
    let command = scene.queue("/context").await;
    let target = scene.projection().await["runs"][0]["id"].clone();
    sequence(
        scene
            .call(json!({"action": "promote_to_steer", "queuedRunId": command,
                         "targetRunId": target}))
            .await,
    );
    assert_eq!(scene.texts().await, ["/context", "queued"]);
    assert!(scene.fake.steers().is_empty());
}

#[tokio::test]
async fn a_caller_may_list_but_not_steer_into_a_turn_above_its_limits() {
    let mut scene = scene().await;
    let queued = scene.queue("mine").await;
    let target = scene.projection().await["runs"][0]["id"].clone();
    // The thread drops to the caller's level while the turn it started is still running above.
    scene
        .dispatch(
            json!({"type": "thread.runtime-mode.set", "commandId": "lower",
                         "threadId": scene.thread, "runtimeMode": "auto"}),
        )
        .await;
    scene.fake.script(|ctx| hold_at(ctx, "never", "done"));
    launch(&scene.harness, "Low", "auto", "wait").await;
    let mut low = connect(&scene.fake, 1).await;

    let listed = low
        .tool(TOOL, json!({"action": "list", "threadId": scene.thread}))
        .await
        .expect("list");
    assert_eq!(listed["items"][0]["text"], "mine");
    let refused = low
        .tool(
            TOOL,
            json!({"action": "promote_to_steer", "threadId": scene.thread,
                   "queuedRunId": queued, "targetRunId": target}),
        )
        .await;
    assert_eq!(refusal(refused).0, "runtime_mode_escalation_denied");
    assert!(scene.fake.steers().is_empty());
    let projection = scene.projection().await;
    assert_eq!(run(&projection, &queued)["status"], "queued");
}

/// Signs an outside MCP client in over OAuth, as Claude Code does.
async fn outside_client(harness: &Harness) -> Mcp {
    const REDIRECT: &str = "http://127.0.0.1/callback";
    let post = |path: &str| harness.http.post(harness.url(path));
    let registered: Value = post("/oauth/mcp/register")
        .json(&json!({"client_name": "outsider", "redirect_uris": [REDIRECT]}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let verifier = "v".repeat(43);
    let resource = format!("{}/mcp", harness.base);
    let decided: Value = post("/oauth/mcp/decision")
        .json(&json!({
            "authorization": {
                "response_type": "code", "client_id": registered["client_id"],
                "redirect_uri": REDIRECT, "state": "s", "resource": resource,
                "code_challenge": URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes())),
                "code_challenge_method": "S256",
            },
            "decision": {"_tag": "pairing-code", "access": "full-access",
                         "code": harness.pair(None)},
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let redirect = url::Url::parse(decided["redirectTo"].as_str().unwrap()).unwrap();
    let (_, code) = redirect.query_pairs().find(|(k, _)| k == "code").unwrap();
    let token: Value = post("/oauth/mcp/token")
        .form(&[
            ("grant_type", "authorization_code"),
            ("code", code.as_ref()),
            ("redirect_uri", REDIRECT),
            ("client_id", registered["client_id"].as_str().unwrap()),
            ("code_verifier", verifier.as_str()),
            ("resource", resource.as_str()),
        ])
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let bearer = format!("Bearer {}", token["access_token"].as_str().unwrap());
    Mcp::connect(&resource, &bearer).await
}

#[tokio::test]
async fn an_outside_client_has_to_name_the_thread() {
    let scene = scene().await;
    let mut outsider = outside_client(&scene.harness).await;
    let refused = outsider.tool(TOOL, json!({"action": "list"})).await;
    assert_eq!(refusal(refused).0, "target_required");
}
