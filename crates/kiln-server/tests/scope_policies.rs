//! The scopes `projects.mutate`, `orchestration.launchThread` and `orchestration.dispatchCommand`
//! need for what their payloads carry (T3's `RpcAuthorization.ts`): scripts need
//! `settings:write`, a provider sign-out prompt needs `providers:manage`.

mod support;

use std::time::Duration;

use kiln_protocol::auth::AuthScope;
use serde_json::{Value, json};
use support::fake_provider::*;
use support::rpc::Rpc;
use support::{Harness, init_repo, launch, project};

const OPERATE: AuthScope = AuthScope::OrchestrationOperate;
const SETTINGS: AuthScope = AuthScope::SettingsWrite;
const PROVIDERS: AuthScope = AuthScope::ProvidersManage;

/// The whole `Exit` of a call refused for lacking `permission`. `requiredScope` is what clients
/// that predate the finer permissions know: here always the base one.
fn denied(permission: &str) -> Value {
    json!({"_tag": "Failure", "cause": [{"_tag": "Fail", "error": {
        "_tag": "EnvironmentAuthorizationError",
        "message": format!("The authenticated token is missing required scope: {permission}."),
        "requiredScope": "orchestration:operate",
        "requiredPermission": permission,
    }}]})
}

/// A session paired with only `scopes` (and reading, which every client has).
async fn client(harness: &Harness, scopes: &[AuthScope]) -> Rpc {
    let mut all = vec![AuthScope::OrchestrationRead];
    all.extend_from_slice(scopes);
    harness.rpc_with(Some(all)).await
}

/// The shell as a client that subscribes now sees it: projects and threads.
async fn shell(harness: &Harness) -> Value {
    let mut rpc = harness.rpc().await;
    let stream = rpc
        .subscribe("orchestration.subscribeShell", json!({}))
        .await;
    rpc.next(stream).await["snapshot"].clone()
}

#[tokio::test]
async fn saving_project_scripts_needs_settings_write() {
    let harness = Harness::start().await;
    let repo = init_repo();
    let other = init_repo();
    let mut reader = client(&harness, &[]).await;
    let mut operator = client(&harness, &[OPERATE]).await;
    let mut maintainer = client(&harness, &[OPERATE, SETTINGS]).await;
    let script = json!([{"id": "test", "name": "Test", "command": "cargo test", "icon": "test",
                         "runOnWorktreeCreate": false}]);
    let create = |id: &str, root: &std::path::Path, scripts: Option<&Value>| {
        let mut create = json!({
            "type": "project.create", "commandId": format!("create-{id}"), "projectId": id,
            "title": id, "workspaceRoot": root.display().to_string(),
        });
        if let Some(scripts) = scripts {
            create["scripts"] = scripts.clone();
        }
        create
    };
    let update = |command: &str, field: &str, value: Value| {
        let mut update = json!({"type": "project.update", "commandId": command,
                                "projectId": "scripted"});
        update[field] = value;
        update
    };

    // The base scope is the first one missed, whatever else the payload needs.
    let with_scripts = create("scripted", repo.path(), Some(&script));
    let refused = reader.call("projects.mutate", with_scripts.clone()).await;
    assert_eq!(refused.unwrap_err(), denied("orchestration:operate"));
    let refused = operator.call("projects.mutate", with_scripts.clone()).await;
    assert_eq!(refused.unwrap_err(), denied("settings:write"));
    assert_eq!(shell(&harness).await["projects"], json!([]));

    // Routine work needs no more than the base scope.
    operator
        .ok("projects.mutate", create("plain", other.path(), None))
        .await;
    maintainer.ok("projects.mutate", with_scripts).await;

    let before = shell(&harness).await["projects"].clone();
    for (command, scripts) in [("add", script.clone()), ("clear", json!([]))] {
        let refused = operator
            .call("projects.mutate", update(command, "scripts", scripts))
            .await;
        assert_eq!(refused.unwrap_err(), denied("settings:write"), "{command}");
    }
    assert_eq!(shell(&harness).await["projects"], before);

    let renamed = operator
        .ok(
            "projects.mutate",
            update("rename", "title", json!("Renamed")),
        )
        .await;
    assert_eq!(renamed["title"], "Renamed");
    assert_eq!(renamed["scripts"], script);
    let cleared = maintainer
        .ok("projects.mutate", update("clear", "scripts", json!([])))
        .await;
    assert_eq!(cleared["scripts"], json!([]));
    operator
        .ok(
            "projects.mutate",
            json!({"type": "project.delete", "commandId": "delete", "projectId": "plain"}),
        )
        .await;
}

