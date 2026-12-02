//! Config, auth and HTTP wire types against `docs/reference/fixtures` and the generated JSON Schema.

use kiln_protocol::auth::{
    AuthAccessTokenResult, AuthScope, AuthSessionState, AuthTokenExchangeRequest,
    AuthWebSocketTicketResult, BootstrapTokenType, build_pairing_app_link, build_pairing_url,
    normalize_pairing_code, scope_required, scope_response,
};
use kiln_protocol::http::{EnvironmentHttpError, OrchestrationProtocolIncompatible};
use kiln_protocol::server_config::{
    ExecutionEnvironmentDescriptor, ServerConfigStreamEvent, ServerLifecycleStreamEvent,
};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};

fn fixture(path: &str) -> String {
    let path = format!(
        "{}/../../docs/reference/fixtures/{path}",
        env!("CARGO_MANIFEST_DIR")
    );
    std::fs::read_to_string(path).unwrap()
}

fn json_fixture(path: &str) -> Value {
    serde_json::from_str(&fixture(path)).unwrap()
}

fn assert_round_trips<T: Serialize + DeserializeOwned>(value: &Value) {
    let typed: T = serde_json::from_value(value.clone()).unwrap();
    assert_eq!(&serde_json::to_value(&typed).unwrap(), value);
}

fn ws_schema_validator(def: &str) -> jsonschema::Validator {
    let path = format!(
        "{}/../../docs/reference/schemas/ws-rpc.schema.json",
        env!("CARGO_MANIFEST_DIR")
    );
    let doc: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let schema = json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "$defs": doc["definitions"],
        "$ref": format!("#/$defs/{def}"),
    });
    jsonschema::validator_for(&schema).unwrap()
}

#[test]
fn server_config_snapshot_fixture_round_trips_and_matches_schema() {
    let snapshot = json_fixture("ws/server-config-snapshot.event.json");
    assert_round_trips::<ServerConfigStreamEvent>(&snapshot);
    let validator = ws_schema_validator("ServerConfigStreamEvent");
    assert!(validator.is_valid(&snapshot));
    // Sanity check that the schema actually constrains: a snapshot without `config` is invalid.
    assert!(!validator.is_valid(&json!({"version": 1, "type": "snapshot"})));
}

#[test]
fn lifecycle_events_from_the_mobile_session_round_trip() {
    let session = json_fixture("ws/mobile-session.json");
    let chunk = session
        .as_array()
        .unwrap()
        .iter()
        .map(|e| &e["frame"])
        .find(|f| f["_tag"] == "Chunk" && f["requestId"] == 2)
        .unwrap();
    let validator = ws_schema_validator("ServerLifecycleStreamEvent");
    for event in chunk["values"].as_array().unwrap() {
        assert_round_trips::<ServerLifecycleStreamEvent>(event);
        assert!(validator.is_valid(event));
    }
}

#[test]
fn http_bodies_round_trip() {
    assert_round_trips::<ExecutionEnvironmentDescriptor>(&json_fixture(
        "http/get-well-known-t3-environment.200.json",
    ));
    assert_round_trips::<AuthAccessTokenResult>(&json_fixture(
        "http/post-oauth-token.200.bearer.json",
    ));
    assert_round_trips::<AuthWebSocketTicketResult>(&json_fixture(
        "http/post-api-auth-websocket-ticket-rpc.200.json",
    ));
    assert_round_trips::<AuthSessionState>(&json_fixture(
        "http/get-api-auth-session.200.anonymous.json",
    ));
    assert_round_trips::<AuthSessionState>(&json_fixture(
        "http/get-api-auth-session.200.authenticated.json",
    ));
    assert_round_trips::<OrchestrationProtocolIncompatible>(&json_fixture(
        "http/get-ws.426.orchestration-protocol-incompatible.json",
    ));
    for (path, status) in [
        ("http/error.401.auth-invalid.json", 401),
        ("http/error.403.insufficient-scope.json", 403),
    ] {
        let body = json_fixture(path);
        assert_round_trips::<EnvironmentHttpError>(&body);
        let error: EnvironmentHttpError = serde_json::from_value(body).unwrap();
        assert_eq!(error.status(), status);
    }
}

#[test]
fn bootstrap_token_exchange_form_decodes() {
    let request = fixture("http/post-oauth-token.bootstrap-bearer.request.http");
    let body = request.split("\r\n\r\n").nth(1).unwrap().trim();
    let form: AuthTokenExchangeRequest = serde_urlencoded::from_str(body).unwrap();
    assert_eq!(form.subject_token, "Q8RZ3NWD5KTC");
    assert_eq!(
        form.subject_token_type,
        BootstrapTokenType::EnvironmentBootstrap
    );
    assert_eq!(form.client_label.as_deref(), Some("iPhone"));
    assert_eq!(form.client_os.as_deref(), Some("iOS"));
    assert_eq!(form.scope, None);
}

#[test]
fn standard_scopes_and_their_legacy_projection_match_the_fixture() {
    let session = json_fixture("http/get-api-auth-session.200.authenticated.json");
    let response = scope_response(AuthScope::STANDARD);
    assert_eq!(
        serde_json::to_value(&response.permissions).unwrap(),
        session["permissions"]
    );
    assert_eq!(
        serde_json::to_value(&response.scopes).unwrap(),
        session["scopes"]
    );
}

#[test]
fn scope_denials_name_the_legacy_parent() {
    let denial = scope_required(AuthScope::FilesystemRead);
    assert_eq!(denial.required_scope, AuthScope::OrchestrationRead);
    assert_eq!(denial.required_permission, AuthScope::FilesystemRead);
    assert_eq!(
        scope_required(AuthScope::RelayConfigure).required_scope,
        AuthScope::RelayWrite
    );
}

#[test]
fn pairing_links_use_the_t3_formats() {
    let url = build_pairing_url(&"http://192.168.1.5:3774".parse().unwrap(), "Q8RZ3NWD5KTC");
    assert_eq!(url, "http://192.168.1.5:3774/pair#token=Q8RZ3NWD5KTC");
    assert_eq!(
        build_pairing_app_link(&url),
        "t3code://pair?pairingUrl=http%3A%2F%2F192.168.1.5%3A3774%2Fpair%23token%3DQ8RZ3NWD5KTC"
    );
    assert_eq!(
        normalize_pairing_code(" q8rz-3nwd 5ktc "),
        "Q8RZ3NWD5KTC".to_owned()
    );
    // Not a pairing-code shape: left as typed.
    assert_eq!(normalize_pairing_code("other-secret"), "other-secret");
}
