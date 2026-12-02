//! The mobile connect path end to end: pair → token → ticket → `/ws` → ready.

mod support;

use kiln_protocol::server_config::{ServerConfigEvent, ServerConfigStreamEvent};
use serde_json::{Value, json};
use support::{Harness, fixture, ws_schema_validator};

#[tokio::test]
async fn paired_client_reaches_ready_with_a_decodable_config_snapshot() {
    let harness = Harness::start().await;
    let descriptor: Value = harness
        .http
        .get(harness.url("/.well-known/t3/environment"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(descriptor["orchestrationProtocolVersion"], 2);

    let mut ws = harness.connect_mobile().await;
    let session = fixture("ws/mobile-session.json");
    ws.send(session[0]["frame"].clone()).await;

    let chunk = ws.recv().await;
    assert_eq!(chunk["_tag"], "Chunk");
    assert_eq!(chunk["requestId"], 0);
    let first = &chunk["values"][0];
    assert!(ws_schema_validator("ServerConfigStreamEvent").is_valid(first));
    let event: ServerConfigStreamEvent = serde_json::from_value(first.clone()).unwrap();
    let ServerConfigEvent::Snapshot { config } = event.event else {
        panic!("first item must be a snapshot: {first}");
    };
    assert_eq!(
        json!(config.environment.environment_id),
        descriptor["environmentId"]
    );
}
