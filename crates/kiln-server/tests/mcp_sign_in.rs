//! MCP sign-in over RPC (MSI1): a live Claude session (scripted CLI) reports a server that needs
//! a sign-in, the thread shows the notice, and `provider.mcpSignIn.start` / `.complete` drive the
//! CLI's `mcp_authenticate` / `mcp_oauth_callback_url` / `mcp_reconnect` control requests.

mod support;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use kiln_providers::claude::replay::canned_initialize_response;
use kiln_providers::claude::{ClaudeAdapter, ClaudeAdapterConfig};
use kiln_providers::models::ProviderModel;
use kiln_providers::provider::{ProviderAdapter, ProviderInstance};
use kiln_providers::replay::{ReplayScript, ReplayStep};
use serde_json::{Value, json};
use support::rpc::Rpc;
use support::{Harness, init_repo};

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

const AUTH_URL: &str = "https://auth.example/authorize?state=abc";

fn reply(frame: &Value, response: Value) -> Value {
    json!({"type": "control_response", "response": {
        "subtype": "success", "request_id": frame["request_id"], "response": response}})
}

/// One turn: the CLI reports `linear` as needing a sign-in, then answers the sign-in requests.
fn script() -> ReplayScript {
    let steps = vec![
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
        ReplayStep::Emit {
            label: "init".into(),
            frame: json!({"type": "system", "subtype": "init", "session_id": "s",
                "mcp_servers": [{"name": "linear", "status": "needs-auth"},
                                {"name": "files", "status": "connected"}]}),
            after_ms: 0,
        },
        ReplayStep::Emit {
            label: "result".into(),
            frame: json!({"type": "result", "subtype": "success", "is_error": false,
                "num_turns": 1, "result": "done", "session_id": "s"}),
            after_ms: 0,
        },
    ];
    ReplayScript::new(
        steps,
        Box::new(|frame| {
            if frame["type"] != "control_request" {
                return None;
            }
            match frame["request"]["subtype"].as_str()? {
                "initialize" => Some(reply(frame, canned_initialize_response())),
                "mcp_authenticate" => Some(reply(
                    frame,
                    json!({"requiresUserAction": true, "authUrl": AUTH_URL}),
                )),
                "mcp_status" => Some(reply(
                    frame,
                    json!({"mcpServers": [{"name": "linear", "status": "needs-auth"}]}),
                )),
                "mcp_oauth_callback_url" | "mcp_reconnect" => Some(reply(frame, json!({}))),
                _ => None,
            }
        }),
    )
}

