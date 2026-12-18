//! `OrchestrationV2Command`: what clients send to `orchestration.dispatchCommand`.
//!
//! Every command has a client-generated `commandId`, the idempotency key. Integration commands
//! this build does not interpret (pull requests and issues) keep their fields
//! as raw JSON. A `type` that is not a public command fails to decode, as upstream rejects it.
//! The server-only `OrchestrationV2InternalCommand`s are not modelled here.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::common::{
    Actor, ApprovalDecision, ChatAttachment, CompletionWake, CreationSource,
    DelegatedCompletionRef, IdleCompaction, InteractionMode, LinkOrigin, LinkedThread,
    ModelSelection, ProviderFailure, RuntimeMode, SourcePlanRef, WorkflowOrigin, WorkspaceStrategy,
};
use super::issue::IssueLinkSource;
use super::pull_request::{
    LinkSource, LinkedPullRequest, PullRequestSnapshot, PullRequestStack, PullRequestWatch,
    WatchUntil,
};
use super::records::Notification;
use crate::ids::{
    CheckpointId, CheckpointScopeId, CommandId, GuestMessageId, MessageId, NodeId, ProjectId,
    ProviderSessionId, RunId, RuntimeRequestId, ScheduledTaskId, ThreadId,
};
use crate::serde_util::double_option;
use crate::time::Timestamp;

