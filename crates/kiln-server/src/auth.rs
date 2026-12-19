//! Environment auth: pairing codes, bearer sessions and WS tickets, persisted in
//! `<home>/auth.sqlite`. See `fa800c2:docs/reference/protocol.md` §4.
//!
//! Tokens follow the TS format (`apps/server/src/auth/SessionStore.ts`):
//! `base64url(JSON claims).base64url(HMAC-SHA256)` with a 32-byte secret kept in the database.
//! Clients treat them as opaque.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::{DateTime, TimeZone, Utc};
use hmac::{Hmac, Mac};
use kiln_protocol::auth::{
    AuthScope, ClientDeviceType, PAIRING_CODE_ALPHABET, PAIRING_CODE_LENGTH, WebSocketTicketUse,
    normalize_pairing_code,
};
use kiln_protocol::peer::{McpClientAccess, PairingPurpose};
use rand::Rng;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use sha2::Sha256;

pub const AUTH_DB_FILE: &str = "auth.sqlite";
/// Pairing codes are one-time and expire after 5 minutes by default.
pub const DEFAULT_PAIRING_TTL: Duration = Duration::from_secs(5 * 60);
/// Bearer sessions last 30 days.
pub const BEARER_SESSION_TTL: Duration = Duration::from_secs(30 * 24 * 60 * 60);
/// WS tickets last 5 minutes and are reusable until then.
pub const WEBSOCKET_TICKET_TTL: Duration = Duration::from_secs(5 * 60);

const SIGNING_SECRET_NAME: &str = "server-signing-key";
/// `kind` of session-token claims.
const SESSION_KIND: &str = "session";
/// `kind` of WS-ticket claims.
const TICKET_KIND: &str = "websocket";
/// `method` of the only session kind this server issues.
const BEARER_METHOD: &str = "bearer-access-token";
/// `subject` of sessions created from pairing codes.
pub(crate) const ONE_TIME_TOKEN_SUBJECT: &str = "one-time-token";
/// Pairing codes of this subject family belong to one MCP sign-in purpose and level; a plain
/// pairing exchange never spends them (`MCP_APPROVAL_SUBJECT_PREFIX`).
pub(crate) const MCP_APPROVAL_SUBJECT_PREFIX: &str = "mcp-approval:";
/// `subject` of the sessions MCP clients (outside agents and peer links) sign in with. Such a
/// session works on `/mcp` only: the HTTP API and WebSocket RPC would bypass its access cap.
pub(crate) const MCP_CLIENT_SUBJECT: &str = "mcp-client";

