//! Stored links to other environments (`peer_environment_links`) and their tokens.
//!
//! The row keeps the link's metadata in sqlite (`<home>/peer-links.sqlite`); the session token
//! lives in a secrets file of its own under `<home>/secrets/` (mode `0600`) that the row names,
//! so a row and its token are replaced together and a token no row names is removed.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use chrono::{DateTime, Utc};
use kiln_protocol::peer::{McpClientAccess, PeerLink, PeerLinkError, PeerLinkFailure};
use kiln_protocol::time::Timestamp;
use rusqlite::{Connection, OptionalExtension, params};

pub const PEER_DB_FILE: &str = "peer-links.sqlite";
const SECRETS_DIR: &str = "secrets";

/// A stored link and the name of its token's secret.
#[derive(Debug, Clone)]
pub struct StoredLink {
    pub link: PeerLink,
    pub secret_name: String,
    /// Linked after peers began fencing linked work. An older token would not be fenced there,
    /// so like an expired link, only a new pairing code brings it back.
    pub fenced: bool,
}

/// One `peer_environment_links` row, in column order.
type Row = (
    String,
    String,
    String,
    String,
    String,
    String,
    String,
    Option<String>,
    Option<String>,
    i64,
);

pub struct LinkStore {
    db: Mutex<Connection>,
    secrets: PathBuf,
}

fn storage(error: impl std::fmt::Display) -> PeerLinkError {
    tracing::warn!(%error, "peer link storage failed");
    PeerLinkError::new(
        PeerLinkFailure::Storage,
        "Linked environments could not be read or saved here. The server log has details.",
    )
}

fn ts(at: DateTime<Utc>) -> String {
    Timestamp::from(at).to_string()
}

fn parse_ts(text: &str) -> Result<DateTime<Utc>, PeerLinkError> {
    DateTime::parse_from_rfc3339(text)
        .map(|at| at.with_timezone(&Utc))
        .map_err(storage)
}

