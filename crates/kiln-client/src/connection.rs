//! Establishing one authenticated RPC connection: descriptor check → WS ticket → `/ws` upgrade →
//! first `subscribeServerConfig` snapshot (`docs/reference/protocol.md` §2.9, §4.4).

use std::time::Duration;

use async_trait::async_trait;
use kiln_protocol::auth::AuthWebSocketTicketResult;
use kiln_protocol::http::{
    ORCHESTRATION_PROTOCOL_QUERY_PARAM, ORCHESTRATION_PROTOCOL_VERSION, WELL_KNOWN_ENVIRONMENT_PATH,
};
use kiln_protocol::rpc::FRAME_PARTS_QUERY_PARAM;
use kiln_protocol::server_config::{
    ExecutionEnvironmentDescriptor, ServerConfig, ServerConfigEvent, ServerConfigStreamEvent,
};
use serde_json::{Value, json};

use crate::credentials::EnvironmentRecord;
use crate::http::{base_url, check_descriptor, ws_base_url};
use crate::observable::Observable;
use crate::pairing::error_message;
use crate::session::{RpcSession, SessionConfig, SocketIo};
use crate::ws::{self, WsOpenError};

/// How long the server may take to send the first config snapshot after the socket opens
/// (`synchronizationTimeout`, `packages/client-runtime/src/connection/supervisor.ts`).
pub const READY_TIMEOUT: Duration = Duration::from_secs(75);

/// Why a connection attempt failed.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum ConnectError {
    /// The token was refused. Retrying with the same token cannot help: wait for new credentials.
    #[error("authentication failed: {0}")]
    Auth(String),
    /// Wrong protocol version, or the first stream item was not a decodable snapshot.
    #[error("incompatible server: {0}")]
    Incompatible(String),
    /// A different environment answers at this address.
    #[error("expected environment {expected} but found {found}")]
    EnvironmentMismatch { expected: String, found: String },
    #[error("network error: {0}")]
    Network(String),
    #[error("timed out waiting for the server")]
    Timeout,
}

impl ConnectError {
    /// Whether only new credentials (or an explicit retry) can fix this.
    pub fn is_auth(&self) -> bool {
        matches!(self, ConnectError::Auth(_))
    }
}

/// A live, ready connection.
#[derive(Clone)]
pub struct Connection {
    pub session: RpcSession,
    pub environment: ExecutionEnvironmentDescriptor,
}

/// Turns a stored record into a ready [`Connection`]. A trait so the supervisor can be tested
/// without a network.
#[async_trait]
pub trait Connector: Send + Sync + 'static {
    /// `config` receives every `ServerConfig` snapshot the server streams; it outlives the
    /// connection so a UI can keep reading it across reconnects.
    async fn connect(
        &self,
        record: &EnvironmentRecord,
        config: &Observable<Option<ServerConfig>>,
    ) -> Result<Connection, ConnectError>;
}

/// The real thing: HTTP + WebSocket.
#[derive(Clone)]
pub struct WsConnector {
    http: reqwest::Client,
    session: SessionConfig,
}

impl WsConnector {
    pub fn new(http: reqwest::Client) -> Self {
        WsConnector {
            http,
            session: SessionConfig::default(),
        }
    }

    pub fn with_session_config(mut self, session: SessionConfig) -> Self {
        self.session = session;
        self
    }
}

impl Default for WsConnector {
    fn default() -> Self {
        WsConnector::new(reqwest::Client::new())
    }
}

#[async_trait]
impl Connector for WsConnector {
    async fn connect(
        &self,
        record: &EnvironmentRecord,
        config: &Observable<Option<ServerConfig>>,
    ) -> Result<Connection, ConnectError> {
        let base = base_url(&record.base_url);
        self.verify_environment(record).await?;
        let ticket = self.ticket(&base, &record.token).await?;
        let url = format!(
            "{}ws?wsTicket={}&{ORCHESTRATION_PROTOCOL_QUERY_PARAM}={ORCHESTRATION_PROTOCOL_VERSION}&{FRAME_PARTS_QUERY_PARAM}=1",
            ws_base_url(&base),
            url::form_urlencoded::byte_serialize(ticket.as_bytes()).collect::<String>(),
        );
        let io = ws::open(&url).await.map_err(|error| match error {
            WsOpenError::Status { status: 401, body } => ConnectError::Auth(error_message(&body)),
            WsOpenError::Status { status: 426, body } => {
                ConnectError::Incompatible(error_message(&body))
            }
            WsOpenError::Timeout => ConnectError::Timeout,
            other => ConnectError::Network(other.to_string()),
        })?;
        establish(io, self.session, &record.environment_id, config).await
    }
}