#[derive(Debug, thiserror::Error)]
pub enum AuthError {
    #[error("no credential was presented")]
    MissingCredential,
    #[error("the credential is invalid, expired or already used")]
    InvalidCredential,
    /// 400 `EnvironmentRequestInvalidError` with this reason.
    #[error("invalid request: {0}")]
    InvalidRequest(&'static str),
    #[error(transparent)]
    Internal(#[from] anyhow::Error),
}

impl From<rusqlite::Error> for AuthError {
    fn from(error: rusqlite::Error) -> Self {
        AuthError::Internal(error.into())
    }
}

/// An authenticated environment session.
#[derive(Debug, Clone, PartialEq)]
pub struct Session {
    pub id: String,
    pub subject: String,
    pub scopes: Vec<AuthScope>,
    pub expires_at: DateTime<Utc>,
}

impl Session {
    pub fn has_scope(&self, scope: AuthScope) -> bool {
        self.scopes.contains(&scope)
    }
}

#[derive(Debug, Clone, Default)]
pub struct ClientMetadata {
    pub label: Option<String>,
    pub device_type: Option<ClientDeviceType>,
    pub os: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct PairingOptions {
    pub label: Option<String>,
    /// Scopes the code delegates. `None` means the standard set.
    pub scopes: Option<Vec<AuthScope>>,
    /// `None` means [`DEFAULT_PAIRING_TTL`].
    pub ttl: Option<Duration>,
    /// Mints a code for one MCP sign-in at this level (scopes follow the level): an app approval
    /// code `AUTO-…`, or with `purpose` a plain code that links another environment.
    pub access: Option<McpClientAccess>,
    pub purpose: Option<PairingPurpose>,
}

#[derive(Debug, Clone)]
pub struct PairingCredential {
    pub id: String,
    pub credential: String,
    pub label: Option<String>,
    pub expires_at: DateTime<Utc>,
    pub access: Option<McpClientAccess>,
    pub purpose: Option<PairingPurpose>,
}

#[derive(Debug, Clone)]
pub struct AccessToken {
    pub token: String,
    pub session: Session,
}

#[derive(Debug, Clone)]
pub struct WebSocketTicket {
    pub ticket: String,
    pub expires_at: DateTime<Utc>,
}

/// Mints a pairing code in the given Kiln home, the way `kiln-server auth pairing create` does.
/// A running server sees it immediately: both use the same database.
pub fn issue_pairing_credential(
    home: &Path,
    options: PairingOptions,
) -> Result<PairingCredential, AuthError> {
    AuthStore::open(home)?.issue_pairing_credential(options)
}

#[derive(Serialize, Deserialize)]
pub(crate) struct SessionClaims {
    pub v: u8,
    pub kind: String,
    pub sid: String,
    pub sub: String,
    pub scopes: Vec<AuthScope>,
    pub method: String,
    /// Runtime-mode ceiling of an MCP client session: the access it was approved for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rtc: Option<String>,
    /// A peer link's session: the session row holds its deadline, not the token, since using the
    /// link renews it and its token is never reissued.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plk: Option<u8>,
    pub iat: i64,
    pub exp: i64,
}

#[derive(Serialize, Deserialize)]
struct TicketClaims {
    v: u8,
    kind: String,
    sid: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    aud: Option<WebSocketTicketUse>,
    iat: i64,
    exp: i64,
}

/// The auth database. Cheap to open; all access is serialized through one connection.
pub struct AuthStore {
    pub(crate) db: Mutex<Connection>,
    secret: Vec<u8>,
}

impl AuthStore {
    pub fn open(home: &Path) -> Result<Self, AuthError> {
        std::fs::create_dir_all(home).map_err(anyhow::Error::from)?;
        let path: PathBuf = home.join(AUTH_DB_FILE);
        let db = Connection::open(path)?;
        db.busy_timeout(Duration::from_secs(5))?;
        db.execute_batch(
            "PRAGMA journal_mode = WAL;
             CREATE TABLE IF NOT EXISTS secrets (
               name TEXT PRIMARY KEY,
               value BLOB NOT NULL
             );
             CREATE TABLE IF NOT EXISTS pairing_links (
               id TEXT PRIMARY KEY,
               credential TEXT NOT NULL UNIQUE,
               label TEXT,
               scopes TEXT NOT NULL,
               created_at INTEGER NOT NULL,
               expires_at INTEGER NOT NULL,
               consumed_at INTEGER,
               revoked_at INTEGER
             );
             CREATE TABLE IF NOT EXISTS sessions (
               id TEXT PRIMARY KEY,
               subject TEXT NOT NULL,
               scopes TEXT NOT NULL,
               method TEXT NOT NULL,
               client_label TEXT,
               client_device_type TEXT,
               client_os TEXT,
               issued_at INTEGER NOT NULL,
               expires_at INTEGER NOT NULL,
               revoked_at INTEGER
             );",
        )?;
        add_column_if_missing(&db, "sessions", "runtime_mode_ceiling", "TEXT")?;
        add_column_if_missing(&db, "sessions", "peer_link", "INTEGER NOT NULL DEFAULT 0")?;
        add_column_if_missing(&db, "sessions", "last_connected_at", "INTEGER")?;
        add_column_if_missing(
            &db,
            "pairing_links",
            "subject",
            "TEXT NOT NULL DEFAULT 'one-time-token'",
        )?;
        let secret = get_or_create_secret(&db, SIGNING_SECRET_NAME)?;
        Ok(AuthStore {
            db: Mutex::new(db),
            secret,
        })
    }

    pub fn issue_pairing_credential(
        &self,
        options: PairingOptions,
    ) -> Result<PairingCredential, AuthError> {
        let (scopes, subject) = match (options.access, options.purpose) {
            (Some(access), Some(PairingPurpose::PeerLink)) => (
                access.scopes().to_vec(),
                format!("{MCP_APPROVAL_SUBJECT_PREFIX}peer-link:{}", access.as_str()),
            ),
            (Some(access), None) => (
                access.scopes().to_vec(),
                format!("{MCP_APPROVAL_SUBJECT_PREFIX}{}", access.as_str()),
            ),
            // A purpose needs the level it binds the code to.
            (None, Some(_)) => return Err(AuthError::InvalidRequest("invalid_scope")),
            (None, None) => (
                options
                    .scopes
                    .unwrap_or_else(|| AuthScope::STANDARD.to_vec()),
                ONE_TIME_TOKEN_SUBJECT.to_owned(),
            ),
        };
        if scopes.is_empty() || scopes.iter().any(|s| !s.is_grantable()) {
            return Err(AuthError::InvalidRequest("invalid_scope"));
        }
        let now = Utc::now();
        let expires_at = now + options.ttl.unwrap_or(DEFAULT_PAIRING_TTL);
        let id = uuid::Uuid::new_v4().to_string();
        let token = random_pairing_code();
        let credential = match (options.access, options.purpose) {
            (Some(access), None) => format!("{}-{token}", access.approval_code_prefix()),
            _ => token,
        };
        self.db.lock().unwrap().execute(
            "INSERT INTO pairing_links (id, credential, label, scopes, subject, created_at, expires_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                id,
                credential,
                options.label,
                serde_json::to_string(&scopes).unwrap(),
                subject,
                now.timestamp_millis(),
                expires_at.timestamp_millis(),
            ],
        )?;
        Ok(PairingCredential {
            id,
            credential,
            label: options.label,
            expires_at,
            access: options.access,
            purpose: options.purpose,
        })
    }

    /// Spends a pairing code for a 30-day bearer session. `requested` narrows the grant; when
    /// nothing is left the code is not spent.
    pub fn exchange_bootstrap_credential(
        &self,
        code: &str,
        requested: Option<&[AuthScope]>,
        client: ClientMetadata,
    ) -> Result<AccessToken, AuthError> {
        let code = normalize_pairing_code(code);
        let now = Utc::now();
        let mut db = self.db.lock().unwrap();
        let tx = db.transaction()?;
        let link: Option<(String, String)> = tx
            .query_row(
                "SELECT id, scopes FROM pairing_links
                 WHERE credential = ?1 AND consumed_at IS NULL AND revoked_at IS NULL
                   AND expires_at > ?2 AND subject NOT LIKE 'mcp-approval:%'",
                params![code, now.timestamp_millis()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let Some((link_id, link_scopes)) = link else {
            return Err(AuthError::InvalidCredential);
        };
        let link_scopes: Vec<AuthScope> =
            serde_json::from_str(&link_scopes).map_err(anyhow::Error::from)?;
        let scopes: Vec<AuthScope> = match requested {
            None => link_scopes,
            Some(requested) => link_scopes
                .into_iter()
                .filter(|s| requested.contains(s))
                .collect(),
        };
        if scopes.is_empty() {
            return Err(AuthError::InvalidRequest("scope_not_granted"));
        }
        tx.execute(
            "UPDATE pairing_links SET consumed_at = ?1 WHERE id = ?2",
            params![now.timestamp_millis(), link_id],
        )?;
        let session = Session {
            id: uuid::Uuid::new_v4().to_string(),
            subject: ONE_TIME_TOKEN_SUBJECT.into(),
            scopes,
            expires_at: now + BEARER_SESSION_TTL,
        };
        tx.execute(
            "INSERT INTO sessions (id, subject, scopes, method, client_label, client_device_type,
               client_os, issued_at, expires_at)
             VALUES (?1, ?2, ?3, 'bearer-access-token', ?4, ?5, ?6, ?7, ?8)",
            params![
                session.id,
                session.subject,
                serde_json::to_string(&session.scopes).unwrap(),
                client.label,
                client.device_type.map(|d| serde_json::to_value(d)
                    .unwrap()
                    .as_str()
                    .unwrap()
                    .to_owned()),
                client.os,
                now.timestamp_millis(),
                session.expires_at.timestamp_millis(),
            ],
        )?;
        tx.commit()?;
        let claims = SessionClaims {
            v: 2,
            kind: SESSION_KIND.into(),
            sid: session.id.clone(),
            sub: session.subject.clone(),
            scopes: session.scopes.clone(),
            method: BEARER_METHOD.into(),
            rtc: None,
            plk: None,
            iat: now.timestamp_millis(),
            exp: session.expires_at.timestamp_millis(),
        };
        Ok(AccessToken {
            token: self.sign(&claims),
            session,
        })
    }

    /// Verifies a bearer access token and that its session is still live.
    pub fn authenticate_access_token(&self, token: &str) -> Result<Session, AuthError> {
        let claims: SessionClaims = self.verify(token)?;
        if claims.kind != SESSION_KIND
            || claims.method != BEARER_METHOD
            || claims.sub == MCP_CLIENT_SUBJECT
        {
            return Err(AuthError::InvalidCredential);
        }
        self.live_session(&claims.sid)
    }

    pub fn issue_websocket_ticket(
        &self,
        session: &Session,
        aud: Option<WebSocketTicketUse>,
    ) -> WebSocketTicket {
        let now = Utc::now();
        let expires_at = now + WEBSOCKET_TICKET_TTL;
        let claims = TicketClaims {
            v: 1,
            kind: TICKET_KIND.into(),
            sid: session.id.clone(),
            aud,
            iat: now.timestamp_millis(),
            exp: expires_at.timestamp_millis(),
        };
        WebSocketTicket {
            ticket: self.sign(&claims),
            expires_at,
        }
    }

    /// Verifies a WS ticket for `use_`. Tickets without an audience are valid for any use.
    pub fn authenticate_websocket_ticket(
        &self,
        ticket: &str,
        use_: WebSocketTicketUse,
    ) -> Result<Session, AuthError> {
        let claims: TicketClaims = self.verify(ticket)?;
        if claims.kind != TICKET_KIND || claims.aud.is_some_and(|aud| aud != use_) {
            return Err(AuthError::InvalidCredential);
        }
        self.live_session(&claims.sid)
    }

    pub(crate) fn live_session(&self, id: &str) -> Result<Session, AuthError> {
        let now = Utc::now().timestamp_millis();
        let row: Option<(String, String, i64)> = self
            .db
            .lock()
            .unwrap()
            .query_row(
                "SELECT subject, scopes, expires_at FROM sessions
                 WHERE id = ?1 AND revoked_at IS NULL AND expires_at > ?2",
                params![id, now],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        let (subject, scopes, expires_at) = row.ok_or(AuthError::InvalidCredential)?;
        Ok(Session {
            id: id.to_owned(),
            subject,
            scopes: serde_json::from_str(&scopes).map_err(anyhow::Error::from)?,
            expires_at: Utc
                .timestamp_millis_opt(expires_at)
                .single()
                .ok_or_else(|| anyhow::anyhow!("corrupt session expiry"))?,
        })
    }

    fn mac(&self) -> Hmac<Sha256> {
        Hmac::<Sha256>::new_from_slice(&self.secret).expect("HMAC takes any key length")
    }

    pub(crate) fn sign<T: Serialize>(&self, claims: &T) -> String {
        let payload = URL_SAFE_NO_PAD.encode(serde_json::to_vec(claims).unwrap());
        let mut mac = self.mac();
        mac.update(payload.as_bytes());
        let signature = URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes());
        format!("{payload}.{signature}")
    }

    /// Checks the signature and expiry of a signed token and decodes its claims.
    pub(crate) fn verify<T: for<'de> Deserialize<'de>>(&self, token: &str) -> Result<T, AuthError> {
        let (payload, signature) = token
            .trim()
            .split_once('.')
            .ok_or(AuthError::InvalidCredential)?;
        let signature = URL_SAFE_NO_PAD
            .decode(signature)
            .map_err(|_| AuthError::InvalidCredential)?;
        let mut mac = self.mac();
        mac.update(payload.as_bytes());
        mac.verify_slice(&signature)
            .map_err(|_| AuthError::InvalidCredential)?;
        let bytes = URL_SAFE_NO_PAD
            .decode(payload)
            .map_err(|_| AuthError::InvalidCredential)?;
        let value: serde_json::Value =
            serde_json::from_slice(&bytes).map_err(|_| AuthError::InvalidCredential)?;
        let exp = value["exp"].as_i64().ok_or(AuthError::InvalidCredential)?;
        // A peer link's session renews while used, so its row holds the deadline.
        let row_holds_deadline = value["plk"].as_i64() == Some(1);
        if !row_holds_deadline && exp <= Utc::now().timestamp_millis() {
            return Err(AuthError::InvalidCredential);
        }
        serde_json::from_value(value).map_err(|_| AuthError::InvalidCredential)
    }
}

fn add_column_if_missing(
    db: &Connection,
    table: &str,
    column: &str,
    definition: &str,
) -> rusqlite::Result<()> {
    let exists = db
        .prepare(&format!("PRAGMA table_info({table})"))?
        .query_map([], |row| row.get::<_, String>(1))?
        .filter_map(Result::ok)
        .any(|name| name == column);
    if !exists {
        db.execute(
            &format!("ALTER TABLE {table} ADD COLUMN {column} {definition}"),
            [],
        )?;
    }
    Ok(())
}

/// A named signing secret kept beside the session key, created on first use.
pub(crate) fn named_secret(db: &Mutex<Connection>, name: &str) -> Result<Vec<u8>, AuthError> {
    get_or_create_secret(&db.lock().unwrap(), name)
}

fn get_or_create_secret(db: &Connection, name: &str) -> Result<Vec<u8>, AuthError> {
    let mut fresh = [0u8; 32];
    rand::rng().fill(&mut fresh);
    // INSERT OR IGNORE keeps the first secret if two processes race.
    db.execute(
        "INSERT OR IGNORE INTO secrets (name, value) VALUES (?1, ?2)",
        params![name, fresh.to_vec()],
    )?;
    Ok(db.query_row(
        "SELECT value FROM secrets WHERE name = ?1",
        params![name],
        |row| row.get(0),
    )?)
}

fn random_pairing_code() -> String {
    let alphabet = PAIRING_CODE_ALPHABET.as_bytes();
    let mut rng = rand::rng();
    (0..PAIRING_CODE_LENGTH)
        .map(|_| alphabet[rng.random_range(0..alphabet.len())] as char)
        .collect()
}
