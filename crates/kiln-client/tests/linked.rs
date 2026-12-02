//! Reading a thread of a linked environment through the one this client is connected to, against
//! a stub that answers `peerLinks.*` the way a real T3 relay does.

mod support;

use std::sync::{Arc, Mutex};

use futures::{StreamExt, stream};
use kiln_client::linked::{HistoryLoad, ReadFailure};
use kiln_client::pairing::{ClientIdentity, PairingTarget};
use kiln_client::shell::SyncStatus;
use kiln_client::supervisor::ConnectionState;
use kiln_protocol::auth::AuthScope;
use kiln_protocol::ids::ThreadId;
use kiln_server::rpc::{Registry, RpcError, RpcResult};
use serde_json::{Value, json};
use support::{TestServer, registry, wait_for};

/// A real snapshot cut to its newest 15 rows, and the page of the 10 older ones.
fn window() -> (Value, Value) {
    let text = include_str!("../../kiln-protocol/tests/fixtures/thread_snapshots.json");
    let mut snapshot = serde_json::from_str::<Vec<Value>>(text).unwrap().remove(1);
    let rows = snapshot["projection"]["visibleTurnItems"]
        .as_array()
        .unwrap()
        .clone();
    snapshot["projection"]["visibleTurnItems"] = json!(rows[10..]);
    snapshot["historyCursor"] = json!("cursor-1");
    snapshot["hasMoreHistory"] = json!(true);
    snapshot["latestLocalTurnOrdinal"] = Value::Null;
    let page = json!({
        "snapshotSequence": snapshot["snapshotSequence"],
        "items": rows[..10],
        "nextCursor": null,
        "hasMoreHistory": false,
    });
    (snapshot, page)
}

fn unreachable_error() -> RpcError {
    RpcError::Fail(json!({
        "_tag": "PeerLinkThreadReadError",
        "reason": "unreachable",
        "label": "Mac",
        "message": "Mac did not answer.",
    }))
}

/// A relay that first fails as unreachable, then serves the thread; every request is recorded.
fn relay(registry: &mut Registry, seen: Arc<Mutex<Vec<(String, Value)>>>) {
    let (snapshot, page) = window();
    let opened = Arc::new(Mutex::new(0));
    let stream_seen = seen.clone();
    registry.register_stream(
        "peerLinks.subscribeThread",
        AuthScope::OrchestrationRead,
        move |_, payload: Value| {
            stream_seen
                .lock()
                .unwrap()
                .push(("subscribeThread".into(), payload));
            let attempt = {
                let mut opened = opened.lock().unwrap();
                *opened += 1;
                *opened
            };
            let items: Vec<RpcResult<Value>> = if attempt == 1 {
                vec![Err(unreachable_error())]
            } else {
                vec![Ok(snapshot.clone()), Ok(json!({"kind": "synchronized"}))]
            };
            stream::iter(items).chain(stream::pending())
        },
    );
    registry.register_unary(
        "peerLinks.threadHistoryPage",
        AuthScope::OrchestrationRead,
        move |_, payload: Value| {
            seen.lock()
                .unwrap()
                .push(("threadHistoryPage".into(), payload));
            let page = page.clone();
            async move { Ok(page) }
        },
    );
}

#[tokio::test]
async fn an_unreachable_environment_is_reported_and_asked_again_on_request() {
    let seen: Arc<Mutex<Vec<(String, Value)>>> = Arc::default();
    let relay_seen = seen.clone();
    let server = TestServer::start_with(move |r| relay(r, relay_seen)).await;
    let registry = registry();
    let target =
        PairingTarget::from_host_and_code(&server.addr.to_string(), &server.pairing_code())
            .unwrap();
    let client = registry
        .pair(&target, &ClientIdentity::default())
        .await
        .unwrap();
    wait_for(client.connection_state(), |s| *s == ConnectionState::Ready).await;

    let thread = client.subscribe_linked_thread("env-b", &ThreadId::new("thread-1"));
    wait_for(thread.state(), |s| s.error.is_some()).await;
    {
        let state = thread.state().read();
        let error = state.error.as_ref().unwrap();
        assert_eq!(error.reason, ReadFailure::Unreachable);
        assert!(error.retries_by_itself());
        assert!(state.projection.is_none());
        assert_eq!(state.status, SyncStatus::Disconnected);
    }
    // The stub answers the first open with a failure; the payload names both environments.
    assert_eq!(
        seen.lock().unwrap()[0],
        (
            "subscribeThread".to_owned(),
            json!({"environmentId": "env-b", "threadId": "thread-1"})
        )
    );

    // The client waits 15 s by itself; "Try again" does not.
    thread.retry();
    wait_for(thread.state(), |s| {
        s.status == SyncStatus::Live && s.projection.is_some()
    })
    .await;
    assert!(thread.state().read().error.is_none());
    assert_eq!(
        thread
            .state()
            .read()
            .projection
            .as_ref()
            .unwrap()
            .visible_turn_items
            .len(),
        15
    );

    // Earlier turns come from the history route with the snapshot's cursor.
    thread.load_earlier();
    wait_for(thread.state(), |s| {
        s.history == HistoryLoad::Idle && s.history_cursor.is_none()
    })
    .await;
    assert_eq!(
        thread
            .state()
            .read()
            .projection
            .as_ref()
            .unwrap()
            .visible_turn_items
            .len(),
        25
    );
    assert_eq!(
        seen.lock().unwrap().last().unwrap(),
        &(
            "threadHistoryPage".to_owned(),
            json!({"environmentId": "env-b", "threadId": "thread-1", "cursor": "cursor-1"})
        )
    );
}

#[tokio::test]
async fn a_refusal_that_will_not_pass_ends_the_stream_until_the_user_asks() {
    let opened: Arc<Mutex<u32>> = Arc::default();
    let counted = opened.clone();
    let server = TestServer::start_with(move |r| {
        r.register_stream(
            "peerLinks.subscribeThread",
            AuthScope::OrchestrationRead,
            move |_, _: Value| {
                *counted.lock().unwrap() += 1;
                stream::iter(vec![RpcResult::<Value>::Err(RpcError::Fail(json!({
                    "_tag": "PeerLinkThreadReadError",
                    "reason": "thread_not_found",
                    "label": "Mac",
                    "message": "That thread is no longer on Mac.",
                })))])
            },
        );
    })
    .await;
    let registry = registry();
    let target =
        PairingTarget::from_host_and_code(&server.addr.to_string(), &server.pairing_code())
            .unwrap();
    let client = registry
        .pair(&target, &ClientIdentity::default())
        .await
        .unwrap();
    wait_for(client.connection_state(), |s| *s == ConnectionState::Ready).await;

    let thread = client.subscribe_linked_thread("env-b", &ThreadId::new("gone"));
    wait_for(thread.state(), |s| s.error.is_some()).await;
    assert_eq!(
        thread.state().read().error.as_ref().unwrap().reason,
        ReadFailure::ThreadNotFound
    );
    // Not asked again by itself, however long it waits (the usual backoff starts at a second).
    tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
    assert_eq!(*opened.lock().unwrap(), 1);

    thread.retry();
    wait_for(thread.state(), |s| s.error.is_some()).await;
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert_eq!(
        *opened.lock().unwrap(),
        2,
        "asking again opens it once more"
    );
}