impl WsConnector {
    /// Checks the HTTP descriptor before opening an RPC session.
    pub async fn verify_environment(&self, record: &EnvironmentRecord) -> Result<(), ConnectError> {
        let descriptor = self.descriptor(&base_url(&record.base_url)).await?;
        check_descriptor(&descriptor).map_err(|e| ConnectError::Incompatible(e.to_string()))?;
        if descriptor.environment_id != record.environment_id {
            return Err(ConnectError::EnvironmentMismatch {
                expected: record.environment_id.clone(),
                found: descriptor.environment_id,
            });
        }
        Ok(())
    }

    async fn descriptor(&self, base: &str) -> Result<ExecutionEnvironmentDescriptor, ConnectError> {
        let response = self
            .http
            .get(format!(
                "{base}{}",
                WELL_KNOWN_ENVIRONMENT_PATH.trim_start_matches('/')
            ))
            .send()
            .await
            .map_err(|error| ConnectError::Network(error.to_string()))?;
        if !response.status().is_success() {
            return Err(ConnectError::Network(format!(
                "environment descriptor returned {}",
                response.status()
            )));
        }
        response
            .json()
            .await
            .map_err(|error| ConnectError::Incompatible(format!("environment descriptor: {error}")))
    }

    /// Mints a fresh `rpc` ticket; falls back to the legacy path on 404.
    async fn ticket(&self, base: &str, token: &str) -> Result<String, ConnectError> {
        for path in ["api/auth/websocket-ticket/rpc", "api/auth/websocket-ticket"] {
            let response = self
                .http
                .post(format!("{base}{path}"))
                .bearer_auth(token)
                .send()
                .await
                .map_err(|error| ConnectError::Network(error.to_string()))?;
            let status = response.status();
            if status == reqwest::StatusCode::NOT_FOUND {
                continue;
            }
            let body = response
                .text()
                .await
                .map_err(|error| ConnectError::Network(error.to_string()))?;
            if status == reqwest::StatusCode::UNAUTHORIZED
                || status == reqwest::StatusCode::FORBIDDEN
            {
                return Err(ConnectError::Auth(error_message(&body)));
            }
            if !status.is_success() {
                return Err(ConnectError::Network(format!(
                    "ticket request returned {status}: {}",
                    error_message(&body)
                )));
            }
            let ticket: AuthWebSocketTicketResult = serde_json::from_str(&body)
                .map_err(|error| ConnectError::Incompatible(format!("ticket response: {error}")))?;
            return Ok(ticket.ticket);
        }
        Err(ConnectError::Incompatible(
            "the server has no websocket ticket route".into(),
        ))
    }
}

/// Runs a session on `io` and waits for the first `subscribeServerConfig` snapshot, which is the
/// only thing that makes a connection ready. Nothing else is sent before it arrives.
pub async fn establish(
    io: SocketIo,
    session_config: SessionConfig,
    expected_environment_id: &str,
    config: &Observable<Option<ServerConfig>>,
) -> Result<Connection, ConnectError> {
    establish_session(
        RpcSession::start(io, session_config),
        expected_environment_id,
        config,
    )
    .await
}

