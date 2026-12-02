//! The whole client stack against our own server, in process.

mod support;

use std::sync::{Arc, Mutex};

use futures::stream;
use kiln_client::environment::MutationError;
use kiln_client::pairing::{ClientIdentity, PairingTarget};
use kiln_client::shell::SyncStatus;
use kiln_client::supervisor::ConnectionState;
use kiln_protocol::auth::AuthScope;
use kiln_protocol::ids::{CommandId, ThreadId};
use kiln_protocol::orchestration::Command;
use kiln_server::rpc::{Registry, RpcResult};
use serde_json::{Value, json};
use support::{TestServer, reconnected, registry, trace_frames, wait_for};

const LONG_STREAM_ITEMS: u64 = 100;

async fn pair_into(
    registry: &kiln_client::registry::EnvironmentRegistry,
    server: &TestServer,
) -> Arc<kiln_client::environment::EnvironmentClient> {
    let target =
        PairingTarget::from_host_and_code(&server.addr.to_string(), &server.pairing_code())
            .unwrap();
    registry
        .pair(&target, &ClientIdentity::default())
        .await
        .unwrap()
}

#[tokio::test]
async fn pairs_connects_and_the_shell_subscription_receives_the_snapshot() {
    let server = TestServer::start().await;
    let registry = registry();
    let client = pair_into(&registry, &server).await;

    wait_for(client.connection_state(), |s| *s == ConnectionState::Ready).await;
    wait_for(client.shell(), |s| s.status == SyncStatus::Live).await;
    let shell = client.shell().get();
    assert_eq!(shell.cursor, Some(0));
    assert!(shell.projects.is_empty() && shell.threads.is_empty());
    assert_eq!(registry.environments().read().len(), 1);
    assert!(registry.get(&client.environment_id()).is_some());
}

#[tokio::test]
async fn the_supervisor_reconnects_after_the_server_restarts_and_the_shell_resumes_with_its_cursor()
{
    let mut server = TestServer::start().await;
    let registry = registry();
    let client = pair_into(&registry, &server).await;
    wait_for(client.shell(), |s| s.status == SyncStatus::Live).await;

    let old = client.session().unwrap();
    server.restart(|_| {}).await;
    // The restarted server keeps its auth database, so the same token works again.
    reconnected(&client, &old).await;
    wait_for(client.shell(), |s| s.status == SyncStatus::Live).await;
    // The stub answers `afterSequence: 0` with an empty replay, so the state kept its cursor.
    assert_eq!(client.shell().get().cursor, Some(0));
}

/// Registers thread subscription and command handlers, recording every payload received.
fn orchestration(registry: &mut Registry, seen: Arc<Mutex<Vec<(String, Value)>>>) {
    let frames = trace_frames();
    let snapshot = frames[14]["values"][0].clone();
    let synchronized = frames[14]["values"][1].clone();
    let event = frames[16]["values"][0].clone();

    let thread_seen = seen.clone();
    registry.register_stream(
        "orchestration.subscribeThread",
        AuthScope::OrchestrationRead,
        move |_, payload: Value| {
            thread_seen
                .lock()
                .unwrap()
                .push(("subscribeThread".into(), payload.clone()));
            let items = if payload.get("afterSequence").is_some() {
                // A resume: nothing newer than the cursor, then the marker.
                vec![synchronized.clone()]
            } else {
                vec![snapshot.clone(), synchronized.clone(), event.clone()]
            };
            stream::iter(items.into_iter().map(RpcResult::Ok)).chain_pending()
        },
    );

    let command_seen = seen;
    registry.register_unary(
        "orchestration.dispatchCommand",
        AuthScope::OrchestrationOperate,
        move |_, payload: Value| {
            command_seen
                .lock()
                .unwrap()
                .push(("dispatchCommand".into(), payload.clone()));
            async move {
                if payload["type"] == "thread.archive" {
                    Ok(json!({"sequence": 7}))
                } else {
                    Err(kiln_server::rpc::RpcError::Fail(json!({
                        "_tag": "OrchestrationV2DispatchCommandError",
                        "commandId": payload["commandId"],
                        "commandType": payload["type"],
                        "message": "nope",
                    })))
                }
            }
        },
    );
}

trait ChainPending: futures::Stream + Sized {
    fn chain_pending(self) -> futures::stream::Chain<Self, futures::stream::Pending<Self::Item>> {
        use futures::StreamExt;
        self.chain(stream::pending())
    }
}
impl<S: futures::Stream> ChainPending for S {}

#[tokio::test]
async fn thread_subscription_projects_events_and_resumes_after_a_reconnect() {
    let seen: Arc<Mutex<Vec<(String, Value)>>> = Arc::default();
    let extend_seen = seen.clone();
    let mut server = TestServer::start_with(|r| orchestration(r, extend_seen)).await;
    let registry = registry();
    let client = pair_into(&registry, &server).await;
    wait_for(client.connection_state(), |s| *s == ConnectionState::Ready).await;

    let thread = client.subscribe_thread(&ThreadId::new("thread-v2"));
    wait_for(thread.state(), |s| {
        s.cursor == Some(6) && s.status == SyncStatus::Live
    })
    .await;
    assert_eq!(
        thread
            .state()
            .read()
            .projection
            .as_ref()
            .unwrap()
            .runtime_requests
            .len(),
        1,
        "the event was applied to the snapshot"
    );
    // The first subscription carried no cursor and the completion-marker request.
    assert_eq!(
        seen.lock().unwrap()[0].1,
        json!({"threadId": "thread-v2", "requestCompletionMarker": true})
    );

    // Subscribing again shares the stream.
    let again = client.subscribe_thread(&ThreadId::new("thread-v2"));
    assert_eq!(seen.lock().unwrap().len(), 1);
    drop(again);

    let old = client.session().unwrap();
    let extend_seen = seen.clone();
    server
        .restart(move |r| orchestration(r, extend_seen.clone()))
        .await;
    reconnected(&client, &old).await;
    wait_for(thread.state(), |s| s.status == SyncStatus::Live).await;

    let resumed = seen.lock().unwrap().last().cloned().unwrap();
    assert_eq!(resumed.0, "subscribeThread");
    assert_eq!(
        resumed.1,
        json!({"threadId": "thread-v2", "afterSequence": 6, "requestCompletionMarker": true})
    );
    // Data survived the reconnect.
    assert_eq!(
        thread
            .state()
            .read()
            .projection
            .as_ref()
            .unwrap()
            .runtime_requests
            .len(),
        1
    );
}