struct Scene {
    fake: FakeProvider,
    harness: Harness,
    _repo: tempfile::TempDir,
}

/// A server with a fake provider and the project `project-1`.
async fn scene() -> Scene {
    let fake = FakeProvider::new();
    let harness = Harness::start_fake(&fake).await;
    let repo = init_repo();
    project(&mut harness.rpc().await, repo.path()).await;
    Scene {
        fake,
        harness,
        _repo: repo,
    }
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

    async fn wait(&self, thread: &str, ready: impl Fn(&Value) -> bool) -> Value {
        for _ in 0..200 {
            let projection = self.projection(thread).await;
            if ready(&projection) {
                return projection;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!(
            "the thread never got there: {}",
            self.projection(thread).await
        );
    }

    /// A thread whose first turn runs until `first` is released.
    async fn busy_thread(&self) -> String {
        self.fake.script(|ctx| hold_at(ctx, "first", "done"));
        let launched = self
            .harness
            .rpc()
            .await
            .ok("orchestration.launchThread", launch("busy", "first"))
            .await;
        let thread = launched["threadId"].as_str().unwrap().to_owned();
        self.wait(&thread, |p| p["providerTurns"][0]["status"] == "running")
            .await;
        thread
    }

    /// Queues a message behind the running turn and returns its run id.
    async fn queue(&self, thread: &str, id: &str, text: &str, attachments: Value) -> String {
        let mut command = message(thread, id, text);
        command["attachments"] = attachments;
        command["dispatchMode"] = json!({"type": "queue_after_active"});
        let mut rpc = self.harness.rpc().await;
        rpc.ok("orchestration.dispatchCommand", command).await;
        let projection = self.projection(thread).await;
        let run = projection["runs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|run| run["userMessageId"] == id)
            .expect("a queued run");
        run["id"].as_str().unwrap().to_owned()
    }

    async fn image(&self) -> Value {
        const PNG: &[u8] = b"\x89PNG\r\n\x1a\nnot really";
        let mut rpc = self.harness.rpc().await;
        let minted = rpc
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
}

fn message(thread: &str, id: &str, text: &str) -> Value {
    json!({
        "type": "message.dispatch", "createdBy": "user", "creationSource": "mobile",
        "commandId": id, "threadId": thread, "messageId": id, "text": text, "attachments": [],
        "dispatchMode": {"type": "start_immediately"},
    })
}

fn edit(thread: &str, id: &str, run: &str, text: &str) -> Value {
    json!({"type": "queued-run.edit", "commandId": id, "threadId": thread, "runId": run,
           "text": text})
}

#[tokio::test]
async fn launching_with_a_sign_out_prompt_needs_providers_manage() {
    let scene = scene().await;
    let mut reader = client(&scene.harness, &[]).await;
    let mut operator = client(&scene.harness, &[OPERATE]).await;
    let mut admin = client(&scene.harness, &[OPERATE, PROVIDERS]).await;
    let sign_out = launch("sign-out", " /LogOut ");

    let refused = reader
        .call("orchestration.launchThread", sign_out.clone())
        .await;
    assert_eq!(refused.unwrap_err(), denied("orchestration:operate"));
    let refused = operator
        .call("orchestration.launchThread", sign_out.clone())
        .await;
    assert_eq!(refused.unwrap_err(), denied("providers:manage"));
    assert_eq!(shell(&scene.harness).await["threads"], json!([]));
    assert!(scene.fake.opened().is_empty());

    operator
        .ok(
            "orchestration.launchThread",
            launch("ask", "what does /logout do?"),
        )
        .await;
    // The refusal left no receipt: the same command goes through for one who may send it.
    let launched = admin.ok("orchestration.launchThread", sign_out).await;
    let thread = launched["threadId"].as_str().unwrap();
    let projection = scene
        .wait(thread, |p| p["runs"][0]["status"] != "queued")
        .await;
    assert_eq!(projection["messages"][0]["text"], " /LogOut ");
    // It reaches the provider like any other prompt.
    for _ in 0..200 {
        if scene
            .fake
            .turns()
            .iter()
            .any(|turn| turn.text.contains("/LogOut"))
        {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!(
        "the provider never got the prompt: {:?}",
        scene.fake.turns()
    );
}

#[tokio::test]
async fn dispatched_sign_out_prompts_need_providers_manage() {
    let scene = scene().await;
    let thread = scene.busy_thread().await;
    let queued = scene.queue(&thread, "q1", "keep me", json!([])).await;
    let running = scene.projection(&thread).await["runs"][0].clone();
    let mut reader = client(&scene.harness, &[]).await;
    let mut operator = client(&scene.harness, &[OPERATE]).await;
    let mut admin = client(&scene.harness, &[OPERATE, PROVIDERS]).await;

    let mut sent = message(&thread, "send", "/logout");
    sent["dispatchMode"] = json!({"type": "queue_after_active"});
    let mut edited = edit(&thread, "edit", &queued, "/logout");
    edited["attachments"] = json!([]);
    // Omitting the attachments keeps the queued message's, and it has none.
    let kept = edit(&thread, "edit-kept", &queued, "/logout");
    let delegated = json!({
        "type": "delegated_task.request", "commandId": "delegate", "createdBy": "agent",
        "creationSource": "mcp", "parentThreadId": thread, "parentRunId": running["id"],
        "parentNodeId": running["rootNodeId"], "task": "/logout",
        "modelSelection": {"instanceId": "claudeAgent", "model": "fake-model"},
        "runtimeMode": "full-access", "interactionMode": "default",
    });
    let commands = [sent, edited, kept, delegated];

    let before = scene.projection(&thread).await;
    let threads = shell(&scene.harness).await["threads"].clone();
    for command in &commands {
        let refused = reader
            .call("orchestration.dispatchCommand", command.clone())
            .await;
        assert_eq!(
            refused.unwrap_err(),
            denied("orchestration:operate"),
            "{command}"
        );
        let refused = operator
            .call("orchestration.dispatchCommand", command.clone())
            .await;
        assert_eq!(
            refused.unwrap_err(),
            denied("providers:manage"),
            "{command}"
        );
    }
    let after = scene.projection(&thread).await;
    for part in ["runs", "messages", "subagents"] {
        assert_eq!(after[part], before[part], "{part}");
    }
    assert_eq!(shell(&scene.harness).await["threads"], threads);
    assert_eq!(scene.fake.turns().len(), 1);
    assert!(scene.fake.steers().is_empty());

    // The same text with other words, or `/compact`, is routine work.
    for (id, text) in [("words", "/logout now"), ("compact", "/compact")] {
        let mut command = message(&thread, id, text);
        command["dispatchMode"] = json!({"type": "queue_after_active"});
        operator.ok("orchestration.dispatchCommand", command).await;
    }
    for command in commands {
        admin.ok("orchestration.dispatchCommand", command).await;
    }
    let after = scene.projection(&thread).await;
    let text_of = |id: &str| {
        let messages = after["messages"].as_array().unwrap();
        messages.iter().find(|m| m["id"] == id).unwrap()["text"].clone()
    };
    assert_eq!(text_of("send"), "/logout");
    assert_eq!(text_of("q1"), "/logout");
    assert_eq!(after["subagents"].as_array().unwrap().len(), 1);
    // The queue drains, and the authorized sign-outs reach the provider.
    scene.fake.release("first");
    for _ in 0..200 {
        if scene
            .fake
            .turns()
            .iter()
            .any(|turn| turn.text.trim() == "/logout")
        {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!(
        "the provider never got a sign-out: {:?}",
        scene.fake.turns()
    );
}

#[tokio::test]
async fn an_edit_that_keeps_queued_attachments_is_an_ordinary_prompt() {
    let scene = scene().await;
    let thread = scene.busy_thread().await;
    let image = scene.image().await;
    let queued = scene.queue(&thread, "q1", "look", json!([image])).await;
    let mut operator = client(&scene.harness, &[OPERATE]).await;

    let command = edit(&thread, "edit", &queued, "/logout");
    let first = operator
        .ok("orchestration.dispatchCommand", command.clone())
        .await;
    let projection = scene.projection(&thread).await;
    let message = projection["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["id"] == "q1")
        .unwrap()
        .clone();
    assert_eq!(message["text"], "/logout");
    assert_eq!(message["attachments"].as_array().unwrap().len(), 1);

    // A retry of the accepted edit replays it, also after its run left the queue.
    scene.fake.release("first");
    scene
        .wait(&thread, |p| p["runs"][1]["status"] == "completed")
        .await;
    let again = operator.ok("orchestration.dispatchCommand", command).await;
    assert_eq!(again, first);
}