/// Waits for the initial config snapshot on either RPC transport.
pub async fn establish_session(
    session: RpcSession,
    expected_environment_id: &str,
    config: &Observable<Option<ServerConfig>>,
) -> Result<Connection, ConnectError> {
    let mut stream = session.stream(
        "subscribeServerConfig",
        // `usageLimitsCommand` has the server list `/usage-limits` among a provider's commands
        // when it has limits to show. Opt-ins this client can ignore are left out.
        json!({"usageLimitsCommand": true}),
    );
    let first = tokio::time::timeout(READY_TIMEOUT, stream.next())
        .await
        .map_err(|_| ConnectError::Timeout)?;
    let snapshot = match first {
        Some(Ok(item)) => decode_snapshot(item)?,
        Some(Err(error)) => return Err(ConnectError::Network(error.to_string())),
        None => return Err(ConnectError::Network("config stream ended".into())),
    };
    if snapshot.environment.environment_id != expected_environment_id {
        return Err(ConnectError::EnvironmentMismatch {
            expected: expected_environment_id.to_owned(),
            found: snapshot.environment.environment_id,
        });
    }
    let environment = snapshot.environment.clone();
    config.set(Some(snapshot));

    // Keep consuming the config stream: that is what acks its chunks, and a later snapshot (the
    // server re-sending its config) replaces ours.
    let sink = config.clone();
    let watched = session.clone();
    tokio::spawn(async move {
        while let Some(item) = stream.next().await {
            let Ok(item) = item else { break };
            match serde_json::from_value::<ServerConfigStreamEvent>(item) {
                Ok(ServerConfigStreamEvent {
                    event: ServerConfigEvent::Snapshot { config },
                    ..
                }) => sink.set(Some(*config)),
                // Provider statuses (models, usage limits) arrive as the whole provider list.
                Ok(ServerConfigStreamEvent {
                    event: ServerConfigEvent::ProviderStatuses { payload },
                    ..
                }) => {
                    sink.update(|config| (apply_provider_statuses(config.as_mut(), &payload), ()))
                }
                // A setting changed (Settings → Labs, …): the whole settings, as T3's client
                // replaces them.
                Ok(ServerConfigStreamEvent {
                    event: ServerConfigEvent::SettingsUpdated { payload },
                    ..
                }) => sink.update(|config| (apply_settings_updated(config.as_mut(), &payload), ())),
                Ok(_) => {}
                Err(error) => {
                    // The TS client drops the session on an undecodable update and reconnects.
                    tracing::warn!(%error, "undecodable server config update; reconnecting");
                    watched.close();
                    return;
                }
            }
        }
        // The stream ended while the session may still be up: reconnect rather than serve
        // a config that will never update. (A no-op when the session is already closed.)
        watched.close();
    });
    Ok(Connection {
        session,
        environment,
    })
}

/// `providerStatuses`: replaces the provider list. Whether anything changed.
fn apply_provider_statuses(config: Option<&mut ServerConfig>, payload: &Value) -> bool {
    let (Some(config), Some(providers)) = (config, payload["providers"].as_array()) else {
        return false;
    };
    if &config.providers == providers {
        return false;
    }
    config.providers = providers.clone();
    true
}

/// A `server.refreshProviders` answer: each provider held takes the answer's entry for its
/// instance, unless a status that arrived meanwhile was checked later. Instances are added and
/// removed by `providerStatuses` only, so an answer cannot bring a removed one back. Whether
/// anything changed.
pub(crate) fn apply_refreshed_providers(
    config: Option<&mut ServerConfig>,
    answered: &[Value],
) -> bool {
    let Some(config) = config else {
        return false;
    };
    let mut changed = false;
    for held in &mut config.providers {
        let newer = answered.iter().find(|answer| {
            answer["instanceId"] == held["instanceId"]
                && answer["checkedAt"].as_str() > held["checkedAt"].as_str()
        });
        if let Some(newer) = newer {
            *held = newer.clone();
            changed = true;
        }
    }
    changed
}

/// `settingsUpdated`: replaces the settings. Whether anything changed.
fn apply_settings_updated(config: Option<&mut ServerConfig>, payload: &Value) -> bool {
    let (Some(config), Some(settings)) = (config, payload.get("settings")) else {
        return false;
    };
    if &config.settings == settings {
        return false;
    }
    config.settings = settings.clone();
    true
}

