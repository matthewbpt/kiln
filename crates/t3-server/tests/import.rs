//! `import.applyThread`: a thread read from one server lands in another with its transcript,
//! ids and state intact, once, and again only when asked to update.

mod support;

use serde_json::{Value, json};
use support::import::{create_project, finished_thread, running_thread};
use support::{Harness, init_repo};

fn apply(projection: &Value, on_existing: &str) -> Value {
    json!({
        "sourceId": "source-env", "projection": projection, "targetProjectId": "project-1",
        "pathMap": [], "sameMachine": true, "onExisting": on_existing,
    })
}

#[tokio::test]
async fn a_thread_is_imported_once_with_its_transcript_and_ids() {
    let source = finished_thread().await;
    let thread_id = source["thread"]["id"].as_str().unwrap().to_owned();

    let target = Harness::start().await;
    let repo = init_repo();
    let mut rpc = target.rpc().await;
    create_project(&mut rpc, "project-1", repo.path()).await;

    let first = rpc.ok("import.applyThread", apply(&source, "skip")).await;
    assert_eq!(first["outcome"], "imported");
    assert_eq!(first["threadId"], thread_id);

    let imported = rpc
        .ok(
            "orchestration.getThreadProjection",
            json!({"threadId": thread_id}),
        )
        .await;
    assert_eq!(imported["messages"], source["messages"]);
    assert_eq!(imported["turnItems"], source["turnItems"]);
    assert_eq!(imported["runs"], source["runs"]);
    assert_eq!(imported["thread"]["title"], "Greeting");
    assert_eq!(
        imported["thread"]["updatedAt"], source["thread"]["updatedAt"],
        "the thread sorts where it did at the source"
    );
    // The provider's session was a process of the source.
    assert_eq!(imported["providerSessions"], json!([]));

    let again = rpc.ok("import.applyThread", apply(&source, "skip")).await;
    assert_eq!(again["outcome"], "skipped");
    let updated = rpc.ok("import.applyThread", apply(&source, "update")).await;
    assert_eq!(updated["outcome"], "updated");

    // It shows in the shell like any thread.
    let shell = rpc
        .subscribe("orchestration.subscribeShell", json!({}))
        .await;
    let snapshot = rpc.next(shell).await;
    let threads = snapshot["snapshot"]["threads"].as_array().unwrap();
    assert!(threads.iter().any(|t| t["id"] == thread_id.as_str()));
}

#[tokio::test]
async fn work_in_flight_at_the_source_is_closed_as_interrupted() {
    let source = running_thread().await;
    let thread_id = source["thread"]["id"].as_str().unwrap().to_owned();
    let target = Harness::start().await;
    let repo = init_repo();
    let mut rpc = target.rpc().await;
    create_project(&mut rpc, "project-1", repo.path()).await;
    let mut input = apply(&source, "skip");
    input["sameMachine"] = json!(false);
    let result = rpc.ok("import.applyThread", input).await;
    assert!(
        result["notes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|n| n["kind"] == "runs_interrupted"),
        "{result}"
    );
    let imported = rpc
        .ok(
            "orchestration.getThreadProjection",
            json!({"threadId": thread_id}),
        )
        .await;
    assert_eq!(imported["runs"][0]["status"], "interrupted");
    let live = |status: &Value| matches!(status.as_str(), Some("running" | "pending" | "waiting"));
    for item in imported["turnItems"].as_array().unwrap() {
        assert!(!live(&item["status"]), "{item}");
    }
    for node in imported["nodes"].as_array().unwrap() {
        assert!(!live(&node["status"]), "{node}");
    }
    // Another computer's provider session cannot be resumed.
    for provider_thread in imported["providerThreads"].as_array().unwrap() {
        assert_eq!(provider_thread["nativeThreadRef"], Value::Null);
    }
}

#[tokio::test]
async fn a_thread_needs_its_project_here() {
    let source = finished_thread().await;
    let target = Harness::start().await;
    let mut rpc = target.rpc().await;
    let error = rpc
        .call("import.applyThread", apply(&source, "skip"))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("was not found"), "{error}");
}
