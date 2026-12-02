//! RPC session behaviour over a real socket: unknown methods, scopes, ack credit, interrupts,
//! ping/pong and frame splitting.

mod support;

use std::time::Duration;

use futures::{StreamExt, stream};
use kiln_protocol::auth::AuthScope;
use kiln_protocol::rpc::FramePartJoiner;
use kiln_server::rpc::{Registry, RpcResult};
use serde_json::{Value, json};
use support::{Harness, fixture};

fn request(id: u64, tag: &str, payload: Value) -> Value {
    json!({"_tag": "Request", "id": id, "tag": tag, "payload": payload, "headers": []})
}

/// `test.count`: `{n, delayMs}` → n items, one every `delayMs`, then the stream ends.
fn register_count(registry: &mut Registry) {
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Input {
        n: u64,
        delay_ms: u64,
        /// Quiet time before the first item.
        #[serde(default)]
        lead_ms: u64,
    }
    registry.register_stream(
        "test.count",
        AuthScope::OrchestrationRead,
        |_, input: Input| {
            let delay = Duration::from_millis(input.delay_ms);
            let lead = Duration::from_millis(input.lead_ms);
            stream::iter(0..input.n).then(move |i| async move {
                if i == 0 {
                    tokio::time::sleep(lead).await;
                }
                tokio::time::sleep(delay).await;
                RpcResult::Ok(i)
            })
        },
    );
    registry.register_unary(
        "test.big",
        AuthScope::OrchestrationRead,
        |_, bytes: usize| async move { Ok("x".repeat(bytes)) },
    );
}

#[tokio::test]
async fn unknown_methods_fail_with_effects_unknown_request_tag_defect() {
    let harness = Harness::start().await;
    let mut ws = harness.connect_mobile().await;
    ws.send(request(11, "no.such.method", json!({}))).await;
    assert_eq!(
        ws.recv().await,
        fixture("ws/exit-encodings.json")["defect_unknown_method"]
    );
}

#[tokio::test]
async fn undecodable_frames_get_a_connection_defect() {
    let harness = Harness::start().await;
    let mut ws = harness.connect_mobile().await;
    ws.send(json!({"_tag": "Bogus"})).await;
    assert_eq!(
        ws.recv().await,
        fixture("ws/exit-encodings.json")["connection_defect"]
    );
}

#[tokio::test]
async fn a_session_without_the_methods_scope_is_refused() {
    let harness = Harness::start().await;
    let code = harness.pair(Some(vec![AuthScope::AccessRead]));
    let token = harness.exchange(&code).await;
    let ticket = harness.ticket(&token).await;
    let mut ws = harness.connect(&ticket, "").await;
    ws.send(request(0, "subscribeServerConfig", json!({})))
        .await;
    assert_eq!(
        ws.recv().await,
        json!({"_tag": "Exit", "requestId": 0, "exit": {"_tag": "Failure", "cause": [{
            "_tag": "Fail",
            "error": {
                "_tag": "EnvironmentAuthorizationError",
                "message": "The authenticated token is missing required scope: orchestration:read.",
                "requiredScope": "orchestration:read",
                "requiredPermission": "orchestration:read",
            },
        }]}})
    );
}

#[tokio::test]
async fn payloads_that_do_not_decode_die() {
    let harness = Harness::start_with(register_count).await;
    let mut ws = harness.connect_mobile().await;
    ws.send(request(4, "test.count", json!({"n": "lots"})))
        .await;
    let exit = ws.recv().await;
    assert_eq!(exit["requestId"], 4);
    assert_eq!(exit["exit"]["cause"][0]["_tag"], "Die");
}

#[tokio::test]
async fn streams_hold_back_after_eight_unacked_chunks() {
    let harness = Harness::start_with(register_count).await;
    let mut ws = harness.connect_mobile().await;
    ws.send(request(1, "test.count", json!({"n": 20, "delayMs": 5})))
        .await;

    let held = ws.drain(Duration::from_millis(400)).await;
    assert_eq!(held.len(), 8, "{held:?}");
    let mut items: Vec<Value> = held
        .iter()
        .flat_map(|c| c["values"].as_array().unwrap().clone())
        .collect();

    // Each ack releases one more chunk.
    ws.send(json!({"_tag": "Ack", "requestId": 1})).await;
    let released = ws.drain(Duration::from_millis(200)).await;
    assert_eq!(released.len(), 1, "{released:?}");
    items.extend(released[0]["values"].as_array().unwrap().clone());

    // Acking everything drains the stream to its end.
    let mut exit = None;
    while exit.is_none() {
        ws.send(json!({"_tag": "Ack", "requestId": 1})).await;
        let frame = ws.recv().await;
        match frame["_tag"].as_str().unwrap() {
            "Chunk" => items.extend(frame["values"].as_array().unwrap().clone()),
            "Exit" => exit = Some(frame),
            other => panic!("unexpected {other}"),
        }
    }
    assert_eq!(items, (0..20).map(|i| json!(i)).collect::<Vec<_>>());
    assert_eq!(
        exit.unwrap(),
        json!({"_tag": "Exit", "requestId": 1, "exit": {"_tag": "Success", "value": null}})
    );
}