#[tokio::test]
async fn mutations_report_typed_rejections_and_are_not_replayed_across_reconnects() {
    let seen: Arc<Mutex<Vec<(String, Value)>>> = Arc::default();
    let extend_seen = seen.clone();
    let mut server = TestServer::start_with(|r| orchestration(r, extend_seen)).await;
    let registry = registry();
    let client = pair_into(&registry, &server).await;
    wait_for(client.connection_state(), |s| *s == ConnectionState::Ready).await;

    let archive = Command::ThreadArchive {
        command_id: CommandId::new("cmd-1"),
        thread_id: ThreadId::new("thread-v2"),
    };
    assert_eq!(client.dispatch(&archive).await.unwrap().sequence, 7);

    let delete = Command::ThreadDelete {
        command_id: CommandId::new("cmd-2"),
        thread_id: ThreadId::new("thread-v2"),
        only_if_unused: None,
    };
    let error = client.dispatch(&delete).await.unwrap_err();
    assert!(
        matches!(&error, MutationError::Rejected { message, .. } if message == "nope"),
        "{error:?}"
    );

    // While the server is down the client does not queue commands for later.
    let old = client.session().unwrap();
    server.server.take().unwrap().shutdown().await;
    wait_for(client.connection_state(), |s| *s != ConnectionState::Ready).await;
    assert_eq!(
        client.dispatch(&archive).await.unwrap_err(),
        MutationError::NotConnected
    );
    let before = seen
        .lock()
        .unwrap()
        .iter()
        .filter(|(k, _)| k == "dispatchCommand")
        .count();

    let extend_seen = seen.clone();
    server
        .restart(move |r| orchestration(r, extend_seen.clone()))
        .await;
    reconnected(&client, &old).await;
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let after = seen
        .lock()
        .unwrap()
        .iter()
        .filter(|(k, _)| k == "dispatchCommand")
        .count();
    assert_eq!(before, after, "no command was replayed after reconnecting");
}

#[tokio::test]
async fn a_long_stream_is_fully_delivered_because_every_chunk_is_acked() {
    // The server lets 8 chunks be in flight; 100 one-item chunks only arrive if acks flow.
    let server = TestServer::start_with(|registry| {
        registry.register_stream(
            "test.longStream",
            AuthScope::OrchestrationRead,
            |_, _: Value| {
                // One item per chunk: a ready batch would be sent as a single chunk.
                stream::unfold(0, |n| async move {
                    if n == LONG_STREAM_ITEMS {
                        return None;
                    }
                    tokio::time::sleep(std::time::Duration::from_micros(200)).await;
                    Some((RpcResult::Ok(json!({"n": n})), n + 1))
                })
            },
        );
    })
    .await;
    let registry = registry();
    let client = pair_into(&registry, &server).await;
    wait_for(client.connection_state(), |s| *s == ConnectionState::Ready).await;
    let session = client.session().unwrap();
    let mut stream = session.stream("test.longStream", json!({}));
    let mut count = 0;
    while let Some(item) = tokio::time::timeout(std::time::Duration::from_secs(10), stream.next())
        .await
        .expect("stream stalled: acks are not flowing")
    {
        assert_eq!(item.unwrap()["n"], count);
        count += 1;
    }
    assert_eq!(count, LONG_STREAM_ITEMS);
}

#[tokio::test]
async fn a_revoked_token_lands_in_auth_failed_until_new_credentials_arrive() {
    let server = TestServer::start().await;
    let registry = registry();
    let client = pair_into(&registry, &server).await;
    wait_for(client.connection_state(), |s| *s == ConnectionState::Ready).await;

    // Replace the token with garbage and drop the connection by restarting.
    let mut record = client.record();
    let good = record.token.clone();
    record.token = "revoked".into();
    client.set_record(record.clone());
    let mut server = server;
    server.restart(|_| {}).await;
    wait_for(client.connection_state(), |s| {
        matches!(s, ConnectionState::AuthFailed { .. })
    })
    .await;

    // Re-pairing (here: restoring a good token) recovers without an explicit wake.
    record.token = good;
    client.set_record(record);
    wait_for(client.connection_state(), |s| *s == ConnectionState::Ready).await;
}

#[tokio::test]
async fn renaming_an_environment_keeps_the_connection_and_changes_only_its_label() {
    let server = TestServer::start().await;
    let registry = registry();
    let client = pair_into(&registry, &server).await;
    wait_for(client.connection_state(), |s| *s == ConnectionState::Ready).await;
    let before = client.record();

    registry
        .rename(&client.environment_id(), "My devbox")
        .unwrap();

    let after = client.record();
    assert_eq!(after.label, "My devbox");
    assert_eq!(
        (after.environment_id, after.base_url, after.token),
        (before.environment_id, before.base_url, before.token)
    );
    assert_eq!(*client.connection_state().read(), ConnectionState::Ready);
    // Unknown environments are ignored, not an error.
    registry.rename("nope", "x").unwrap();
}
