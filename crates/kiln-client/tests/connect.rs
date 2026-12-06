//! Pair → connect → ready against our own server, in process.

mod support;

use kiln_client::connection::{ConnectError, Connector, WsConnector};
use kiln_client::credentials::EnvironmentRecord;
use kiln_client::observable::Observable;
use kiln_client::pairing::{ClientIdentity, PairingError, PairingTarget, pair};
use support::TestServer;

#[tokio::test]
async fn pairs_with_a_code_then_connects_and_reaches_ready() {
    let server = TestServer::start().await;
    let http = reqwest::Client::new();
    let target =
        PairingTarget::from_host_and_code(&server.addr.to_string(), &server.pairing_code())
            .unwrap();

    let record = pair(&http, &target, &ClientIdentity::default())
        .await
        .unwrap();
    assert_eq!(record.base_url, server.base_url());
    assert!(!record.token.is_empty());
    assert!(!record.environment_id.is_empty());

    let config = Observable::new(None);
    let connection = WsConnector::new(http)
        .connect(&record, &config)
        .await
        .unwrap();
    assert_eq!(connection.environment.environment_id, record.environment_id);
    assert_eq!(
        config.read().as_ref().unwrap().environment.environment_id,
        record.environment_id
    );
    // The session is usable.
    let probe = connection
        .session
        .call("server.probe", serde_json::json!({}))
        .await
        .unwrap();
    assert!(probe.get("serverTime").is_some());
}

#[tokio::test]
async fn pairs_from_a_pairing_url() {
    let server = TestServer::start().await;
    let link = kiln_protocol::auth::build_pairing_url(
        &url::Url::parse(&server.base_url()).unwrap(),
        &server.pairing_code(),
    );
    let target = PairingTarget::parse(&link).unwrap();
    let record = pair(&reqwest::Client::new(), &target, &ClientIdentity::default())
        .await
        .unwrap();
    assert!(!record.token.is_empty());
}

#[tokio::test]
async fn a_used_pairing_code_is_rejected() {
    let server = TestServer::start().await;
    let code = server.pairing_code();
    let target = PairingTarget::from_host_and_code(&server.addr.to_string(), &code).unwrap();
    let http = reqwest::Client::new();
    pair(&http, &target, &ClientIdentity::default())
        .await
        .unwrap();
    let error = pair(&http, &target, &ClientIdentity::default())
        .await
        .unwrap_err();
    assert!(
        matches!(error, PairingError::Rejected { status: 401, .. }),
        "{error:?}"
    );
}

#[tokio::test]
async fn a_bad_token_is_an_auth_failure_not_a_network_error() {
    let server = TestServer::start().await;
    let target =
        PairingTarget::from_host_and_code(&server.addr.to_string(), &server.pairing_code())
            .unwrap();
    let http = reqwest::Client::new();
    let mut record = pair(&http, &target, &ClientIdentity::default())
        .await
        .unwrap();
    record.token = "not-a-token".into();
    let error = WsConnector::new(http)
        .connect(&record, &Observable::new(None))
        .await
        .err()
        .unwrap();
    assert!(error.is_auth(), "{error:?}");
}

#[tokio::test]
async fn a_different_environment_at_the_address_is_refused() {
    let server = TestServer::start().await;
    let record = EnvironmentRecord {
        environment_id: "someone-else".into(),
        label: "x".into(),
        base_url: server.base_url(),
        token: "t".into(),
    };
    let error = WsConnector::default()
        .connect(&record, &Observable::new(None))
        .await
        .err()
        .unwrap();
    assert!(
        matches!(error, ConnectError::EnvironmentMismatch { .. }),
        "{error:?}"
    );
}

#[tokio::test]
async fn embedded_rpc_reaches_ready_and_closes_on_server_shutdown() {
    let mut server = TestServer::start().await;
    let http = reqwest::Client::new();
    let target =
        PairingTarget::from_host_and_code(&server.addr.to_string(), &server.pairing_code())
            .unwrap();
    let record = pair(&http, &target, &ClientIdentity::default())
        .await
        .unwrap();
    let running = server.server.take().unwrap();
    let endpoint = running.embedded_rpc();
    let (incoming, outgoing) = endpoint.open(&record.token).unwrap();
    let session = kiln_client::session::RpcSession::start_embedded(incoming, outgoing);
    let connection = kiln_client::connection::establish_session(
        session,
        &record.environment_id,
        &Observable::new(None),
    )
    .await
    .unwrap();
    let probe = connection
        .session
        .call("server.probe", serde_json::json!({}))
        .await
        .unwrap();
    assert!(probe.get("serverTime").is_some());

    let calls = (0..512).map(|_| {
        connection
            .session
            .call("unknown.method", serde_json::Value::Null)
    });
    let results = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        futures::future::join_all(calls),
    )
    .await
    .expect("the client must keep draining responses while sending requests");
    assert!(
        results
            .into_iter()
            .all(|result| matches!(result, Err(kiln_client::session::RpcError::Die(_))))
    );

    running.shutdown().await;
    assert_eq!(
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            connection.session.closed()
        )
        .await
        .unwrap(),
        kiln_client::session::SessionClosed::Remote
    );
    assert!(matches!(
        endpoint.open(&record.token),
        Err(kiln_server::EmbeddedOpenError::ServerStopped)
    ));
}
