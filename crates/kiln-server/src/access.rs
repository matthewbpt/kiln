//! Who has access to this environment: pairing codes not yet used and paired devices' sessions,
//! and how to revoke them (`subscribeAuthAccess`, `POST /api/auth/{pairing-links,clients}/revoke`).
//!
//! Only sessions made from pairing codes are listed: MCP clients and peer links have their own
//! management (`kiln-server environment …`).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, TimeZone, Utc};
use futures::stream;
use kiln_protocol::auth::{
    AuthAccessSnapshot, AuthAccessStreamEvent, AuthClientMetadata, AuthClientSession,
    AuthPairingLink, AuthScope, ClientDeviceType, ServerAuthSessionMethod, scope_response,
};
use kiln_protocol::time::Timestamp;
use rusqlite::params;
use serde::Deserialize;
use serde_json::Value;
use tokio::sync::broadcast;

use crate::ServerState;
use crate::auth::{AuthError, AuthStore, ONE_TIME_TOKEN_SUBJECT};
use crate::rpc::{Registry, RpcResult};

/// How often the access stream looks for changes. Pairing codes are minted and used by other
/// processes too (`kiln-server auth pairing create`), so a poll sees them all.
const POLL_INTERVAL: Duration = Duration::from_millis(750);

/// Which sessions have a socket open, and the news that one was revoked.
pub(crate) struct Connections {
    live: Mutex<HashMap<String, usize>>,
    revoked: broadcast::Sender<String>,
}

impl Connections {
    pub fn new() -> Self {
        Connections {
            live: Mutex::new(HashMap::new()),
            revoked: broadcast::channel(64).0,
        }
    }

    /// Marks `session_id` connected until the guard drops.
    pub fn connect(self: &Arc<Self>, session_id: &str) -> ConnectionGuard {
        *self
            .live
            .lock()
            .unwrap()
            .entry(session_id.to_owned())
            .or_default() += 1;
        ConnectionGuard {
            connections: self.clone(),
            session_id: session_id.to_owned(),
        }
    }

    pub fn is_connected(&self, session_id: &str) -> bool {
        self.live.lock().unwrap().contains_key(session_id)
    }

    /// Tells the sockets of `session_id` to close.
    pub fn revoked(&self, session_id: &str) {
        let _ = self.revoked.send(session_id.to_owned());
    }

    pub fn subscribe_revocations(&self) -> broadcast::Receiver<String> {
        self.revoked.subscribe()
    }
}

pub(crate) struct ConnectionGuard {
    connections: Arc<Connections>,
    session_id: String,
}

impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        let mut live = self.connections.live.lock().unwrap();
        if let Some(count) = live.get_mut(&self.session_id) {
            *count -= 1;
            if *count == 0 {
                live.remove(&self.session_id);
            }
        }
    }
}

fn time(millis: i64) -> Timestamp {
    Timestamp::from(
        Utc.timestamp_millis_opt(millis)
            .single()
            .unwrap_or(DateTime::<Utc>::UNIX_EPOCH),
    )
}

fn scopes_of(json: &str) -> Vec<AuthScope> {
    serde_json::from_str(json).unwrap_or_default()
}

