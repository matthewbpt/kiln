//! `orchestration.subscribeShell`: the sidebar's thread and project summaries.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::common::{
    Actor, CreationSource, InteractionMode, LinkOrigin, LinkedThread, ModelSelection,
    ProviderFailureClass, RuntimeMode, ThreadHistoryOrigin, WorkflowOrigin,
};
use super::issue::ThreadIssueLink;
use super::provider::{PendingBackgroundTask, ProviderGoal};
use super::pull_request::{LinkedPullRequest, PullRequestLink};
use super::records::{MessageRole, RuntimeRequestKind};
use super::run::RunStatus;
use super::thread::{SettledOverride, ThreadForkedFrom, ThreadLineage, TitleRegeneration};
use crate::ids::{
    MessageId, ProjectId, ProviderInstanceId, ProviderThreadId, RunId, RuntimeRequestId, ThreadId,
};
use crate::serde_util::{double_option, lenient_tags};
use crate::time::Timestamp;

/// A thread as the sidebar shows it, derived from its projection.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadShell {
    pub created_by: Actor,
    pub creation_source: CreationSource,
    pub id: ThreadId,
    pub project_id: ProjectId,
    pub title: String,
    pub provider_instance_id: ProviderInstanceId,
    pub model_selection: ModelSelection,
    pub runtime_mode: RuntimeMode,
    pub interaction_mode: InteractionMode,
    pub branch: Option<String>,
    pub worktree_path: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "double_option"
    )]
    pub linked_pull_request: Option<Option<LinkedPullRequest>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pull_requests: Option<Vec<PullRequestLink>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "double_option"
    )]
    pub branch_pull_request: Option<Option<LinkedPullRequest>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issues: Option<Vec<ThreadIssueLink>>,
    pub lineage: ThreadLineage,
    pub forked_from: Option<ThreadForkedFrom>,
    pub active_provider_thread_id: Option<ProviderThreadId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history_origin: Option<ThreadHistoryOrigin>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link_origin: Option<LinkOrigin>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "double_option"
    )]
    // `Schema.optional` upstream, but MCP-launched threads store `null` here at runtime
    // (`isDelegatedAppThread`), so null is kept apart from absent.
    pub delegated_from: Option<Option<LinkedThread>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow_run: Option<WorkflowOrigin>,
    pub latest_run_id: Option<RunId>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "double_option"
    )]
    pub latest_run_requested_at: Option<Option<Timestamp>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "double_option"
    )]
    pub latest_run_started_at: Option<Option<Timestamp>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "double_option"
    )]
    pub latest_run_completed_at: Option<Option<Timestamp>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_run_stop_requested: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_run_background_wake: Option<bool>,
    pub active_run_id: Option<RunId>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "double_option"
    )]
    pub activity_run_started_at: Option<Option<Timestamp>>,
    /// `preparing`, `starting`, `running` or `waiting`.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "double_option"
    )]
    pub activity_run_status: Option<Option<RunStatus>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked_on_thread_wait: Option<bool>,
    pub status: ShellThreadStatus,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "double_option"
    )]
    pub last_error: Option<Option<String>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "double_option"
    )]
    pub last_error_class: Option<Option<ProviderFailureClass>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "double_option"
    )]
    pub last_error_code: Option<Option<String>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "double_option"
    )]
    pub usage_limit_reset_at: Option<Option<String>>,
    pub pending_runtime_request: Option<PendingRuntimeRequestSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_guest_message_count: Option<u64>,
    pub latest_visible_message: Option<LatestVisibleMessage>,
    pub latest_user_message_at: Option<Timestamp>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "double_option"
    )]
    pub latest_user_authored_message_at: Option<Option<Timestamp>>,
    pub has_actionable_proposed_plan: bool,
    /// Absent from older servers; read as empty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_background_tasks: Option<Vec<PendingBackgroundTask>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub running_subagent_count: Option<u64>,
    /// Absent from older servers; read as empty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_instance_history: Option<Vec<ProviderInstanceId>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "double_option"
    )]
    pub goal: Option<Option<ProviderGoal>>,
    pub item_count: u64,
    pub visible_item_count: u64,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
    pub archived_at: Option<Timestamp>,
    pub settled_override: Option<SettledOverride>,
    pub settled_at: Option<Timestamp>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "double_option"
    )]
    pub unsettled_at: Option<Option<Timestamp>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "double_option"
    )]
    pub snoozed_until: Option<Option<Timestamp>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "double_option"
    )]
    pub snoozed_at: Option<Option<Timestamp>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "double_option"
    )]
    pub limit_recovery: Option<Option<super::thread::LimitRecovery>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "double_option"
    )]
    pub pinned_at: Option<Option<Timestamp>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "double_option"
    )]
    pub auto_settle_disabled_at: Option<Option<Timestamp>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "double_option"
    )]
    pub pin_order_key: Option<Option<String>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "double_option"
    )]
    pub active_order_key: Option<Option<String>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "lenient_tags::deserialize"
    )]
    pub tags: Option<Vec<String>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "double_option"
    )]
    pub last_visited_at: Option<Option<Timestamp>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "double_option"
    )]
    pub opens: Option<Option<Value>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "double_option"
    )]
    pub title_regeneration: Option<Option<TitleRegeneration>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "double_option"
    )]
    pub last_title_regeneration: Option<Option<Value>>,
    pub deleted_at: Option<Timestamp>,
}

