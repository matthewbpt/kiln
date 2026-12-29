//! A thread too large for one WebSocket message, against our own server.

mod support;

use std::time::Duration;

use kiln_client::shell::SyncStatus;
use kiln_protocol::ids::ThreadId;
use serde_json::json;
use support::{TestServer, reconnected, registry, wait_for};

#[tokio::test]
async fn a_thread_larger_than_a_frame_reaches_every_client_and_they_apply_the_same_updates() {
    let mut server = TestServer::start().await;
    let ws_registry = registry();
    let target = kiln_client::pairing::PairingTarget::from_host_and_code(
        &server.addr.to_string(),
        &server.pairing_code(),
    )
    .unwrap();
    let ws = ws_registry
        .pair(&target, &Default::default())
        .await
        .unwrap();
    wait_for(ws.shell(), |s| s.status == SyncStatus::Live).await;
    let session = ws.session().unwrap();
    session
        .call(
            "projects.mutate",
            json!({
                "type": "project.create", "commandId": "create-project", "projectId": "project",
                "title": "Project", "workspaceRoot": server.home.path(),
            }),
        )
        .await
        .unwrap();

    let thread_id = ThreadId::new("thread-v2");
    // Over the 16 MB a WebSocket message may have.
    let title_size = 17 * 1024 * 1024;
    // Seed through the server's command interface so the large payload only needs to travel
    // outward. Use the same model selection as the captured mobile thread snapshot.
    let frames = support::trace_frames();
    let model = &frames[14]["values"][0]["projection"]["thread"]["modelSelection"];
    let command = serde_json::from_value(json!({
        "type": "thread.create", "createdBy": "user", "creationSource": "mobile",
        "commandId": "create-thread", "threadId": thread_id, "projectId": "project",
        "title": "a".repeat(title_size), "modelSelection": model,
        "runtimeMode": "full-access", "interactionMode": "default",
    }))
    .unwrap();
    let running = server.server.as_ref().unwrap();
    running.orchestrator().dispatch(command).await.unwrap();

    let other_registry = registry();
    let other = other_registry.add(ws.record()).unwrap();
    for client in [&ws, &other] {
        wait_for(client.shell(), |s| {
            s.status == SyncStatus::Live && s.threads.contains_key(&thread_id)
        })
        .await;
    }

    let ws_thread = ws.subscribe_thread(&thread_id);
    let other_thread = other.subscribe_thread(&thread_id);
    for thread in [&ws_thread, &other_thread] {
        wait_for(thread.state(), |s| s.status == SyncStatus::Live).await;
    }
    let shown = ws_thread.state().read().projection.clone().unwrap();
    assert_eq!(shown.thread.title.len(), title_size);
    assert_eq!(
        ws_thread.state().read().projection,
        other_thread.state().read().projection
    );
    assert_eq!(*ws.shell().read(), *other.shell().read());

    let command = serde_json::from_value(json!({
        "type": "thread.metadata.update", "commandId": "rename-thread",
        "threadId": thread_id, "title": "Renamed",
    }))
    .unwrap();
    let sequence = other.dispatch(&command).await.unwrap().sequence;
    for thread in [&ws_thread, &other_thread] {
        wait_for(thread.state(), |s| s.cursor == Some(sequence)).await;
        assert_eq!(
            thread
                .state()
                .read()
                .projection
                .as_ref()
                .unwrap()
                .thread
                .title,
            "Renamed"
        );
    }
    for client in [&ws, &other] {
        wait_for(client.shell(), |s| {
            s.threads
                .get(&thread_id)
                .is_some_and(|t| t.title == "Renamed")
        })
        .await;
        assert!(
            client
                .session()
                .unwrap()
                .call("server.probe", json!({}))
                .await
                .unwrap()["serverTime"]
                .is_string()
        );
    }
    assert_eq!(*ws.shell().read(), *other.shell().read());

    let old = other.session().unwrap();
    server.restart(|_| {}).await;
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), old.closed())
            .await
            .unwrap(),
        kiln_client::session::SessionClosed::Remote
    );
    reconnected(&other, &old).await;
    wait_for(other_thread.state(), |s| s.status == SyncStatus::Live).await;
    assert_eq!(other_thread.state().read().cursor, Some(sequence));
}
