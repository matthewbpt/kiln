//! Reading a T3 Code installation on this computer (spec: `fa800c2:docs/reference/import.md` §2).
//!
//! **The install is never touched.** `statev2.sqlite` is live (T3 runs against it in WAL mode), so
//! the database and its `-wal`/`-shm` files are copied into a temp directory and the copy is read.
//! The copy is verified; a copy that raced a checkpoint is retried.
//!
//! The data is the v2 *projection* tables (`orchestration_v2_projection_*`), whose `payload_json`
//! is the wire entity. The event log is not read: T3 prunes it.

use std::path::{Path, PathBuf};

use kiln_protocol::ids::{ProjectId, ThreadId};
use kiln_protocol::import::{CatalogProject, CatalogThread, ImportCatalog, SourceKind};
use kiln_protocol::orchestration::{AppThread, ThreadProjection};
use rusqlite::{Connection, OptionalExtension, params};
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::attachments::AttachmentStore;

#[derive(Debug, thiserror::Error)]
pub enum LocalError {
    #[error("{0} is not a T3 Code data folder (no statev2.sqlite in it)")]
    NotAnInstall(PathBuf),
    #[error("could not copy the database: {0}")]
    Copy(#[from] std::io::Error),
    #[error("could not read the database: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("the copied database is unreadable ({0}); close T3 Code and try again")]
    Corrupt(String),
    #[error("thread {thread}: {message}")]
    Decode { thread: String, message: String },
    #[error("thread {0} is not in this install")]
    NoSuchThread(String),
}

/// The `userdata` folder of the install at `path`, which may be that folder itself or the base
/// directory that holds it (`--base-dir`).
pub fn locate(path: &Path) -> Result<PathBuf, LocalError> {
    for candidate in [path.to_path_buf(), path.join("userdata")] {
        if candidate.join("statev2.sqlite").is_file() {
            return Ok(candidate);
        }
    }
    Err(LocalError::NotAnInstall(path.to_path_buf()))
}

/// `~/.t3/userdata`, when it exists.
pub fn default_install() -> Option<PathBuf> {
    let path = std::env::home_dir()?.join(".t3").join("userdata");
    locate(&path).ok()
}

/// An opened copy of an install.
pub struct LocalInstall {
    dir: PathBuf,
    // Dropped (and the copy deleted) with the install.
    _copy: tempfile::TempDir,
    conn: Connection,
    attachments: AttachmentStore,
}

fn copy_database(dir: &Path, into: &Path) -> Result<(), LocalError> {
    // Main file first, then the log it is read together with.
    for name in ["statev2.sqlite", "statev2.sqlite-wal", "statev2.sqlite-shm"] {
        let from = dir.join(name);
        if from.is_file() {
            std::fs::copy(&from, into.join(name))?;
        }
    }
    Ok(())
}

impl LocalInstall {
    pub fn open(path: &Path) -> Result<Self, LocalError> {
        let dir = locate(path)?;
        let mut last = String::new();
        for _ in 0..3 {
            let copy = tempfile::tempdir()?;
            copy_database(&dir, copy.path())?;
            let opened = Connection::open(copy.path().join("statev2.sqlite")).and_then(|conn| {
                conn.query_row("PRAGMA quick_check", [], |row| row.get::<_, String>(0))
                    .map(|verdict| (conn, verdict))
            });
            match opened {
                Ok((conn, verdict)) if verdict == "ok" => {
                    return Ok(Self {
                        attachments: AttachmentStore::new(dir.join("attachments"), Vec::new()),
                        dir,
                        _copy: copy,
                        conn,
                    });
                }
                // A copy that raced T3's checkpoint: copy again.
                Ok((_, verdict)) => last = format!("the integrity check said: {verdict}"),
                Err(error) => last = error.to_string(),
            }
        }
        Err(LocalError::Corrupt(last))
    }

    /// The install's own id, as `environment-id` records it.
    pub fn environment_id(&self) -> String {
        std::fs::read_to_string(self.dir.join("environment-id"))
            .map(|text| text.trim().to_owned())
            .ok()
            .filter(|id| !id.is_empty())
            .unwrap_or_else(|| format!("local:{}", self.dir.display()))
    }

    /// Where an attachment's bytes are in the install, if they are.
    pub fn attachment_path(&self, id: &str) -> Option<PathBuf> {
        self.attachments.path_by_id(id)
    }

    /// `settings.json` / `client-settings.json`, when present and readable.
    pub fn settings_file(&self, name: &str) -> Option<Value> {
        let text = std::fs::read_to_string(self.dir.join(name)).ok()?;
        serde_json::from_str(&text).ok()
    }

