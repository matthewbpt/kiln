//! MCP client sessions and the pairing codes that approve them (`EnvironmentAuth.ts`:
//! `issueMcpClientSession`, `authenticateMcpClient`, `consumeMcpApprovalCode`,
//! `renewPeerLinkSession`, `revokeMcpClientToken`).
//!
//! An outside agent or another environment signs in to `/mcp` with a 30-day bearer session of
//! subject `mcp-client`. A peer link's session renews on use, so a link expires after 30 days of
//! inactivity, not 30 days after linking.

use std::time::Duration;

use chrono::{DateTime, TimeZone, Utc};
use rusqlite::{OptionalExtension, params};
use t3_protocol::auth::{AuthScope, normalize_pairing_code};
use t3_protocol::peer::{McpClientAccess, is_mcp_approval_code};

use crate::auth::{
    AuthError, AuthStore, ClientMetadata, MCP_APPROVAL_SUBJECT_PREFIX, MCP_CLIENT_SUBJECT,
    SessionClaims,
};

/// An MCP client session lasts 30 days.
pub const MCP_CLIENT_SESSION_TTL: Duration = Duration::from_secs(30 * 24 * 60 * 60);
/// A peer link's session moves back out to its full lifetime when a call finds it this far
/// short, so a used link never expires and a busy one writes at most once per step.
pub const PEER_LINK_RENEWAL_STEP: Duration = Duration::from_secs(24 * 60 * 60);

const SESSION_KIND: &str = "session";
const BEARER_METHOD: &str = "bearer-access-token";

/// Why a pairing code could not approve a sign-in (`ServerAuthMcpApprovalCodeError`).
#[derive(Debug, thiserror::Error)]
pub enum ApprovalCodeError {
    #[error("That pairing code is unknown, expired, or already used.")]
    UnknownOrUsed,
    /// The code was not spent.
    #[error(
        "That pairing code cannot grant this access. It has not been used, so choose an access level it grants, or create a code with the standard scopes."
    )]
    InsufficientScope,
    #[error(transparent)]
    Internal(#[from] AuthError),
}

impl From<rusqlite::Error> for ApprovalCodeError {
    fn from(error: rusqlite::Error) -> Self {
        ApprovalCodeError::Internal(error.into())
    }
}

/// A verified MCP client session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpClientSession {
    pub session_id: String,
    pub label: String,
    pub access: McpClientAccess,
    /// Another environment's link: what it starts here stays within it.
    pub peer_link: bool,
    /// When a peer link's session ends unless it is used again.
    pub link_expires_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone)]
pub struct IssuedMcpSession {
    pub token: String,
    pub session_id: String,
    pub expires_at: DateTime<Utc>,
}

/// The code as stored: pairing codes are upper case without separators; approval codes keep
/// their `LEVEL-` prefix (`PairingGrantStore.consume`).
fn canonical_code(code: &str) -> String {
    let normalized = normalize_pairing_code(code);
    if normalized != code && normalized.len() < code.len() + 1 && !is_mcp_approval_code(code) {
        return normalized;
    }
    if is_mcp_approval_code(code) {
        return code.trim().to_ascii_uppercase();
    }
    normalized
}

fn millis(at: i64) -> Result<DateTime<Utc>, AuthError> {
    Utc.timestamp_millis_opt(at)
        .single()
        .ok_or_else(|| anyhow::anyhow!("corrupt timestamp").into())
}

