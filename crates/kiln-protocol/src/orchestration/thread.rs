//! `OrchestrationV2AppThread` and its parts.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::common::{
    Actor, CreationSource, InteractionMode, LinkOrigin, LinkedThread, ModelSelection, RuntimeMode,
    ThreadHistoryOrigin, WorkflowOrigin,
};
use super::issue::ThreadIssueLink;
use super::pull_request::{LinkedPullRequest, PullRequestLink};
use crate::ids::{
    CommandId, NodeId, ProjectId, ProviderInstanceId, ProviderThreadId, ProviderTurnId, RunId,
    ThreadId,
};
use crate::serde_util::{double_option, lenient_tags};
use crate::time::Timestamp;

/// A thread as the orchestrator stores it. Every `thread.*` mutation event carries the whole
/// updated thread.
///
/// Integration-specific fields this build does not interpret (pull requests, issues, guest
/// share, rollback outcomes, open stats) are kept as raw JSON.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppThread {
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
    pub lineage: ThreadLineage,
    pub forked_from: Option<ThreadForkedFrom>,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
    pub archived_at: Option<Timestamp>,
    // `settledOverride`, `settledAt` and `lastVisitedAt` are absent on older records and read
    // as null.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "double_option"
    )]
    pub settled_override: Option<Option<SettledOverride>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "double_option"
    )]
    pub settled_at: Option<Option<Timestamp>>,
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
    pub last_snooze_wake_at: Option<Option<Timestamp>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "double_option"
    )]
    pub limit_recovery: Option<Option<LimitRecovery>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "double_option"
    )]
    pub guest_share: Option<Option<Value>>,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title_renamed: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rollback_request_id: Option<CommandId>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "double_option"
    )]
    pub rollback_failure: Option<Option<Value>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "double_option"
    )]
    pub rollback_unrestored: Option<Option<Value>>,
    pub deleted_at: Option<Timestamp>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadLineage {
    pub parent_thread_id: Option<ThreadId>,
    pub relationship_to_parent: Option<ThreadRelationship>,
    pub root_thread_id: ThreadId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub side_chat: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow_step: Option<bool>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThreadRelationship {
    Fork,
    Subagent,
}

/// Where a forked thread or turn item came from.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum ThreadForkedFrom {
    Run {
        thread_id: ThreadId,
        run_id: RunId,
    },
    Node {
        node_id: NodeId,
    },
    ProviderThread {
        provider_thread_id: ProviderThreadId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider_turn_id: Option<ProviderTurnId>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SettledOverride {
    Settled,
    Active,
}

/// `OrchestrationV2LimitRecovery`: what happens to a thread stopped by a usage limit once the
/// limit resets. It names the limited run and the reset it waits for; a newer failure or reset
/// leaves it stale.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LimitRecovery {
    pub run_id: RunId,
    /// `IsoDateTime`, compared as text with the failure's `resetAt` as T3 does.
    pub reset_at: String,
    /// Send "Continue where you left off." once the reset passes.
    pub auto_resume: bool,
    /// The thread is snoozed until the reset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snooze: Option<bool>,
    /// The command that last set it; a resume names it, so a later choice voids an earlier one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<CommandId>,
}

/// `OrchestrationV2LimitRecoveryUpdate`: a change to [`LimitRecovery`]; an absent flag keeps
/// what the same limit already had.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LimitRecoveryUpdate {
    pub run_id: RunId,
    pub reset_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_resume: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snooze: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TitleRegeneration {
    pub request_id: CommandId,
    pub started_at: Timestamp,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TitleRegenerationStatus {
    Renamed,
    Unchanged,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TitleRegenerationOutcome {
    pub status: TitleRegenerationStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LastTitleRegeneration {
    #[serde(flatten)]
    pub outcome: TitleRegenerationOutcome,
    pub request_id: CommandId,
    pub completed_at: Timestamp,
}

/// The payload of `thread.visit-recorded`: read state only.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadVisit {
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
}
