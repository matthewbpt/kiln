//! SUB1: Claude's own subagents (its `Agent` tool) as T3 shows them. The parent gets a
//! `subagents` row and a `subagent` card, the subagent's conversation goes to a hidden,
//! read-only child thread with no runs, and none of its tool calls reach the parent. Driven
//! through the real Claude adapter replaying T3's `subagent` recording, and, for a restart, the
//! fake provider.

mod support;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use kiln_providers::claude::replay::canned_initialize_response;
use kiln_providers::claude::{ClaudeAdapter, ClaudeAdapterConfig};
use kiln_providers::events::{ItemStatus, NativeSubagent, ProviderEvent};
use kiln_providers::models::ProviderModel;
use kiln_providers::provider::{ProviderAdapter, ProviderInstance};
use kiln_providers::replay::{ReplayScript, ReplayStep};
use serde_json::{Value, json};
use support::fake_provider::{FakeProvider, Step, turn_running};
use support::rpc::Rpc;
use support::{Harness, init_repo};

const READ_ONLY: &str = "This subagent is run by its provider and cannot take messages. Message the parent thread instead.";

struct ReplayInstance(Arc<ClaudeAdapter>);

#[async_trait::async_trait]
impl ProviderInstance for ReplayInstance {
    fn id(&self) -> &str {
        "claudeAgent"
    }
    fn adapter(&self) -> Arc<dyn ProviderAdapter> {
        self.0.clone()
    }
    async fn list_models(&self, _: PathBuf) -> kiln_providers::error::Result<Vec<ProviderModel>> {
        Ok(Vec::new())
    }
}

fn emits(name: &str) -> Vec<ReplayStep> {
    let path = format!(
        "{}/../kiln-providers/tests/fixtures/claude/{name}.ndjson",
        env!("CARGO_MANIFEST_DIR")
    );
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|entry| entry["type"] == "emit_inbound")
        .map(|entry| ReplayStep::Emit {
            label: entry["label"].as_str().unwrap_or("emit").into(),
            frame: entry["frame"].clone(),
            after_ms: 0,
        })
        .collect()
}

/// Any launch, then any first prompt, then `rest`.
fn script(rest: Vec<ReplayStep>) -> ReplayScript {
    let mut steps = vec![
        ReplayStep::Launch {
            label: "launch".into(),
            check: Box::new(|_| Ok(())),
        },
        ReplayStep::Expect {
            label: "prompt".into(),
            frame: json!({"type": "user", "message": {"role": "user", "content": "<any>"},
                          "parent_tool_use_id": null, "uuid": "<optional>"}),
            reply: None,
        },
    ];
    steps.extend(rest);
    ReplayScript::new(
        steps,
        Box::new(|frame| {
            (frame["type"] == "control_request" && frame["request"]["subtype"] == "initialize")
                .then(|| {
                    json!({"type": "control_response", "response": {
                    "subtype": "success", "request_id": frame["request_id"],
                    "response": canned_initialize_response()}})
                })
        }),
    )
}

async fn start_replay(script: &ReplayScript) -> Harness {
    let home = tempfile::tempdir().unwrap();
    let mut options = support::options(home.path());
    options.providers = kiln_server::providers::ProviderSetup::Explicit(vec![
        kiln_server::providers::ProviderInstanceSpec {
            instance_id: "claudeAgent".into(),
            driver: "claudeAgent".into(),
            display_name: "Claude (replay)".into(),
            instance: Arc::new(ReplayInstance(Arc::new(ClaudeAdapter::new(
                ClaudeAdapterConfig::default(),
                Arc::new(script.clone()),
            )))),
            models: Vec::new(),
            version: None,
        },
    ]);
    let app = kiln_server::App::open(options).unwrap();
    let registry = app.default_registry();
    let server = app.serve(registry).await.unwrap();
    Harness {
        home,
        base: format!("http://{}", server.local_addr()),
        server,
        http: reqwest::Client::new(),
    }
}

async fn launch(rpc: &mut Rpc, repo: &std::path::Path, instance: &str) -> String {
    rpc.ok(
        "projects.mutate",
        json!({"type": "project.create", "commandId": "cmd-project", "projectId": "project-1",
               "title": "Demo", "workspaceRoot": repo.display().to_string()}),
    )
    .await;
    let launched = rpc
        .ok(
            "orchestration.launchThread",
            json!({
                "commandId": "cmd-launch", "projectId": "project-1", "title": "Subagents",
                "modelSelection": {"instanceId": instance, "model": "claude-sonnet-4-6"},
                "runtimeMode": "full-access", "interactionMode": "default",
                "workspaceStrategy": {"type": "root"},
                "initialMessage": {"text": "spawn two subagents", "attachments": []},
            }),
        )
        .await;
    launched["threadId"].as_str().unwrap().to_owned()
}

