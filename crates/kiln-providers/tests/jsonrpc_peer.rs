//! The JSON-RPC peer over a channel-backed transport: request ids, response routing,
//! server-initiated requests and notifications (Codex wire style: no `"jsonrpc"` member).

use std::time::Duration;

use kiln_providers::jsonrpc::{CallError, Inbound, JsonRpcPeer};
use kiln_providers::transport::Transport;
use serde_json::{Value, json};
use tokio::sync::mpsc;

/// The far end of a peer: what the process would read and write.
struct Remote {
    /// Frames the peer wrote.
    written: mpsc::Receiver<Value>,
    /// Frames the peer reads.
    send: mpsc::Sender<Value>,
}

fn peer() -> (JsonRpcPeer, mpsc::Receiver<Inbound>, Remote) {
    let (out_tx, written) = mpsc::channel(16);
    let (send, in_rx) = mpsc::channel(16);
    let (peer, inbound) = JsonRpcPeer::start(Transport::new(out_tx, in_rx, Box::new(())));
    (peer, inbound, Remote { written, send })
}

async fn next<T>(rx: &mut mpsc::Receiver<T>) -> T {
    tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("timed out")
        .expect("channel closed")
}

#[tokio::test]
async fn requests_get_sequential_ids_and_no_jsonrpc_member() {
    let (peer, _inbound, mut remote) = peer();
    let first = tokio::spawn({
        let peer = peer.clone();
        async move {
            peer.request("initialize", json!({"clientInfo": {"name": "x"}}))
                .await
        }
    });
    assert_eq!(
        next(&mut remote.written).await,
        json!({"id": 1, "method": "initialize", "params": {"clientInfo": {"name": "x"}}})
    );
    remote
        .send
        .send(json!({"id": 1, "result": {"ok": true}}))
        .await
        .unwrap();
    assert_eq!(first.await.unwrap().unwrap(), json!({"ok": true}));

    let second = tokio::spawn({
        let peer = peer.clone();
        async move { peer.request("model/list", Value::Null).await }
    });
    // Null params are left out entirely.
    assert_eq!(
        next(&mut remote.written).await,
        json!({"id": 2, "method": "model/list"})
    );
    remote
        .send
        .send(json!({"id": 2, "result": {}}))
        .await
        .unwrap();
    second.await.unwrap().unwrap();
}

#[tokio::test]
async fn responses_route_to_their_request_in_any_order() {
    let (peer, _inbound, mut remote) = peer();
    let a = tokio::spawn({
        let peer = peer.clone();
        async move { peer.request("a", json!({})).await }
    });
    assert_eq!(next(&mut remote.written).await["id"], 1);
    let b = tokio::spawn({
        let peer = peer.clone();
        async move { peer.request("b", json!({})).await }
    });
    assert_eq!(next(&mut remote.written).await["id"], 2);
    remote
        .send
        .send(json!({"id": 2, "result": "second"}))
        .await
        .unwrap();
    remote
        .send
        .send(json!({"id": 1, "result": "first"}))
        .await
        .unwrap();
    assert_eq!(a.await.unwrap().unwrap(), json!("first"));
    assert_eq!(b.await.unwrap().unwrap(), json!("second"));
}

#[tokio::test]
async fn error_responses_surface_code_and_message() {
    let (peer, _inbound, mut remote) = peer();
    let call = tokio::spawn({
        let peer = peer.clone();
        async move { peer.request("initialize", json!({})).await }
    });
    next(&mut remote.written).await;
    remote
        .send
        .send(json!({"id": 1, "error": {"code": -32600, "message": "Already initialized"}}))
        .await
        .unwrap();
    match call.await.unwrap() {
        Err(CallError::Rpc(error)) => {
            assert_eq!(error.code, -32600);
            assert_eq!(error.message, "Already initialized");
        }
        other => panic!("expected an rpc error, got {other:?}"),
    }
}

#[tokio::test]
async fn notifications_are_written_without_an_id() {
    let (peer, _inbound, mut remote) = peer();
    peer.notify("initialized", Value::Null).await.unwrap();
    assert_eq!(
        next(&mut remote.written).await,
        json!({"method": "initialized"})
    );
    peer.notify("thread/x", json!({"a": 1})).await.unwrap();
    assert_eq!(
        next(&mut remote.written).await,
        json!({"method": "thread/x", "params": {"a": 1}})
    );
}

