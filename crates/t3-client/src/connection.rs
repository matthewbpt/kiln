//! Establishing one authenticated RPC connection: descriptor check → WS ticket → `/ws` upgrade →
//! first `subscribeServerConfig` snapshot (`docs/reference/protocol.md` §2.9, §4.4).

use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use t3_protocol::auth::AuthWebSocketTicketResult;
use t3_protocol::http::{
    ORCHESTRATION_PROTOCOL_QUERY_PARAM, ORCHESTRATION_PROTOCOL_VERSION, WELL_KNOWN_ENVIRONMENT_PATH,
};
use t3_protocol::rpc::FRAME_PARTS_QUERY_PARAM;
use t3_protocol::server_config::{
    ExecutionEnvironmentDescriptor, ServerConfig, ServerConfigEvent, ServerConfigStreamEvent,
};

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
        let descriptor = self.descriptor(&base).await?;
        check_descriptor(&descriptor).map_err(|e| ConnectError::Incompatible(e.to_string()))?;
        if descriptor.environment_id != record.environment_id {
            return Err(ConnectError::EnvironmentMismatch {
                expected: record.environment_id.clone(),
                found: descriptor.environment_id,
            });
        }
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
    let session = RpcSession::start(io, session_config);
    let mut stream = session.stream(
        "subscribeServerConfig",
        // What mobile opts into that this client can ignore is left out: a minimal subscription.
        json!({}),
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
                Ok(ServerConfigStreamEvent {
                    event: ServerConfigEvent::ProviderStatuses { payload },
                    ..
                }) => {
                    if let Some(providers) = payload.get("providers").and_then(Value::as_array) {
                        sink.update(|current| {
                            let Some(cfg) = current.as_mut() else {
                                return (false, ());
                            };
                            if cfg.providers == *providers {
                                return (false, ());
                            }
                            cfg.providers = providers.clone();
                            (true, ())
                        });
                    }
                }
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
    use super::*;
    use serde_json::json;
    use t3_protocol::server_config::default_server_settings;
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

    #[tokio::test(start_paused = true)]
    async fn provider_statuses_update_replaces_config_providers_and_notifies_subscribers() {
        let (io, mut peer) = socket();
        let config = Observable::new(None);
        let handshake = tokio::spawn({
            let config = config.clone();
            async move { establish(io, SessionConfig::default(), "env-1", &config).await }
        });
        next_request(&mut peer).await;
        peer.to_client
            .send(
                json!({"_tag":"Chunk","requestId":0,"values":[config_snapshot("env-1")]})
                    .to_string(),
            )
            .await
            .unwrap();
        let _connection = handshake.await.unwrap().unwrap();
        assert!(config.read().as_ref().unwrap().providers.is_empty());

        let mut sub = config.subscribe();
        let updated_providers = json!([
            {
                "instanceId": "antigravity",
                "driver": "antigravity",
                "displayName": "Antigravity",
                "models": [{"slug": "gemini-3.8-flash", "name": "Gemini 3.8 Flash"}]
            }
        ]);
        peer.to_client
            .send(
                json!({
                    "_tag": "Chunk",
                    "requestId": 0,
                    "values": [{
                        "version": 1,
                        "type": "providerStatuses",
                        "payload": {"providers": updated_providers}
                    }]
                })
                .to_string(),
            )
            .await
            .unwrap();

        assert!(
            tokio::time::timeout(Duration::from_secs(1), sub.changed())
                .await
                .expect("subscriber notified of providerStatuses")
        );
        let config_guard = config.read();
        let providers = &config_guard.as_ref().unwrap().providers;
        assert_eq!(providers.len(), 1);
        assert_eq!(providers[0]["instanceId"], "antigravity");
        assert_eq!(providers[0]["models"][0]["slug"], "gemini-3.8-flash");
    }
}