async fn wait_for(rpc: &mut Rpc, thread: &str, ready: impl Fn(&Value) -> bool) -> Value {
    let mut last = Value::Null;
    for _ in 0..200 {
        last = rpc
            .ok(
                "orchestration.getThreadProjection",
                json!({"threadId": thread}),
            )
            .await;
        if ready(&last) {
            return last;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("the thread never reached the expected state: {last:#}");
}

fn types(projection: &Value) -> Vec<&str> {
    projection["turnItems"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["type"].as_str().unwrap())
        .collect()
}

fn send_to(thread: &str) -> Value {
    json!({"type": "message.dispatch", "commandId": "cmd-to-child", "createdBy": "user",
           "creationSource": "web", "threadId": thread, "messageId": "m-child",
           "text": "are you there?", "attachments": [],
           "dispatchMode": {"type": "start_immediately"}})
}

/// T3's `subagent` recording through the real adapter: the `claude_output.ts` assertions, on the
/// server, plus the shell and the refusal.
#[tokio::test]
async fn claudes_subagents_become_hidden_read_only_child_threads() {
    let script = script(emits("subagent"));
    let harness = start_replay(&script).await;
    let repo = init_repo();
    let mut rpc = harness.rpc().await;
    let thread = launch(&mut rpc, repo.path(), "claudeAgent").await;
    let parent = wait_for(&mut rpc, &thread, |p| {
        p["runs"][0]["status"] == "completed"
            && p["subagents"]
                .as_array()
                .is_some_and(|s| s.len() == 2 && s.iter().all(|s| s["status"] == "completed"))
    })
    .await;
    script.finished().await.unwrap();

    assert!(
        !types(&parent).contains(&"dynamic_tool"),
        "subagent tools must not be projected into the parent thread: {:?}",
        types(&parent)
    );
    let kinds: Vec<&str> = parent["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| n["kind"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, ["root_turn", "subagent", "subagent"]);
    assert_eq!(
        types(&parent).iter().filter(|t| **t == "subagent").count(),
        2
    );
    for subagent in parent["subagents"].as_array().unwrap() {
        assert_eq!(subagent["origin"], "provider_native");
        assert_eq!(subagent["createdBy"], "agent");
        assert_eq!(subagent["driver"], "claudeAgent");
        assert!(subagent["providerThreadId"].is_null());
        assert!(!subagent["completedAt"].is_null());
        assert_eq!(subagent["nativeTaskRef"]["strength"], "strong");
        let progress = if subagent["prompt"]
            .as_str()
            .unwrap()
            .contains("package.json")
        {
            "Summarizing package.json"
        } else {
            "Reading tsconfig.json"
        };
        assert_eq!(subagent["progress"], progress);
        let card = parent["turnItems"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["type"] == "subagent" && i["subagentId"] == subagent["id"])
            .unwrap();
        assert_eq!(card["progress"], progress);
        assert_eq!(card["childThreadId"], subagent["childThreadId"]);

        let child_id = subagent["childThreadId"].as_str().unwrap();
        assert!(child_id.starts_with("thread:subagent:"));
        let child = rpc
            .ok(
                "orchestration.getThreadProjection",
                json!({"threadId": child_id}),
            )
            .await;
        assert_eq!(child["thread"]["lineage"]["parentThreadId"], thread);
        assert_eq!(
            child["thread"]["lineage"]["relationshipToParent"],
            "subagent"
        );
        assert_eq!(child["thread"]["creationSource"], "provider");
        assert!(child["thread"]["activeProviderThreadId"].is_null());
        for empty in ["runs", "providerThreads", "providerTurns"] {
            assert_eq!(child[empty], json!([]), "{empty}");
        }
        assert_eq!(
            types(&child),
            ["user_message", "dynamic_tool", "assistant_message"]
        );
        assert_eq!(child["turnItems"][0]["text"], subagent["prompt"]);
        let reply = child["turnItems"][2]["text"].as_str().unwrap();
        let result = subagent["result"].as_str().unwrap();
        assert!(reply.contains(&result[..40]));
        assert!(
            child["turnItems"]
                .as_array()
                .unwrap()
                .iter()
                .all(|i| i["runId"].is_null())
        );

        // Read-only: T3's refusal, word for word.
        let refused = rpc
            .call("orchestration.dispatchCommand", send_to(child_id))
            .await
            .unwrap_err();
        assert!(refused.to_string().contains(READ_ONLY), "{refused:#}");
    }

    // The shell lists the children as hidden subagent lineage.
    let shell = rpc
        .subscribe("orchestration.subscribeShell", json!({}))
        .await;
    let snapshot = rpc.next(shell).await;
    let threads = snapshot["snapshot"]["threads"].as_array().unwrap().clone();
    let children: Vec<&Value> = threads
        .iter()
        .filter(|t| t["lineage"]["relationshipToParent"] == "subagent")
        .collect();
    assert_eq!(children.len(), 2, "{snapshot:#}");
    harness.stop().await;
}

/// A stop ends the subagents the stopped turn launched, `interrupted`, even when Claude exits
/// right after.
#[tokio::test]
async fn stopping_the_parent_run_interrupts_its_subagents() {
    let launch_frames: Vec<ReplayStep> = emits("subagent")
        .into_iter()
        .take_while(|step| {
            !matches!(step, ReplayStep::Emit { frame, .. } if frame["subtype"] == "task_progress")
        })
        .collect();
    let mut rest = launch_frames;
    rest.push(ReplayStep::Expect {
        label: "interrupt".into(),
        frame: json!({"type": "control_request", "request_id": "<any>",
                      "request": {"subtype": "interrupt"}}),
        reply: Some(json!({"type": "control_response", "response": {
            "subtype": "success", "request_id": "<request_id>", "response": {}}})),
    });
    rest.push(ReplayStep::Exit);
    let script = script(rest);
    let harness = start_replay(&script).await;
    let repo = init_repo();
    let mut rpc = harness.rpc().await;
    let thread = launch(&mut rpc, repo.path(), "claudeAgent").await;
    let running = wait_for(&mut rpc, &thread, |p| {
        p["subagents"].as_array().is_some_and(|s| s.len() == 2)
    })
    .await;
    let run = running["runs"][0]["id"].clone();
    rpc.ok(
        "orchestration.dispatchCommand",
        json!({"type": "run.interrupt", "commandId": "cmd-stop", "threadId": thread, "runId": run}),
    )
    .await;
    let stopped = wait_for(&mut rpc, &thread, |p| {
        p["runs"][0]["status"] == "interrupted"
            && p["subagents"]
                .as_array()
                .unwrap()
                .iter()
                .all(|s| s["status"] != "running")
    })
    .await;
    for subagent in stopped["subagents"].as_array().unwrap() {
        assert_eq!(subagent["status"], "interrupted", "{subagent:#}");
        let child = rpc
            .ok(
                "orchestration.getThreadProjection",
                json!({"threadId": subagent["childThreadId"]}),
            )
            .await;
        assert_eq!(child["nodes"][0]["status"], "interrupted");
    }
    harness.stop().await;
}

fn native(ctx: &support::fake_provider::TurnCtx) -> NativeSubagent {
    NativeSubagent {
        task_id: "task-left-running".into(),
        provider_turn_id: ctx.provider_turn_id.clone(),
        owner_task_id: None,
        title: Some("Long look".into()),
        prompt: "Look for a long time".into(),
        model: None,
        status: ItemStatus::Running,
        progress: None,
        result: None,
        ordinal: 1,
    }
}

/// A restart ends the subagents the old process left running, `cancelled`.
#[tokio::test]
async fn a_restart_cancels_subagents_left_running() {
    let fake = FakeProvider::new();
    fake.script(|ctx| {
        vec![
            turn_running(ctx),
            Step::Emit(ProviderEvent::SubagentUpdated {
                subagent: native(ctx),
            }),
            Step::Gate("never".into()),
        ]
    });
    let harness = Harness::start_fake(&fake).await;
    let repo = init_repo();
    let mut rpc = harness.rpc().await;
    let thread = launch(&mut rpc, repo.path(), "claudeAgent").await;
    let running = wait_for(&mut rpc, &thread, |p| {
        p["subagents"].as_array().is_some_and(|s| s.len() == 1)
    })
    .await;
    assert_eq!(running["subagents"][0]["status"], "running");
    let child = running["subagents"][0]["childThreadId"].clone();
    drop(rpc);
    let home = harness.stop().await;

    let harness = Harness::start_fake_in(home, &FakeProvider::new()).await;
    let mut rpc = harness.rpc().await;
    let after = wait_for(&mut rpc, &thread, |p| {
        p["subagents"][0]["status"] == "cancelled"
    })
    .await;
    let card = after["turnItems"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["type"] == "subagent")
        .unwrap();
    assert_eq!(card["status"], "cancelled");
    let child = rpc
        .ok(
            "orchestration.getThreadProjection",
            json!({"threadId": child}),
        )
        .await;
    assert_eq!(child["nodes"][0]["status"], "cancelled");
    harness.stop().await;
}