#[tokio::test]
async fn server_requests_and_notifications_arrive_in_order_and_can_be_answered() {
    let (peer, mut inbound, mut remote) = peer();
    remote
        .send
        .send(json!({"method": "turn/started", "params": {"threadId": "t"}}))
        .await
        .unwrap();
    remote
        .send
        .send(json!({"method": "item/commandExecution/requestApproval", "id": 0, "params": {"itemId": "i"}}))
        .await
        .unwrap();
    remote
        .send
        .send(json!({"method": "x/y", "id": "str-id", "params": {}}))
        .await
        .unwrap();

    match next(&mut inbound).await {
        Inbound::Notification { method, params } => {
            assert_eq!(method, "turn/started");
            assert_eq!(params, json!({"threadId": "t"}));
        }
        other => panic!("{other:?}"),
    }
    match next(&mut inbound).await {
        Inbound::Request { id, method, params } => {
            assert_eq!(id, json!(0));
            assert_eq!(method, "item/commandExecution/requestApproval");
            assert_eq!(params, json!({"itemId": "i"}));
            peer.respond(id, json!({"decision": "accept"}))
                .await
                .unwrap();
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(
        next(&mut remote.written).await,
        json!({"id": 0, "result": {"decision": "accept"}})
    );
    match next(&mut inbound).await {
        Inbound::Request { id, .. } => {
            peer.respond_error(id, -32601, "no such method")
                .await
                .unwrap();
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(
        next(&mut remote.written).await,
        json!({"id": "str-id", "error": {"code": -32601, "message": "no such method"}})
    );
}

#[tokio::test]
async fn a_request_can_wait_while_server_requests_are_served() {
    // Responses are routed independently of the inbound stream, so serving a server request
    // while a call is outstanding works.
    let (peer, mut inbound, mut remote) = peer();
    let call = tokio::spawn({
        let peer = peer.clone();
        async move { peer.request("turn/start", json!({})).await }
    });
    next(&mut remote.written).await;
    remote
        .send
        .send(json!({"method": "m", "id": 7, "params": {}}))
        .await
        .unwrap();
    let Inbound::Request { id, .. } = next(&mut inbound).await else {
        panic!("expected a request");
    };
    peer.respond(id, json!({})).await.unwrap();
    remote
        .send
        .send(json!({"id": 1, "result": {"turn": 1}}))
        .await
        .unwrap();
    assert_eq!(call.await.unwrap().unwrap(), json!({"turn": 1}));
}

#[tokio::test]
async fn eof_fails_pending_calls_and_ends_the_inbound_stream() {
    let (peer, mut inbound, mut remote) = peer();
    let call = tokio::spawn({
        let peer = peer.clone();
        async move { peer.request("turn/start", json!({})).await }
    });
    next(&mut remote.written).await;
    drop(remote.send);
    assert!(matches!(call.await.unwrap(), Err(CallError::Closed)));
    assert!(
        tokio::time::timeout(Duration::from_secs(5), inbound.recv())
            .await
            .unwrap()
            .is_none()
    );
    assert!(matches!(
        peer.request("late", json!({})).await,
        Err(CallError::Closed)
    ));
}

#[tokio::test]
async fn request_with_timeout_gives_up_and_forgets_the_call() {
    let (peer, _inbound, mut remote) = peer();
    let result = peer
        .request_with_timeout("slow", json!({}), Duration::from_millis(30))
        .await;
    assert!(matches!(result, Err(CallError::Timeout)));
    next(&mut remote.written).await;
    // A late answer is dropped without disturbing later calls.
    remote
        .send
        .send(json!({"id": 1, "result": {}}))
        .await
        .unwrap();
    let call = tokio::spawn({
        let peer = peer.clone();
        async move { peer.request("next", json!({})).await }
    });
    assert_eq!(next(&mut remote.written).await["id"], 2);
    remote
        .send
        .send(json!({"id": 2, "result": "ok"}))
        .await
        .unwrap();
    assert_eq!(call.await.unwrap().unwrap(), json!("ok"));
}

#[tokio::test]
async fn a_jsonrpc_member_on_inbound_frames_is_tolerated() {
    let (peer, mut inbound, mut remote) = peer();
    let call = tokio::spawn({
        let peer = peer.clone();
        async move { peer.request("a", json!({})).await }
    });
    next(&mut remote.written).await;
    remote
        .send
        .send(json!({"jsonrpc": "2.0", "id": 1, "result": 5}))
        .await
        .unwrap();
    assert_eq!(call.await.unwrap().unwrap(), json!(5));
    remote
        .send
        .send(json!({"jsonrpc": "2.0", "method": "n", "params": {}}))
        .await
        .unwrap();
    assert!(matches!(
        next(&mut inbound).await,
        Inbound::Notification { .. }
    ));
}

fn versioned_peer() -> (JsonRpcPeer, mpsc::Receiver<Inbound>, Remote) {
    let (out_tx, written) = mpsc::channel(16);
    let (send, in_rx) = mpsc::channel(16);
    let (peer, inbound) = JsonRpcPeer::start_versioned(Transport::new(out_tx, in_rx, Box::new(())));
    (peer, inbound, Remote { written, send })
}

#[tokio::test]
async fn a_versioned_peer_stamps_every_outbound_frame_with_the_version_member_first() {
    let (peer, mut inbound, mut remote) = versioned_peer();
    let call = tokio::spawn({
        let peer = peer.clone();
        async move {
            peer.request("initialize", json!({"protocolVersion": 2}))
                .await
        }
    });
    let frame = next(&mut remote.written).await;
    assert_eq!(
        frame.to_string(),
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":2}}"#
    );
    remote
        .send
        .send(json!({"jsonrpc": "2.0", "id": 1, "result": {"ok": true}}))
        .await
        .unwrap();
    assert_eq!(call.await.unwrap().unwrap(), json!({"ok": true}));

    peer.notify("session/cancel", Value::Null).await.unwrap();
    assert_eq!(
        next(&mut remote.written).await.to_string(),
        r#"{"jsonrpc":"2.0","method":"session/cancel"}"#
    );

    remote
        .send
        .send(json!({"jsonrpc": "2.0", "id": "p-1", "method": "session/request_permission", "params": {}}))
        .await
        .unwrap();
    let Inbound::Request { id, .. } = next(&mut inbound).await else {
        panic!("expected a request");
    };
    peer.respond(id.clone(), json!({"outcome": "cancelled"}))
        .await
        .unwrap();
    assert_eq!(
        next(&mut remote.written).await.to_string(),
        r#"{"jsonrpc":"2.0","id":"p-1","result":{"outcome":"cancelled"}}"#
    );
    peer.respond_error(id, -32601, "nope").await.unwrap();
    assert_eq!(
        next(&mut remote.written).await.to_string(),
        r#"{"jsonrpc":"2.0","id":"p-1","error":{"code":-32601,"message":"nope"}}"#
    );
}

#[tokio::test]
async fn a_deferred_request_lets_the_caller_serve_inbound_requests_while_it_waits() {
    let (peer, mut inbound, mut remote) = peer();
    let mut pending = peer
        .request_deferred("session/prompt", json!({}))
        .await
        .unwrap();
    assert_eq!(next(&mut remote.written).await["id"], 1);
    remote
        .send
        .send(json!({"method": "ask", "id": 9, "params": {}}))
        .await
        .unwrap();
    let Inbound::Request { id, .. } = next(&mut inbound).await else {
        panic!("expected a request");
    };
    peer.respond(id, json!({})).await.unwrap();
    remote
        .send
        .send(json!({"id": 1, "result": {"stopReason": "end_turn"}}))
        .await
        .unwrap();
    assert_eq!(
        (&mut pending).await.unwrap(),
        json!({"stopReason": "end_turn"})
    );
}

#[tokio::test]
async fn dropping_a_deferred_request_forgets_it_and_closing_fails_it() {
    let (peer, _inbound, mut remote) = peer();
    drop(peer.request_deferred("a", json!({})).await.unwrap());
    next(&mut remote.written).await;
    // The answer to a forgotten call is dropped without disturbing the next one.
    remote
        .send
        .send(json!({"id": 1, "result": "late"}))
        .await
        .unwrap();
    let pending = peer.request_deferred("b", json!({})).await.unwrap();
    assert_eq!(next(&mut remote.written).await["id"], 2);
    drop(remote.send);
    assert_eq!(pending.await, Err(CallError::Closed));
}
