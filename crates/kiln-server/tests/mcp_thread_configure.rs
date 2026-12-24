//! `t3_thread_configure` against a real server: a thread's model and modes read and set by an
//! agent, and the change reaching the thread's open provider session on its next turn.

mod support;

use std::time::Duration;

use kiln_providers::events::ProviderEvent;
use kiln_providers::models::{ModelSelection, OptionValue};
use kiln_providers::provider::NativeThread;
use serde_json::{Value, json};
use support::fake_provider::*;
use support::mcp::Mcp;
use support::rpc::Rpc;
use support::{Harness, init_repo};

const TOOL: &str = "t3_thread_configure";

struct Scene {
    fake: FakeProvider,
    _harness: Harness,
    rpc: Rpc,
    _repo: tempfile::TempDir,
}

async fn scene() -> Scene {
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
    Scene {
        fake,
        _harness: harness,
        rpc,
        _repo: repo,
    }
}

impl Scene {
    /// A thread whose first turn is held at a gate named after it, and an MCP client acting as
    /// its agent (only a live turn may set).
    async fn thread(&mut self, title: &str, runtime: &str, options: Value) -> (String, Mcp) {
        let opened = self.fake.opened().len();
        let mut selection = json!({"instanceId": "claudeAgent", "model": "model-a"});
        if !options.is_null() {
            selection["options"] = options;
        }
        let gate = title.to_owned();
        self.fake.script(move |ctx| hold_at(ctx, &gate, "done"));
        let launched = self
            .rpc
            .ok(
                "orchestration.launchThread",
                json!({"commandId": format!("launch-{title}"), "projectId": "project-1",
                       "title": title, "modelSelection": selection,
                       "runtimeMode": runtime, "interactionMode": "default",
                       "workspaceStrategy": {"type": "root"},
                       "initialMessage": {"text": "start", "attachments": []}}),
            )
            .await;
        let thread = launched["threadId"].as_str().unwrap().to_owned();
        for _ in 0..200 {
            if self.fake.opened().len() > opened && self.fake.turns().len() > opened {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let config = self.fake.opened()[opened]
            .mcp
            .clone()
            .expect("MCP injected");
        let mcp = Mcp::connect(&config.endpoint, &config.authorization_header).await;
        (thread, mcp)
    }

    async fn projection(&mut self, thread: &str) -> Value {
        self.rpc
            .ok(
                "orchestration.getThreadProjection",
                json!({"threadId": thread}),
            )
            .await
    }

    async fn finished_runs(&mut self, thread: &str, count: usize) {
        for _ in 0..200 {
            let projection = self.projection(thread).await;
            let done = projection["runs"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|run| run["status"] == "completed")
                .count();
            if done >= count {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("run {count} never finished");
    }

    /// Ends the held first turn of the thread named `title`.
    async fn finish(&mut self, thread: &str, title: &str) {
        self.fake.release(title);
        self.finished_runs(thread, 1).await;
    }

    async fn pending_background_tasks(&mut self, thread: &str, expected: usize) {
        for _ in 0..200 {
            let projection = self.projection(thread).await;
            let tasks = projection["providerThreads"][0]["pendingBackgroundTasks"]
                .as_array()
                .map_or(0, Vec::len);
            if tasks == expected {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("the thread never had {expected} background tasks");
    }

    async fn say(&mut self, thread: &str, id: &str) {
        self.rpc
            .ok(
                "orchestration.dispatchCommand",
                json!({"type": "message.dispatch", "commandId": id, "createdBy": "user",
                       "creationSource": "web", "threadId": thread, "messageId": id,
                       "text": "again", "attachments": [],
                       "dispatchMode": {"type": "start_immediately"}}),
            )
            .await;
    }
}

fn set(model: &str) -> Value {
    json!({"modelSelection": {"instanceId": "claudeAgent", "model": model}})
}

#[tokio::test]
async fn the_callers_thread_is_read_and_set() {
    let mut scene = scene().await;
    let (thread, mut mcp) = scene.thread("Own", "full-access", Value::Null).await;
    assert_eq!(
        mcp.tool(TOOL, json!({})).await.unwrap(),
        json!({"threadId": thread, "runtimeMode": "full-access", "interactionMode": "default",
               "modelSelection": {"instanceId": "claudeAgent", "model": "model-a"}})
    );
    let set = json!({"modelSelection": {"provider": "claudeAgent", "model": "no-such-model",
                                        "options": {"effort": "high"}}});
    let first = mcp.tool(TOOL, set.clone()).await.unwrap()["sequence"]
        .as_u64()
        .unwrap();
    let again = mcp.tool(TOOL, set).await.unwrap()["sequence"]
        .as_u64()
        .unwrap();
    assert!(again > first);
    assert_eq!(
        mcp.tool(TOOL, json!({"threadId": thread})).await.unwrap()["modelSelection"],
        json!({"instanceId": "claudeAgent", "model": "no-such-model",
               "options": [{"id": "effort", "value": "high"}]})
    );
}

#[tokio::test]
async fn the_callers_own_turn_keeps_its_provider_and_an_unknown_one_is_refused() {
    let mut scene = scene().await;
    let (thread, mut mcp) = scene.thread("Own", "full-access", Value::Null).await;
    let before = scene.projection(&thread).await["thread"]["modelSelection"].clone();
    let refused = mcp
        .tool(
            TOOL,
            json!({"modelSelection": {"instanceId": "codex", "model": "m"}}),
        )
        .await
        .unwrap_err();
    assert_eq!(refused["code"], "invalid_request");
    assert_eq!(
        refused["message"],
        format!(
            "Thread {thread} has an active turn. Wait for it to finish, then retry the provider selection change."
        )
    );
    let unknown = mcp
        .tool(
            TOOL,
            json!({"modelSelection": {"instanceId": "nope-provider", "model": "m"}}),
        )
        .await
        .unwrap_err();
    assert_eq!(unknown["code"], "orchestration_error");
    assert_eq!(unknown["message"], "The operation could not be completed.");
    assert_eq!(
        scene.projection(&thread).await["thread"]["modelSelection"],
        before
    );
}

#[tokio::test]
async fn another_idle_thread_moves_to_another_provider() {
    let mut scene = scene().await;
    let (idle, _) = scene.thread("Idle", "full-access", Value::Null).await;
    scene.finish(&idle, "Idle").await;
    let (_, mut mcp) = scene.thread("Own", "full-access", Value::Null).await;
    mcp.tool(
        TOOL,
        json!({"threadId": idle, "modelSelection": {"instanceId": "codex", "model": "m"}}),
    )
    .await
    .unwrap();
    let thread = scene.projection(&idle).await["thread"].clone();
    assert_eq!(
        thread["modelSelection"],
        json!({"instanceId": "codex", "model": "m"})
    );
    assert_eq!(thread["providerInstanceId"], "codex");
}

#[tokio::test]
async fn a_thread_above_the_callers_modes_is_read_but_not_set() {
    let mut scene = scene().await;
    let (broad, _) = scene.thread("Broad", "full-access", Value::Null).await;
    let (_, mut mcp) = scene
        .thread("Narrow", "approval-required", Value::Null)
        .await;
    assert_eq!(
        mcp.tool(TOOL, json!({"threadId": broad})).await.unwrap()["runtimeMode"],
        "full-access"
    );
    let mut arguments = set("model-b");
    arguments["threadId"] = json!(broad);
    let refused = mcp.tool(TOOL, arguments).await.unwrap_err();
    assert_eq!(refused["code"], "runtime_mode_escalation_denied");
    let missing = mcp
        .tool(TOOL, json!({"threadId": "nope"}))
        .await
        .unwrap_err();
    assert_eq!(missing["code"], "thread_not_found");
    assert_eq!(missing["message"], "The thread was not found.");
}

#[tokio::test]
async fn only_a_full_access_caller_picks_an_agents_own_mode() {
    let mut scene = scene().await;
    let mode = |value: &str| json!([{"id": "_t3/session-mode", "value": value}]);
    let pick = |thread: &str, value: &str| {
        json!({"threadId": thread, "modelSelection": {"instanceId": "claudeAgent",
               "model": "model-a", "options": {"_t3/session-mode": value}}})
    };
    let (narrow, mut mcp) = scene
        .thread("Narrow", "approval-required", mode("ask"))
        .await;
    let before = scene.projection(&narrow).await["thread"]["modelSelection"].clone();
    let refused = mcp.tool(TOOL, pick(&narrow, "yolo")).await.unwrap_err();
    assert_eq!(refused["code"], "runtime_mode_escalation_denied");
    assert_eq!(
        refused["message"],
        "Option _t3/session-mode sets the agent's own mode, which T3 cannot hold to approval-required. Only a full-access caller may set it; leave it out."
    );
    assert_eq!(
        scene.projection(&narrow).await["thread"]["modelSelection"],
        before
    );
    mcp.tool(TOOL, pick(&narrow, "ask")).await.unwrap();

    let (_, mut full) = scene.thread("Full", "full-access", Value::Null).await;
    full.tool(TOOL, pick(&narrow, "yolo")).await.unwrap();
}

#[tokio::test]
async fn a_new_model_reaches_the_open_session_before_the_next_turn() {
    let mut scene = scene().await;
    let (thread, mut mcp) = scene.thread("Own", "full-access", Value::Null).await;
    mcp.tool(TOOL, set("model-b")).await.unwrap();
    scene.finish(&thread, "Own").await;
    assert!(scene.fake.applied().is_empty());
    scene.say(&thread, "m2").await;
    scene.finished_runs(&thread, 2).await;
    assert_eq!(scene.fake.applied(), [(1, ModelSelection::new("model-b"))]);
    assert_eq!(scene.fake.opened().len(), 1);
    // The same selection again is not repeated.
    scene.say(&thread, "m3").await;
    scene.finished_runs(&thread, 3).await;
    assert_eq!(scene.fake.applied().len(), 1);
}

#[tokio::test]
async fn a_session_that_cannot_change_model_is_reopened_with_the_same_native_thread() {
    let mut scene = scene().await;
    let (thread, mut mcp) = scene.thread("Own", "full-access", Value::Null).await;
    scene.fake.fix_selection();
    mcp.tool(TOOL, set("model-b")).await.unwrap();
    scene.finish(&thread, "Own").await;
    assert!(scene.fake.applied().is_empty());
    scene.say(&thread, "m2").await;
    scene.finished_runs(&thread, 2).await;
    let opened = scene.fake.opened();
    assert_eq!(opened.len(), 2);
    assert_eq!(
        opened[1].native_thread,
        NativeThread::Resume(opened[0].native_thread.id().to_owned())
    );
    assert_eq!(opened[1].model_selection, ModelSelection::new("model-b"));
}

#[tokio::test]
async fn a_session_with_background_work_keeps_its_options_until_the_work_ends() {
    let mut scene = scene().await;
    let (thread, mut mcp) = scene.thread("Own", "full-access", Value::Null).await;
    scene.fake.set_background(&["shell-1"]);
    mcp.tool("t3_background_wait", json!({"taskIds": ["shell-1"]}))
        .await
        .unwrap();
    scene.pending_background_tasks(&thread, 1).await;
    scene.fake.fix_selection();
    mcp.tool(
        TOOL,
        json!({"modelSelection": {"instanceId": "claudeAgent", "model": "model-a",
                                  "options": {"effort": "high"}}}),
    )
    .await
    .unwrap();
    scene.finish(&thread, "Own").await;
    // The work ends during the second turn, which still ran with the old options.
    scene.fake.script(|ctx| {
        let mut steps = vec![Step::Emit(ProviderEvent::BackgroundTasksUpdated {
            tasks: Vec::new(),
        })];
        steps.extend(reply(ctx, "ok"));
        steps
    });
    scene.say(&thread, "m2").await;
    scene.finished_runs(&thread, 2).await;
    assert_eq!(scene.fake.opened().len(), 1);
    scene.pending_background_tasks(&thread, 0).await;

    scene.say(&thread, "m3").await;
    scene.finished_runs(&thread, 3).await;
    let opened = scene.fake.opened();
    assert_eq!(opened.len(), 2);
    assert_eq!(
        opened[1].model_selection,
        ModelSelection::new("model-a").with_option("effort", OptionValue::Text("high".into()))
    );
}
