//! Opt-in Codex MCP smoke test on an isolated Kiln server.
//! cargo test -p kiln-server --test live_codex -- --ignored --nocapture

mod support;

use std::time::Duration;

use kiln_providers::codex::CodexDriver;
use kiln_providers::provider::{InstanceConfig, ProviderDriver};
use kiln_server::App;
use kiln_server::providers::{ProviderInstanceSpec, ProviderSetup};
use serde_json::json;
use support::{Harness, init_repo};

#[tokio::test]
#[ignore = "needs the real codex CLI, a login and one model turn"]
async fn full_access_codex_can_read_another_kiln_thread() {
    let home = tempfile::tempdir().unwrap();
    let repo = init_repo();
    let instance = CodexDriver
        .create(InstanceConfig {
            instance_id: "codex".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    let models = instance
        .list_models(repo.path().to_path_buf())
        .await
        .unwrap();
    let model = models
        .iter()
        .find(|model| model.is_default == Some(true))
        .or_else(|| models.first())
        .expect("Codex offers a model");

    let mut options = support::options(home.path());
    options.providers = ProviderSetup::Explicit(vec![ProviderInstanceSpec {
        instance_id: "codex".into(),
        driver: "codex".into(),
        display_name: "Codex".into(),
        instance,
        models: models.clone(),
        version: None,
    }]);
    let app = App::open(options).unwrap();
    let registry = app.default_registry();
    let server = app.serve(registry).await.unwrap();
    let harness = Harness {
        home,
        base: format!("http://{}", server.local_addr()),
        server,
        http: reqwest::Client::new(),
    };
    let mut rpc = harness.rpc().await;
    rpc.ok(
        "projects.mutate",
        json!({"type": "project.create", "commandId": "p", "projectId": "project-1",
               "title": "Codex live test", "workspaceRoot": repo.path()}),
    )
    .await;

    let title = format!("Kiln MCP read {}", uuid::Uuid::new_v4());
    let model_selection = json!({"instanceId": "codex", "model": model.slug});
    rpc.ok(
        "orchestration.dispatchCommand",
        json!({"type": "thread.create", "createdBy": "user", "creationSource": "web",
               "commandId": "target", "threadId": "read-target", "projectId": "project-1",
               "title": title, "modelSelection": model_selection,
               "runtimeMode": "full-access", "interactionMode": "default",
               "branch": null, "worktreePath": null}),
    )
    .await;

    let launched = rpc
        .ok(
            "orchestration.launchThread",
            json!({"commandId": "reader", "projectId": "project-1", "title": "MCP reader",
                   "generateTitle": false, "modelSelection": model_selection,
                   "runtimeMode": "full-access", "interactionMode": "default",
                   "workspaceStrategy": {"type": "root"},
                   "initialMessage": {
                       "text": "Use the t3_thread_read MCP tool with threadId read-target. Reply with the exact title returned by the tool. Use no other tool except to discover or call t3_thread_read.",
                       "attachments": []
                   }}),
        )
        .await;
    let thread_id = launched["threadId"].as_str().unwrap();
    let result = tokio::time::timeout(Duration::from_secs(180), async {
        loop {
            let projection = rpc
                .ok(
                    "orchestration.getThreadProjection",
                    json!({"threadId": thread_id}),
                )
                .await;
            assert!(
                !projection["runtimeRequests"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|request| request["kind"] == "mcp-elicitation"),
                "full access opened an approval: {projection:#}",
            );
            match projection["runs"][0]["status"].as_str() {
                Some("completed") => break projection,
                Some("failed" | "interrupted" | "cancelled") => {
                    panic!("the Codex turn ended early: {projection:#}")
                }
                _ => tokio::time::sleep(Duration::from_millis(500)).await,
            }
        }
    })
    .await
    .expect("Codex turn finished");
    assert!(
        result["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|message| {
                message["role"] == "assistant"
                    && message["text"]
                        .as_str()
                        .is_some_and(|text| text.contains(&title))
            }),
        "Codex did not return the title from t3_thread_read: {result:#}",
    );
    harness.stop().await;
}
