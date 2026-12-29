//! The thread-management MCP tools an agent calls: create_threads, t3_thread_update,
//! t3_thread_organize and t3_worktree_handoff.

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

/// A project with a launched, finished parent thread, and an MCP client acting as that thread.
struct Scene {
    fake: FakeProvider,
    harness: Harness,
    repo: tempfile::TempDir,
    parent: String,
    mcp: Mcp,
}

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
    for _ in 0..100 {
        if !fake.opened().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let config = fake.opened()[0]
        .mcp
        .clone()
        .expect("the T3 MCP server is injected");
    let mcp = Mcp::connect(&config.endpoint, &config.authorization_header).await;
    let mut scene = Scene {
        fake,
        harness,
        repo,
        parent,
        mcp,
    };
    scene
        .wait_for(|p| p["runs"][0]["status"] == "completed")
        .await;
    scene
}

impl Scene {
    async fn projection(&self, thread: &str) -> Value {
        let mut rpc = self.harness.rpc().await;
        rpc.ok(
            "orchestration.getThreadProjection",
            json!({"threadId": thread}),
        )
        .await
    }

    async fn wait_for(&mut self, ready: impl Fn(&Value) -> bool) -> Value {
        for _ in 0..200 {
            let p = self.projection(&self.parent.clone()).await;
            if ready(&p) {
                return p;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("the parent never reached the expected state");
    }
}

#[tokio::test]
async fn create_threads_makes_threads_in_the_callers_checkout_and_replays_by_request_id() {
    let mut scene = scene().await;
    scene.fake.script(|ctx| reply(ctx, "first reply"));
    let args = json!({
        "clientRequestId": "batch-1",
        "threads": [{"prompt": "do the first thing", "title": "First"}, {"title": "Empty"}],
    });
    let created = scene
        .mcp
        .tool("create_threads", args.clone())
        .await
        .expect("create_threads");
    let threads = created["threads"].as_array().unwrap();
    assert_eq!(threads.len(), 2);
    assert_eq!(threads[0]["title"], "First");
    assert!(threads[0]["runId"].is_string());
    assert_eq!(threads[0]["createdBy"], "agent");
    assert_eq!(threads[0]["creationSource"], "mcp");
    assert_eq!(threads[0]["providerInstanceId"], "claudeAgent");
    assert_eq!(threads[1]["runId"], Value::Null);
    assert_eq!(threads[1]["status"], "idle");
    let child = scene
        .projection(threads[0]["threadId"].as_str().unwrap())
        .await;
    assert_eq!(child["thread"]["projectId"], "project-1");

    let again = scene
        .mcp
        .tool("create_threads", args)
        .await
        .expect("replay");
    assert_eq!(again["threads"][0]["threadId"], threads[0]["threadId"]);
    assert_eq!(again["threads"][1]["threadId"], threads[1]["threadId"]);
}

#[tokio::test]
async fn thread_update_renames_and_reports_the_new_title() {
    let mut scene = scene().await;
    let renamed = scene
        .mcp
        .tool(
            "t3_thread_update",
            json!({"action": "rename", "title": "A better title\nsecond line"}),
        )
        .await
        .expect("rename");
    assert_eq!(renamed["action"], "rename");
    assert_eq!(renamed["title"], "A better title");
    assert_eq!(renamed["threadId"], scene.parent.as_str());
    assert!(renamed["sequence"].as_u64().unwrap() > 0);
    assert_eq!(renamed["titleRegeneration"], Value::Null);
    assert_eq!(
        scene.projection(&scene.parent).await["thread"]["title"],
        "A better title"
    );

    let missing = scene
        .mcp
        .tool("t3_thread_update", json!({"action": "rename"}))
        .await
        .unwrap_err();
    assert!(missing.to_string().contains("title"), "{missing}");
}

#[tokio::test]
async fn thread_organize_pins_snoozes_settles_and_archives() {
    let mut scene = scene().await;
    let sequence = |result: &Value| result["sequence"].as_u64().unwrap();
    let pinned = scene
        .mcp
        .tool("t3_thread_organize", json!({"action": "pin"}))
        .await
        .expect("pin");
    assert!(sequence(&pinned) > 0);
    assert!(scene.projection(&scene.parent).await["thread"]["pinnedAt"].is_string());
    scene
        .mcp
        .tool("t3_thread_organize", json!({"action": "unpin"}))
        .await
        .expect("unpin");
    assert!(scene.projection(&scene.parent).await["thread"]["pinnedAt"].is_null());

    scene
        .mcp
        .tool(
            "t3_thread_organize",
            json!({"action": "snooze", "snoozedUntil": "2099-01-01T00:00:00.000Z"}),
        )
        .await
        .expect("snooze");
    assert!(scene.projection(&scene.parent).await["thread"]["snoozedUntil"].is_string());
    let no_time = scene
        .mcp
        .tool("t3_thread_organize", json!({"action": "snooze"}))
        .await
        .unwrap_err();
    assert!(no_time.to_string().contains("snoozedUntil"), "{no_time}");
    scene
        .mcp
        .tool("t3_thread_organize", json!({"action": "unsnooze"}))
        .await
        .expect("unsnooze");

    scene
        .mcp
        .tool("t3_thread_organize", json!({"action": "settle"}))
        .await
        .expect("settle");
    assert_eq!(
        scene.projection(&scene.parent).await["thread"]["settledOverride"],
        "settled"
    );
    scene
        .mcp
        .tool("t3_thread_organize", json!({"action": "archive"}))
        .await
        .expect("archive");
    assert!(scene.projection(&scene.parent).await["thread"]["archivedAt"].is_string());
}

#[tokio::test]
async fn worktree_handoff_moves_the_thread_into_a_new_worktree_and_continues_there() {
    let mut scene = scene().await;
    scene.fake.script(|ctx| reply(ctx, "continued"));
    let handed = scene
        .mcp
        .tool(
            "t3_worktree_handoff",
            json!({"branch": "handoff-branch", "continuationPrompt": "carry on", "startFromOrigin": false}),
        )
        .await
        .expect("handoff");
    let path = handed["worktreePath"].as_str().unwrap().to_owned();
    assert_eq!(handed["branch"], "handoff-branch");
    assert_eq!(handed["baseRef"], "main");
    assert_eq!(
        handed["continuation"],
        json!({"status": "scheduled", "delivery": "started"})
    );
    assert_eq!(handed["setupScript"], json!({"status": "no-script"}));
    assert!(std::path::Path::new(&path).join("README.md").exists());

    // The thread now lives in the worktree and its next turn runs there.
    let bound = scene.projection(&scene.parent).await;
    assert_eq!(bound["thread"]["worktreePath"], path.as_str());
    assert_eq!(bound["thread"]["branch"], "handoff-branch");
    scene
        .wait_for(|p| {
            p["runs"]
                .as_array()
                .is_some_and(|r| r.len() == 2 && r[1]["status"] == "completed")
        })
        .await;
    assert_eq!(
        scene.fake.opened().last().unwrap().cwd,
        std::path::PathBuf::from(&path)
    );

    // The moved thread's new session carries a new credential; the old one is revoked.
    let renewed = scene.fake.opened().last().unwrap().mcp.clone().unwrap();
    let mut mcp = Mcp::connect(&renewed.endpoint, &renewed.authorization_header).await;
    let again = mcp
        .tool("t3_worktree_handoff", json!({"branch": "another"}))
        .await
        .unwrap_err();
    assert!(
        again.to_string().contains("already works in the worktree"),
        "{again}"
    );
    drop(scene.repo);
}

#[tokio::test]
async fn a_handoff_is_a_git_action_until_the_worktree_is_there() {
    use kiln_server::control::{self, Reply, Request};
    use std::os::unix::fs::PermissionsExt as _;
    let Scene {
        harness,
        repo,
        mut mcp,
        ..
    } = scene().await;
    let gate = tempfile::tempdir().unwrap();
    let (reached, go) = (gate.path().join("reached"), gate.path().join("go"));
    let hook = repo.path().join(".git/hooks/post-checkout");
    let script = format!(
        "#!/bin/sh\ntouch '{}'\nuntil [ -e '{}' ]; do sleep 0.02; done\n",
        reached.display(),
        go.display()
    );
    std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
    std::fs::write(&hook, script).unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    let git_actions = async || match control::request(harness.home.path(), &Request::Work).await {
        Ok(Reply::Work(work)) => work.git_actions,
        other => panic!("{other:?}"),
    };

    let handoff = json!({"branch": "topic", "startFromOrigin": false});
    let (handed, during) = tokio::join!(mcp.tool("t3_worktree_handoff", handoff), async {
        while !reached.exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let during = git_actions().await;
        std::fs::write(&go, "").unwrap();
        during
    });

    handed.unwrap();
    assert_eq!(during, 1);
    assert_eq!(git_actions().await, 0);
}

/// It takes effect a moment after the turn, when nothing runs any more.
#[tokio::test]
async fn an_agent_that_settles_its_own_thread_leaves_work_until_the_thread_is_settled() {
    use kiln_server::control::{self, Reply, Request};
    let mut scene = scene().await;
    scene.fake.script(|ctx| hold_at(ctx, "go", "done"));
    let mut rpc = scene.harness.rpc().await;
    let message = json!({"type": "message.dispatch", "commandId": "m", "messageId": "m",
        "threadId": scene.parent, "text": "more", "attachments": [], "createdBy": "user",
        "creationSource": "web", "dispatchMode": {"type": "start_immediately"}});
    rpc.ok("orchestration.dispatchCommand", message).await;
    scene
        .wait_for(|p| p["runs"][1]["status"] == "running")
        .await;
    let settle = json!({"action": "settle"});
    let mcp = &mut scene.mcp;
    mcp.tool("t3_thread_organize", settle).await.unwrap();
    scene.fake.release("go");

    let idle = async {
        loop {
            match control::request(scene.harness.home.path(), &Request::Work).await {
                Ok(Reply::Work(work)) if work.is_empty() => return,
                Ok(Reply::Work(_)) => tokio::time::sleep(Duration::from_millis(5)).await,
                other => panic!("{other:?}"),
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(20), idle)
        .await
        .expect("it ends");
    let after = scene.projection(&scene.parent).await;
    assert_eq!(after["runs"][1]["status"], "completed");
    assert_eq!(after["thread"]["settledOverride"], "settled");
}
