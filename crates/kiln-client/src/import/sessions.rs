//! The Claude Code and Codex CLI sessions on this computer as an import source (IMP2; see
//! `docs/reference/import.md`, "CLI sessions").
//!
//! The environment this reads from is the app's own server, which scans the config folders
//! (`import.scanSessions`) and turns a session into a thread (`import.readSession`). A session
//! shows as a thread of a project that stands for its folder, so the plan and the engine work as
//! for the other sources.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use kiln_protocol::ids::{ProjectId, ThreadId};
use kiln_protocol::import::{
    CatalogProject, CatalogThread, ImportCatalog, ImportNote, ReadSessionResult,
    ScanSessionsResult, SessionFacts, SessionStatus, SourceKind,
};
use kiln_protocol::orchestration::{ChatAttachment, ThreadProjection};
use serde_json::{Value, json};

use super::{ImportError, ImportSource};
use crate::environment::EnvironmentClient;

/// The catalog's `sourceId`: receipts of these imports are `import:cli-sessions:<thread>`.
pub const SOURCE_ID: &str = "cli-sessions";

pub struct SessionsSource {
    env: Arc<EnvironmentClient>,
    include_older: bool,
    notes: Mutex<Vec<ImportNote>>,
}

impl SessionsSource {
    pub fn new(env: Arc<EnvironmentClient>, include_older: bool) -> Self {
        Self {
            env,
            include_older,
            notes: Mutex::new(Vec::new()),
        }
    }
}

/// A short stable id for the project that stands for a folder.
fn folder_project_id(root: &str) -> ProjectId {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in root.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    ProjectId::new(format!("cli-folder-{hash:016x}"))
}

fn folder_title(root: &str) -> String {
    std::path::Path::new(root)
        .file_name()
        .map_or_else(|| root.to_owned(), |n| n.to_string_lossy().into_owned())
}

/// The sessions grouped by project folder, the folder with the newest session first.
pub fn catalog_from_scan(scan: &ScanSessionsResult) -> ImportCatalog {
    let mut by_root: BTreeMap<&str, Vec<&kiln_protocol::import::SessionEntry>> = BTreeMap::new();
    for session in &scan.sessions {
        by_root
            .entry(session.project_root.as_str())
            .or_default()
            .push(session);
    }
    let mut projects: Vec<(String, CatalogProject)> = by_root
        .into_iter()
        .map(|(root, mut sessions)| {
            sessions.sort_by(|a, b| b.last_activity.cmp(&a.last_activity));
            let newest = sessions[0].last_activity.clone();
            let threads = sessions
                .into_iter()
                .map(|s| {
                    let id = ThreadId::new(format!(
                        "import:{}:{}",
                        s.provider_instance_id, s.session_id
                    ));
                    CatalogThread {
                        id: id.clone(),
                        title: s.title.clone(),
                        archived: false,
                        updated_at: s.last_activity.clone(),
                        root_thread_id: id,
                        is_child: false,
                        session: Some(SessionFacts {
                            provider: s.provider.clone(),
                            folder: s.folder.clone(),
                            worktree_path: s.worktree_path.clone(),
                            started_by_app: s.started_by_app,
                            status: s.status,
                        }),
                    }
                })
                .collect();
            (
                newest,
                CatalogProject {
                    id: folder_project_id(root),
                    title: folder_title(root),
                    workspace_root: root.to_owned(),
                    repository_identity: None,
                    threads,
                },
            )
        })
        .collect();
    projects.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.title.cmp(&b.1.title)));
    ImportCatalog {
        kind: SourceKind::Sessions,
        label: "Claude Code and Codex sessions".into(),
        source_id: SOURCE_ID.into(),
        projects: projects.into_iter().map(|(_, p)| p).collect(),
        same_machine: true,
    }
}

/// Whether a session can be ticked: a new one, or one whose thread has not run and has changed.
pub fn is_tickable(status: SessionStatus) -> bool {
    matches!(status, SessionStatus::New | SessionStatus::Changed)
}

fn source_error(error: impl std::fmt::Display) -> ImportError {
    ImportError::Source(error.to_string())
}

