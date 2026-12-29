//! A thread moved to another provider, against a real server: what each provider is told, which
//! session is open, and what a client may see of the handoff. Modelled on T3's
//! `ProviderSwitch.integration.test.ts`.

mod support;

use std::time::Duration;

use kiln_protocol::ids::ThreadId;
use kiln_providers::events::ProviderEvent;
use kiln_providers::provider::NativeThread;
use kiln_store::{EffectStatus, NewEffect, Store};
use serde_json::{Value, json};
use support::fake_provider::*;
use support::mcp::Mcp;
use support::rpc::Rpc;
use support::{Harness, init_repo};

const INSTANCES: [(&str, &str); 2] = [("claudeAgent", "claudeAgent"), ("codex", "codex")];
const CONTINUE: &str = "\n\nUser message:\nContinue";

struct Scene {
    fake: FakeProvider,
    harness: Harness,
    rpc: Rpc,
    _repo: tempfile::TempDir,
    sent: usize,
}

/// A thread `t-1` on Codex.
async fn scene() -> Scene {
    let fake = FakeProvider::new();
    let harness = Harness::start_fakes(&fake, &INSTANCES).await;
    let repo = init_repo();
    let mut rpc = harness.rpc().await;
    rpc.ok(
        "projects.mutate",
        json!({"type": "project.create", "commandId": "p", "projectId": "project-1",
               "title": "Demo", "workspaceRoot": repo.path().display().to_string()}),
    )
    .await;
    rpc.ok(
        "orchestration.dispatchCommand",
        json!({"type": "thread.create", "createdBy": "user", "creationSource": "web",
               "commandId": "c", "threadId": "t-1", "projectId": "project-1", "title": "Switch",
               "modelSelection": selection("codex"), "runtimeMode": "full-access",
               "interactionMode": "default", "branch": null, "worktreePath": null}),
    )
    .await;
    Scene {
        fake,
        harness,
        rpc,
        _repo: repo,
        sent: 0,
    }
}

fn selection(instance: &str) -> Value {
    json!({"instanceId": instance, "model": "fake-model"})
}

impl Scene {
    async fn dispatch(&mut self, instance: &str, text: &str) -> Result<Value, Value> {
        self.sent += 1;
        let id = format!("m-{}", self.sent);
        self.rpc
            .call(
                "orchestration.dispatchCommand",
                json!({"type": "message.dispatch", "commandId": id, "createdBy": "user",
                       "creationSource": "web", "threadId": "t-1", "messageId": id, "text": text,
                       "attachments": [], "modelSelection": selection(instance),
                       "dispatchMode": {"type": "start_immediately"}}),
            )
            .await
    }

