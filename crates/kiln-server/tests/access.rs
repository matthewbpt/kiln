//! The access list: unused pairing codes and paired devices, live over `subscribeAuthAccess`,
//! and revoking them over HTTP.

mod support;

use std::time::Duration;

use futures::StreamExt;
use kiln_protocol::auth::AuthScope;
use serde_json::{Value, json};
use support::Harness;

fn sessions(snapshot: &Value) -> &Vec<Value> {
    snapshot["payload"]["clientSessions"].as_array().unwrap()
}

fn links(snapshot: &Value) -> &Vec<Value> {
    snapshot["payload"]["pairingLinks"].as_array().unwrap()
}

async fn post(harness: &Harness, token: &str, path: &str, body: Value) -> (u16, Value) {
    let response = harness
        .http
        .post(harness.url(path))
        .bearer_auth(token)
        .json(&body)
        .send()
        .await
        .unwrap();
    (
        response.status().as_u16(),
        response.json().await.unwrap_or(Value::Null),
    )
}

#[tokio::test]
async fn the_first_snapshot_lists_the_asking_device_as_current_and_connected() {
    let harness = Harness::start().await;
    let mut rpc = harness.rpc().await;
    let stream = rpc.subscribe("subscribeAuthAccess", json!({})).await;
    let first = rpc.next(stream).await;
    assert_eq!(first["type"], "snapshot");
    assert_eq!(first["version"], 1);
    assert_eq!(first["revision"], 1);
    assert!(links(&first).is_empty());
    let [me] = sessions(&first).as_slice() else {
        panic!("one device expected: {first:#}");
    };
    assert_eq!(me["current"], true);
    assert_eq!(me["connected"], true);
    assert_eq!(me["client"]["label"], "iPhone");
    assert_eq!(me["client"]["deviceType"], "mobile");
    assert_eq!(me["method"], "bearer-access-token");
    assert!(me["lastConnectedAt"].is_string());
}

#[tokio::test]
async fn an_unused_pairing_code_is_listed_and_a_revoked_one_stops_working() {
    let harness = Harness::start().await;
    let mut rpc = harness.rpc().await;
    let stream = rpc.subscribe("subscribeAuthAccess", json!({})).await;
    rpc.next(stream).await;

    let code = harness.pair(None);
    let listed = rpc
        .next_matching(stream, |event| !links(event).is_empty())
        .await;
    assert_eq!(listed["revision"], 2);
    let link = &links(&listed)[0];
    assert_eq!(link["label"], "test");
    assert_eq!(link["subject"], "one-time-token");
    let id = link["id"].as_str().unwrap().to_owned();

    // Any paired device with `access:write` may revoke.
    let admin = harness.exchange(&harness.pair(None)).await;
    let (status, body) = post(
        &harness,
        &admin,
        "/api/auth/pairing-links/revoke",
        json!({"id": id}),
    )
    .await;
    assert_eq!((status, &body), (200, &json!({"revoked": true})));
    let (_, again) = post(
        &harness,
        &admin,
        "/api/auth/pairing-links/revoke",
        json!({"id": id}),
    )
    .await;
    assert_eq!(again, json!({"revoked": false}));
    assert_eq!(harness.exchange_raw(&code).await.status(), 401);
}

#[tokio::test]
async fn a_used_code_leaves_the_list_and_its_device_appears() {
    let harness = Harness::start().await;
    let mut rpc = harness.rpc().await;
    let stream = rpc.subscribe("subscribeAuthAccess", json!({})).await;
    rpc.next(stream).await;
    let code = harness.pair(None);
    rpc.next_matching(stream, |event| !links(event).is_empty())
        .await;
    harness.exchange(&code).await;
    let after = rpc
        .next_matching(stream, |event| {
            links(event).is_empty() && sessions(event).len() == 2
        })
        .await;
    let other = sessions(&after)
        .iter()
        .find(|session| session["current"] == false)
        .unwrap();
    assert_eq!(other["connected"], false);
    assert_eq!(other["lastConnectedAt"], Value::Null);
}

