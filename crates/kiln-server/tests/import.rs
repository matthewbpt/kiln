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
        imported["thread"]["activeProviderThreadId"],
        source["thread"]["activeProviderThreadId"]
    );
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

#[tokio::test]
async fn an_attachment_is_stored_under_the_id_its_message_names() {
    use base64::Engine as _;
    let target = Harness::start().await;
    let mut rpc = target.rpc().await;
    // 1×1 PNG.
    let png = base64::engine::general_purpose::STANDARD.encode([
        0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0, 0, 0, 0x0d, b'I', b'H', b'D', b'R', 0,
        0, 0, 1, 0, 0, 0, 1, 8, 6, 0, 0, 0, 0x1f, 0x15, 0xc4, 0x89,
    ]);
    let id = "some-thread-3f2a6d0e-1111-4222-8333-444455556666";
    let attachment = json!({"type": "image", "id": id, "name": "pixel.png",
                            "mimeType": "image/png", "sizeBytes": 33});
    let input = json!({"attachment": attachment, "dataBase64": png});
    assert_eq!(rpc.ok("import.putAttachment", input.clone()).await, true);
    // Putting it again changes nothing.
    assert_eq!(rpc.ok("import.putAttachment", input).await, false);
    let url = rpc
        .ok(
            "assets.createUrl",
            json!({"resource": {"_tag": "attachment", "attachmentId": id}}),
        )
        .await;
    assert!(
        url["relativeUrl"]
            .as_str()
            .unwrap()
            .starts_with("/api/assets/")
    );
}

#[tokio::test]
async fn an_imported_thread_continues_in_a_fresh_session_that_is_given_the_transcript() {
    use support::fake_provider::{FakeProvider, reply};
    let source = finished_thread().await;
    let thread_id = source["thread"]["id"].as_str().unwrap().to_owned();
    let fake = FakeProvider::new();
    let target = Harness::start_fake(&fake).await;
    let repo = init_repo();
    let mut rpc = target.rpc().await;
    create_project(&mut rpc, "project-1", repo.path()).await;
    let mut input = apply(&source, "skip");
    input["sameMachine"] = json!(false);
    rpc.ok("import.applyThread", input).await;

    fake.script(|ctx| reply(ctx, "Sure."));
    rpc.ok(
        "orchestration.dispatchCommand",
        json!({
            "type": "message.dispatch", "createdBy": "user", "creationSource": "mobile",
            "commandId": "cmd-follow-up", "threadId": thread_id, "messageId": "message-follow-up",
            "text": "and again?", "attachments": [], "dispatchMode": {"type": "start_immediately"},
        }),
    )
    .await;
    for _ in 0..100 {
        if !fake.opened().is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let opened = fake.opened();
    let prompt = opened[0].append_system_prompt.as_deref().unwrap();
    assert!(prompt.contains("User: say hello"), "{prompt}");
    assert!(prompt.contains("Assistant: Hello there"), "{prompt}");
    assert!(
        !prompt.contains("and again?"),
        "the new message is not history"
    );
    assert!(matches!(
        opened[0].native_thread,
        kiln_providers::provider::NativeThread::Start(_)
    ));
}