    async fn wait(&mut self, ready: impl Fn(&Value) -> bool) -> Value {
        let mut last = Value::Null;
        for _ in 0..200 {
            last = self
                .rpc
                .ok(
                    "orchestration.getThreadProjection",
                    json!({"threadId": "t-1"}),
                )
                .await;
            if ready(&last) {
                return last;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("the thread never reached the expected state: {last:#}");
    }

    /// Sends a message to `instance`, waits for its run to end as `status`, and returns the
    /// prompt the provider was given.
    async fn run(&mut self, instance: &str, text: &str, status: &str) -> String {
        let runs = self.wait(|_| true).await["runs"].as_array().unwrap().len();
        self.dispatch(instance, text).await.unwrap();
        self.wait(|p| {
            p["runs"][runs]["status"] == status
                && (status != "completed" || p["runs"][runs]["checkpointId"].is_string())
        })
        .await;
        self.fake
            .turns()
            .last()
            .map(|t| t.text.clone())
            .unwrap_or_default()
    }

    fn store(&self) -> Store {
        Store::open(self.harness.home.path().join("state.sqlite")).unwrap()
    }
}

fn detach(session: &str) -> NewEffect {
    NewEffect {
        command_id: None,
        effect_id: "replayed-detach".into(),
        thread_id: ThreadId::new("t-1"),
        effect_type: "provider-session.detach".into(),
        payload: json!({"type": "provider-session.detach", "providerSessionId": session,
                        "detail": null}),
    }
}

async fn effect_done(store: &Store, id: &str) {
    for _ in 0..200 {
        if store
            .effect(id)
            .unwrap()
            .is_some_and(|effect| effect.status == EffectStatus::Succeeded)
        {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("the effect never ran: {:?}", store.effect(id).unwrap());
}

#[tokio::test]
async fn each_provider_is_told_once_what_it_missed() {
    let mut scene = scene().await;
    scene.fake.script(|ctx| reply(ctx, "codex-answer"));
    let first = scene.run("codex", "remember-alpha", "completed").await;
    assert_eq!(first, "remember-alpha");

    scene.fake.script(|ctx| reply(ctx, "claude-answer"));
    let second = scene.run("claudeAgent", "Continue", "completed").await;
    assert!(second.starts_with("Context handoff (full_thread_summary):"));
    assert!(second.ends_with(CONTINUE), "{second}");
    assert_eq!(second.matches("remember-alpha").count(), 1);
    assert_eq!(second.matches("codex-answer").count(), 1);

    let third = scene.run("codex", "Continue", "completed").await;
    assert!(third.starts_with("Context handoff (delta_since_target_last_seen):"));
    assert!(third.ends_with(CONTINUE), "{third}");
    assert_eq!(third.matches("claude-answer").count(), 1);
    assert!(!third.contains("remember-alpha") && !third.contains("codex-answer"));

    // Staying put owes nothing.
    assert_eq!(scene.run("codex", "more", "completed").await, "more");

    let opened = scene.fake.opened();
    assert_eq!(opened.len(), 3);
    assert_eq!(
        opened[2].native_thread,
        NativeThread::Resume(opened[0].native_thread.id().to_owned())
    );
    // The handoff brought the history, so the system prompt does not repeat it.
    assert!(opened.iter().all(|o| o.append_system_prompt.is_none()));
    // The message itself is stored as it was written.
    let projection = scene.wait(|_| true).await;
    let texts: Vec<_> = projection["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "user")
        .map(|m| m["text"].as_str().unwrap())
        .collect();
    assert_eq!(texts, ["remember-alpha", "Continue", "Continue", "more"]);
}

#[tokio::test]
async fn a_refused_prompts_handoff_goes_with_the_next_one() {
    let mut scene = scene().await;
    scene.run("codex", "remember-alpha", "completed").await;
    scene.fake.fail_start_with("no");
    let refused = scene.run("claudeAgent", "Continue", "failed").await;
    assert!(refused.contains("remember-alpha"));
    let next = scene.run("claudeAgent", "Continue", "completed").await;
    assert_eq!(next.matches("remember-alpha").count(), 1);
    assert!(next.ends_with(CONTINUE));
    assert_eq!(scene.run("claudeAgent", "more", "completed").await, "more");
}

#[tokio::test]
async fn a_slash_command_goes_alone_and_the_handoff_follows() {
    let mut scene = scene().await;
    scene.run("codex", "remember-alpha", "completed").await;
    assert_eq!(
        scene
            .run("claudeAgent", "/implement do X", "completed")
            .await,
        "/implement do X"
    );
    assert!(scene.fake.opened()[1].append_system_prompt.is_none());
    let next = scene.run("claudeAgent", "Continue", "completed").await;
    assert_eq!(next.matches("remember-alpha").count(), 1);
    assert!(next.ends_with(CONTINUE));
}

#[tokio::test]
async fn a_message_starting_with_a_path_gets_the_handoff_at_once() {
    let mut scene = scene().await;
    scene.run("codex", "remember-alpha", "completed").await;
    let prompt = scene
        .run("claudeAgent", "/usr/lib/foo is broken", "completed")
        .await;
    assert!(prompt.contains("remember-alpha"));
    assert!(prompt.ends_with("\n\nUser message:\n/usr/lib/foo is broken"));
}

#[tokio::test]
async fn a_request_that_leaves_no_room_fails_and_the_handoff_waits() {
    let mut scene = scene().await;
    scene.run("codex", "remember-alpha", "completed").await;
    // The default window is 128,000, a quarter of it kept for work.
    let long = "x".repeat(97_000);
    scene.run("claudeAgent", &long, "failed").await;
    assert_eq!(scene.fake.turns().len(), 1);
    let projection = scene.wait(|_| true).await;
    assert!(
        projection.to_string().contains(
            "The request leaves too little context for a provider handoff. Shorten the request or use a larger-context model; the current request has not been truncated."
        )
    );
    let next = scene.run("claudeAgent", "Continue", "completed").await;
    assert!(next.contains("remember-alpha"));
}

#[tokio::test]
async fn the_old_session_closes_at_the_switch_and_a_replayed_detach_spares_the_new_one() {
    let mut scene = scene().await;
    scene.run("codex", "remember-alpha", "completed").await;
    let before = scene.wait(|_| true).await;
    let old = before["providerThreads"][0]["providerSessionId"]
        .as_str()
        .unwrap()
        .to_owned();
    scene
        .rpc
        .ok(
            "orchestration.dispatchCommand",
            json!({"type": "provider.switch", "commandId": "s", "threadId": "t-1",
                   "modelSelection": selection("claudeAgent")}),
        )
        .await;
    // Before anything is sent to the new provider.
    let codex = scene.fake.opened()[0].native_thread.id().to_owned();
    for _ in 0..200 {
        if !scene.fake.closed().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(scene.fake.closed(), std::slice::from_ref(&codex));

    scene.run("claudeAgent", "Continue", "completed").await;
    let store = scene.store();
    store.enqueue_effect(&detach(&old)).unwrap();
    // The outbox is read when something new is written to it.
    assert_eq!(scene.run("claudeAgent", "more", "completed").await, "more");
    effect_done(&store, "replayed-detach").await;
    assert_eq!(scene.run("claudeAgent", "last", "completed").await, "last");
    assert_eq!(scene.fake.closed(), [codex]);
    assert_eq!(scene.fake.opened().len(), 2);
}

#[tokio::test]
async fn a_switch_survives_a_restart_before_its_effect_ran() {
    let mut scene = scene().await;
    scene.run("codex", "remember-alpha", "completed").await;
    let before = scene.wait(|_| true).await;
    let old = before["providerThreads"][0]["providerSessionId"]
        .as_str()
        .unwrap()
        .to_owned();
    scene
        .rpc
        .ok(
            "orchestration.dispatchCommand",
            json!({"type": "provider.switch", "commandId": "s", "threadId": "t-1",
                   "modelSelection": selection("claudeAgent")}),
        )
        .await;
    let home = scene.harness.stop().await;
    let store = Store::open(home.path().join("state.sqlite")).unwrap();
    store.enqueue_effect(&detach(&old)).unwrap();

    scene.harness = Harness::start_fakes_in(home, &scene.fake, &INSTANCES).await;
    scene.rpc = scene.harness.rpc().await;
    effect_done(&store, "replayed-detach").await;
    let prompt = scene.run("claudeAgent", "Continue", "completed").await;
    assert_eq!(prompt.matches("remember-alpha").count(), 1);
}

#[tokio::test]
async fn background_work_keeps_the_provider_until_it_ends() {
    let mut scene = scene().await;
    scene.fake.script(|ctx| {
        let mut steps = vec![Step::Emit(ProviderEvent::BackgroundTasksUpdated {
            tasks: vec![kiln_providers::background::BackgroundTask {
                task_id: "shell-1".into(),
                kind: kiln_providers::background::BackgroundKind::Command,
                description: None,
                tool_use_id: None,
                awaited: false,
            }],
        })];
        steps.extend(reply(ctx, "ok"));
        steps
    });
    scene.run("codex", "remember-alpha", "completed").await;
    let row = |p: &Value| p["thread"].clone();
    let before = row(&scene.wait(|_| true).await);
    let refused = scene.dispatch("claudeAgent", "Continue").await.unwrap_err();
    assert!(
        refused.to_string().contains(
            "The previous provider is still running background agents or commands, and switching would end them."
        ),
        "{refused:#}"
    );
    assert_eq!(row(&scene.wait(|_| true).await), before);
    assert!(scene.fake.closed().is_empty());

    scene.fake.script(|ctx| {
        let mut steps = vec![Step::Emit(ProviderEvent::BackgroundTasksUpdated {
            tasks: Vec::new(),
        })];
        steps.extend(reply(ctx, "ok"));
        steps
    });
    scene.run("codex", "wait", "completed").await;
    let prompt = scene.run("claudeAgent", "Continue", "completed").await;
    assert!(prompt.contains("remember-alpha"));
}

/// It went with the server. The provider's next session, here after a turn on another one, does
/// not run it.
#[tokio::test]
async fn background_work_from_before_a_restart_does_not_keep_the_provider() {
    let mut scene = scene().await;
    scene.fake.script(|ctx| {
        let mut steps = vec![Step::Emit(ProviderEvent::BackgroundTasksUpdated {
            tasks: vec![kiln_providers::background::BackgroundTask {
                task_id: "shell-1".into(),
                kind: kiln_providers::background::BackgroundKind::Command,
                description: None,
                tool_use_id: None,
                awaited: false,
            }],
        })];
        steps.extend(reply(ctx, "ok"));
        steps
    });
    scene.run("codex", "remember-alpha", "completed").await;
    let home = scene.harness.stop().await;
    scene.harness = Harness::start_fakes_in(home, &scene.fake, &INSTANCES).await;
    scene.rpc = scene.harness.rpc().await;

    scene.run("claudeAgent", "Continue", "completed").await;
    scene.run("codex", "Go on", "completed").await;
    scene.run("claudeAgent", "Continue", "completed").await;
}

/// No key a client must not be sent, anywhere below `value`.
fn assert_stripped(place: &str, value: &Value) {
    let mut found = 0;
    walk(value, &mut |object| {
        if object.get("strategy").is_some() && object.get("transferId").is_some() {
            found += 1;
            assert!(object.get("history").is_none(), "{place}: {object:?}");
            assert!(object.get("delivery").is_none(), "{place}: {object:?}");
            assert_eq!(object["summaryText"], "", "{place}");
        }
        if object.get("type").is_some_and(|t| t == "handoff") {
            found += 1;
            assert!(object.get("summary").is_none(), "{place}: {object:?}");
        }
    });
    assert!(found > 0, "{place} shows no handoff");
    assert!(
        !value.to_string().contains("Provider context handoff."),
        "{place} shows handoff text"
    );
}

fn walk(value: &Value, visit: &mut impl FnMut(&serde_json::Map<String, Value>)) {
    match value {
        Value::Object(object) => {
            visit(object);
            object.values().for_each(|v| walk(v, visit));
        }
        Value::Array(items) => items.iter().for_each(|v| walk(v, visit)),
        _ => {}
    }
}

#[tokio::test]
async fn clients_never_see_the_history_a_handoff_carries() {
    let mut scene = scene().await;
    scene.run("codex", "remember-alpha", "completed").await;
    scene.run("claudeAgent", "Continue", "completed").await;

    assert_stripped("projection", &scene.wait(|_| true).await);
    let mut rpc = scene.harness.rpc().await;
    let stream = rpc
        .subscribe("orchestration.subscribeThread", json!({"threadId": "t-1"}))
        .await;
    let snapshot = rpc.collect(stream, Duration::from_millis(500)).await;
    assert_stripped("snapshot", &json!(snapshot));
    let replayed = rpc
        .subscribe(
            "orchestration.subscribeThread",
            json!({"threadId": "t-1", "afterSequence": 1}),
        )
        .await;
    let replayed = rpc.collect(replayed, Duration::from_millis(500)).await;
    assert_stripped("replay", &json!(replayed));

    let token = scene.harness.exchange(&scene.harness.pair(None)).await;
    for path in ["", "/bounded"] {
        let body: Value = scene
            .harness
            .http
            .get(
                scene
                    .harness
                    .url(&format!("/api/orchestration/threads/t-1{path}")),
            )
            .bearer_auth(&token)
            .header("x-t3-orchestration-protocol", "2")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_stripped(&format!("http {path}"), &body);
    }

    // An agent reading the thread, while its own turn is live.
    scene.fake.script(|ctx| hold_at(ctx, "read", "done"));
    scene.dispatch("claudeAgent", "hold").await.unwrap();
    scene.wait(|p| p["runs"][2]["status"] == "running").await;
    let config = scene.fake.opened()[1].mcp.clone().unwrap();
    let mut mcp = Mcp::connect(&config.endpoint, &config.authorization_header).await;
    for view in ["messages", "activity"] {
        let read = mcp
            .tool("t3_thread_read", json!({"threadId": "t-1", "view": view}))
            .await
            .unwrap();
        assert!(
            !read.to_string().contains("Provider context handoff."),
            "{read:#}"
        );
    }
    scene.fake.release("read");
}

/// The event types of a real T3 server for a message to another provider
/// (`provider_switch_oracle.rs`), and the fields it gives each record of the handoff.
#[tokio::test]
async fn a_switch_commits_what_t3_commits() {
    let captured: Value = serde_json::from_str(include_str!(
        "../../../docs/reference/fixtures/ws/oracle/provider-switch.json"
    ))
    .unwrap();
    let mut scene = scene().await;
    scene.run("codex", "remember-alpha", "completed").await;
    let mut rpc = scene.harness.rpc().await;
    let stream = rpc
        .subscribe("orchestration.subscribeThread", json!({"threadId": "t-1"}))
        .await;
    rpc.next(stream).await;
    scene.dispatch("claudeAgent", "Continue").await.unwrap();
    let mut events = Vec::new();
    while events
        .last()
        .is_none_or(|e: &Value| e["type"] != "provider-session.detached")
    {
        let frame = rpc.next(stream).await;
        if frame["kind"] == "event" {
            events.push(frame["event"].clone());
        }
    }
    // Kiln makes a thread's checkpoint scope once, with its first run.
    let expected: Vec<&Value> = captured["messageToAnotherProvider"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["type"] != "checkpoint-scope.created")
        .collect();
    let types = |events: &[&Value]| -> Vec<String> {
        events
            .iter()
            .map(|e| e["type"].as_str().unwrap().to_owned())
            .collect()
    };
    let ours: Vec<&Value> = events.iter().collect();
    assert_eq!(types(&ours), types(&expected));
    let keys = |value: &Value| -> Vec<String> {
        let mut keys: Vec<_> = value.as_object().unwrap().keys().cloned().collect();
        keys.sort();
        keys
    };
    for (ours, theirs) in ours.iter().zip(&expected) {
        let (ours, theirs) = (&ours["payload"], &theirs["payload"]);
        let handoff = ours["type"] == "provider_handoff"
            || ours["type"] == "handoff"
            || ours.get("transferId").is_some();
        if handoff {
            assert_eq!(keys(ours), keys(theirs));
            for field in ["status", "strategy", "title", "summaryText", "createdBy"] {
                assert_eq!(ours[field], theirs[field], "{field}");
            }
        }
    }
}