fn decode_snapshot(item: Value) -> Result<ServerConfig, ConnectError> {
    match serde_json::from_value::<ServerConfigStreamEvent>(item) {
        Ok(ServerConfigStreamEvent {
            event: ServerConfigEvent::Snapshot { config },
            ..
        }) => Ok(*config),
        Ok(other) => Err(ConnectError::Incompatible(format!(
            "first config item was not a snapshot: {other:?}"
        ))),
        Err(error) => Err(ConnectError::Incompatible(format!(
            "config snapshot did not decode: {error}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn provider_statuses_replace_the_list_and_report_whether_it_changed() {
        let ServerConfigStreamEvent {
            event: ServerConfigEvent::Snapshot { config },
            ..
        } = serde_json::from_value(config_snapshot("env-1")).unwrap()
        else {
            panic!("a snapshot")
        };
        let mut config = *config;
        config.providers = vec![json!({"instanceId": "a"})];
        let update = json!({"providers": [{"instanceId": "a", "usageLimits": {"windows": []}}]});
        assert!(super::apply_provider_statuses(Some(&mut config), &update));
        assert_eq!(config.providers[0]["usageLimits"], json!({"windows": []}));
        assert!(!super::apply_provider_statuses(Some(&mut config), &update));
        assert!(!super::apply_provider_statuses(None, &update));
        assert!(!super::apply_provider_statuses(
            Some(&mut config),
            &json!({})
        ));
    }

    #[test]
    fn a_refresh_answer_replaces_only_providers_not_checked_later() {
        let ServerConfigStreamEvent {
            event: ServerConfigEvent::Snapshot { config },
            ..
        } = serde_json::from_value(config_snapshot("env-1")).unwrap()
        else {
            panic!("a snapshot")
        };
        let mut config = *config;
        let provider = |id: &str, hour: u8, version: &str| json!({"instanceId": id, "checkedAt": format!("2026-12-24T{hour:02}:00:00.000Z"), "version": version});
        config.providers = vec![provider("a", 8, "1"), provider("b", 10, "2")];
        let answer = [
            provider("a", 9, "answer"),
            provider("b", 9, "answer"),
            provider("gone", 9, "answer"),
        ];
        assert!(super::apply_refreshed_providers(Some(&mut config), &answer));
        assert_eq!(
            config.providers,
            [provider("a", 9, "answer"), provider("b", 10, "2")]
        );
        assert!(!super::apply_refreshed_providers(
            Some(&mut config),
            &answer
        ));
        assert!(!super::apply_refreshed_providers(None, &answer));
    }

    #[test]
    fn settings_updated_replaces_the_settings() {
        let ServerConfigStreamEvent {
            event: ServerConfigEvent::Snapshot { config },
            ..
        } = serde_json::from_value(config_snapshot("env-1")).unwrap()
        else {
            panic!("a snapshot")
        };
        let mut config = *config;
        assert_eq!(config.settings["linkedEnvironmentsEnabled"], false);
        let mut settings = default_server_settings();
        settings["linkedEnvironmentsEnabled"] = json!(true);
        let update = json!({ "settings": settings });
        assert!(super::apply_settings_updated(Some(&mut config), &update));
        assert_eq!(config.settings["linkedEnvironmentsEnabled"], true);
        assert!(!super::apply_settings_updated(Some(&mut config), &update));
        assert!(!super::apply_settings_updated(
            Some(&mut config),
            &json!({})
        ));
    }

    use super::*;
    use kiln_protocol::server_config::default_server_settings;
    use serde_json::json;
    use tokio::sync::mpsc;

    fn config_snapshot(environment_id: &str) -> Value {
        json!({
            "version": 1,
            "type": "snapshot",
            "config": {
                "environment": {
                    "environmentId": environment_id,
                    "label": "fake",
                    "platform": {"os": "linux", "arch": "x64"},
                    "serverVersion": "0",
                    "orchestrationProtocolVersion": 2,
                    "capabilities": {"repositoryIdentity": false}
                },
                "auth": {
                    "policy": "loopback-browser",
                    "bootstrapMethods": ["one-time-token"],
                    "sessionMethods": ["bearer-access-token"],
                    "sessionCookieName": "t3_session"
                },
                "cwd": "/",
                "keybindingsConfigPath": "/k.json",
                "keybindings": [],
                "issues": [],
                "providers": [],
                "availableEditors": [],
                "observability": {
                    "logsDirectoryPath": "/logs",
                    "localTracingEnabled": false,
                    "otlpTracesEnabled": false,
                    "otlpMetricsEnabled": false,
                    "otlpLogsEnabled": false
                },
                "settings": default_server_settings()
            }
        })
    }

    struct Peer {
        sent: mpsc::Receiver<String>,
        to_client: mpsc::Sender<String>,
    }

    fn socket() -> (SocketIo, Peer) {
        let (to_client, incoming) = mpsc::channel(16);
        let (outgoing, sent) = mpsc::channel(16);
        (SocketIo { incoming, outgoing }, Peer { sent, to_client })
    }

    async fn next_request(peer: &mut Peer) -> Value {
        loop {
            let frame: Value = serde_json::from_str(&peer.sent.recv().await.unwrap()).unwrap();
            if frame["_tag"] != "Ping" {
                return frame;
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn ready_only_after_the_first_config_snapshot() {
        let (io, mut peer) = socket();
        let config = Observable::new(None);
        let handshake = tokio::spawn({
            let config = config.clone();
            async move { establish(io, SessionConfig::default(), "env-1", &config).await }
        });
        let request = next_request(&mut peer).await;
        assert_eq!(request["tag"], "subscribeServerConfig");
        assert_eq!(request["payload"], json!({"usageLimitsCommand": true}));

        tokio::time::sleep(Duration::from_secs(5)).await;
        assert!(!handshake.is_finished(), "ready before any snapshot");
        assert!(config.read().is_none());

        peer.to_client
            .send(
                json!({"_tag":"Chunk","requestId":0,"values":[config_snapshot("env-1")]})
                    .to_string(),
            )
            .await
            .unwrap();
        let connection = handshake.await.unwrap().unwrap();
        assert_eq!(connection.environment.environment_id, "env-1");
        assert_eq!(
            config.read().as_ref().unwrap().environment.environment_id,
            "env-1"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_snapshot_for_another_environment_is_refused() {
        let (io, mut peer) = socket();
        let config = Observable::new(None);
        let handshake = tokio::spawn({
            let config = config.clone();
            async move { establish(io, SessionConfig::default(), "env-1", &config).await }
        });
        next_request(&mut peer).await;
        peer.to_client
            .send(
                json!({"_tag":"Chunk","requestId":0,"values":[config_snapshot("other")]})
                    .to_string(),
            )
            .await
            .unwrap();
        assert_eq!(
            handshake.await.unwrap().err().unwrap(),
            ConnectError::EnvironmentMismatch {
                expected: "env-1".into(),
                found: "other".into()
            }
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_first_item_that_is_not_a_decodable_snapshot_is_incompatible() {
        let (io, mut peer) = socket();
        let config = Observable::new(None);
        let handshake = tokio::spawn({
            let config = config.clone();
            async move { establish(io, SessionConfig::default(), "env-1", &config).await }
        });
        next_request(&mut peer).await;
        peer.to_client
            .send(json!({"_tag":"Chunk","requestId":0,"values":[{"version":1,"type":"snapshot","config":{}}]}).to_string())
            .await
            .unwrap();
        assert!(matches!(
            handshake.await.unwrap().err().unwrap(),
            ConnectError::Incompatible(_)
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn gives_up_when_no_snapshot_ever_arrives() {
        let (io, mut peer) = socket();
        let config = Observable::new(None);
        let handshake = tokio::spawn({
            let config = config.clone();
            async move {
                let config_session = SessionConfig {
                    // Keep the socket alive past the ready timeout with server pongs below.
                    ping_timeout: Duration::from_secs(1000),
                    ..SessionConfig::default()
                };
                establish(io, config_session, "env-1", &config).await
            }
        });
        next_request(&mut peer).await;
        assert_eq!(
            handshake.await.unwrap().err().unwrap(),
            ConnectError::Timeout
        );
    }
}