async fn start(script: &ReplayScript, home: tempfile::TempDir) -> Harness {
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

/// Runs the scripted turn; returns the thread id, its provider thread id and the projection.
async fn run_turn(rpc: &mut Rpc) -> (String, String, Value) {
    let repo = init_repo();
    rpc.ok(
        "projects.mutate",
        json!({"type": "project.create", "commandId": "cmd-project", "projectId": "project-1",
               "title": "Demo", "workspaceRoot": repo.path().display().to_string()}),
    )
    .await;
    let launched = rpc
        .ok(
            "orchestration.launchThread",
            json!({
                "commandId": "cmd-launch", "projectId": "project-1", "title": "MCP",
                "modelSelection": {"instanceId": "claudeAgent", "model": "claude-sonnet-4-6"},
                "runtimeMode": "full-access", "interactionMode": "default",
                "workspaceStrategy": {"type": "root"},
                "initialMessage": {"text": "hello", "attachments": []},
            }),
        )
        .await;
    let thread = launched["threadId"].as_str().unwrap().to_owned();
    for _ in 0..200 {
        let projection = rpc
            .ok(
                "orchestration.getThreadProjection",
                json!({"threadId": thread}),
            )
            .await;
        let done = projection["runs"].as_array().is_some_and(|runs| {
            !runs.is_empty() && runs.iter().all(|r| r["status"] == "completed")
        });
        if done {
            let provider_thread = projection["providerThreads"][0]["id"]
                .as_str()
                .unwrap()
                .to_owned();
            return (thread, provider_thread, projection);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("the turn never completed");
}

/// The typed error a failed call carries.
fn failure(exit: &Value) -> &Value {
    &exit["cause"][0]["error"]
}

fn notices(projection: &Value) -> Vec<Value> {
    projection["turnItems"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| item["type"] == "system_notice")
        .cloned()
        .collect()
}

#[tokio::test]
async fn a_server_needing_a_sign_in_shows_a_notice_and_can_be_signed_in_from_the_thread() {
    let script = script();
    let harness = start(&script, tempfile::tempdir().unwrap()).await;
    let mut rpc = harness.rpc().await;
    let (thread, provider_thread, projection) = run_turn(&mut rpc).await;

    let shown = notices(&projection);
    assert_eq!(shown.len(), 1, "{shown:#?}");
    assert_eq!(shown[0]["mcpSignIn"], json!({"server": "linear"}));
    assert_eq!(shown[0]["title"], "MCP server linear needs a sign-in");
    assert_eq!(
        shown[0]["message"],
        "The linear MCP server needs a sign-in before Claude can use it."
    );

    let started = rpc
        .ok(
            "provider.mcpSignIn.start",
            json!({"threadId": thread, "providerThreadId": provider_thread, "server": "linear"}),
        )
        .await;
    assert_eq!(
        started,
        json!({"authorizationUrl": AUTH_URL, "signedInAt": null})
    );

    let completed = rpc
        .ok(
            "provider.mcpSignIn.complete",
            json!({"threadId": thread, "providerThreadId": provider_thread, "server": "linear",
                   "callbackUrl": "localhost:1/callback?code=c&state=abc"}),
        )
        .await;
    assert!(completed["signedInAt"].as_str().is_some(), "{completed}");
    let written = script.outbound_frames();
    let callback = written
        .iter()
        .find(|f| f["request"]["subtype"] == "mcp_oauth_callback_url")
        .unwrap();
    assert_eq!(
        callback["request"]["callbackUrl"],
        "http://localhost:1/callback?code=c&state=abc"
    );
    assert!(
        written
            .iter()
            .any(|f| f["request"]["subtype"] == "mcp_reconnect")
    );
    harness.stop().await;
}

#[tokio::test]
async fn a_dismissed_servers_notice_is_not_shown_and_a_sign_in_turns_it_back_on() {
    let script = script();
    let home = tempfile::tempdir().unwrap();
    std::fs::write(
        home.path().join("settings.json"),
        r#"{"dismissedMcpSignIns": ["linear", "other"]}"#,
    )
    .unwrap();
    let harness = start(&script, home).await;
    let mut rpc = harness.rpc().await;
    let (thread, provider_thread, projection) = run_turn(&mut rpc).await;
    assert!(notices(&projection).is_empty());

    rpc.ok(
        "provider.mcpSignIn.complete",
        json!({"threadId": thread, "providerThreadId": provider_thread, "server": "linear",
               "callbackUrl": "http://localhost:1/cb?code=c"}),
    )
    .await;
    let settings = std::fs::read_to_string(harness.home.path().join("settings.json")).unwrap();
    let settings: Value = serde_json::from_str(&settings).unwrap();
    assert_eq!(settings["dismissedMcpSignIns"], json!(["other"]));
    harness.stop().await;
}

#[tokio::test]
async fn sign_in_failures_are_typed_and_safe_to_show() {
    let script = script();
    let harness = start(&script, tempfile::tempdir().unwrap()).await;
    let mut rpc = harness.rpc().await;
    let (thread, provider_thread, _) = run_turn(&mut rpc).await;

    // Not an address.
    let error = rpc
        .call(
            "provider.mcpSignIn.complete",
            json!({"threadId": thread, "providerThreadId": provider_thread, "server": "linear",
                   "callbackUrl": "not an address"}),
        )
        .await
        .unwrap_err();
    assert_eq!(
        failure(&error),
        &json!({"_tag": "ProviderMcpSignInError", "server": "linear",
               "detail": "That isn't an address. Paste the whole address from your browser."})
    );

    // A provider thread the thread does not have: no live session behind it.
    let error = rpc
        .call(
            "provider.mcpSignIn.start",
            json!({"threadId": thread, "providerThreadId": "provider-thread:nope", "server": "linear"}),
        )
        .await
        .unwrap_err();
    assert_eq!(
        failure(&error),
        &json!({"_tag": "ProviderMcpSignInError", "server": "linear",
               "detail": "The agent session has ended. Send a message, then sign in again."})
    );
    harness.stop().await;
}

#[tokio::test]
async fn an_unknown_thread_and_a_blank_server_fail_as_t3_does() {
    // Frames captured from a real T3 server (`mcp_sign_in_oracle`).
    let script = script();
    let harness = start(&script, tempfile::tempdir().unwrap()).await;
    let mut rpc = harness.rpc().await;
    let error = rpc
        .call(
            "provider.mcpSignIn.start",
            json!({"threadId": "thread-x", "providerThreadId": "pt-x", "server": "linear"}),
        )
        .await
        .unwrap_err();
    assert_eq!(
        failure(&error),
        &json!({"_tag": "ProviderMcpSignInError", "server": "linear",
                "detail": "Couldn't start the sign-in to linear."})
    );
    let error = rpc
        .call(
            "provider.mcpSignIn.complete",
            json!({"threadId": "thread-x", "providerThreadId": "pt-x", "server": "linear",
                   "callbackUrl": "http://localhost:1/cb"}),
        )
        .await
        .unwrap_err();
    assert_eq!(
        failure(&error)["detail"],
        "Couldn't finish the sign-in to linear."
    );
    let error = rpc
        .call(
            "provider.mcpSignIn.start",
            json!({"threadId": "thread-x", "providerThreadId": "pt-x", "server": ""}),
        )
        .await
        .unwrap_err();
    assert_eq!(
        error["cause"][0],
        json!({"_tag": "Die", "defect": "Expected a non-blank string\n  at [\"server\"]"})
    );
    harness.stop().await;
}