    pub fn catalog(&self) -> Result<ImportCatalog, LocalError> {
        let mut projects = Vec::new();
        let mut statement = self.conn.prepare(
            "SELECT project_id, title, workspace_root FROM projection_projects
             WHERE deleted_at IS NULL ORDER BY created_at",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?;
        for row in rows {
            let (id, title, workspace_root) = row?;
            let threads = self.catalog_threads(&id)?;
            projects.push(CatalogProject {
                id: ProjectId::new(id),
                title,
                workspace_root,
                repository_identity: None,
                threads,
            });
        }
        Ok(ImportCatalog {
            kind: SourceKind::Local,
            label: self.dir.display().to_string(),
            source_id: self.environment_id(),
            projects,
            same_machine: true,
        })
    }

    fn catalog_threads(&self, project_id: &str) -> Result<Vec<CatalogThread>, LocalError> {
        let mut statement = self.conn.prepare(
            "SELECT thread_id, title, updated_at, archived_at IS NOT NULL,
                    json_extract(payload_json, '$.lineage.rootThreadId'),
                    json_extract(payload_json, '$.lineage.relationshipToParent'),
                    json_extract(payload_json, '$.lineage.sideChat'),
                    json_extract(payload_json, '$.lineage.workflowStep')
             FROM orchestration_v2_projection_threads
             WHERE project_id = ?1 AND deleted_at IS NULL ORDER BY updated_at DESC",
        )?;
        let rows = statement.query_map(params![project_id], |row| {
            let id: String = row.get(0)?;
            let root: Option<String> = row.get(4)?;
            let relationship: Option<String> = row.get(5)?;
            let side_chat: Option<bool> = row.get(6)?;
            let workflow_step: Option<bool> = row.get(7)?;
            Ok(CatalogThread {
                root_thread_id: ThreadId::new(root.unwrap_or_else(|| id.clone())),
                id: ThreadId::new(id),
                title: row.get(1)?,
                updated_at: row.get(2)?,
                archived: row.get(3)?,
                is_child: relationship.as_deref() == Some("subagent")
                    || side_chat == Some(true)
                    || workflow_step == Some(true),
                session: None,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Every entity of the thread, as the wire shows it.
    pub fn thread(&self, id: &ThreadId) -> Result<ThreadProjection, LocalError> {
        let decode_error = |message: String| LocalError::Decode {
            thread: id.to_string(),
            message,
        };
        let payload: Option<String> = self
            .conn
            .query_row(
                "SELECT payload_json FROM orchestration_v2_projection_threads WHERE thread_id = ?1",
                params![id.as_str()],
                |row| row.get(0),
            )
            .optional()?;
        let payload = payload.ok_or_else(|| LocalError::NoSuchThread(id.to_string()))?;
        let thread: AppThread =
            serde_json::from_str(&payload).map_err(|e| decode_error(e.to_string()))?;
        let rows = |table: &str, order: &str| -> Result<Vec<Value>, LocalError> {
            // A transfer belongs to the thread that received it.
            let owner = if table.ends_with("context_transfers") {
                "target_thread_id"
            } else {
                "thread_id"
            };
            let mut statement = self.conn.prepare(&format!(
                "SELECT payload_json FROM {table} WHERE {owner} = ?1 ORDER BY {order}"
            ))?;
            let found = statement
                .query_map(params![id.as_str()], |row| row.get::<_, String>(0))?
                .map(|row| {
                    let text = row?;
                    serde_json::from_str::<Value>(&text).map_err(|e| decode_error(e.to_string()))
                })
                .collect::<Result<Vec<_>, _>>()?;
            Ok(found)
        };
        // The projection as one JSON document, so every entity decodes with the wire's own types.
        let mut document = serde_json::Map::new();
        document.insert(
            "thread".into(),
            serde_json::to_value(&thread).unwrap_or_default(),
        );
        for (key, table, order) in [
            ("runs", "orchestration_v2_projection_runs", "ordinal, rowid"),
            (
                "attempts",
                "orchestration_v2_projection_run_attempts",
                "rowid",
            ),
            ("nodes", "orchestration_v2_projection_nodes", "rowid"),
            (
                "subagents",
                "orchestration_v2_projection_subagents",
                "rowid",
            ),
            (
                "providerSessions",
                "orchestration_v2_projection_provider_sessions",
                "rowid",
            ),
            (
                "providerThreads",
                "orchestration_v2_projection_provider_threads",
                "rowid",
            ),
            (
                "providerTurns",
                "orchestration_v2_projection_provider_turns",
                "rowid",
            ),
            (
                "runtimeRequests",
                "orchestration_v2_projection_runtime_requests",
                "rowid",
            ),
            (
                "messages",
                "orchestration_v2_projection_messages",
                "created_at, rowid",
            ),
            ("plans", "orchestration_v2_projection_plans", "rowid"),
            (
                "turnItems",
                "orchestration_v2_projection_turn_items",
                "ordinal, rowid",
            ),
            (
                "checkpointScopes",
                "orchestration_v2_projection_checkpoint_scopes",
                "rowid",
            ),
            (
                "checkpoints",
                "orchestration_v2_projection_checkpoints",
                "rowid",
            ),
            (
                "contextHandoffs",
                "orchestration_v2_projection_context_handoffs",
                "rowid",
            ),
            (
                "contextTransfers",
                "orchestration_v2_projection_context_transfers",
                "rowid",
            ),
        ] {
            document.insert(key.into(), Value::Array(rows(table, order)?));
        }
        document.insert("visibleTurnItems".into(), Value::Array(Vec::new()));
        document.insert(
            "updatedAt".into(),
            serde_json::to_value(thread.updated_at).unwrap_or_default(),
        );
        decode(Value::Object(document)).map_err(decode_error)
    }
}

fn decode<T: DeserializeOwned>(value: Value) -> Result<T, String> {
    serde_json::from_value(value).map_err(|e| e.to_string())
}
