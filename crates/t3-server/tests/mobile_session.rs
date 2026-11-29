//! The annotated mobile session fixture (`docs/reference/fixtures/ws/mobile-session.json`)
//! replayed against the real orchestrator: every client frame is sent as recorded, and every
//! server reply must satisfy the schema T3's own codecs produced for it.
//!
//! The fixture's thread (`thread-v2`, with the pending approval `request-1`) is created through
//! the same commands a client would use, so what the session sees is real state.

mod support;

use std::time::Duration;

use serde_json::{Value, json};
use support::fake_provider::*;
use support::rpc::Rpc;
use support::{Harness, fixture, init_repo, ws_schema_validator};

/// Chunk values of `request_id`, until `done` says to stop. Each chunk is acked, as mobile does.
async fn read_stream(
    ws: &mut support::Ws,
    request_id: u64,
    done: impl Fn(&[Value]) -> bool,
) -> Vec<Value> {
    let mut values = Vec::new();
    loop {
        let frame = ws.recv().await;
        assert_eq!(frame["_tag"], "Chunk", "{frame}");
        assert_eq!(frame["requestId"], request_id);
        values.extend(frame["values"].as_array().unwrap().iter().cloned());
        ws.send(json!({"_tag": "Ack", "requestId": request_id}))
            .await;
        if done(&values) {
            return values;
        }
    }
}

#[tokio::test]
async fn the_recorded_mobile_session_replays_against_the_orchestrator() {
    let fake = FakeProvider::new();
    let harness = Harness::start_fake(&fake).await;
    let repo = init_repo();

    // State the recording assumes: a project, and a thread with an approval waiting.
    fake.script(|ctx| approval_then_reply(ctx, "request-1", "ran the tests"));
    let mut setup: Rpc = harness.rpc().await;
    setup
        .ok(
            "projects.mutate",
            json!({"type": "project.create", "commandId": "p", "projectId": "project-v2",
                   "title": "Project", "workspaceRoot": repo.path().display().to_string()}),
        )
        .await;
    setup
        .ok(
            "orchestration.launchThread",
            json!({"commandId": "l", "threadId": "thread-v2", "projectId": "project-v2",
                   "title": "Thread",
                   "modelSelection": {"instanceId": "claudeAgent", "model": "fake-model"},
                   "runtimeMode": "full-access", "interactionMode": "default",
                   "workspaceStrategy": {"type": "root"},
                   "initialMessage": {"text": "Please run the build", "attachments": []}}),
        )
        .await;
    let mut pending = false;
    for _ in 0..100 {
        let projection = setup
            .ok(
                "orchestration.getThreadProjection",
                json!({"threadId": "thread-v2"}),
            )
            .await;
        if projection["runtimeRequests"][0]["status"] == "pending" {
            pending = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(pending, "the approval never became pending");
    drop(setup);

    let shell_item = ws_schema_validator("OrchestrationV2ShellStreamItem");
    let thread_item = ws_schema_validator("OrchestrationV2ThreadStreamItemEncoded");
    let config_event = ws_schema_validator("ServerConfigStreamEvent");
    let lifecycle_event = ws_schema_validator("ServerLifecycleStreamEvent");
    let dispatch_result = ws_schema_validator("OrchestrationV2DispatchCommandResult");

    let mut ws = harness.connect_mobile().await;
    let session = fixture("ws/mobile-session.json");
    for entry in session.as_array().unwrap() {
        if entry["dir"] != "c2s" {
            continue; // the replies are checked against schemas, not byte for byte
        }
        let frame = entry["frame"].clone();
        let tag = frame["tag"].as_str().unwrap_or_default().to_owned();
        let id = frame["id"].as_u64();
        ws.send(frame.clone()).await;
        match (frame["_tag"].as_str().unwrap(), tag.as_str()) {
            ("Request", "subscribeServerConfig") => {
                let values = read_stream(&mut ws, id.unwrap(), |v| !v.is_empty()).await;
                assert!(config_event.is_valid(&values[0]), "{}", values[0]);
            }
            ("Request", "server.probe") => {
                let reply = ws.recv().await;
                assert_eq!(reply["exit"]["_tag"], "Success");
                assert!(reply["exit"]["value"]["serverTime"].is_string());
            }
            ("Request", "subscribeServerLifecycle") => {
                let values = read_stream(&mut ws, id.unwrap(), |v| v.len() >= 2).await;
                for value in &values {
                    assert!(lifecycle_event.is_valid(value), "{value}");
                }
            }
            ("Request", "orchestration.subscribeShell") => {
                let values = read_stream(&mut ws, id.unwrap(), |v| {
                    v.iter().any(|i| i["kind"] == "synchronized")
                })
                .await;
                for value in &values {
                    assert!(shell_item.is_valid(value), "{value}");
                }
                assert_eq!(values[0]["kind"], "snapshot");
                assert_eq!(values[0]["snapshot"]["threads"][0]["id"], "thread-v2");
                assert_eq!(values[0]["snapshot"]["projects"][0]["id"], "project-v2");
            }
            ("Request", "orchestration.subscribeThread") => {
                let values = read_stream(&mut ws, id.unwrap(), |v| {
                    v.iter().any(|i| i["kind"] == "synchronized")
                })
                .await;
                for value in &values {
                    assert!(thread_item.is_valid(value), "{value}");
                }
                let pending = &values[0]["projection"]["runtimeRequests"][0];
                assert_eq!(pending["id"], "request-1");
                assert_eq!(pending["status"], "pending");
            }
            ("Request", "orchestration.dispatchCommand") => {
                // Skip stream chunks (live thread events) that arrive before the Exit.
                let reply = loop {
                    let reply = ws.recv().await;
                    if reply["_tag"] == "Exit" {
                        break reply;
                    }
                    ws.send(json!({"_tag": "Ack", "requestId": reply["requestId"]}))
                        .await;
                };
                assert_eq!(reply["requestId"], id.unwrap(), "{reply}");
                assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
                assert!(dispatch_result.is_valid(&reply["exit"]["value"]));
            }
            ("Ping", _) => assert_eq!(ws.recv_text().await, r#"{"_tag":"Pong"}"#),
            ("Interrupt", _) => {
                // The thread stream may deliver events produced by the commands above first.
                loop {
                    let reply = ws.recv().await;
                    if reply["_tag"] == "Exit" && reply["requestId"] == frame["requestId"] {
                        assert_eq!(reply["exit"]["cause"][0]["_tag"], "Interrupt");
                        break;
                    }
                }
            }
            ("Ack", _) => {}
            other => panic!("unhandled fixture frame {other:?}"),
        }
    }
}
