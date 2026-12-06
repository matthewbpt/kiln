mod support;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use kiln_client::connection::{ConnectError, Connection, Connector, establish_session};
use kiln_client::credentials::{EnvironmentRecord, MemoryCredentialStore};
use kiln_client::observable::Observable;
use kiln_client::registry::EnvironmentRegistry;
use kiln_client::session::RpcSession;
use kiln_client::shell::SyncStatus;
use kiln_protocol::ids::ThreadId;
use kiln_protocol::rpc::{ClientMessage, EmbeddedMessage, Request, StreamItem};
use kiln_protocol::server_config::ServerConfig;
use kiln_server::EmbeddedRpc;
use serde_json::json;
use support::{TestServer, fast_policy, reconnected, registry, wait_for};

struct EmbeddedConnector(Mutex<EmbeddedRpc>);

#[async_trait::async_trait]
impl Connector for EmbeddedConnector {
    async fn connect(
        &self,
        record: &EnvironmentRecord,
        config: &Observable<Option<ServerConfig>>,
    ) -> Result<Connection, ConnectError> {
        let (incoming, outgoing) = self
            .0
            .lock()
            .unwrap()
            .open(&record.token)
            .map_err(|error| ConnectError::Network(error.to_string()))?;
        establish_session(
            RpcSession::start_embedded(incoming, outgoing),
            &record.environment_id,
            config,
        )
        .await
    }
}

#[tokio::test]
async fn embedded_snapshots_stay_typed_and_both_clients_apply_the_same_updates() {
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

    let endpoint = running.embedded_rpc();
    let (mut incoming, outgoing) = endpoint.open(&ws.record().token).unwrap();
    outgoing
        .send(ClientMessage::Request(Request::new(
            1,
            "orchestration.subscribeThread",
            json!({"threadId": thread_id}),
        )))
        .unwrap();
    let reply = tokio::time::timeout(Duration::from_secs(10), incoming.recv())
        .await
        .unwrap()
        .unwrap();
    let EmbeddedMessage::Chunk { values, .. } = reply else {
        panic!("expected an embedded chunk");
    };
    let Some(StreamItem::Thread(item)) = values.into_iter().next() else {
        panic!("expected a typed thread item");
    };
    let kiln_protocol::orchestration::ThreadStreamItem::Snapshot(snapshot) = *item else {
        panic!("expected a thread snapshot");
    };
    assert_eq!(snapshot.projection.thread.title.len(), title_size);
    drop(snapshot);

    outgoing
        .send(ClientMessage::Request(Request::new(
            2,
            "orchestration.subscribeShell",
            json!({}),
        )))
        .unwrap();
    let reply = tokio::time::timeout(Duration::from_secs(10), incoming.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        reply,
        EmbeddedMessage::Chunk { request_id, values }
            if request_id == 2_u64.into() && matches!(values.first(),
                Some(StreamItem::Shell(item))
                    if matches!(item.as_ref(), kiln_protocol::orchestration::ShellStreamItem::Snapshot { .. }))
    ));
    drop((incoming, outgoing));

    let connector = Arc::new(EmbeddedConnector(Mutex::new(endpoint)));
    let embedded_registry = EnvironmentRegistry::new(
        Arc::new(MemoryCredentialStore::default()),
        connector.clone(),
        fast_policy(),
    );
    let embedded = embedded_registry.add(ws.record()).unwrap();
    for client in [&ws, &embedded] {
        wait_for(client.shell(), |s| {
            s.status == SyncStatus::Live && s.threads.contains_key(&thread_id)
        })
        .await;
    }

    let ws_thread = ws.subscribe_thread(&thread_id);
    let embedded_thread = embedded.subscribe_thread(&thread_id);
    for thread in [&ws_thread, &embedded_thread] {
        wait_for(thread.state(), |s| s.status == SyncStatus::Live).await;
    }
    assert_eq!(
        ws_thread.state().read().projection,
        embedded_thread.state().read().projection
    );
    assert_eq!(*ws.shell().read(), *embedded.shell().read());

    let command = serde_json::from_value(json!({
        "type": "thread.metadata.update", "commandId": "rename-thread",
        "threadId": thread_id, "title": "Renamed",
    }))
    .unwrap();
    let sequence = embedded.dispatch(&command).await.unwrap().sequence;
    for thread in [&ws_thread, &embedded_thread] {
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
    for client in [&ws, &embedded] {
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
    assert_eq!(*ws.shell().read(), *embedded.shell().read());

    let old = embedded.session().unwrap();
    server.restart(|_| {}).await;
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), old.closed())
            .await
            .unwrap(),
        kiln_client::session::SessionClosed::Remote
    );
    *connector.0.lock().unwrap() = server.server.as_ref().unwrap().embedded_rpc();
    reconnected(&embedded, &old).await;
    wait_for(embedded_thread.state(), |s| s.status == SyncStatus::Live).await;
    assert_eq!(embedded_thread.state().read().cursor, Some(sequence));
}