impl LinkStore {
    pub fn open(home: &Path) -> Result<Self, PeerLinkError> {
        std::fs::create_dir_all(home).map_err(storage)?;
        let db = Connection::open(home.join(PEER_DB_FILE)).map_err(storage)?;
        db.busy_timeout(Duration::from_secs(5)).map_err(storage)?;
        db.execute_batch(
            "PRAGMA journal_mode = WAL;
             CREATE TABLE IF NOT EXISTS peer_environment_links (
               environment_id TEXT PRIMARY KEY,
               secret_name TEXT NOT NULL,
               label TEXT NOT NULL,
               urls_json TEXT NOT NULL,
               access TEXT NOT NULL,
               linked_at TEXT NOT NULL,
               expires_at TEXT NOT NULL,
               last_reached_at TEXT,
               last_error TEXT,
               fenced INTEGER NOT NULL DEFAULT 1
             );",
        )
        .map_err(storage)?;
        let secrets = home.join(SECRETS_DIR);
        std::fs::create_dir_all(&secrets).map_err(storage)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&secrets, std::fs::Permissions::from_mode(0o700))
                .map_err(storage)?;
        }
        Ok(LinkStore {
            db: Mutex::new(db),
            secrets,
        })
    }

    fn to_stored(row: Row) -> Result<StoredLink, PeerLinkError> {
        let (
            environment_id,
            secret_name,
            label,
            urls_json,
            access,
            linked_at,
            expires_at,
            reached,
            error,
            fenced,
        ) = row;
        Ok(StoredLink {
            link: PeerLink {
                environment_id,
                label,
                urls: serde_json::from_str(&urls_json).map_err(storage)?,
                access: McpClientAccess::parse(&access).ok_or_else(|| storage("unknown access"))?,
                linked_at: Timestamp::from(parse_ts(&linked_at)?),
                expires_at: Timestamp::from(parse_ts(&expires_at)?),
                last_reached_at: reached
                    .as_deref()
                    .map(parse_ts)
                    .transpose()?
                    .map(Timestamp::from),
                last_error: error,
            },
            secret_name,
            fenced: fenced == 1,
        })
    }

    const COLUMNS: &'static str = "environment_id, secret_name, label, urls_json, access, linked_at, expires_at, last_reached_at, last_error, fenced";

    fn read_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Row> {
        Ok((
            row.get(0)?,
            row.get(1)?,
            row.get(2)?,
            row.get(3)?,
            row.get(4)?,
            row.get(5)?,
            row.get(6)?,
            row.get(7)?,
            row.get(8)?,
            row.get(9)?,
        ))
    }

    pub fn get(&self, environment_id: &str) -> Result<Option<StoredLink>, PeerLinkError> {
        let row = self
            .db
            .lock()
            .unwrap()
            .query_row(
                &format!(
                    "SELECT {} FROM peer_environment_links WHERE environment_id = ?1",
                    Self::COLUMNS
                ),
                params![environment_id],
                Self::read_row,
            )
            .optional()
            .map_err(storage)?;
        row.map(Self::to_stored).transpose()
    }

    /// Every link, ordered by label.
    pub fn list(&self) -> Result<Vec<StoredLink>, PeerLinkError> {
        let db = self.db.lock().unwrap();
        let mut statement = db
            .prepare(&format!(
                "SELECT {} FROM peer_environment_links ORDER BY label, environment_id",
                Self::COLUMNS
            ))
            .map_err(storage)?;
        let rows = statement
            .query_map([], Self::read_row)
            .map_err(storage)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(storage)?;
        rows.into_iter().map(Self::to_stored).collect()
    }

    /// Inserts or replaces a link. Returns the secret the previous row named, to remove.
    pub fn upsert(
        &self,
        link: &PeerLink,
        secret_name: &str,
    ) -> Result<Option<String>, PeerLinkError> {
        let db = self.db.lock().unwrap();
        let previous: Option<String> = db
            .query_row(
                "SELECT secret_name FROM peer_environment_links WHERE environment_id = ?1",
                params![link.environment_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(storage)?;
        db.execute(
            "INSERT INTO peer_environment_links (environment_id, secret_name, label, urls_json,
               access, linked_at, expires_at, last_reached_at, last_error, fenced)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, NULL, 1)
             ON CONFLICT (environment_id) DO UPDATE SET
               secret_name = excluded.secret_name, fenced = excluded.fenced,
               label = excluded.label, urls_json = excluded.urls_json, access = excluded.access,
               linked_at = excluded.linked_at, expires_at = excluded.expires_at,
               last_reached_at = excluded.last_reached_at, last_error = NULL",
            params![
                link.environment_id,
                secret_name,
                link.label,
                serde_json::to_string(&link.urls).map_err(storage)?,
                link.access.as_str(),
                link.linked_at.to_string(),
                link.expires_at.to_string(),
                link.last_reached_at.map(|at| at.to_string()),
            ],
        )
        .map_err(storage)?;
        Ok(previous.filter(|previous| previous != secret_name))
    }

    /// Deletes a link; returns the secret and addresses it had.
    pub fn delete(
        &self,
        environment_id: &str,
    ) -> Result<Option<(String, Vec<String>)>, PeerLinkError> {
        let db = self.db.lock().unwrap();
        let row: Option<(String, String)> = db
            .query_row(
                "DELETE FROM peer_environment_links WHERE environment_id = ?1
                 RETURNING secret_name, urls_json",
                params![environment_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(storage)?;
        row.map(|(secret, urls)| Ok((secret, serde_json::from_str(&urls).map_err(storage)?)))
            .transpose()
    }

    pub fn set_label(&self, environment_id: &str, label: &str) {
        let _ = self.db.lock().unwrap().execute(
            "UPDATE peer_environment_links SET label = ?1 WHERE environment_id = ?2",
            params![label, environment_id],
        );
    }

    /// Records the outcome of a call, so listing shows whether the peer answered last time.
    pub fn record_outcome(&self, environment_id: &str, error: Option<&str>) {
        let db = self.db.lock().unwrap();
        let _ = match error {
            None => db.execute(
                "UPDATE peer_environment_links SET last_reached_at = ?1, last_error = NULL
                 WHERE environment_id = ?2",
                params![ts(Utc::now()), environment_id],
            ),
            Some(error) => db.execute(
                "UPDATE peer_environment_links SET last_error = ?1 WHERE environment_id = ?2",
                params![error, environment_id],
            ),
        };
    }

    /// Records a later end the peer gives the link's session: using a link renews it there. It
    /// only ever moves the expiry later.
    pub fn record_expiry(&self, environment_id: &str, expires_at: DateTime<Utc>) {
        let _ = self.db.lock().unwrap().execute(
            "UPDATE peer_environment_links SET expires_at = ?1
             WHERE environment_id = ?2 AND expires_at < ?1",
            params![ts(expires_at), environment_id],
        );
    }

    fn secret_path(&self, name: &str) -> PathBuf {
        // Names are generated here (`peer-link-<hex>`); refuse anything else.
        assert!(
            name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'),
            "secret names are plain"
        );
        self.secrets.join(name)
    }

    pub fn secret_set(&self, name: &str, value: &str) -> Result<(), PeerLinkError> {
        let path = self.secret_path(name);
        #[cfg(unix)]
        {
            use std::io::Write;
            use std::os::unix::fs::OpenOptionsExt;
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(&path)
                .map_err(storage)?;
            file.write_all(value.as_bytes()).map_err(storage)
        }
        #[cfg(not(unix))]
        {
            std::fs::write(&path, value).map_err(storage)
        }
    }

    pub fn secret_get(&self, name: &str) -> Result<Option<String>, PeerLinkError> {
        match std::fs::read_to_string(self.secret_path(name)) {
            Ok(value) => Ok(Some(value)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(storage(error)),
        }
    }

    pub fn secret_remove(&self, name: &str) {
        let _ = std::fs::remove_file(self.secret_path(name));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn link(id: &str, label: &str) -> PeerLink {
        PeerLink {
            environment_id: id.into(),
            label: label.into(),
            urls: vec!["http://127.0.0.1:1".into()],
            access: McpClientAccess::Auto,
            linked_at: Timestamp::from(Utc::now()),
            expires_at: Timestamp::from(Utc::now() + chrono::Duration::days(30)),
            last_reached_at: None,
            last_error: None,
        }
    }

    #[test]
    fn links_round_trip_and_replacing_names_the_old_secret_to_remove() {
        let home = tempfile::tempdir().unwrap();
        let store = LinkStore::open(home.path()).unwrap();
        assert!(store.get("e1").unwrap().is_none());
        assert_eq!(
            store.upsert(&link("e1", "B"), "peer-link-aa").unwrap(),
            None
        );
        assert_eq!(
            store.upsert(&link("e2", "A"), "peer-link-bb").unwrap(),
            None
        );
        assert_eq!(
            store.upsert(&link("e1", "B2"), "peer-link-cc").unwrap(),
            Some("peer-link-aa".into())
        );
        let listed: Vec<_> = store
            .list()
            .unwrap()
            .into_iter()
            .map(|s| s.link.label)
            .collect();
        assert_eq!(listed, ["A", "B2"], "ordered by label");
        let (secret, urls) = store.delete("e1").unwrap().unwrap();
        assert_eq!(
            (secret.as_str(), urls),
            ("peer-link-cc", vec!["http://127.0.0.1:1".to_owned()])
        );
        assert!(store.delete("e1").unwrap().is_none());
    }

    #[test]
    fn expiry_only_moves_later_and_outcomes_are_recorded() {
        let home = tempfile::tempdir().unwrap();
        let store = LinkStore::open(home.path()).unwrap();
        let original = link("e1", "B");
        store.upsert(&original, "peer-link-aa").unwrap();
        let later = Timestamp::from(original.expires_at.as_datetime() + chrono::Duration::days(1))
            .as_datetime();
        store.record_expiry("e1", later);
        store.record_expiry("e1", original.expires_at.as_datetime());
        assert_eq!(
            store
                .get("e1")
                .unwrap()
                .unwrap()
                .link
                .expires_at
                .to_string(),
            Timestamp::from(later).to_string()
        );
        store.record_outcome("e1", Some("boom"));
        assert_eq!(
            store.get("e1").unwrap().unwrap().link.last_error.as_deref(),
            Some("boom")
        );
        store.record_outcome("e1", None);
        let after = store.get("e1").unwrap().unwrap().link;
        assert!(after.last_error.is_none() && after.last_reached_at.is_some());
    }

    #[cfg(unix)]
    #[test]
    fn tokens_live_in_files_only_their_owner_reads() {
        use std::os::unix::fs::PermissionsExt;
        let home = tempfile::tempdir().unwrap();
        let store = LinkStore::open(home.path()).unwrap();
        store.secret_set("peer-link-aa", "token").unwrap();
        let mode = std::fs::metadata(home.path().join("secrets/peer-link-aa"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        let dir = std::fs::metadata(home.path().join("secrets"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(dir & 0o777, 0o700);
        assert_eq!(
            store.secret_get("peer-link-aa").unwrap().as_deref(),
            Some("token")
        );
        store.secret_remove("peer-link-aa");
        assert_eq!(store.secret_get("peer-link-aa").unwrap(), None);
    }
}