macro_rules! commands {
    ($( $(#[$meta:meta])* $variant:ident = $tag:literal $body:tt ),* $(,)?) => {
        // Commands are decoded, dispatched and dropped; their size does not matter.
        #[allow(clippy::large_enum_variant)]
        #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
        #[serde(tag = "type", rename_all_fields = "camelCase")]
        pub enum Command {
            $( $(#[$meta])* #[serde(rename = $tag)] $variant $body, )*
        }

        impl Command {
            /// The wire `type`, as receipts and dispatch errors name it.
            pub fn command_type(&self) -> &'static str {
                match self {
                    $( Self::$variant { .. } => $tag, )*
                }
            }
        }
    };
}

commands! {
    ThreadStop = "thread.stop" {
        command_id: CommandId,
        thread_id: ThreadId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        /// False when the caller stops the thread's delegated tasks itself.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stop_delegated_tasks: Option<bool>,
    },
    ThreadCreate = "thread.create" {
        created_by: Actor,
        creation_source: CreationSource,
        command_id: CommandId,
        thread_id: ThreadId,
        project_id: ProjectId,
        title: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title_renamed: Option<bool>,
        model_selection: ModelSelection,
        runtime_mode: RuntimeMode,
        interaction_mode: InteractionMode,
        branch: Option<String>,
        worktree_path: Option<String>,
        /// Server-only.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        link_origin: Option<LinkOrigin>,
        /// Server-only.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        delegated_from: Option<LinkedThread>,
        /// Server-only.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        workflow_run: Option<WorkflowOrigin>,
        /// Server-only, kept as sent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        imported_native_thread: Option<Value>,
        /// Server-only: the first run, committed with the thread. Kept as sent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        initial_message: Option<Value>,
    },
    ThreadArchive = "thread.archive" { command_id: CommandId, thread_id: ThreadId },
    ThreadGuestShareClose = "thread.guest-share.close" { command_id: CommandId, thread_id: ThreadId },
    ThreadGuestMessageDismiss = "thread.guest-message.dismiss" {
        command_id: CommandId,
        thread_id: ThreadId,
        guest_message_id: GuestMessageId,
    },
    ThreadUnarchive = "thread.unarchive" { command_id: CommandId, thread_id: ThreadId },
    ThreadDelete = "thread.delete" {
        command_id: CommandId,
        thread_id: ThreadId,
        /// Delete only a thread with no runs and no messages; otherwise succeed unchanged.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        only_if_unused: Option<bool>,
    },
    ThreadSettle = "thread.settle" {
        command_id: CommandId,
        thread_id: ThreadId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected_latest_run_id: Option<RunId>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        settled_at: Option<Timestamp>,
    },
    ThreadAutoSettle = "thread.auto-settle" {
        command_id: CommandId,
        thread_id: ThreadId,
        snapshot_at: Timestamp,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        settled_at: Option<Timestamp>,
    },
    ThreadUnsettle = "thread.unsettle" {
        command_id: CommandId,
        thread_id: ThreadId,
        /// Always `"user"`.
        reason: String,
        #[serde(default, skip_serializing_if = "Option::is_none", with = "double_option")]
        restore_unsettled_at: Option<Option<String>>,
    },
    ThreadSnooze = "thread.snooze" {
        command_id: CommandId,
        thread_id: ThreadId,
        snoozed_until: String,
    },
    ThreadUnsnooze = "thread.unsnooze" {
        command_id: CommandId,
        thread_id: ThreadId,
        /// Always `"user"`.
        reason: String,
    },
    ThreadAutoSettleSet = "thread.auto-settle.set" {
        command_id: CommandId,
        thread_id: ThreadId,
        enabled: bool,
    },
    ThreadPin = "thread.pin" {
        command_id: CommandId,
        thread_id: ThreadId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        order_key: Option<String>,
    },
    ThreadUnpin = "thread.unpin" { command_id: CommandId, thread_id: ThreadId },
    ThreadTagSet = "thread.tag.set" {
        command_id: CommandId,
        thread_id: ThreadId,
        tag: String,
        tagged: bool,
    },
    ThreadPinReorder = "thread.pin.reorder" {
        command_id: CommandId,
        thread_id: ThreadId,
        order_key: String,
    },
    ThreadActiveReorder = "thread.active.reorder" {
        command_id: CommandId,
        thread_id: ThreadId,
        order_key: String,
    },
    ThreadVisit = "thread.visit" {
        command_id: CommandId,
        thread_id: ThreadId,
        visited_at: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        opened: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        search_query: Option<String>,
    },
    /// Moves a thread to a project rooted at the folder it already works in.
    ThreadProjectAdoptFolder = "thread.project.adopt-folder" {
        command_id: CommandId,
        thread_id: ThreadId,
        project_id: ProjectId,
    },
    ThreadMarkUnread = "thread.mark-unread" { command_id: CommandId, thread_id: ThreadId },
    ThreadMetadataUpdate = "thread.metadata.update" {
        command_id: CommandId,
        thread_id: ThreadId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        regenerate_title: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none", with = "double_option")]
        branch: Option<Option<String>>,
        #[serde(default, skip_serializing_if = "Option::is_none", with = "double_option")]
        worktree_path: Option<Option<String>>,
        #[serde(default, skip_serializing_if = "Option::is_none", with = "double_option")]
        expected_worktree_path: Option<Option<String>>,
        #[serde(default, skip_serializing_if = "Option::is_none", with = "double_option")]
        expected_branch: Option<Option<String>>,
        /// A message queued in the same commit.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        continuation: Option<Continuation>,
        /// Reject unless no message or run has landed on the thread.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected_empty: Option<bool>,
        /// Set (or with `null` clear) the thread's usage-limit recovery.
        #[serde(default, skip_serializing_if = "Option::is_none", with = "double_option")]
        limit_recovery: Option<Option<super::thread::LimitRecoveryUpdate>>,
        /// Link (object) or unlink (null) a pull request, kept as sent.
        #[serde(default, skip_serializing_if = "Option::is_none", with = "double_option")]
        linked_pull_request: Option<Option<LinkedPullRequest>>,
    },
    ThreadPullRequestLink = "thread.pull-request.link" {
        command_id: CommandId,
        thread_id: ThreadId,
        host: String,
        repository: String,
        number: u64,
        url: String,
        source: LinkSource,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        repository_web_url: Option<String>,
    },
    ThreadPullRequestUnlink = "thread.pull-request.unlink" {
        command_id: CommandId,
        thread_id: ThreadId,
        host: String,
        repository: String,
        number: u64,
    },
    ThreadPullRequestLinkSync = "thread.pull-request-link.sync" {
        command_id: CommandId,
        thread_id: ThreadId,
        host: String,
        repository: String,
        number: u64,
        snapshot: PullRequestSnapshot,
        stack: Option<PullRequestStack>,
    },
    ThreadIssueLink = "thread.issue.link" {
        command_id: CommandId,
        thread_id: ThreadId,
        tracker: String,
        host: String,
        scope: String,
        key: String,
        project_id: ProjectId,
        url: String,
        display_key: String,
        title: String,
        source: IssueLinkSource,
    },
    ThreadIssueUnlink = "thread.issue.unlink" {
        command_id: CommandId,
        thread_id: ThreadId,
        tracker: String,
        host: String,
        scope: String,
        key: String,
    },
    ThreadPullRequestWatch = "thread.pull-request.watch" {
        command_id: CommandId,
        thread_id: ThreadId,
        host: String,
        repository: String,
        number: u64,
        watching: bool,
        /// With `watching`, how long the watch holds its thread; absent keeps the current one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        until: Option<WatchUntil>,
        /// Whether CI was pending with no failure yet when the watch started.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        checks_pending: Option<bool>,
        /// With `watching`, the start time of the link's last ended watch (null: none) when the
        /// caller looked. A stopped link whose last ended watch differs was stopped since, and
        /// stays stopped.
        #[serde(default, skip_serializing_if = "Option::is_none", with = "double_option")]
        expected_ended_watch: Option<Option<String>>,
        /// Links the pull request first when the thread has no visible link to it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        link: Option<WatchLinkRequest>,
    },
    /// Server-only (`OrchestrationV2ServerCommand`): the watch reactor records what it read of a
    /// watched pull request, ends a watch (`watch: null`), and wakes the agent with `wake`.
    /// Applied only while the same watch (`startedAt`) is on, so a stop or restart that lands
    /// during the host read wins.
    ThreadPullRequestWatchSync = "thread.pull-request-watch.sync" {
        command_id: CommandId,
        thread_id: ThreadId,
        host: String,
        repository: String,
        number: u64,
        started_at: String,
        watch: Option<PullRequestWatch>,
        /// The watch's `checksPending` when this read started.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        checks_pending_before: Option<bool>,
        /// With `watch: null`, the state the ended watch keeps instead of its last saved one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ended_watch: Option<PullRequestWatch>,
        /// More watches of this thread recorded together, which `wake` also reports on.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        others: Option<Vec<PullRequestWatchSyncEntry>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        wake: Option<PullRequestWatchWake>,
    },
    ThreadPullRequestSync = "thread.pull-request.sync" {
        command_id: CommandId,
        thread_id: ThreadId,
        project_id: ProjectId,
        snapshot_sequence: u64,
        expected: PullRequestSyncExpected,
        branch_pull_request: Option<LinkedPullRequest>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        linked_pull_request: Option<LinkedPullRequest>,
    },
    ThreadTitleRegenerationComplete = "thread.title.regeneration.complete" {
        command_id: CommandId,
        thread_id: ThreadId,
        request_id: CommandId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        outcome: Option<super::thread::TitleRegenerationOutcome>,
    },
    ThreadRuntimeModeSet = "thread.runtime-mode.set" {
        command_id: CommandId,
        thread_id: ThreadId,
        runtime_mode: RuntimeMode,
    },
    ThreadInteractionModeSet = "thread.interaction-mode.set" {
        command_id: CommandId,
        thread_id: ThreadId,
        interaction_mode: InteractionMode,
    },
    ThreadModelSelectionSet = "thread.model-selection.set" {
        command_id: CommandId,
        thread_id: ThreadId,
        model_selection: ModelSelection,
    },
    ProviderSessionDetach = "provider-session.detach" {
        command_id: CommandId,
        thread_id: ThreadId,
        provider_session_id: ProviderSessionId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    MessageDispatch = "message.dispatch" (Box<MessageDispatch>),
    PreparedRunRelease = "prepared-run.release" {
        command_id: CommandId,
        thread_id: ThreadId,
        run_id: RunId,
    },
    /// Server-only (`OrchestrationV2InternalCommand`): the card `request_secret` shows, opened
    /// or closed. Clients cannot send it: a card is marked saved only once its value is stored.
    SecretRequestRecord = "secret_request.record" {
        command_id: CommandId,
        thread_id: ThreadId,
        run_id: RunId,
        node_id: NodeId,
        turn_item_id: crate::ids::TurnItemId,
        label: String,
        reason: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        url: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        placeholder: Option<String>,
        /// `"file"`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        delivery: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        fields: Option<Vec<super::turn_item::SecretRequestField>>,
        secret_status: super::turn_item::SecretRequestStatus,
    },
    /// Server-only (`OrchestrationV2InternalCommand`): the card `t3_environment_link` shows,
    /// opened or answered. Clients cannot send it: a card is marked linked only once the link is
    /// made. `wake` tells the agent how the card ended, in the same commit that closes it.
    LinkRequestRecord = "link_request.record" {
        command_id: CommandId,
        thread_id: ThreadId,
        run_id: RunId,
        node_id: NodeId,
        turn_item_id: crate::ids::TurnItemId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        url: Option<String>,
        reason: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        environment_id: Option<crate::ids::EnvironmentId>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        hint: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        requested_access: Option<String>,
        link_status: super::turn_item::LinkRequestStatus,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        linked_environment_id: Option<crate::ids::EnvironmentId>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        linked_label: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        linked_access: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        failure: Option<String>,
        /// Cards still being answered when this one linked; never stored on a card.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        answering_turn_item_ids: Option<Vec<crate::ids::TurnItemId>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        wake: Option<LinkRequestWake>,
    },
    NotificationDeliveryAccept = "notification.delivery.accept" {
        command_id: CommandId,
        thread_id: ThreadId,
        message_id: MessageId,
    },
    PreparedRunProgress = "prepared-run.progress" {
        command_id: CommandId,
        thread_id: ThreadId,
        run_id: RunId,
        phase: PreparationPhase,
    },
    PreparedRunFail = "prepared-run.fail" {
        command_id: CommandId,
        thread_id: ThreadId,
        run_id: RunId,
        failure: ProviderFailure,
    },
    PreparedRunRetry = "prepared-run.retry" {
        command_id: CommandId,
        thread_id: ThreadId,
        run_id: RunId,
    },
    SubagentStop = "subagent.stop" {
        command_id: CommandId,
        thread_id: ThreadId,
        run_id: RunId,
        subagent_id: NodeId,
    },
    RunInterrupt = "run.interrupt" {
        command_id: CommandId,
        thread_id: ThreadId,
        run_id: RunId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        hold_queue: Option<bool>,
    },
    QueuedMessagePromoteToSteer = "queued-message.promote-to-steer" {
        command_id: CommandId,
        thread_id: ThreadId,
        queued_run_id: RunId,
        target_run_id: RunId,
    },
    QueueResume = "queue.resume" { command_id: CommandId, thread_id: ThreadId },
    QueuedRunStart = "queued-run.start" {
        command_id: CommandId,
        thread_id: ThreadId,
        run_id: RunId,
    },
    QueuedRunReorder = "queued-run.reorder" {
        command_id: CommandId,
        thread_id: ThreadId,
        run_id: RunId,
        before_run_id: Option<RunId>,
    },
    QueuedRunCancel = "queued-run.cancel" {
        command_id: CommandId,
        thread_id: ThreadId,
        run_id: RunId,
    },
    QueuedRunEdit = "queued-run.edit" {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model_selection: Option<ModelSelection>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        context: Option<Value>,
        command_id: CommandId,
        thread_id: ThreadId,
        run_id: RunId,
        text: String,
        /// Replaces all attachments; absent keeps them.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        attachments: Option<Vec<ChatAttachment>>,
    },
    RuntimeRequestRespond = "runtime-request.respond" {
        command_id: CommandId,
        thread_id: ThreadId,
        request_id: RuntimeRequestId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        decision: Option<ApprovalDecision>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        feedback: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        answers: Option<Map<String, Value>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        attachments_by_question_id: Option<Map<String, Value>>,
    },
    ThreadUserInputDismiss = "thread.user-input.dismiss" {
        command_id: CommandId,
        thread_id: ThreadId,
        request_id: RuntimeRequestId,
    },
    CheckpointRollback = "checkpoint.rollback" {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        restore_files: Option<bool>,
        command_id: CommandId,
        thread_id: ThreadId,
        scope_id: CheckpointScopeId,
        checkpoint_id: CheckpointId,
    },
    ThreadFork = "thread.fork" {
        created_by: Actor,
        creation_source: CreationSource,
        command_id: CommandId,
        source_thread_id: ThreadId,
        target_thread_id: ThreadId,
        source_point: ForkSourcePoint,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        side_chat: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        created_at: Option<Timestamp>,
    },
    ThreadMergeBack = "thread.merge_back" {
        created_by: Actor,
        creation_source: CreationSource,
        command_id: CommandId,
        source_thread_id: ThreadId,
        target_thread_id: ThreadId,
        source_point: ForkSourcePoint,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        created_at: Option<Timestamp>,
    },
    DelegatedTaskRequest = "delegated_task.request" {
        created_by: Actor,
        creation_source: CreationSource,
        command_id: CommandId,
        parent_thread_id: ThreadId,
        parent_run_id: RunId,
        parent_node_id: NodeId,
        task: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        model_selection: ModelSelection,
        runtime_mode: RuntimeMode,
        interaction_mode: InteractionMode,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        workspace_strategy: Option<WorkspaceStrategy>,
        /// Defaults to `settled_only`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        completion_wake: Option<CompletionWake>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        created_at: Option<Timestamp>,
    },
    DelegatedTaskWakePolicy = "delegated_task.wake-policy" {
        command_id: CommandId,
        parent_thread_id: ThreadId,
        task_id: NodeId,
        completion_wake: CompletionWake,
    },
    DelegatedTaskCompletionDeliveryAcknowledge = "delegated_task.completion-delivery.acknowledge" {
        command_id: CommandId,
        parent_thread_id: ThreadId,
        task_id: NodeId,
        observed_by_run_id: Option<RunId>,
    },
    DelegatedTaskCompletionDeliveryDispose = "delegated_task.completion-delivery.dispose" {
        command_id: CommandId,
        parent_thread_id: ThreadId,
        task_id: NodeId,
    },
    ThreadCreatedRecord = "thread.created.record" {
        command_id: CommandId,
        parent_thread_id: ThreadId,
        parent_run_id: RunId,
        parent_node_id: NodeId,
        target_thread_id: ThreadId,
        target_run_id: Option<RunId>,
    },
    ProviderSwitch = "provider.switch" {
        command_id: CommandId,
        thread_id: ThreadId,
        model_selection: ModelSelection,
    },
}

/// The payload of `message.dispatch`: a user (or agent) message and how to deliver it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MessageDispatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notification: Option<Notification>,
    /// Sends this pending guest message; the server uses the guest's text, not `text`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guest_message_id: Option<GuestMessageId>,
    pub created_by: Actor,
    pub creation_source: CreationSource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scheduled_task_id: Option<ScheduledTaskId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender_thread_id: Option<ThreadId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub linked_sender: Option<LinkedThread>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_compaction: Option<IdleCompaction>,
    /// Start a new provider session without the thread's earlier context. Never steers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fresh_context: Option<bool>,
    /// A JSON Schema the run's result must match. Never steers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_schema: Option<Map<String, Value>>,
    pub command_id: CommandId,
    pub thread_id: ThreadId,
    pub message_id: MessageId,
    pub text: String,
    /// `OrchestrationMessageContext`, kept as sent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<Value>,
    pub attachments: Vec<ChatAttachment>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title_seed: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_selection: Option<ModelSelection>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_plan_ref: Option<SourcePlanRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restart_continuation_of_run_id: Option<RunId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage_limit_continuation_of_run_id: Option<RunId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manual_continuation_of_run_id: Option<RunId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub steer_follow_up_of_run_id: Option<RunId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub steer_follow_up_after_run_ordinal: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage_limit_recovery_request_id: Option<CommandId>,
    /// When set, the server picks the dispatch mode itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_intent: Option<DeliveryIntent>,
    /// Always `true` when present: the sender asked for a separate turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub explicit_queue: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delegated_completion: Option<DelegatedCompletionRef>,
    pub dispatch_mode: DispatchMode,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum DispatchMode {
    /// Create the run as `preparing` while its workspace is set up.
    DeferStart {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        workspace_strategy: Option<WorkspaceStrategy>,
    },
    SteerActive {
        target_run_id: RunId,
    },
    RestartActive {
        target_run_id: RunId,
    },
    QueueAfterActive,
    /// Start now if nothing is active, otherwise queue.
    StartImmediately,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DeliveryIntent {
    Auto,
    Steer,
    Restart,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Continuation {
    pub message_id: MessageId,
    pub text: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PreparationPhase {
    Worktree,
    Setup,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum ForkSourcePoint {
    LatestStable,
    Run { run_id: RunId },
    Checkpoint { checkpoint_id: CheckpointId },
}

/// `thread.pull-request.watch`'s `link`: how to link the pull request when it is not yet.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WatchLinkRequest {
    pub url: String,
    pub source: LinkSource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repository_web_url: Option<String>,
}

/// What a `thread.pull-request.sync` read when it looked; the sync is refused if any of it
/// changed since.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PullRequestSyncExpected {
    pub workspace_root: String,
    pub branch: Option<String>,
    pub worktree_path: Option<String>,
    pub linked_pull_request: Option<LinkedPullRequest>,
    pub branch_pull_request: Option<LinkedPullRequest>,
}

/// One more watch a `thread.pull-request-watch.sync` records.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PullRequestWatchSyncEntry {
    pub host: String,
    pub repository: String,
    pub number: u64,
    pub started_at: String,
    pub watch: Option<PullRequestWatch>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checks_pending_before: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_watch: Option<PullRequestWatch>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub includes_remarks: Option<bool>,
}

/// One pull request's part of a wake, which stands alone once the others are outdated.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PullRequestWakeSection {
    pub text: String,
    pub outcome: super::records::NotificationOutcome,
    pub summary: String,
}

/// `thread.pull-request-watch.sync`'s `wake`: the message that wakes the agent.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PullRequestWatchWake {
    pub message_id: MessageId,
    pub text: String,
    pub notification: Notification,
    /// Comments stay worth reading after a push, so the wake outlives a newer head.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub includes_remarks: Option<bool>,
    /// With `others`, each pull request's own part, in the same order.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sections: Option<Vec<PullRequestWakeSection>>,
}

/// `link_request.record`'s `wake`: the notification that tells the agent how its card ended.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LinkRequestWake {
    pub message_id: MessageId,
    pub text: String,
    pub notification: Notification,
}
