//! Importing another T3 installation's projects, threads and settings (ticket IMP1, spec:
//! `fa800c2:docs/reference/import.md`).
//!
//! These types are ours, not T3's: T3 has no import feature. The catalog types describe what a
//! source (a local install's files, or a remote environment over its RPCs) offers; the `import.*`
//! RPC types are what the wizard sends to *our* server to write one thread. Nothing here is sent
//! to a real T3 server.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::ids::{ProjectId, ThreadId};
use crate::orchestration::{ChatAttachment, ThreadProjection};

/// Where a catalog came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceKind {
    /// A T3 data folder on this computer (`~/.t3/userdata`, or a folder the user picked).
    Local,
    /// Another environment, reached over its RPCs after pairing.
    Remote,
    /// The Claude Code and Codex CLI sessions on this computer (IMP2).
    Sessions,
}

/// What a source offers, before anything is chosen.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportCatalog {
    pub kind: SourceKind,
    /// A name for the source in the wizard (the folder, or the environment's label).
    pub label: String,
    /// Identifies the source in receipt ids, so importing twice from it is idempotent: the source
    /// environment's id (`environment-id` for a local install).
    pub source_id: String,
    pub projects: Vec<CatalogProject>,
    /// `true` when this catalog's files read as another computer's (see the spec): a local
    /// folder is assumed to be this computer's unless the user says otherwise.
    #[serde(default)]
    pub same_machine: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CatalogProject {
    pub id: ProjectId,
    pub title: String,
    pub workspace_root: String,
    /// `RepositoryIdentity` as the source reported it (`{canonicalKey, ...}`), for matching.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repository_identity: Option<Value>,
    pub threads: Vec<CatalogThread>,
}

impl CatalogProject {
    /// The repository's canonical key, when the source knew it.
    pub fn repository_key(&self) -> Option<&str> {
        self.repository_identity
            .as_ref()?
            .get("canonicalKey")?
            .as_str()
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CatalogThread {
    pub id: ThreadId,
    pub title: String,
    pub archived: bool,
    pub updated_at: String,
    /// The thread this one belongs to; its own id for a top-level thread.
    pub root_thread_id: ThreadId,
    /// A delegated task, fork or side chat: imported with its root thread, not listed on its own.
    pub is_child: bool,
    /// What a CLI session adds to the listing (IMP2).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<SessionFacts>,
}

/// A CLI session as the wizard lists it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionFacts {
    /// `claudeAgent` or `codex`.
    pub provider: String,
    pub folder: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_path: Option<String>,
    pub started_by_app: bool,
    pub status: SessionStatus,
}

/// What to do with a thread this server already has.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OnExisting {
    #[default]
    Skip,
    /// Replace the thread's content with the source's.
    Update,
}

/// `from` rewritten to `to` wherever a path starts with it (whole path segments only).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PathRemap {
    pub from: String,
    pub to: String,
}

/// `import.applyThread` (scope `orchestration:operate`): write one source thread.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApplyThreadInput {
    /// The catalog's `sourceId`.
    pub source_id: String,
    pub projection: ThreadProjection,
    /// The project here the thread belongs to (the source's project id when it was created as
    /// itself, or an existing project it was mapped to).
    pub target_project_id: ProjectId,
    #[serde(default)]
    pub path_map: Vec<PathRemap>,
    /// `true` when provider sessions, worktrees and checkpoints of the source exist on this
    /// computer too (a local install, not another machine).
    #[serde(default)]
    pub same_machine: bool,
    #[serde(default)]
    pub on_existing: OnExisting,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApplyOutcome {
    Imported,
    Updated,
    Skipped,
}

/// A thing the import changed or could not carry over, for the result report.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoteKind {
    /// The worktree is not on this computer; the thread uses its project's folder.
    WorktreeDropped,
    /// Checkpoints are git refs of the source's repository; reverting is unavailable.
    CheckpointsDropped,
    /// The provider's own session does not exist here; the next turn starts a fresh one that is
    /// given the earlier transcript.
    NativeSessionDropped,
    /// A turn that was running or queued at the source did not finish.
    RunsInterrupted,
    /// A long CLI session kept its first request and its latest messages (IMP2).
    HistoryTruncated,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportNote {
    pub kind: NoteKind,
    pub detail: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApplyThreadResult {
    pub thread_id: ThreadId,
    pub outcome: ApplyOutcome,
    #[serde(default)]
    pub notes: Vec<ImportNote>,
}

/// `import.putAttachment` (scope `orchestration:operate`): a message attachment's bytes, stored
/// where this server looks for the attachment the message names.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PutAttachmentInput {
    pub attachment: ChatAttachment,
    pub data_base64: String,
}

/// One line of the settings report.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SettingLine {
    /// The source's key (or a group of keys).
    pub key: String,
    /// What happened to it, or why it did not map.
    pub note: String,
}

/// What importing settings did, or would do (a dry run is the same report).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SettingsReport {
    pub applied: Vec<SettingLine>,
    /// Settings with no equivalent here, or that are never imported (secrets).
    pub skipped: Vec<SettingLine>,
}

impl SettingsReport {
    pub fn applied(&mut self, key: impl Into<String>, note: impl Into<String>) {
        self.applied.push(SettingLine {
            key: key.into(),
            note: note.into(),
        });
    }

    pub fn skipped(&mut self, key: impl Into<String>, note: impl Into<String>) {
        self.skipped.push(SettingLine {
            key: key.into(),
            note: note.into(),
        });
    }
}

// ---------------------------------------------------------------------------------------------
// Claude Code and Codex CLI sessions (IMP2, spec: ticket IMP2 in fa800c2:docs/DONE.md).

/// `import.scanSessions` (scope `orchestration:operate`): the CLI sessions on this computer.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScanSessionsInput {
    /// Lift the 30-day limit.
    #[serde(default)]
    pub include_older: bool,
}

/// Where a session stands against this server's threads.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionStatus {
    /// Not imported yet.
    New,
    /// A thread here owns it and it has not changed since (or the thread has run here).
    Imported,
    /// A thread here owns it, has no runs, and the transcript has grown.
    Changed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionEntry {
    /// `claudeAgent` or `codex`.
    pub provider: String,
    pub provider_instance_id: String,
    pub session_id: String,
    pub title: String,
    /// Where the session ran.
    pub folder: String,
    /// The project folder it belongs to: an existing project, else the repository's main
    /// checkout, else the folder itself.
    pub project_root: String,
    /// The linked worktree the session ran in, and its branch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// RFC 3339.
    pub last_activity: String,
    /// Kiln, T3 Code or another SDK app started it, not the user at a terminal.
    pub started_by_app: bool,
    pub status: SessionStatus,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScanSessionsResult {
    pub sessions: Vec<SessionEntry>,
    /// A source held more files than were read.
    #[serde(default)]
    pub truncated: bool,
}

/// `import.readSession` (scope `orchestration:operate`): one scanned session as a thread.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReadSessionInput {
    pub provider_instance_id: String,
    pub session_id: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReadSessionResult {
    pub projection: ThreadProjection,
    #[serde(default)]
    pub notes: Vec<ImportNote>,
}