#[tokio::test]
async fn revoking_a_device_closes_its_socket_and_ends_its_token() {
    let harness = Harness::start().await;
    let admin = harness.exchange(&harness.pair(None)).await;
    let other_token = harness.exchange(&harness.pair(None)).await;
    let ticket = harness.ticket(&other_token).await;
    let mut other = harness.connect(&ticket, "").await;

    let mut rpc = harness.rpc().await;
    let stream = rpc.subscribe("subscribeAuthAccess", json!({})).await;
    let snapshot = rpc.next(stream).await;
    let victim = sessions(&snapshot)
        .iter()
        .find(|s| s["connected"] == true && s["current"] == false)
        .expect("the other device is connected")["sessionId"]
        .as_str()
        .unwrap()
        .to_owned();

    let (status, body) = post(
        &harness,
        &admin,
        "/api/auth/clients/revoke",
        json!({"sessionId": victim}),
    )
    .await;
    assert_eq!((status, &body), (200, &json!({"revoked": true})));

    // Its socket is closed by the server...
    let closed = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match other.socket.next().await {
                None | Some(Err(_)) => return,
                Some(Ok(tokio_tungstenite::tungstenite::Message::Close(_))) => return,
                Some(Ok(_)) => {}
            }
        }
    })
    .await;
    assert!(closed.is_ok(), "the revoked device's socket stayed open");
    // ...its token is dead, and the list drops it.
    let response = harness
        .http
        .get(harness.url("/api/auth/session"))
        .bearer_auth(&other_token)
        .send()
        .await
        .unwrap();
    let state: Value = response.json().await.unwrap();
    assert_eq!(state["authenticated"], false);
    rpc.next_matching(stream, |event| {
        sessions(event)
            .iter()
            .all(|s| s["sessionId"] != victim.as_str())
    })
    .await;
}

#[tokio::test]
async fn a_device_cannot_revoke_its_own_session() {
    let harness = Harness::start().await;
    let mut rpc = harness.rpc().await;
    let stream = rpc.subscribe("subscribeAuthAccess", json!({})).await;
    let snapshot = rpc.next(stream).await;
    let own = sessions(&snapshot)[0]["sessionId"]
        .as_str()
        .unwrap()
        .to_owned();
    // A second device asks to revoke the very session it asks with.
    let token = harness.exchange(&harness.pair(None)).await;
    let state: Value = harness
        .http
        .get(harness.url("/api/auth/session"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let me = state["sessionId"].as_str().unwrap();
    assert_ne!(me, own);
    let (status, body) = post(
        &harness,
        &token,
        "/api/auth/clients/revoke",
        json!({"sessionId": me}),
    )
    .await;
    assert_eq!(status, 403, "{body}");
    assert_eq!(body["_tag"], "EnvironmentOperationForbiddenError");
    assert_eq!(body["code"], "operation_forbidden");
    assert_eq!(body["reason"], "current_session_revoke_not_allowed");
    // Still alive.
    let state: Value = harness
        .http
        .get(harness.url("/api/auth/session"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(state["authenticated"], true);
}

#[tokio::test]
async fn revoke_others_keeps_the_asking_device() {
    let harness = Harness::start().await;
    let admin = harness.exchange(&harness.pair(None)).await;
    let a = harness.exchange(&harness.pair(None)).await;
    let b = harness.exchange(&harness.pair(None)).await;
    let (status, body) = post(
        &harness,
        &admin,
        "/api/auth/clients/revoke-others",
        json!({}),
    )
    .await;
    assert_eq!((status, &body), (200, &json!({"revokedCount": 2})));
    for token in [a, b] {
        let state: Value = harness
            .http
            .get(harness.url("/api/auth/session"))
            .bearer_auth(token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(state["authenticated"], false);
    }
    let state: Value = harness
        .http
        .get(harness.url("/api/auth/session"))
        .bearer_auth(&admin)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(state["authenticated"], true);
}

#[tokio::test]
async fn managing_access_needs_the_access_scopes() {
    let harness = Harness::start().await;
    let narrow = harness
        .exchange(&harness.pair(Some(vec![AuthScope::OrchestrationRead])))
        .await;
    for (path, body) in [
        ("/api/auth/pairing-links/revoke", json!({"id": "x"})),
        ("/api/auth/clients/revoke", json!({"sessionId": "x"})),
        ("/api/auth/clients/revoke-others", json!({})),
    ] {
        let (status, body) = post(&harness, &narrow, path, body).await;
        assert_eq!(status, 403, "{path}: {body}");
    }
    let (status, _) = post(
        &harness,
        "nope.nope",
        "/api/auth/clients/revoke-others",
        json!({}),
    )
    .await;
    assert_eq!(status, 401);
}