impl AuthStore {
    /// Spends a pairing code that approves an MCP sign-in at `access`, and returns the level it
    /// approves. A plain pairing code approves any level its scopes cover; a code minted for
    /// one sign-in (`AUTO-…`) or one link approves exactly its level. A code whose scopes fall
    /// short is not spent.
    pub fn consume_mcp_approval_code(
        &self,
        code: &str,
        access: McpClientAccess,
        peer_link: bool,
    ) -> Result<McpClientAccess, ApprovalCodeError> {
        let code = canonical_code(code.trim());
        let allowed_subject = if peer_link {
            format!("{MCP_APPROVAL_SUBJECT_PREFIX}peer-link:{}", access.as_str())
        } else {
            format!("{MCP_APPROVAL_SUBJECT_PREFIX}{}", access.as_str())
        };
        let now = Utc::now().timestamp_millis();
        let mut db = self.db.lock().unwrap();
        let tx = db.transaction()?;
        let row: Option<(String, String, String)> = tx
            .query_row(
                "SELECT id, scopes, subject FROM pairing_links
                 WHERE credential = ?1 AND consumed_at IS NULL AND revoked_at IS NULL
                   AND expires_at > ?2
                   AND (subject NOT LIKE 'mcp-approval:%' OR subject = ?3)",
                params![code, now, allowed_subject],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        let Some((id, scopes, subject)) = row else {
            return Err(ApprovalCodeError::UnknownOrUsed);
        };
        let scopes: Vec<AuthScope> = serde_json::from_str(&scopes)
            .map_err(anyhow::Error::from)
            .map_err(AuthError::from)?;
        if !access.scopes().iter().all(|s| scopes.contains(s)) {
            return Err(ApprovalCodeError::InsufficientScope);
        }
        tx.execute(
            "UPDATE pairing_links SET consumed_at = ?1 WHERE id = ?2",
            params![now, id],
        )?;
        tx.commit()?;
        // `mcp-approval:<level>` names the level; anything else approves what was asked.
        Ok(subject
            .strip_prefix(MCP_APPROVAL_SUBJECT_PREFIX)
            .and_then(McpClientAccess::parse)
            .unwrap_or(access))
    }

    /// Signs in an MCP client: a 30-day bearer session of subject `mcp-client` whose scopes follow
    /// `access`.
    pub fn issue_mcp_client_session(
        &self,
        label: &str,
        access: McpClientAccess,
        peer_link: bool,
        client: ClientMetadata,
    ) -> Result<IssuedMcpSession, AuthError> {
        let now = Utc::now();
        let expires_at = now + MCP_CLIENT_SESSION_TTL;
        let session_id = uuid::Uuid::new_v4().to_string();
        let scopes = access.scopes().to_vec();
        self.db.lock().unwrap().execute(
            "INSERT INTO sessions (id, subject, scopes, method, client_label, client_device_type,
               client_os, issued_at, expires_at, runtime_mode_ceiling, peer_link)
             VALUES (?1, ?2, ?3, ?4, ?5, 'bot', ?6, ?7, ?8, ?9, ?10)",
            params![
                session_id,
                MCP_CLIENT_SUBJECT,
                serde_json::to_string(&scopes).unwrap(),
                BEARER_METHOD,
                label,
                client.os,
                now.timestamp_millis(),
                expires_at.timestamp_millis(),
                (access != McpClientAccess::ReadOnly).then(|| access.as_str().to_owned()),
                peer_link as i64,
            ],
        )?;
        let claims = SessionClaims {
            v: 1,
            kind: SESSION_KIND.into(),
            sid: session_id.clone(),
            sub: MCP_CLIENT_SUBJECT.into(),
            scopes,
            method: BEARER_METHOD.into(),
            rtc: (access != McpClientAccess::ReadOnly).then(|| access.as_str().to_owned()),
            plk: peer_link.then_some(1),
            iat: now.timestamp_millis(),
            exp: expires_at.timestamp_millis(),
        };
        Ok(IssuedMcpSession {
            token: self.sign(&claims),
            session_id,
            expires_at,
        })
    }

