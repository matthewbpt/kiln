//! `/api/orchestration/*` snapshot routes: the shell, a thread, its bounded window and history
//! page, validated against the TS HTTP API schema.

mod support;

use serde_json::{Value, json};
use support::fake_provider::*;
use support::{Harness, http_schema_validator, init_repo, settled};

async fn get(harness: &Harness, token: &str, path: &str, protocol: Option<&str>) -> (u16, Value) {
    let mut request = harness.http.get(harness.url(path)).bearer_auth(token);
    if let Some(version) = protocol {
        request = request.header("x-t3-orchestration-protocol", version);
    }
    let response = request.send().await.unwrap();
    let status = response.status().as_u16();
    (status, response.json().await.unwrap_or(Value::Null))
}

#[tokio::test]
async fn snapshots_over_http_match_the_ts_schemas_and_the_socket() {
    let fake = FakeProvider::new();
    let harness = Harness::start_fake(&fake).await;
    let repo = init_repo();
    let code = harness.pair(None);
    let token = harness.exchange(&code).await;
    let mut rpc = harness.rpc().await;
    rpc.ok(
        "projects.mutate",
        json!({"type": "project.create", "commandId": "p", "projectId": "project-1",
               "title": "Demo", "workspaceRoot": repo.path().display().to_string()}),
    )
    .await;
    fake.script(|ctx| reply(ctx, "hello there"));
    let launched = rpc
        .ok(
            "orchestration.launchThread",
            json!({
                "commandId": "cmd", "projectId": "project-1", "title": "Work", "generateTitle": false,
                "modelSelection": {"instanceId": "claudeAgent", "model": "fake-model"},
                "runtimeMode": "full-access", "interactionMode": "default",
                "workspaceStrategy": {"type": "root"},
                "initialMessage": {"text": "hi", "attachments": []},
            }),
        )
        .await;
    let thread = launched["threadId"].as_str().unwrap().to_owned();
    // Settled, not just `completed`: the run's checkpoint capture would otherwise land between
    // the reads below and move the thread's `updatedAt`.
    let mut projection = Value::Null;
    for _ in 0..200 {
        projection = rpc
            .ok(
                "orchestration.getThreadProjection",
                json!({"threadId": thread}),
            )
            .await;
        if projection["runs"][0]["status"] == "completed" && settled(&projection) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
    }
    assert!(
        settled(&projection),
        "the run never settled: {projection:#}"
    );

    let (status, shell) = get(&harness, &token, "/api/orchestration/shell", Some("2")).await;
    assert_eq!(status, 200);
    let errors: Vec<_> = http_schema_validator("OrchestrationV2ShellSnapshot")
        .iter_errors(&shell)
        .map(|e| e.to_string())
        .collect();
    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(shell["projects"][0]["id"], "project-1");
    assert_eq!(shell["threads"][0]["id"], thread.as_str());

    let path = format!("/api/orchestration/threads/{thread}/bounded");
    let (status, bounded) = get(&harness, &token, &path, Some("2")).await;
    assert_eq!(status, 200);
    let errors: Vec<_> = http_schema_validator("OrchestrationV2ThreadBoundedSnapshotEncoded")
        .iter_errors(&bounded)
        .map(|e| e.to_string())
        .collect();
    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(bounded["hasMoreHistory"], false);
    assert_eq!(bounded["historyCursor"], Value::Null);
    assert_eq!(bounded["projection"]["messages"][1]["text"], "hello there");

    let path = format!("/api/orchestration/threads/{thread}/history?cursor=x");
    let (status, history) = get(&harness, &token, &path, Some("2")).await;
    assert_eq!(status, 200);
    let errors: Vec<_> = http_schema_validator("OrchestrationV2ThreadHistoryPageEncoded")
        .iter_errors(&history)
        .map(|e| e.to_string())
        .collect();
    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(history["hasMoreHistory"], false);

    let path = format!("/api/orchestration/threads/{thread}");
    let (status, full) = get(&harness, &token, &path, Some("2")).await;
    assert_eq!(status, 200);
    assert_eq!(full["projection"]["thread"]["id"], thread.as_str());

    // The export is the thread's visible timeline, in order, under the schema's envelope.
    let path = format!("/api/orchestration/threads/{thread}/transcript");
    let (status, transcript) = get(&harness, &token, &path, Some("2")).await;
    assert_eq!(status, 200, "{transcript}");
    let errors: Vec<_> = http_schema_validator("OrchestrationV2ThreadTranscript")
        .iter_errors(&transcript)
        .map(|e| e.to_string())
        .collect();
    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(transcript["threadId"], thread.as_str());
    assert_eq!(transcript["title"], "Work");
    assert_eq!(transcript["updatedAt"], full["projection"]["updatedAt"]);
    assert_eq!(transcript["items"], full["projection"]["visibleTurnItems"]);
    assert!(!transcript["items"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn the_routes_demand_a_credential_the_scope_and_protocol_2() {
    let harness = Harness::start().await;
    let token = harness.exchange(&harness.pair(None)).await;
    let (status, body) = get(&harness, &token, "/api/orchestration/shell", None).await;
    assert_eq!(status, 400, "{body}");
    let (status, _) = get(&harness, &token, "/api/orchestration/shell", Some("1")).await;
    assert_eq!(status, 400);

    let anonymous = harness
        .http
        .get(harness.url("/api/orchestration/shell"))
        .header("x-t3-orchestration-protocol", "2")
        .send()
        .await
        .unwrap();
    assert_eq!(anonymous.status(), 401);

    let (status, body) = get(
        &harness,
        &token,
        "/api/orchestration/threads/nope/bounded",
        Some("2"),
    )
    .await;
    assert_eq!(status, 404);
    assert_eq!(body["_tag"], "EnvironmentResourceNotFoundError");
    assert_eq!(body["reason"], "thread_not_found");

    let (status, body) = get(
        &harness,
        &token,
        "/api/orchestration/threads/nope/transcript",
        Some("2"),
    )
    .await;
    assert_eq!(status, 404);
    assert_eq!(body["_tag"], "EnvironmentResourceNotFoundError");
    assert_eq!(body["reason"], "thread_not_found");
    let (status, _) = get(
        &harness,
        &token,
        "/api/orchestration/threads/nope/transcript",
        None,
    )
    .await;
    assert_eq!(status, 400);
}