#[tokio::test]
async fn interrupting_a_stream_ends_it_with_an_interrupt_exit() {
    let harness = Harness::start().await;
    let mut ws = harness.connect_mobile().await;
    ws.send(request(0, "subscribeServerConfig", json!({})))
        .await;
    assert_eq!(ws.recv().await["_tag"], "Chunk");
    ws.send(json!({"_tag": "Interrupt", "requestId": 0})).await;
    let exit = ws.recv().await;
    assert_eq!(exit["requestId"], 0);
    assert_eq!(exit["exit"]["cause"][0]["_tag"], "Interrupt");
    assert!(exit["exit"]["cause"][0]["fiberId"].is_i64());
    // Nothing else follows for that request.
    assert!(ws.drain(Duration::from_millis(200)).await.is_empty());
}

#[tokio::test]
async fn interrupting_an_unknown_request_still_answers() {
    let harness = Harness::start().await;
    let mut ws = harness.connect_mobile().await;
    ws.send(json!({"_tag": "Interrupt", "requestId": 99})).await;
    assert_eq!(
        ws.recv().await,
        json!({"_tag": "Exit", "requestId": 99, "exit": {"_tag": "Failure", "cause": [{"_tag": "Interrupt", "fiberId": null}]}})
    );
}

#[tokio::test]
async fn pings_get_pongs_and_idle_sockets_get_heartbeats() {
    let harness = Harness::start().await;
    let mut ws = harness.connect_mobile().await;
    ws.send(json!({"_tag": "Ping"})).await;
    assert_eq!(ws.recv_text().await, r#"{"_tag":"Pong"}"#);
    // The harness heartbeat is 300 ms; wait for an unsolicited one.
    let started = tokio::time::Instant::now();
    assert_eq!(ws.recv_text().await, r#"{"_tag":"Pong"}"#);
    assert!(started.elapsed() >= Duration::from_millis(200));
}

#[tokio::test]
async fn large_frames_are_split_only_when_the_client_asks() {
    let harness = Harness::start_with(register_count).await;

    let mut plain = harness.connect_mobile().await;
    plain.send(request(1, "test.big", json!(100_000))).await;
    let whole: Value = serde_json::from_str(&plain.recv_text().await).unwrap();
    assert_eq!(whole["exit"]["value"].as_str().unwrap().len(), 100_000);

    let code = harness.pair(None);
    let token = harness.exchange(&code).await;
    let ticket = harness.ticket(&token).await;
    let mut split = harness.connect(&ticket, "&frameParts=1").await;
    split.send(request(1, "test.big", json!(100_000))).await;
    let mut joiner = FramePartJoiner::default();
    let mut parts = 0;
    let joined = loop {
        let text = split.recv_text().await;
        if text == r#"{"_tag":"Pong"}"# {
            continue;
        }
        parts += 1;
        assert!(text.len() <= 48 * 1024);
        if let Some(frame) = joiner.push(&text) {
            break frame;
        }
    };
    assert_eq!(parts, 3);
    assert_eq!(serde_json::from_str::<Value>(&joined).unwrap(), whole);
}

#[tokio::test]
async fn replays_the_annotated_mobile_session_as_far_as_implemented() {
    let harness = Harness::start().await;
    let mut ws = harness.connect_mobile().await;
    let session = fixture("ws/mobile-session.json");
    let entries = session.as_array().unwrap();

    // Client frames up to the first orchestration.subscribeThread (not implemented here).
    let stop = entries
        .iter()
        .position(|e| e["frame"]["tag"] == "orchestration.subscribeThread")
        .unwrap();
    for entry in &entries[..stop] {
        let expected = &entry["frame"];
        if entry["dir"] == "c2s" {
            ws.send(expected.clone()).await;
            continue;
        }
        // Server frames: same message kind, request and item kinds; content is our own.
        let actual = if expected["_tag"] == "Pong" {
            serde_json::from_str(&ws.recv_text().await).unwrap()
        } else {
            ws.recv().await
        };
        assert_eq!(actual["_tag"], expected["_tag"], "{}", entry["note"]);
        assert_eq!(
            actual["requestId"], expected["requestId"],
            "{}",
            entry["note"]
        );
        if expected["_tag"] == "Chunk" {
            let kinds = |frame: &Value| -> Vec<Value> {
                frame["values"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|v| v.get("type").or(v.get("kind")).cloned().unwrap())
                    .collect()
            };
            assert_eq!(kinds(&actual), kinds(expected), "{}", entry["note"]);
            if expected["requestId"] == 3 {
                let shell = support::ws_schema_validator("OrchestrationV2ShellStreamItem");
                for item in actual["values"].as_array().unwrap() {
                    assert!(shell.is_valid(item), "{item}");
                }
            }
        }
        if expected["_tag"] == "Exit" {
            assert_eq!(actual["exit"]["_tag"], expected["exit"]["_tag"]);
            assert!(actual["exit"]["value"]["serverTime"].is_string());
        }
    }

    // The final unsubscribe: interrupting the shell stream ends it.
    ws.send(json!({"_tag": "Interrupt", "requestId": 3})).await;
    let exit = ws.recv().await;
    assert_eq!(exit["requestId"], 3);
    assert_eq!(exit["exit"]["cause"][0]["_tag"], "Interrupt");
}

#[tokio::test]
async fn spurious_acks_do_not_raise_credit_above_eight() {
    let harness = Harness::start_with(register_count).await;
    let mut ws = harness.connect_mobile().await;
    ws.send(request(
        1,
        "test.count",
        json!({"n": 20, "delayMs": 5, "leadMs": 200}),
    ))
    .await;
    for _ in 0..5 {
        ws.send(json!({"_tag": "Ack", "requestId": 1})).await;
    }
    let held = ws.drain(Duration::from_millis(600)).await;
    assert_eq!(held.len(), 8, "{held:?}");
}

#[tokio::test]
async fn a_finished_stream_exits_without_waiting_for_acks() {
    let harness = Harness::start_with(register_count).await;
    let mut ws = harness.connect_mobile().await;
    ws.send(request(1, "test.count", json!({"n": 8, "delayMs": 5})))
        .await;
    let frames = ws.drain(Duration::from_millis(400)).await;
    assert_eq!(frames.len(), 9, "{frames:?}");
    assert_eq!(
        frames[8],
        json!({"_tag": "Exit", "requestId": 1, "exit": {"_tag": "Success", "value": null}})
    );
}

#[tokio::test]
async fn discarded_requests_are_acknowledged_once_and_notifications_never() {
    let harness = Harness::start_with(register_count).await;
    let mut ws = harness.connect_mobile().await;
    let mut discard = request(1, "test.count", json!({"n": 3, "delayMs": 5}));
    discard["discard"] = json!(true);
    ws.send(discard).await;
    let mut notification = request(2, "test.count", json!({"n": 3, "delayMs": 5}));
    notification["isNotification"] = json!(true);
    ws.send(notification).await;
    let mut unknown = request(3, "no.such.method", json!({}));
    unknown["isNotification"] = json!(true);
    ws.send(unknown).await;
    assert_eq!(
        ws.drain(Duration::from_millis(300)).await,
        vec![json!({"_tag": "Exit", "requestId": 1, "exit": {"_tag": "Success", "value": null}})]
    );
}

#[tokio::test]
async fn frames_over_16_mib_close_the_socket_with_1009() {
    use futures::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;
    let harness = Harness::start().await;
    let mut ws = harness.connect_mobile().await;
    let huge = format!("\"{}\"", "x".repeat(17 * 1024 * 1024));
    let _ = ws.socket.send(Message::text(huge)).await;
    let close = loop {
        match tokio::time::timeout(support::TIMEOUT, ws.socket.next())
            .await
            .unwrap()
        {
            Some(Ok(Message::Close(frame))) => break frame,
            Some(Ok(_)) => continue,
            other => panic!("expected a close frame, got {other:?}"),
        }
    };
    assert_eq!(u16::from(close.unwrap().code), 1009);
}