    /// The MCP client behind a bearer token. Using a peer link's session renews it.
    pub fn authenticate_mcp_client(&self, token: &str) -> Result<McpClientSession, AuthError> {
        let claims: SessionClaims = self.verify(token)?;
        if claims.kind != SESSION_KIND
            || claims.sub != MCP_CLIENT_SUBJECT
            || claims.method != BEARER_METHOD
        {
            return Err(AuthError::InvalidCredential);
        }
        let now = Utc::now();
        let row: Option<(String, Option<String>, i64, i64)> = self
            .db
            .lock()
            .unwrap()
            .query_row(
                "SELECT client_label, runtime_mode_ceiling, peer_link, expires_at FROM sessions
                 WHERE id = ?1 AND revoked_at IS NULL AND subject = ?2 AND expires_at > ?3",
                params![claims.sid, MCP_CLIENT_SUBJECT, now.timestamp_millis()],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()?;
        let (label, ceiling, peer_link, expires_at) = row.ok_or(AuthError::InvalidCredential)?;
        let access = if claims.scopes.contains(&AuthScope::OrchestrationOperate) {
            ceiling
                .as_deref()
                .and_then(McpClientAccess::parse)
                .unwrap_or(McpClientAccess::ApprovalRequired)
        } else {
            McpClientAccess::ReadOnly
        };
        let peer_link = peer_link == 1;
        let link_expires_at = if peer_link {
            Some(self.renew_peer_link(&claims.sid, millis(expires_at)?, now)?)
        } else {
            None
        };
        Ok(McpClientSession {
            session_id: claims.sid,
            label: if label.is_empty() {
                "MCP client".into()
            } else {
                label
            },
            access,
            peer_link,
            link_expires_at,
        })
    }

    /// Moves a used peer link's expiry back out to a full lifetime, unless it is already within a
    /// step of it. The step is checked in the update, so of two uses that read the same expiry
    /// one writes.
    fn renew_peer_link(
        &self,
        session_id: &str,
        expires_at: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> Result<DateTime<Utc>, AuthError> {
        // Stored with millisecond precision; answer with what is stored.
        let renewed = millis((now + MCP_CLIENT_SESSION_TTL).timestamp_millis())?;
        let step = chrono::Duration::from_std(PEER_LINK_RENEWAL_STEP).unwrap();
        if renewed - expires_at < step {
            return Ok(expires_at);
        }
        let db = self.db.lock().unwrap();
        let updated = db.execute(
            "UPDATE sessions SET expires_at = ?1
             WHERE id = ?2 AND revoked_at IS NULL AND expires_at <= ?3 AND expires_at > ?4",
            params![
                renewed.timestamp_millis(),
                session_id,
                (renewed - step).timestamp_millis(),
                now.timestamp_millis(),
            ],
        )?;
        if updated == 1 {
            return Ok(renewed);
        }
        // Another use renewed it, or a revoke landed in between.
        let current: Option<i64> = db
            .query_row(
                "SELECT expires_at FROM sessions
                 WHERE id = ?1 AND revoked_at IS NULL AND expires_at > ?2",
                params![session_id, now.timestamp_millis()],
                |row| row.get(0),
            )
            .optional()?;
        match current {
            Some(at) => millis(at),
            None => Err(AuthError::InvalidCredential),
        }
    }

    /// Ends the session a token belongs to (RFC 7009). `false` for an unknown, expired,
    /// already revoked or non-MCP token.
    pub fn revoke_mcp_client_token(&self, token: &str) -> Result<bool, AuthError> {
        let Ok(claims) = self.verify::<SessionClaims>(token) else {
            return Ok(false);
        };
        if claims.sub != MCP_CLIENT_SUBJECT || claims.method != BEARER_METHOD {
            return Ok(false);
        }
        let revoked = self.db.lock().unwrap().execute(
            "UPDATE sessions SET revoked_at = ?1
             WHERE id = ?2 AND subject = ?3 AND revoked_at IS NULL",
            params![
                Utc::now().timestamp_millis(),
                claims.sid,
                MCP_CLIENT_SUBJECT
            ],
        )?;
        Ok(revoked == 1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::PairingOptions;
    use t3_protocol::peer::PairingPurpose;

    fn store() -> (tempfile::TempDir, AuthStore) {
        let home = tempfile::tempdir().unwrap();
        let store = AuthStore::open(home.path()).unwrap();
        (home, store)
    }

    fn code(
        store: &AuthStore,
        access: Option<McpClientAccess>,
        purpose: Option<PairingPurpose>,
    ) -> String {
        store
            .issue_pairing_credential(PairingOptions {
                access,
                purpose,
                ..PairingOptions::default()
            })
            .unwrap()
            .credential
    }

    #[test]
    fn a_plain_pairing_code_approves_any_level_its_scopes_cover_once() {
        let (_home, store) = store();
        let plain = code(&store, None, None);
        let level = store
            .consume_mcp_approval_code(&plain.to_lowercase(), McpClientAccess::Auto, true)
            .unwrap();
        assert_eq!(level, McpClientAccess::Auto);
        assert!(matches!(
            store.consume_mcp_approval_code(&plain, McpClientAccess::Auto, true),
            Err(ApprovalCodeError::UnknownOrUsed)
        ));
    }

    #[test]
    fn a_code_that_falls_short_is_not_spent() {
        let (_home, store) = store();
        let narrow = store
            .issue_pairing_credential(PairingOptions {
                scopes: Some(vec![
                    AuthScope::OrchestrationRead,
                    AuthScope::OrchestrationOperate,
                ]),
                ..PairingOptions::default()
            })
            .unwrap()
            .credential;
        assert!(matches!(
            store.consume_mcp_approval_code(&narrow, McpClientAccess::FullAccess, true),
            Err(ApprovalCodeError::InsufficientScope)
        ));
        // Still good for a level it grants.
        assert_eq!(
            store
                .consume_mcp_approval_code(&narrow, McpClientAccess::Auto, true)
                .unwrap(),
            McpClientAccess::Auto
        );
    }

    #[test]
    fn purpose_bound_codes_work_only_for_their_purpose_and_level() {
        let (_home, store) = store();
        let link = code(
            &store,
            Some(McpClientAccess::Auto),
            Some(PairingPurpose::PeerLink),
        );
        // Not for an app sign-in, nor another level.
        assert!(matches!(
            store.consume_mcp_approval_code(&link, McpClientAccess::Auto, false),
            Err(ApprovalCodeError::UnknownOrUsed)
        ));
        assert!(matches!(
            store.consume_mcp_approval_code(&link, McpClientAccess::FullAccess, true),
            Err(ApprovalCodeError::UnknownOrUsed)
        ));
        assert_eq!(
            store
                .consume_mcp_approval_code(&link, McpClientAccess::Auto, true)
                .unwrap(),
            McpClientAccess::Auto
        );

        // An app approval code carries its level, and may never link.
        let approval = code(&store, Some(McpClientAccess::Auto), None);
        assert!(approval.starts_with("AUTO-"), "{approval}");
        assert!(matches!(
            store.consume_mcp_approval_code(&approval, McpClientAccess::Auto, true),
            Err(ApprovalCodeError::UnknownOrUsed)
        ));
        assert_eq!(
            store
                .consume_mcp_approval_code(&approval.to_lowercase(), McpClientAccess::Auto, false)
                .unwrap(),
            McpClientAccess::Auto
        );
    }

    #[test]
    fn purpose_bound_codes_never_pass_a_plain_pairing_exchange() {
        let (_home, store) = store();
        let link = code(
            &store,
            Some(McpClientAccess::Auto),
            Some(PairingPurpose::PeerLink),
        );
        assert!(matches!(
            store.exchange_bootstrap_credential(&link, None, ClientMetadata::default()),
            Err(AuthError::InvalidCredential)
        ));
    }

    #[test]
    fn mcp_sessions_authenticate_with_their_access_and_never_as_environment_sessions() {
        let (_home, store) = store();
        let issued = store
            .issue_mcp_client_session(
                "Claude",
                McpClientAccess::Auto,
                false,
                ClientMetadata::default(),
            )
            .unwrap();
        let session = store.authenticate_mcp_client(&issued.token).unwrap();
        assert_eq!(session.label, "Claude");
        assert_eq!(session.access, McpClientAccess::Auto);
        assert!(!session.peer_link && session.link_expires_at.is_none());
        // `/mcp` only.
        assert!(matches!(
            store.authenticate_access_token(&issued.token),
            Err(AuthError::InvalidCredential)
        ));
        let read_only = store
            .issue_mcp_client_session(
                "R",
                McpClientAccess::ReadOnly,
                false,
                ClientMetadata::default(),
            )
            .unwrap();
        assert_eq!(
            store
                .authenticate_mcp_client(&read_only.token)
                .unwrap()
                .access,
            McpClientAccess::ReadOnly
        );
    }

    #[test]
    fn using_a_peer_link_renews_it_and_revoking_ends_it() {
        let (_home, store) = store();
        let issued = store
            .issue_mcp_client_session(
                "T3 Code · a",
                McpClientAccess::Auto,
                true,
                ClientMetadata::default(),
            )
            .unwrap();
        // Twenty days in: a use moves the end out to a full 30 days from now.
        let twenty_days_ago = Utc::now() - chrono::Duration::days(20);
        store
            .db
            .lock()
            .unwrap()
            .execute(
                "UPDATE sessions SET expires_at = ?1 WHERE id = ?2",
                params![
                    (twenty_days_ago + chrono::Duration::days(30)).timestamp_millis(),
                    issued.session_id
                ],
            )
            .unwrap();
        let before = Utc::now() + MCP_CLIENT_SESSION_TTL - chrono::Duration::milliseconds(1);
        let used = store.authenticate_mcp_client(&issued.token).unwrap();
        assert!(used.peer_link);
        let renewed = used.link_expires_at.unwrap();
        assert!(renewed >= before && renewed <= Utc::now() + MCP_CLIENT_SESSION_TTL);
        // A second use finds it fresh and writes nothing.
        let again = store.authenticate_mcp_client(&issued.token).unwrap();
        assert_eq!(again.link_expires_at, Some(renewed));

        assert!(store.revoke_mcp_client_token(&issued.token).unwrap());
        assert!(!store.revoke_mcp_client_token(&issued.token).unwrap());
        assert!(store.authenticate_mcp_client(&issued.token).is_err());
        assert!(!store.revoke_mcp_client_token("junk").unwrap());
    }

    #[test]
    fn a_peer_link_past_its_end_is_refused_even_though_its_token_carries_no_deadline() {
        let (_home, store) = store();
        let issued = store
            .issue_mcp_client_session(
                "T3 Code · a",
                McpClientAccess::Auto,
                true,
                ClientMetadata::default(),
            )
            .unwrap();
        store
            .db
            .lock()
            .unwrap()
            .execute(
                "UPDATE sessions SET expires_at = ?1 WHERE id = ?2",
                params![Utc::now().timestamp_millis() - 1000, issued.session_id],
            )
            .unwrap();
        assert!(store.authenticate_mcp_client(&issued.token).is_err());
    }
}
