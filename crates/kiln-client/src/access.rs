//! Who may use an environment: its unused pairing codes and paired devices, kept current from
//! `subscribeAuthAccess`, and the HTTP calls that mint and revoke them (`access:read` /
//! `access:write`).

use kiln_protocol::auth::{
    AuthAccessSnapshot, AuthAccessStreamEvent, AuthPairingCredentialRequest,
    AuthPairingCredentialResult, AuthRevokeOthersResult, AuthRevokeResult,
};
use serde_json::{Value, json};

use crate::environment::MutationError;
use crate::shell::{Applied, SyncStatus};

#[derive(Debug, Clone, Default, PartialEq)]
pub struct AccessState {
    pub status: SyncStatus,
    /// `None` until the first snapshot.
    pub snapshot: Option<AuthAccessSnapshot>,
    pub revision: u64,
    pub error: Option<String>,
}

impl AccessState {
    pub fn stream_opened(&mut self) {
        self.status = SyncStatus::Synchronizing;
        self.error = None;
    }

    pub fn stream_closed(&mut self, error: Option<String>) {
        self.status = SyncStatus::Disconnected;
        if error.is_some() {
            self.error = error;
        }
    }

    pub fn apply(&mut self, event: AuthAccessStreamEvent) -> Applied {
        match event {
            AuthAccessStreamEvent::Snapshot {
                revision, payload, ..
            } => {
                self.revision = revision;
                self.snapshot = Some(payload);
                self.status = SyncStatus::Live;
            }
            AuthAccessStreamEvent::PairingLinkUpserted {
                revision, payload, ..
            } => {
                self.revision = revision;
                let links = &mut self
                    .snapshot
                    .get_or_insert_with(Default::default)
                    .pairing_links;
                match links.iter_mut().find(|link| link.id == payload.id) {
                    Some(link) => *link = payload,
                    None => links.push(payload),
                }
            }
            AuthAccessStreamEvent::PairingLinkRemoved {
                revision, payload, ..
            } => {
                self.revision = revision;
                if let Some(snapshot) = &mut self.snapshot {
                    snapshot.pairing_links.retain(|link| link.id != payload.id);
                }
            }
            AuthAccessStreamEvent::ClientUpserted {
                revision, payload, ..
            } => {
                self.revision = revision;
                let clients = &mut self
                    .snapshot
                    .get_or_insert_with(Default::default)
                    .client_sessions;
                match clients
                    .iter_mut()
                    .find(|client| client.session_id == payload.session_id)
                {
                    Some(client) => *client = payload,
                    None => clients.push(payload),
                }
            }
            AuthAccessStreamEvent::ClientRemoved {
                revision, payload, ..
            } => {
                self.revision = revision;
                if let Some(snapshot) = &mut self.snapshot {
                    snapshot
                        .client_sessions
                        .retain(|client| client.session_id != payload.session_id);
                }
            }
        }
        Applied::Continue
    }
}

/// `POST` a JSON body with a bearer token; the decoded answer or why it failed.
pub(crate) async fn post<T: serde::de::DeserializeOwned>(
    http: &reqwest::Client,
    base_url: &str,
    token: &str,
    path: &str,
    body: Value,
) -> Result<T, MutationError> {
    let url = format!("{}{path}", crate::http::base_url(base_url));
    let response = http
        .post(url)
        .bearer_auth(token)
        .json(&body)
        .send()
        .await
        .map_err(|error| MutationError::Rejected {
            message: format!("could not reach the server: {error}"),
            error: Value::Null,
        })?;
    let status = response.status();
    let text = response.text().await.unwrap_or_default();
    if !status.is_success() {
        let error: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        let message = error
            .get("message")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .unwrap_or_else(|| format!("the server answered {status}"));
        return Err(MutationError::Rejected { message, error });
    }
    serde_json::from_str(&text).map_err(|error| MutationError::Decode(error.to_string()))
}

pub(crate) async fn create_pairing_credential(
    http: &reqwest::Client,
    base_url: &str,
    token: &str,
    label: Option<String>,
) -> Result<AuthPairingCredentialResult, MutationError> {
    let request = AuthPairingCredentialRequest {
        label,
        ..Default::default()
    };
    post(
        http,
        base_url,
        token,
        "api/auth/pairing-token",
        serde_json::to_value(request).expect("request serializes"),
    )
    .await
}

pub(crate) async fn revoke_pairing_link(
    http: &reqwest::Client,
    base_url: &str,
    token: &str,
    id: &str,
) -> Result<bool, MutationError> {
    let result: AuthRevokeResult = post(
        http,
        base_url,
        token,
        "api/auth/pairing-links/revoke",
        json!({"id": id}),
    )
    .await?;
    Ok(result.revoked)
}

pub(crate) async fn revoke_client(
    http: &reqwest::Client,
    base_url: &str,
    token: &str,
    session_id: &str,
) -> Result<bool, MutationError> {
    let result: AuthRevokeResult = post(
        http,
        base_url,
        token,
        "api/auth/clients/revoke",
        json!({"sessionId": session_id}),
    )
    .await?;
    Ok(result.revoked)
}

pub(crate) async fn revoke_other_clients(
    http: &reqwest::Client,
    base_url: &str,
    token: &str,
) -> Result<u64, MutationError> {
    let result: AuthRevokeOthersResult = post(
        http,
        base_url,
        token,
        "api/auth/clients/revoke-others",
        json!({}),
    )
    .await?;
    Ok(result.revoked_count)
}