#[async_trait]
impl ImportSource for SessionsSource {
    async fn catalog(&self) -> Result<ImportCatalog, ImportError> {
        let answer = self
            .env
            .call(
                "import.scanSessions",
                json!({"includeOlder": self.include_older}),
            )
            .await
            .map_err(source_error)?;
        let scan: ScanSessionsResult = serde_json::from_value(answer).map_err(source_error)?;
        Ok(catalog_from_scan(&scan))
    }

    async fn thread(&self, id: &ThreadId) -> Result<ThreadProjection, ImportError> {
        let (instance, session) = id
            .as_str()
            .strip_prefix("import:")
            .and_then(|rest| rest.split_once(':'))
            .ok_or_else(|| source_error(format!("{id} is not a CLI session")))?;
        let answer = self
            .env
            .call(
                "import.readSession",
                json!({"providerInstanceId": instance, "sessionId": session}),
            )
            .await
            .map_err(source_error)?;
        let read: ReadSessionResult = serde_json::from_value(answer).map_err(source_error)?;
        *self.notes.lock().unwrap() = read.notes;
        Ok(read.projection)
    }

    fn drain_notes(&self) -> Vec<ImportNote> {
        std::mem::take(&mut *self.notes.lock().unwrap())
    }

    async fn attachment(&self, _: &ChatAttachment) -> Result<Option<Vec<u8>>, ImportError> {
        Ok(None)
    }

    async fn server_settings(&self) -> Option<Value> {
        None
    }

    async fn client_settings(&self) -> Option<Value> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scan() -> ScanSessionsResult {
        serde_json::from_value(json!({"sessions": [
            {"provider": "claudeAgent", "providerInstanceId": "claudeAgent", "sessionId": "a",
             "title": "Older", "folder": "/work/app/crates/x", "projectRoot": "/work/app",
             "lastActivity": "2026-12-01T09:00:00.000Z", "startedByApp": false, "status": "new"},
            {"provider": "codex", "providerInstanceId": "codex", "sessionId": "b",
             "title": "Newer", "folder": "/work/app", "projectRoot": "/work/app",
             "lastActivity": "2026-12-02T09:00:00.000Z", "startedByApp": true, "status": "imported"},
            {"provider": "claudeAgent", "providerInstanceId": "claudeAgent", "sessionId": "c",
             "title": "Elsewhere", "folder": "/notes", "projectRoot": "/notes",
             "worktreePath": "/wt/n", "lastActivity": "2026-12-03T09:00:00.000Z",
             "startedByApp": false, "status": "changed"},
        ], "truncated": false}))
        .unwrap()
    }

    #[test]
    fn sessions_are_grouped_by_project_folder_newest_folder_first() {
        let catalog = catalog_from_scan(&scan());
        assert_eq!(catalog.kind, SourceKind::Sessions);
        assert_eq!(catalog.source_id, "cli-sessions");
        let roots: Vec<_> = catalog
            .projects
            .iter()
            .map(|p| p.workspace_root.as_str())
            .collect();
        assert_eq!(roots, ["/notes", "/work/app"]);
        let app = &catalog.projects[1];
        assert_eq!(app.title, "app");
        let titles: Vec<_> = app.threads.iter().map(|t| t.title.as_str()).collect();
        assert_eq!(titles, ["Newer", "Older"]);
        assert_eq!(app.threads[0].id.as_str(), "import:codex:b");
        let facts = app.threads[0].session.as_ref().unwrap();
        assert!(facts.started_by_app);
        assert_eq!(facts.status, SessionStatus::Imported);
        assert_eq!(
            catalog.projects[0].threads[0]
                .session
                .as_ref()
                .unwrap()
                .worktree_path
                .as_deref(),
            Some("/wt/n")
        );
        // The same folder gives the same project id on the next scan.
        assert_eq!(app.id, catalog_from_scan(&scan()).projects[1].id);
    }

    #[test]
    fn only_new_and_changed_sessions_can_be_ticked() {
        assert!(is_tickable(SessionStatus::New));
        assert!(is_tickable(SessionStatus::Changed));
        assert!(!is_tickable(SessionStatus::Imported));
    }
}