impl AuthStore {
    /// The unused pairing codes and live device sessions. `current` is the asking session.
    pub(crate) fn access_snapshot(
        &self,
        current: Option<&str>,
        connections: &Connections,
    ) -> Result<AuthAccessSnapshot, AuthError> {
        let now = Utc::now().timestamp_millis();
        let db = self.db.lock().unwrap();
        let mut links = db.prepare(
            "SELECT id, scopes, subject, label, created_at, expires_at FROM pairing_links
             WHERE consumed_at IS NULL AND revoked_at IS NULL AND expires_at > ?1 AND subject = ?2
             ORDER BY created_at, id",
        )?;
        let pairing_links = links
            .query_map(params![now, ONE_TIME_TOKEN_SUBJECT], |row| {
                let scopes = scopes_of(&row.get::<_, String>(1)?);
                let response = scope_response(&scopes);
                Ok(AuthPairingLink {
                    id: row.get(0)?,
                    scopes: response.scopes,
                    permissions: Some(response.permissions),
                    subject: row.get(2)?,
                    label: row.get(3)?,
                    created_at: time(row.get(4)?),
                    expires_at: time(row.get(5)?),
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        let mut sessions = db.prepare(
            "SELECT id, subject, scopes, client_label, client_device_type, client_os, issued_at,
                    expires_at, last_connected_at
             FROM sessions
             WHERE revoked_at IS NULL AND expires_at > ?1 AND subject = ?2 AND peer_link = 0
             ORDER BY issued_at, id",
        )?;
        let client_sessions = sessions
            .query_map(params![now, ONE_TIME_TOKEN_SUBJECT], |row| {
                let id: String = row.get(0)?;
                let scopes = scopes_of(&row.get::<_, String>(2)?);
                let response = scope_response(&scopes);
                let device_type: Option<String> = row.get(4)?;
                Ok(AuthClientSession {
                    current: current == Some(id.as_str()),
                    connected: connections.is_connected(&id),
                    session_id: id,
                    subject: row.get(1)?,
                    scopes: response.scopes,
                    permissions: Some(response.permissions),
                    method: ServerAuthSessionMethod::BearerAccessToken,
                    client: AuthClientMetadata {
                        label: row.get(3)?,
                        ip_address: None,
                        user_agent: None,
                        device_type: device_type
                            .and_then(|d| serde_json::from_value(Value::String(d)).ok())
                            .unwrap_or(ClientDeviceType::Unknown),
                        os: row.get(5)?,
                        browser: None,
                    },
                    issued_at: time(row.get(6)?),
                    expires_at: time(row.get(7)?),
                    last_connected_at: row.get::<_, Option<i64>>(8)?.map(time),
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(AuthAccessSnapshot {
            pairing_links,
            client_sessions,
        })
    }

    /// Records that a device opened a socket.
    pub(crate) fn record_connection(&self, session_id: &str) {
        let _ = self.db.lock().unwrap().execute(
            "UPDATE sessions SET last_connected_at = ?1 WHERE id = ?2",
            params![Utc::now().timestamp_millis(), session_id],
        );
    }

    /// Cancels a pairing code that has not been used. `false` when there was none.
    pub(crate) fn revoke_pairing_link(&self, id: &str) -> Result<bool, AuthError> {
        let changed = self.db.lock().unwrap().execute(
            "UPDATE pairing_links SET revoked_at = ?1
             WHERE id = ?2 AND consumed_at IS NULL AND revoked_at IS NULL AND subject = ?3",
            params![Utc::now().timestamp_millis(), id, ONE_TIME_TOKEN_SUBJECT],
        )?;
        Ok(changed > 0)
    }

    /// Ends a device's session. `false` when it was not (or no longer) a live device session.
    pub(crate) fn revoke_client_session(&self, id: &str) -> Result<bool, AuthError> {
        let changed = self.db.lock().unwrap().execute(
            "UPDATE sessions SET revoked_at = ?1
             WHERE id = ?2 AND revoked_at IS NULL AND subject = ?3 AND peer_link = 0",
            params![Utc::now().timestamp_millis(), id, ONE_TIME_TOKEN_SUBJECT],
        )?;
        Ok(changed > 0)
    }

    /// Ends every device session but `keep`; the ids it ended.
    pub(crate) fn revoke_other_client_sessions(
        &self,
        keep: &str,
    ) -> Result<Vec<String>, AuthError> {
        let now = Utc::now().timestamp_millis();
        let db = self.db.lock().unwrap();
        let mut select = db.prepare(
            "SELECT id FROM sessions
             WHERE revoked_at IS NULL AND expires_at > ?1 AND subject = ?2 AND peer_link = 0
               AND id != ?3",
        )?;
        let ids = select
            .query_map(params![now, ONE_TIME_TOKEN_SUBJECT, keep], |row| row.get(0))?
            .collect::<Result<Vec<String>, _>>()?;
        for id in &ids {
            db.execute(
                "UPDATE sessions SET revoked_at = ?1 WHERE id = ?2",
                params![now, id],
            )?;
        }
        Ok(ids)
    }
}

#[derive(Deserialize)]
struct EmptyPayload(#[allow(dead_code)] Value);

pub(crate) fn register(registry: &mut Registry, state: Arc<ServerState>) {
    registry.register_stream(
        "subscribeAuthAccess",
        AuthScope::AccessRead,
        move |ctx, _: EmptyPayload| {
            let state = state.clone();
            let current = ctx.session.id.clone();
            struct Poll {
                last: Option<AuthAccessSnapshot>,
                revision: u64,
                first: bool,
            }
            stream::unfold(
                Poll {
                    last: None,
                    revision: 0,
                    first: true,
                },
                move |mut poll| {
                    let state = state.clone();
                    let current = current.clone();
                    async move {
                        loop {
                            if !std::mem::take(&mut poll.first) {
                                tokio::time::sleep(POLL_INTERVAL).await;
                            }
                            let snapshot = match state
                                .auth_store
                                .access_snapshot(Some(&current), &state.connections)
                            {
                                Ok(snapshot) => snapshot,
                                Err(error) => {
                                    tracing::warn!(%error, "reading the access list failed");
                                    continue;
                                }
                            };
                            if poll.last.as_ref() == Some(&snapshot) {
                                continue;
                            }
                            poll.revision += 1;
                            poll.last = Some(snapshot.clone());
                            let event = AuthAccessStreamEvent::Snapshot {
                                version: 1,
                                revision: poll.revision,
                                payload: snapshot,
                            };
                            return Some((RpcResult::Ok(event), poll));
                        }
                    }
                },
            )
        },
    );
}
