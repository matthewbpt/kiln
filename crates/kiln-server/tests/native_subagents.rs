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
use kiln_providers::codex::replay::SocketReplay;
use kiln_providers::codex::socket::SocketLauncher;
use kiln_providers::events::{ItemStatus, NativeSubagent, ProviderEvent};
use kiln_providers::models::ProviderModel;
use kiln_providers::provider::{ProviderAdapter, ProviderInstance};
use kiln_providers::replay::{ReplayScript, ReplayStep};
use kiln_providers::transport::Launcher;
use kiln_server::control::{self, Reply, Request, Work};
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

struct CodexReplayInstance(Arc<kiln_providers::codex::CodexAdapter>);

#[async_trait::async_trait]
impl ProviderInstance for CodexReplayInstance {
    fn id(&self) -> &str {
        "codex"
    }

    fn adapter(&self) -> Arc<dyn ProviderAdapter> {
        self.0.clone()
    }

    async fn list_models(&self, _: PathBuf) -> kiln_providers::error::Result<Vec<ProviderModel>> {
        Ok(Vec::new())
    }
}

async fn start_codex(script: &ReplayScript) -> Harness {
    start_codex_in(tempfile::tempdir().unwrap(), script).await
}

async fn start_codex_in(home: tempfile::TempDir, script: &ReplayScript) -> Harness {
    // `native_subagents_socket` includes this file.
    let launcher: Arc<dyn Launcher> = if env!("CARGO_CRATE_NAME").ends_with("_socket") {
        let codex = SocketReplay(script.clone());
        Arc::new(SocketLauncher::new(Arc::new(codex)))
    } else {
        Arc::new(script.clone())
    };
    let mut options = support::options(home.path());
    options.providers = kiln_server::providers::ProviderSetup::Explicit(vec![
        kiln_server::providers::ProviderInstanceSpec {
            instance_id: "codex".into(),
            driver: "codex".into(),
            display_name: "Codex (replay)".into(),
            instance: Arc::new(CodexReplayInstance(Arc::new(
                kiln_providers::codex::CodexAdapter::new(Default::default(), launcher),
            ))),
            models: vec![],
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

fn codex_fixture(name: &str) -> String {
    std::fs::read_to_string(format!(
        "{}/../kiln-providers/tests/fixtures/codex/{name}.ndjson",
        env!("CARGO_MANIFEST_DIR")
    ))
    .unwrap()
    .lines()
    .map(|line| {
        let mut entry: Value = serde_json::from_str(line).unwrap();
        if entry["type"] == "expect_outbound" && entry["frame"]["method"] == "thread/start" {
            // The server adds this instance's MCP endpoint and authorization.
            let config = &mut entry["frame"]["params"]["config"];
            config["mcp_servers.t3-code"] = json!("<any>");
            config["mcp_servers.t3-code-direct"] = json!("<any>");
        }
        entry.to_string()
    })
    .collect::<Vec<_>>()
    .join("\n")
}

async fn launch_codex(
    rpc: &mut Rpc,
    repo: &std::path::Path,
    replay: &kiln_providers::codex::replay::CodexReplay,
    mode: &str,
) -> String {
    rpc.ok(
        "projects.mutate",
        json!({"type": "project.create", "commandId": "cmd-project", "projectId": "project-1",
               "title": "Demo", "workspaceRoot": repo}),
    )
    .await;
    rpc.ok(
        "orchestration.launchThread",
        json!({
            "commandId": "cmd-launch", "projectId": "project-1",
            "title": format!("Replay fixture: {}", replay.scenario()),
            "modelSelection": {"instanceId": "codex", "model": replay.model()},
            "runtimeMode": mode, "interactionMode": "default",
            "workspaceStrategy": {"type": "root"},
            "initialMessage": {"text": replay.prompts()[0], "attachments": []},
        }),
    )
    .await["threadId"]
        .as_str()
        .unwrap()
        .to_owned()
}

async fn assert_codex_child(
    rpc: &mut Rpc,
    parent: &Value,
    row: &Value,
    root_id: &str,
    turn_count: usize,
) -> Value {
    let child_id = row["childThreadId"].as_str().unwrap();
    let child = wait_for(rpc, child_id, |p| {
        p["providerTurns"].as_array().is_some_and(|turns| {
            turns.len() == turn_count && turns.iter().all(|turn| turn["status"] == "completed")
        })
    })
    .await;
    assert_eq!(
        child["thread"]["lineage"]["parentThreadId"],
        parent["thread"]["id"]
    );
    assert_eq!(child["thread"]["lineage"]["rootThreadId"], root_id);
    assert_eq!(
        child["thread"]["lineage"]["relationshipToParent"],
        "subagent"
    );
    assert_eq!(child["thread"]["creationSource"], "provider");
    assert_eq!(
        child["thread"]["forkedFrom"],
        json!({"type": "node", "nodeId": row["id"]})
    );
    assert_eq!(child["runs"], json!([]));
    assert_eq!(child["runtimeRequests"], json!([]));
    assert_eq!(
        child["thread"]["activeProviderThreadId"],
        row["providerThreadId"]
    );
    let provider = child["providerThreads"]
        .as_array()
        .unwrap()
        .iter()
        .find(|thread| thread["id"] == row["providerThreadId"])
        .unwrap();
    assert_eq!(provider["status"], "idle");
    assert_eq!(provider["appThreadId"], child_id);
    assert!(provider["ownerNodeId"].is_null());
    assert_eq!(
        provider["forkedFrom"]["providerThreadId"],
        parent["thread"]["activeProviderThreadId"]
    );
    let launching_provider = parent["providerThreads"]
        .as_array()
        .unwrap()
        .iter()
        .find(|thread| thread["id"] == provider["forkedFrom"]["providerThreadId"])
        .unwrap();
    assert!(provider["providerSessionId"].is_string());
    assert_eq!(
        provider["providerSessionId"],
        launching_provider["providerSessionId"]
    );
    let roots: Vec<_> = child["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|node| node["kind"] == "root_turn")
        .collect();
    assert_eq!(roots.len(), turn_count);
    for turn in child["providerTurns"].as_array().unwrap() {
        let root = roots
            .iter()
            .find(|node| node["id"] == turn["nodeId"])
            .unwrap();
        assert_eq!(root["providerTurnId"], turn["id"]);
        assert_eq!(root["providerThreadId"], provider["id"]);
        assert_eq!(root["status"], "completed");
        assert!(root["runId"].is_null());
        assert!(turn["runAttemptId"].is_null());
    }
    let card = parent["turnItems"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["type"] == "subagent" && item["subagentId"] == row["id"])
        .unwrap();
    assert_eq!(card["result"], row["result"]);
    assert_eq!(card["providerThreadId"], provider["id"]);
    assert_eq!(card["childThreadId"], child_id);
    assert_eq!(row["origin"], "provider_native");
    assert_eq!(row["driver"], "codex");
    assert_eq!(row["status"], "completed");
    assert!(
        child["turnItems"]
            .as_array()
            .unwrap()
            .iter()
            .all(|item| item["runId"].is_null())
    );
    child
}

#[tokio::test]
async fn codex_fixtures_project_read_only_children_and_nested_lineage() {
    for name in [
        "subagent",
        "subagent_v2",
        "subagent_v2_nested",
        "subagent_continue",
    ] {
        let repo = init_repo();
        let replay = kiln_providers::codex::replay::CodexReplay::parse(
            &codex_fixture(name),
            repo.path().to_str().unwrap(),
        )
        .unwrap();
        let harness = start_codex(&replay.script).await;
        let mut rpc = harness.rpc().await;
        let root = launch_codex(&mut rpc, repo.path(), &replay, "full-access").await;
        let mut projection =
            wait_for(&mut rpc, &root, |p| p["runs"][0]["status"] == "completed").await;
        if name == "subagent_continue" {
            rpc.ok(
                "orchestration.dispatchCommand",
                json!({
                    "type": "message.dispatch", "commandId": "continue", "threadId": root,
                    "messageId": "continue", "text": replay.prompts()[1], "attachments": [],
                    "createdBy": "user", "creationSource": "web",
                    "dispatchMode": {"type": "queue_after_active"},
                }),
            )
            .await;
            projection = wait_for(&mut rpc, &root, |p| p["runs"][1]["status"] == "completed").await;
            assert_eq!(
                projection["subagents"][0]["runId"],
                projection["runs"][1]["id"]
            );
            assert_eq!(
                projection["subagents"][0]["result"],
                "continued subagent response"
            );
        }
        replay.script.finished().await.unwrap();
        assert!(!types(&projection).contains(&"dynamic_tool"));
        assert_eq!(
            projection["subagents"].as_array().unwrap().len(),
            if name == "subagent" { 2 } else { 1 }
        );

        for row in projection["subagents"].as_array().unwrap() {
            let child = assert_codex_child(
                &mut rpc,
                &projection,
                row,
                &root,
                if name == "subagent_continue" { 2 } else { 1 },
            )
            .await;
            let kinds = types(&child);
            match name {
                "subagent" => {
                    for kind in [
                        "user_message",
                        "reasoning",
                        "command_execution",
                        "assistant_message",
                    ] {
                        assert!(kinds.contains(&kind), "{kinds:?}");
                    }
                    assert_eq!(child["turnItems"][0]["ordinal"], 100);
                    assert_eq!(child["turnItems"][0]["text"], row["prompt"]);
                }
                "subagent_v2" => {
                    assert_eq!(kinds, ["assistant_message"]);
                    assert_eq!(row["result"], "Hello.");
                    assert_eq!(row["title"], "/root/say_hello");
                    let parent_usage = &projection["providerTurns"][0]["turnTokenUsage"];
                    assert_eq!(parent_usage["usageStatus"], "complete");
                    assert_eq!(parent_usage["outputTokens"], 69);
                    assert_eq!(parent_usage["models"], json!(["gpt-6-luna"]));
                    let child_usage = &child["providerTurns"][0]["turnTokenUsage"];
                    assert_eq!(child_usage["usageStatus"], "complete");
                    assert_eq!(child_usage["outputTokens"], 6);
                    assert!(child_usage.get("models").is_none());
                }
                "subagent_continue" => {
                    let turns = child["providerTurns"].as_array().unwrap();
                    assert_ne!(turns[0]["nodeId"], turns[1]["nodeId"]);
                    assert_eq!(
                        kinds.iter().filter(|kind| **kind == "user_message").count(),
                        2
                    );
                    assert!(child["turnItems"].as_array().unwrap().iter().any(|item| {
                        item["type"] == "user_message"
                            && item["text"] == "Reply exactly: continued subagent response"
                            && item["providerTurnId"] == turns[1]["id"]
                    }));
                }
                _ => {
                    let second =
                        assert_codex_child(&mut rpc, &child, &child["subagents"][0], &root, 1)
                            .await;
                    let leaf =
                        assert_codex_child(&mut rpc, &second, &second["subagents"][0], &root, 1)
                            .await;
                    assert!(child["subagents"][0]["runId"].is_null());
                    assert!(second["subagents"][0]["runId"].is_null());
                    assert!(types(&leaf).contains(&"assistant_message"));
                }
            }

            let child_id = child["thread"]["id"].as_str().unwrap();
            let stream = rpc
                .subscribe(
                    "orchestration.subscribeThread",
                    json!({"threadId": child_id}),
                )
                .await;
            let snapshot = rpc.next(stream).await;
            assert_eq!(
                snapshot["projection"]["thread"]["id"], child_id,
                "{snapshot:#}"
            );
            let refusal = rpc
                .call("orchestration.dispatchCommand", send_to(child_id))
                .await
                .unwrap_err();
            assert!(refusal.to_string().contains(READ_ONLY));
        }
        let shell = rpc
            .subscribe("orchestration.subscribeShell", json!({}))
            .await;
        let snapshot = rpc.next(shell).await;
        let children: Vec<_> = snapshot["snapshot"]["threads"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|thread| thread["lineage"]["relationshipToParent"] == "subagent")
            .collect();
        assert_eq!(
            children.len(),
            match name {
                "subagent" => 2,
                "subagent_v2_nested" => 3,
                _ => 1,
            }
        );
        assert!(
            children
                .iter()
                .all(|thread| thread["status"] == "completed")
        );
        assert_runless_history(&harness);
        harness.stop().await;
    }
}

#[tokio::test]
async fn codex_child_and_grandchild_approvals_answer_the_native_request() {
    for name in ["subagent_v2_approval", "subagent_v2_nested_approval"] {
        let repo = init_repo();
        let replay = kiln_providers::codex::replay::CodexReplay::parse(
            &codex_fixture(name),
            repo.path().to_str().unwrap(),
        )
        .unwrap();
        let harness = start_codex(&replay.script).await;
        let mut rpc = harness.rpc().await;
        let root = launch_codex(&mut rpc, repo.path(), &replay, "approval-required").await;
        let pending = wait_for(&mut rpc, &root, |p| {
            p["runtimeRequests"][0]["status"] == "pending"
        })
        .await;
        let request = &pending["runtimeRequests"][0];
        let node = pending["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|n| n["id"] == request["nodeId"])
            .unwrap();
        assert_eq!(node["kind"], "approval_request");
        assert_eq!(node["parentNodeId"], pending["subagents"][0]["id"]);
        assert_eq!(node["runId"], pending["runs"][0]["id"]);
        let turn = pending["providerTurns"]
            .as_array()
            .unwrap()
            .iter()
            .find(|turn| turn["id"] == request["providerTurnId"])
            .unwrap();
        assert_eq!(turn["runAttemptId"], pending["runs"][0]["activeAttemptId"]);
        let shell = rpc
            .subscribe("orchestration.subscribeShell", json!({}))
            .await;
        let snapshot = rpc.next(shell).await;
        let shells = snapshot["snapshot"]["threads"].as_array().unwrap();
        let parent_shell = shells.iter().find(|thread| thread["id"] == root).unwrap();
        assert_eq!(parent_shell["pendingRuntimeRequest"]["id"], request["id"]);
        for child_shell in shells.iter().filter(|thread| thread["id"] != root) {
            assert!(child_shell["pendingRuntimeRequest"].is_null());
            assert_eq!(child_shell["status"], "running");
        }
        rpc.ok(
            "orchestration.dispatchCommand",
            json!({
                "type": "runtime-request.respond", "commandId": "approve-child", "threadId": root,
                "requestId": request["id"], "decision": "accept",
            }),
        )
        .await;
        replay.script.finished().await.unwrap();
        let final_state =
            wait_for(&mut rpc, &root, |p| p["runs"][0]["status"] == "completed").await;
        assert_eq!(final_state["runtimeRequests"][0]["status"], "resolved");
        assert_eq!(final_state["runtimeRequests"][0]["decision"], "accept");
        let row = &final_state["subagents"][0];
        assert_eq!(row["result"], "Written.");
        let child = assert_codex_child(&mut rpc, &final_state, row, &root, 1).await;
        let writer = if name == "subagent_v2_nested_approval" {
            assert_codex_child(&mut rpc, &child, &child["subagents"][0], &root, 1).await
        } else {
            child
        };
        let command = writer["turnItems"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["type"] == "command_execution")
            .unwrap();
        assert_eq!(command["status"], "completed");
        assert!(!types(&writer).contains(&"approval_request"));
        assert_runless_history(&harness);
        harness.stop().await;
    }
}

/// Holds the recorded root, child and grandchild turns open just before the approval.
fn assert_runless_history(harness: &Harness) {
    use kiln_protocol::orchestration::{EventBody, NodeKind, TurnItemBody};
    let events: Vec<_> = harness
        .server
        .orchestrator()
        .store()
        .read_events_after(0, None, None)
        .unwrap()
        .into_iter()
        .filter_map(|logged| logged.into_stored())
        .map(|stored| stored.event)
        .collect();
    for child in events.iter().filter_map(|event| match &event.body {
        EventBody::ThreadCreated(thread)
            if kiln_domain::is_provider_native_subagent_thread(thread) =>
        {
            Some(thread)
        }
        _ => None,
    }) {
        let own: Vec<_> = events
            .iter()
            .filter(|event| event.thread_id == child.id)
            .collect();
        assert!(own.iter().all(|event| event.run_id.is_none()));
        let roots: Vec<_> = own
            .iter()
            .enumerate()
            .filter_map(|(index, event)| match &event.body {
                EventBody::NodeUpdated(node) if node.kind == NodeKind::RootTurn => {
                    Some((index, node.status))
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            roots[0].1,
            kiln_protocol::orchestration::NodeStatus::Running
        );
        let first_item = own.iter().position(|event| matches!(&event.body,
            EventBody::TurnItemUpdated(item) if item.known().is_some_and(|item| !matches!(item.body, TurnItemBody::UserMessage(_)))
        )).unwrap();
        assert!(roots[0].0 < first_item);
        let activity = |value: Value| {
            let status = value.as_str().unwrap();
            if matches!(status, "idle" | "pending" | "running" | "waiting") {
                "active".to_owned()
            } else {
                status.to_owned()
            }
        };
        let mut root_activity: Vec<_> = roots
            .iter()
            .map(|(_, status)| activity(json!(status)))
            .collect();
        root_activity.dedup();
        let mut row_activity: Vec<_> = events
            .iter()
            .filter_map(|event| match &event.body {
                EventBody::SubagentUpdated(row)
                    if row.child_thread_id.as_ref() == Some(&child.id) =>
                {
                    Some(activity(json!(row.status)))
                }
                _ => None,
            })
            .collect();
        row_activity.dedup();
        assert_eq!(root_activity, row_activity, "{}", child.id);
    }
}

fn codex_nested_running() -> Vec<Value> {
    let mut started = 0;
    codex_fixture("subagent_v2_nested_approval")
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .take_while(|entry| {
            if started == 3 {
                return false;
            }
            if entry["frame"]["method"] == "turn/started" {
                started += 1;
            }
            true
        })
        .collect()
}

fn codex_frames(entries: &[Value]) -> String {
    entries
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n")
}

async fn open_codex_tree(rpc: &mut Rpc, root: &str) -> (Value, Value, Value) {
    let parent = wait_for(rpc, root, |p| p["subagents"][0]["model"].is_string()).await;
    let child_id = parent["subagents"][0]["childThreadId"].as_str().unwrap();
    let child = wait_for(rpc, child_id, |p| p["subagents"][0]["model"].is_string()).await;
    let grandchild_id = child["subagents"][0]["childThreadId"].as_str().unwrap();
    let grandchild = wait_for(rpc, grandchild_id, |p| {
        p["providerTurns"][0]["status"] == "running"
    })
    .await;
    (parent, child, grandchild)
}

/// Neither the child nor the grandchild has a run, and the grandchild has no subagents either.
#[tokio::test]
async fn each_thread_of_a_running_codex_tree_is_work_that_a_stop_cuts_off() {
    let repo = init_repo();
    let replay = kiln_providers::codex::replay::CodexReplay::parse(
        &codex_frames(&codex_nested_running()),
        repo.path().to_str().unwrap(),
    )
    .unwrap();
    let harness = start_codex(&replay.script).await;
    let mut rpc = harness.rpc().await;
    let root = launch_codex(&mut rpc, repo.path(), &replay, "full-access").await;
    open_codex_tree(&mut rpc, &root).await;

    let reply = control::request(harness.home.path(), &Request::Work)
        .await
        .unwrap();
    let work = Work {
        turns: 3,
        ..Work::default()
    };
    assert_eq!(reply, Reply::Work(work));
    harness.stop().await;
}

#[tokio::test]
async fn codex_stop_interrupts_each_native_descendant_turn() {
    let repo = init_repo();
    let mut entries = codex_nested_running();
    let turns: Vec<_> = entries
        .iter()
        .filter(|entry| entry["frame"]["method"] == "turn/started")
        .map(|entry| entry["frame"]["params"].clone())
        .collect();
    for (index, turn) in turns.iter().enumerate() {
        let id = 9 + index;
        entries.push(json!({
            "type": "expect_outbound", "label": "interrupt descendant",
            "frame": {"id": id, "method": "turn/interrupt",
                      "params": {"threadId": turn["threadId"], "turnId": turn["turn"]["id"]}},
        }));
        entries.push(json!({"type": "emit_inbound", "frame": {"id": id, "result": {}}}));
    }
    for mut turn in turns.into_iter().rev() {
        turn["turn"]["status"] = json!("interrupted");
        entries.push(json!({"type": "emit_inbound", "frame": {
            "method": "turn/completed", "params": turn,
        }}));
    }
    let replay = kiln_providers::codex::replay::CodexReplay::parse(
        &codex_frames(&entries),
        repo.path().to_str().unwrap(),
    )
    .unwrap();
    let harness = start_codex(&replay.script).await;
    let mut rpc = harness.rpc().await;
    let root = launch_codex(&mut rpc, repo.path(), &replay, "full-access").await;
    let (parent, child, grandchild) = open_codex_tree(&mut rpc, &root).await;
    rpc.ok(
        "orchestration.dispatchCommand",
        json!({
            "type": "run.interrupt", "commandId": "stop-tree", "threadId": root,
            "runId": parent["runs"][0]["id"],
        }),
    )
    .await;
    replay.script.finished().await.unwrap();
    let stopped = wait_for(&mut rpc, &root, |p| p["runs"][0]["status"] == "interrupted").await;
    assert_eq!(stopped["subagents"][0]["status"], "interrupted");
    let child = wait_for(&mut rpc, child["thread"]["id"].as_str().unwrap(), |p| {
        p["providerTurns"][0]["status"] == "interrupted"
    })
    .await;
    assert_eq!(child["subagents"][0]["status"], "interrupted");
    wait_for(
        &mut rpc,
        grandchild["thread"]["id"].as_str().unwrap(),
        |p| p["providerTurns"][0]["status"] == "interrupted",
    )
    .await;
    harness.stop().await;
}

fn snapshot_codex_home(harness: &Harness) -> tempfile::TempDir {
    // Capture durable state before graceful shutdown can interrupt the children.
    let restart_home = tempfile::tempdir().unwrap();
    rusqlite::Connection::open(harness.home.path().join("state.sqlite"))
        .unwrap()
        .execute(
            "VACUUM INTO ?1",
            [restart_home.path().join("state.sqlite").to_str().unwrap()],
        )
        .unwrap();
    restart_home
}

#[tokio::test]
async fn codex_restart_cancels_runless_turns_at_every_depth() {
    let repo = init_repo();
    let replay = kiln_providers::codex::replay::CodexReplay::parse(
        &codex_frames(&codex_nested_running()),
        repo.path().to_str().unwrap(),
    )
    .unwrap();
    let harness = start_codex(&replay.script).await;
    let mut rpc = harness.rpc().await;
    let root = launch_codex(&mut rpc, repo.path(), &replay, "full-access").await;
    let (_, child, grandchild) = open_codex_tree(&mut rpc, &root).await;
    let restart_home = snapshot_codex_home(&harness);
    drop(rpc);
    harness.stop().await;

    let harness = start_codex_in(restart_home, &replay.script).await;
    let mut rpc = harness.rpc().await;
    wait_for(&mut rpc, &root, |p| {
        p["subagents"][0]["status"] == "cancelled"
    })
    .await;
    let shell = rpc
        .subscribe("orchestration.subscribeShell", json!({}))
        .await;
    let snapshot = rpc.next(shell).await;
    let root_shell = snapshot["snapshot"]["threads"]
        .as_array()
        .unwrap()
        .iter()
        .find(|thread| thread["id"] == root)
        .unwrap();
    assert_eq!(root_shell["pendingBackgroundTasks"], json!([]));
    let child = wait_for(&mut rpc, child["thread"]["id"].as_str().unwrap(), |p| {
        p["subagents"][0]["status"] == "cancelled"
    })
    .await;
    assert_eq!(child["providerTurns"][0]["status"], "cancelled");
    let grandchild = wait_for(
        &mut rpc,
        grandchild["thread"]["id"].as_str().unwrap(),
        |p| p["providerTurns"][0]["status"] == "cancelled",
    )
    .await;
    assert_eq!(grandchild["nodes"][0]["status"], "cancelled");
    harness.stop().await;
}

#[tokio::test]
async fn codex_child_approval_stays_answerable_after_the_root_completes() {
    for already_completed in [false, true] {
        let repo = init_repo();
        let mut frames: Vec<Value> = codex_fixture("subagent_v2_approval")
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let root_end = frames
            .iter()
            .rfind(|entry| entry["frame"]["method"] == "turn/completed")
            .unwrap()
            .clone();
        let ask = frames
            .iter()
            .position(|entry| entry["frame"]["method"] == "item/commandExecution/requestApproval")
            .unwrap();
        frames.truncate(ask + 2);
        let root_end_position = if already_completed { ask } else { ask + 1 };
        frames.insert(root_end_position, root_end);
        frames.push(json!({"type": "runtime_exit", "status": "success"}));
        let replay = kiln_providers::codex::replay::CodexReplay::parse(
            &codex_frames(&frames),
            repo.path().to_str().unwrap(),
        )
        .unwrap();
        let harness = start_codex(&replay.script).await;
        let mut rpc = harness.rpc().await;
        let root = launch_codex(&mut rpc, repo.path(), &replay, "approval-required").await;
        let parent = wait_for(&mut rpc, &root, |p| {
            p["runs"][0]["status"] == "completed" && p["runtimeRequests"][0]["status"] == "pending"
        })
        .await;
        if already_completed {
            let recovered = start_codex_in(snapshot_codex_home(&harness), &replay.script).await;
            let mut recovered_rpc = recovered.rpc().await;
            let after = wait_for(&mut recovered_rpc, &root, |p| {
                p["runtimeRequests"][0]["status"] == "cancelled"
            })
            .await;
            assert_eq!(after["subagents"][0]["status"], "cancelled");
            recovered.stop().await;
        }
        rpc.ok(
            "orchestration.dispatchCommand",
            json!({
                "type": "runtime-request.respond", "commandId": "approve-background-child", "threadId": root,
                "requestId": parent["runtimeRequests"][0]["id"], "decision": "accept",
            }),
        )
        .await;
        replay.script.finished().await.unwrap();
        harness.stop().await;
    }
}

#[tokio::test]
async fn codex_sends_a_wake_message_when_a_direct_child_finishes_after_the_root() {
    let repo = init_repo();
    let mut frames: Vec<Value> = codex_fixture("subagent_v2")
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    frames.retain(|entry| entry["type"] != "runtime_exit");
    let root_end = frames
        .iter()
        .rposition(|entry| entry["frame"]["method"] == "turn/completed")
        .unwrap();
    let root_end = frames.remove(root_end);
    let child_end = frames
        .iter()
        .position(|entry| entry["frame"]["method"] == "turn/completed")
        .unwrap();
    let child_id = frames[child_end]["frame"]["params"]["threadId"].clone();
    frames.insert(child_end, root_end.clone());
    let spawn = frames
        .iter()
        .position(|entry| {
            entry["frame"]["method"] == "item/started"
                && entry["frame"]["params"]["item"]["kind"] == "started"
        })
        .unwrap();
    frames.splice(spawn + 1..spawn + 1, [
        json!({"type": "expect_outbound", "frame": {
            "id": 7, "method": "thread/read", "params": {"threadId": child_id, "includeTurns": false},
        }}),
        json!({"type": "emit_inbound", "frame": {
            "id": 7, "result": {"thread": {"id": child_id, "model": "gpt-6-luna"}},
        }}),
    ]);
    let details = "Subagent completed: /root/say_hello\n\nResult:\nHello.";
    let mut wake = frames
        .iter()
        .find(|entry| {
            entry["type"] == "expect_outbound" && entry["frame"]["method"] == "turn/start"
        })
        .unwrap()
        .clone();
    wake["frame"]["id"] = json!(9);
    wake["frame"]["params"]["input"][0]["text"] = json!(details);
    let mut ended = root_end;
    ended["frame"]["params"]["turn"]["id"] = json!("wake-turn");
    frames.extend([
        json!({"type": "expect_outbound", "frame": {
            "id": 8, "method": "config/read", "params": {"cwd": "<workspace>", "includeLayers": false}
        }}),
        json!({"type": "emit_inbound", "frame": {"id": 8, "result": {"config": {}, "origins": {}}}}),
        wake,
        json!({"type": "emit_inbound", "frame": {"id": 9, "result": {
            "turn": {"id": "wake-turn", "status": "inProgress", "items": [], "error": null},
        }}}),
        ended,
    ]);
    let replay = kiln_providers::codex::replay::CodexReplay::parse(
        &codex_frames(&frames),
        repo.path().to_str().unwrap(),
    )
    .unwrap();
    let harness = start_codex(&replay.script).await;
    let mut rpc = harness.rpc().await;
    let root = launch_codex(&mut rpc, repo.path(), &replay, "full-access").await;
    let parent = wait_for(&mut rpc, &root, |p| p["runs"][1]["status"] == "completed").await;
    replay.script.finished().await.unwrap();
    let wake = parent["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["text"] == details)
        .unwrap();
    assert_eq!(wake["creationSource"], "server");
    assert_eq!(wake["notification"]["source"]["kind"], "subagent");
    assert_eq!(
        wake["notification"]["source"]["childThreadId"],
        parent["subagents"][0]["childThreadId"]
    );
    assert_eq!(wake["notification"]["outcome"], "completed");
    harness.stop().await;
}