/// `"idle"` when the thread has no run, otherwise its latest run's status.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShellThreadStatus {
    Idle,
    Preparing,
    Queued,
    Starting,
    Running,
    Waiting,
    Completed,
    Interrupted,
    Failed,
    Cancelled,
    RolledBack,
}

/// The thread's oldest pending request.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingRuntimeRequestSummary {
    pub id: RuntimeRequestId,
    pub kind: RuntimeRequestKind,
    pub created_at: Timestamp,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocking: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_only: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LatestVisibleMessage {
    pub id: MessageId,
    pub role: MessageRole,
    pub text: String,
    pub updated_at: Timestamp,
}

/// `OrchestrationProjectShell` (`orchestrationProject.ts`). Its dates are plain ISO strings.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectShell {
    pub id: ProjectId,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub has_custom_title: Option<bool>,
    pub workspace_root: String,
    /// `RepositoryIdentity`, kept as sent.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "double_option"
    )]
    pub repository_identity: Option<Option<Value>>,
    pub default_model_selection: Option<ModelSelection>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "double_option"
    )]
    pub default_thread_env_mode: Option<Option<ThreadEnvMode>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_pull: Option<bool>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "double_option"
    )]
    pub favicon_path: Option<Option<String>>,
    /// `ReceivedProjectIcon`, kept as sent.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "double_option"
    )]
    pub project_icon: Option<Option<Value>>,
    pub scripts: Vec<ProjectScript>,
    /// Absent from older servers: a single-folder project.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tracked_folders: Option<Vec<TrackedFolder>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "double_option"
    )]
    pub pinned_at: Option<Option<String>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "double_option"
    )]
    pub archived_at: Option<Option<String>>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThreadEnvMode {
    Local,
    Worktree,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectScript {
    pub id: String,
    pub name: String,
    pub command: String,
    pub icon: ProjectScriptIcon,
    pub run_on_worktree_create: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_on_settle: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_on_settle: Option<bool>,
    #[serde(rename = "async", default, skip_serializing_if = "Option::is_none")]
    pub run_async: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_open_preview: Option<bool>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProjectScriptIcon {
    Play,
    Test,
    Lint,
    Configure,
    Build,
    Debug,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TrackedFolder {
    pub path: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub discovered: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShellSnapshot {
    pub schema_version: u64,
    pub snapshot_sequence: u64,
    pub threads: Vec<ThreadShell>,
    pub archived_threads: Vec<ThreadShell>,
    pub projects: Vec<ProjectShell>,
    /// `OrchestrationV2OlderSettledThreads` (`omitOlderSettled`), kept as sent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub older_settled: Option<Value>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ShellLocation {
    Active,
    Archive,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all_fields = "camelCase")]
pub enum ShellStreamItem {
    #[serde(rename = "synchronized")]
    Synchronized,
    /// A resume the server cannot replay, for a client that asked for `httpSnapshotFallback`.
    #[serde(rename = "snapshot-required")]
    SnapshotRequired,
    #[serde(rename = "snapshot")]
    Snapshot {
        snapshot: Box<ShellSnapshot>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        resolved_repository_identity_roots: Option<Vec<String>>,
    },
    #[serde(rename = "project.updated")]
    ProjectUpdated {
        sequence: u64,
        project: Box<ProjectShell>,
    },
    #[serde(rename = "project.removed")]
    ProjectRemoved {
        sequence: u64,
        project_id: ProjectId,
    },
    #[serde(rename = "thread.updated")]
    ThreadUpdated {
        sequence: u64,
        location: ShellLocation,
        thread: Box<ThreadShell>,
    },
    #[serde(rename = "thread.removed")]
    ThreadRemoved {
        sequence: u64,
        location: ShellLocation,
        thread_id: ThreadId,
    },
}

/// Input of `orchestration.subscribeShell`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubscribeShellInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_sequence: Option<u64>,
    /// Always `true` when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http_snapshot_fallback: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub known_project_identities: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_completion_marker: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub omit_idle_subagents: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub omit_older_settled: Option<bool>,
}
