//! Typed tool inputs. Field names and optionality follow `definitions.json` (upstream's
//! `inputSchema`s, which the dispatcher validates before deserializing). `environmentId` is
//! routing, handled before a tool runs, so no input carries it.

use std::time::Duration;

use crate::caller::Modes;
use crate::error::McpFailure;
use kiln_protocol::ids::{NodeId, ProjectId, RunId, RuntimeRequestId, ThreadId};
use kiln_protocol::orchestration::{
    CompletionWake, ForkSourcePoint, InteractionMode, LinkedThread, ModelSelection, RuntimeMode,
    WorkspaceStrategy,
};
use kiln_protocol::serde_util::double_option;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CapabilitiesInput {
    pub search: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectListInput {
    pub cursor: Option<u64>,
    /// At most 100.
    pub limit: Option<u64>,
}

/// `t3_environment_link`. Here `environmentId` is the machine to link, not routing.
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentLinkInput {
    pub environment_id: Option<String>,
    pub url: Option<String>,
    pub hint: Option<String>,
    pub reason: Option<String>,
    pub requested_access: Option<kiln_protocol::peer::McpClientAccess>,
    pub client_request_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectReadInput {
    pub project_id: ProjectId,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectCloneInput {
    pub provider: Option<String>,
    pub repository: Option<String>,
    pub remote_url: Option<String>,
    pub destination_path: String,
    pub protocol: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadListInput {
    pub project_id: Option<ProjectId>,
    pub all_projects: Option<bool>,
    pub statuses: Option<Vec<String>>,
    pub title_contains: Option<String>,
    pub settled: Option<bool>,
    pub snoozed: Option<bool>,
    pub include_subagents: Option<bool>,
    pub cursor: Option<u64>,
    /// At most 100.
    pub limit: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ThreadView {
    Messages,
    Activity,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadReadInput {
    pub thread_id: ThreadId,
    pub item_id: Option<String>,
    pub text_offset: Option<u64>,
    pub view: Option<ThreadView>,
    /// `-1` reads from the start.
    pub after_position: Option<i64>,
    pub before_position: Option<u64>,
    /// At most 100.
    pub limit: Option<u64>,
    /// At most 50.
    pub run_limit: Option<u64>,
    /// At most 20000.
    pub max_chars_per_item: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadSearchInput {
    pub query: String,
    /// 1 to 50.
    pub limit: Option<u64>,
    pub project_id: Option<ProjectId>,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadLaunchInput {
    pub project_id: Option<ProjectId>,
    pub scratch: Option<bool>,
    pub title: String,
    pub generate_title: Option<bool>,
    pub model_selection: Option<ModelSelection>,
    pub runtime_mode: Option<RuntimeMode>,
    pub interaction_mode: Option<InteractionMode>,
    pub workspace_strategy: Option<WorkspaceStrategy>,
    pub message: Option<String>,
    pub attachments: Option<Vec<Value>>,
    /// JSON Schema for a result the first turn must return.
    pub output_schema: Option<Value>,
    pub client_request_id: Option<String>,
    /// Set by a peer for remote delegation.
    pub delegated_from: Option<LinkedThread>,
    pub workflow_run: Option<Value>,
    /// Kiln-only ([`crate::forward::KILN_ISOLATION_FIELD`]): `"worktree"` without a
    /// `workspaceStrategy` starts in a new worktree from the project's default branch.
    pub kiln_isolation: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SendMode {
    Auto,
    Queue,
    Steer,
    Restart,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadInterruptInput {
    pub thread_id: ThreadId,
    /// `None`: the newest running turn.
    pub run_id: Option<RunId>,
    /// At most 2000 characters.
    pub reason: Option<String>,
    /// Stop the thread as its Stop button does: interrupt, hold the queue, stop its delegates.
    pub stop: Option<bool>,
    pub client_request_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadSendInput {
    pub thread_id: ThreadId,
    pub message: String,
    pub mode: Option<SendMode>,
    pub fresh_context: Option<bool>,
    pub output_schema: Option<Value>,
    pub client_request_id: Option<String>,
}

/// Wait defaults and cap, so a result returns before MCP client timeouts expire.
pub const DEFAULT_WAIT_TIMEOUT: Duration = Duration::from_millis(30_000);
pub const MAX_WAIT_TIMEOUT: Duration = Duration::from_millis(45_000);

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ThreadWaitWire {
    pub thread_id: ThreadId,
    pub run_id: Option<RunId>,
    pub timeout_ms: Option<f64>,
    pub until_delegated_work_settled: Option<bool>,
    pub until_output: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadWaitInput {
    pub thread_id: ThreadId,
    /// `None`: the thread's latest run.
    pub run_id: Option<RunId>,
    /// Already clamped to `1 ms ..= 45 s` (default 30 s).
    pub timeout: Duration,
    pub until_delegated_work_settled: bool,
    pub until_output: bool,
}

impl From<ThreadWaitWire> for ThreadWaitInput {
    fn from(wire: ThreadWaitWire) -> Self {
        // `Math.min(MAX, Math.max(1, timeoutMs ?? DEFAULT))` (`OrchestratorMcpService.ts`).
        let ms = wire
            .timeout_ms
            .unwrap_or(DEFAULT_WAIT_TIMEOUT.as_millis() as f64)
            .clamp(1.0, MAX_WAIT_TIMEOUT.as_millis() as f64);
        ThreadWaitInput {
            thread_id: wire.thread_id,
            run_id: wire.run_id,
            timeout: Duration::from_millis(ms as u64),
            until_delegated_work_settled: wire.until_delegated_work_settled.unwrap_or(false),
            until_output: wire.until_output.unwrap_or(false),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum RefKind {
    All,
    Local,
    Remote,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorktreeListInput {
    /// `None`: the calling thread.
    pub thread_id: Option<ThreadId>,
    pub query: Option<String>,
    pub cursor: Option<u64>,
    /// 1 to 200.
    pub limit: Option<u64>,
    pub ref_kind: Option<RefKind>,
    pub include_matching_remote_refs: Option<bool>,
}

/// `target` of `delegate_task` and `create_threads`: where and on what the new agent runs.
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskTarget {
    pub provider_instance_id: Option<String>,
    pub driver_kind: Option<String>,
    pub model: Option<String>,
    /// `[{id, value}]` or `{id: value}`; `[]` or `{}` clears the inherited options.
    pub options: Option<Value>,
    pub environment_id: Option<String>,
    pub project_id: Option<ProjectId>,
}

impl TaskTarget {
    /// Normalize the MCP shorthand into the model-selection wire array.
    pub fn selection_options(&self) -> Option<Value> {
        self.options.as_ref().map(|options| match options {
            Value::Object(entries) => Value::Array(
                entries
                    .iter()
                    .map(|(id, value)| serde_json::json!({"id": id, "value": value}))
                    .collect(),
            ),
            _ => options.clone(),
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum TaskRole {
    Implementation,
    Research,
    Review,
    Design,
    Test,
    General,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Isolation {
    Shared,
    Worktree,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum DelegateMode {
    Async,
    Wait,
}

/// The prompt of `delegate_task` and `create_threads` entries (`OMcp` prompt limit).
pub const MAX_PROMPT_CHARS: usize = 120_000;

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DelegateTaskWire {
    pub task: String,
    pub target: Option<TaskTarget>,
    pub title: Option<String>,
    pub role: Option<TaskRole>,
    pub isolation: Option<Isolation>,
    pub mode: Option<DelegateMode>,
    pub timeout_ms: Option<f64>,
    pub client_request_id: Option<String>,
    pub runtime_mode: Option<String>,
    pub interaction_mode: Option<String>,
}

/// One `delegate_task`, validated and resolved.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DelegateTaskRequest {
    pub task: String,
    pub target: Option<TaskTarget>,
    pub title: Option<String>,
    pub role: Option<TaskRole>,
    pub isolation: Isolation,
    pub client_request_id: Option<String>,
    /// What the child runs at: requested or the caller's own, never broader than the caller's.
    pub modes: Modes,
    /// `always` for `async`; `settled_only` for `wait`, whose blocking call delivers the result.
    pub completion_wake: CompletionWake,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskStatusInput {
    pub task_id: NodeId,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskCancelInput {
    pub task_id: NodeId,
    /// At most 2000 characters.
    pub reason: Option<String>,
    pub client_request_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CreateThreadsWire {
    pub threads: Vec<ThreadSpecWire>,
    pub client_request_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ThreadSpecWire {
    pub prompt: Option<String>,
    pub title: Option<String>,
    pub target: Option<TaskTarget>,
    pub runtime_mode: Option<String>,
    pub interaction_mode: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadSpec {
    pub prompt: Option<String>,
    pub title: Option<String>,
    pub target: Option<TaskTarget>,
    /// Resolved against the caller's limits.
    pub modes: Modes,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateThreadsInput {
    /// 1 to 20.
    pub threads: Vec<ThreadSpec>,
    pub client_request_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorktreeHandoffInput {
    pub branch: String,
    pub base_ref: Option<String>,
    pub start_from_origin: Option<bool>,
    /// Default true.
    pub run_setup_script: Option<bool>,
    pub continuation_prompt: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum OrganizeAction {
    Pin,
    Unpin,
    Snooze,
    Unsnooze,
    Settle,
    Unsettle,
    Archive,
    Unarchive,
    MarkUnread,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadOrganizeInput {
    /// `None`: the calling thread.
    pub thread_id: Option<ThreadId>,
    pub action: OrganizeAction,
    /// Required by `snooze`.
    pub snoozed_until: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadConfigureInput {
    /// `None`: the calling thread.
    pub thread_id: Option<ThreadId>,
    /// `None`: read the thread's configuration.
    pub model_selection: Option<ModelSelection>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TransferAction {
    Fork,
    MergeBack,
    Status,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadTransferInput {
    pub action: TransferAction,
    /// `None`: the calling thread.
    pub thread_id: Option<ThreadId>,
    /// `None`: the latest stable run.
    pub source_point: Option<ForkSourcePoint>,
    /// Where `merge_back` goes.
    pub target_thread_id: Option<ThreadId>,
    pub title: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PendingRequestAction {
    List,
    Read,
    Respond,
}

/// `t3_pending_request` as sent; the tool layer turns it into [`PendingRequestInput`].
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingRequestWire {
    pub action: PendingRequestAction,
    pub thread_id: Option<ThreadId>,
    pub request_id: Option<RuntimeRequestId>,
    pub answers: Option<serde_json::Map<String, Value>>,
}

/// `t3_pending_request` once its required fields are checked. `thread_id` `None` is the
/// calling thread.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(
    tag = "action",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum PendingRequestInput {
    List {
        thread_id: Option<ThreadId>,
    },
    Read {
        thread_id: Option<ThreadId>,
        request_id: RuntimeRequestId,
    },
    Respond {
        thread_id: Option<ThreadId>,
        request_id: RuntimeRequestId,
        answers: serde_json::Map<String, Value>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum QueueAction {
    List,
    Read,
    Edit,
    Cancel,
    Reorder,
    PromoteToSteer,
}

impl QueueAction {
    pub fn writes(self) -> bool {
        !matches!(self, Self::List | Self::Read)
    }
}

/// `t3_queue` as sent; the tool layer turns it into [`QueueInput`].
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QueueWire {
    pub action: QueueAction,
    pub thread_id: Option<ThreadId>,
    pub queued_run_id: Option<RunId>,
    pub text: Option<String>,
    #[serde(default, with = "double_option")]
    pub before_run_id: Option<Option<RunId>>,
    pub target_run_id: Option<RunId>,
    pub cursor: Option<u64>,
    pub limit: Option<u64>,
}

/// `t3_queue` once its write fields are checked. A write has the fields its action needs;
/// `read`'s `queued_run_id` is checked after the thread is found.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QueueInput {
    pub action: QueueAction,
    /// `None` is the calling thread.
    pub thread_id: Option<ThreadId>,
    pub queued_run_id: Option<RunId>,
    pub text: Option<String>,
    /// `Some(None)` is the end of the queue.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub before_run_id: Option<Option<RunId>>,
    pub target_run_id: Option<RunId>,
    pub cursor: u64,
    /// From 1 to 100.
    pub limit: u64,
}

impl TryFrom<QueueWire> for QueueInput {
    type Error = McpFailure;

    fn try_from(wire: QueueWire) -> Result<Self, McpFailure> {
        let needs = match wire.action {
            QueueAction::List | QueueAction::Read => None,
            _ if wire.queued_run_id.is_none() => Some("queuedRunId"),
            QueueAction::Edit => wire.text.is_none().then_some("text"),
            QueueAction::Cancel => None,
            QueueAction::Reorder => wire.before_run_id.is_none().then_some("beforeRunId"),
            QueueAction::PromoteToSteer => wire.target_run_id.is_none().then_some("targetRunId"),
        };
        if let Some(name) = needs {
            return Err(McpFailure::needs(name));
        }
        Ok(Self {
            action: wire.action,
            thread_id: wire.thread_id,
            queued_run_id: wire.queued_run_id,
            text: wire.text,
            before_run_id: wire.before_run_id,
            target_run_id: wire.target_run_id,
            cursor: wire.cursor.unwrap_or(0),
            limit: wire.limit.unwrap_or(20).min(100),
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UpdateAction {
    Rename,
    RegenerateTitle,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadUpdateInput {
    /// `None`: the calling thread.
    pub thread_id: Option<ThreadId>,
    pub action: UpdateAction,
    /// Required by `rename`.
    pub title: Option<String>,
    pub client_request_id: Option<String>,
}

/// The pull request a tool names: a `url`, or a `repository` (and `host`) with a `number`.
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PullRequestTarget {
    pub url: Option<String>,
    pub repository: Option<String>,
    pub number: Option<u64>,
    /// Default: the thread's project's host.
    pub host: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum PullRequestStateFilter {
    Open,
    Closed,
    Merged,
}

/// The pull request tools of one thread (`link_pull_request` … `unwatch_pull_request`). The
/// thread is `thread_id`, else the calling one.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "tool", rename_all = "snake_case")]
pub enum PullRequestCall {
    Link {
        thread_id: Option<ThreadId>,
        target: PullRequestTarget,
    },
    LinkMany {
        thread_id: Option<ThreadId>,
        urls: Vec<String>,
    },
    Unlink {
        thread_id: Option<ThreadId>,
        target: PullRequestTarget,
    },
    /// Unlinks every link whose last known state is in `states`.
    UnlinkByState {
        thread_id: Option<ThreadId>,
        states: Vec<PullRequestStateFilter>,
    },
    List {
        thread_id: Option<ThreadId>,
        /// Empty: no filter.
        states: Vec<PullRequestStateFilter>,
        cursor: Option<String>,
    },
    /// `until` is how long the watch holds its thread (`checks`, else `merged`).
    Watch {
        thread_id: Option<ThreadId>,
        target: PullRequestTarget,
        until: Option<PullRequestWatchUntil>,
    },
    Unwatch {
        thread_id: Option<ThreadId>,
        target: PullRequestTarget,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum PullRequestWatchUntil {
    Checks,
    Merged,
}

/// The arguments the pull request tools share, as sent.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PullRequestArguments {
    pub thread_id: Option<ThreadId>,
    #[serde(flatten)]
    pub target: PullRequestTarget,
    pub until: Option<PullRequestWatchUntil>,
    pub urls: Option<Vec<String>>,
    pub states: Option<Vec<PullRequestStateFilter>>,
    pub cursor: Option<String>,
}

/// The issue a tool names: its `url`, or its `key` in a project's tracker.
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IssueTarget {
    pub url: Option<String>,
    pub key: Option<String>,
    /// Defaults to the calling thread's project.
    pub project_id: Option<ProjectId>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum IssueListFilter {
    All,
    #[default]
    Open,
    Closed,
}

/// The issue tools (`list_issues` … `list_thread_issues`).
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "tool", rename_all = "snake_case")]
pub enum IssueCall {
    List {
        project_id: Option<ProjectId>,
        state: IssueListFilter,
        query: Option<String>,
        limit: Option<u64>,
        cursors: Option<std::collections::BTreeMap<String, String>>,
    },
    Read {
        target: IssueTarget,
    },
    Create {
        project_id: Option<ProjectId>,
        scope: Option<String>,
        title: String,
        body: Option<String>,
        labels: Vec<String>,
        assignees: Vec<String>,
    },
    Comment {
        target: IssueTarget,
        body: String,
    },
    SetState {
        target: IssueTarget,
        state: String,
    },
    /// `thread_id`: the calling thread when absent.
    Link {
        thread_id: Option<ThreadId>,
        target: IssueTarget,
    },
    Unlink {
        thread_id: Option<ThreadId>,
        target: IssueTarget,
    },
    ListThread {
        thread_id: Option<ThreadId>,
    },
}

/// The arguments the issue tools share, as sent.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IssueArguments {
    #[serde(flatten)]
    pub target: IssueTarget,
    pub thread_id: Option<ThreadId>,
    pub state: Option<String>,
    pub query: Option<String>,
    pub limit: Option<u64>,
    pub cursors: Option<std::collections::BTreeMap<String, String>>,
    pub scope: Option<String>,
    pub title: Option<String>,
    pub body: Option<String>,
    pub labels: Option<Vec<String>>,
    pub assignees: Option<Vec<String>>,
}

/// `t3_background_wait`.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BackgroundWaitInput {
    /// 1 to 20 trimmed ids.
    pub task_ids: Vec<String>,
    /// `false` stops waiting; absent means `true`.
    pub waiting: Option<bool>,
}

/// `send_to_user`.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
pub struct SendToUserInput {
    /// Markdown, at most 4000 characters.
    pub message: String,
}

/// `request_secret` (`OrchestratorMcpRequestSecretInput`).
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RequestSecretInput {
    pub label: String,
    pub reason: String,
    pub url: Option<String>,
    pub placeholder: Option<String>,
    pub delivery: Option<SecretDelivery>,
    pub fields: Option<Vec<SecretField>>,
    /// A secret the user already pasted in the thread: saved to a file, no card.
    pub value: Option<String>,
    pub timeout_ms: Option<u64>,
    pub client_request_id: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum SecretDelivery {
    SecretRef,
    File,
}

/// One input of a multi-value secret card.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SecretField {
    pub name: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placeholder: Option<String>,
    /// `false` shows what the user types (an email).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret: Option<bool>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn wait(timeout_ms: Option<f64>) -> Duration {
        ThreadWaitInput::from(ThreadWaitWire {
            thread_id: "t".into(),
            run_id: None,
            timeout_ms,
            until_delegated_work_settled: None,
            until_output: None,
        })
        .timeout
    }

    #[test]
    fn wait_timeout_defaults_to_30s_and_clamps_to_1ms_and_45s() {
        assert_eq!(wait(None), Duration::from_secs(30));
        assert_eq!(wait(Some(5_000.0)), Duration::from_secs(5));
        assert_eq!(wait(Some(600_000.0)), Duration::from_secs(45));
        assert_eq!(wait(Some(0.0)), Duration::from_millis(1));
        assert_eq!(wait(Some(-5.0)), Duration::from_millis(1));
    }

    #[test]
    fn launch_input_reuses_protocol_types() {
        let input: ThreadLaunchInput = serde_json::from_value(json!({
            "title": "t",
            "modelSelection": {"provider": "claudeAgent", "model": "claude-sonnet-5-5"},
            "workspaceStrategy": {"type": "worktree", "baseRef": "origin/main", "startFromOrigin": true},
            "runtimeMode": "auto",
            "delegatedFrom": {"environmentId": "e", "threadId": "t", "title": "p"}
        }))
        .unwrap();
        assert_eq!(
            input.model_selection.unwrap().instance_id.as_str(),
            "claudeAgent"
        );
        assert!(matches!(
            input.workspace_strategy,
            Some(WorkspaceStrategy::Worktree {
                start_from_origin: Some(true),
                ..
            })
        ));
        assert_eq!(input.runtime_mode, Some(RuntimeMode::Auto));
        assert_eq!(input.delegated_from.unwrap().title, "p");
    }
}
