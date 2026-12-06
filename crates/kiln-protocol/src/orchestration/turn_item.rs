//! `OrchestrationV2TurnItem`: the timeline rows clients render.
//!
//! The union is discriminated on `type`. A `type` this build does not know decodes to
//! [`TurnItem::Unknown`] with its JSON kept whole, so it re-encodes unchanged; a known `type`
//! must decode in full (`ForwardCompatibleUnion`).

use std::sync::Arc;

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Map, Value};

use super::common::{
    Actor, ApprovalDecision, ChatAttachment, CreationSource, IdleCompaction, LinkedThread,
    ModelSelection, ProviderFailure, ProviderRef, ProviderRequestKind, ProviderRetry,
};
use super::records::{CheckpointFileSummary, CheckpointFileTotals, HandoffStrategy, ItemStatus};
use super::records::{PlanStep, SubagentOrigin};
use super::thread::ThreadForkedFrom;
use crate::ids::{
    CheckpointId, CheckpointScopeId, ContextHandoffId, EnvironmentId, MessageId, NodeId, PlanId,
    ProviderDriverKind, ProviderInstanceId, ProviderThreadId, ProviderTurnId, RunId,
    RuntimeRequestId, ScheduledTaskId, ThreadId, TurnItemId,
};
use crate::time::Timestamp;

#[derive(Clone, Debug, PartialEq)]
pub enum TurnItem {
    Known(Arc<KnownTurnItem>),
    /// A `type` from a newer server, kept as sent. Clients skip it.
    Unknown(Arc<Map<String, Value>>),
}

impl TurnItem {
    pub fn known(&self) -> Option<&KnownTurnItem> {
        match self {
            Self::Known(item) => Some(item),
            Self::Unknown(_) => None,
        }
    }
}

impl From<KnownTurnItem> for TurnItem {
    fn from(item: KnownTurnItem) -> Self {
        Self::Known(Arc::new(item))
    }
}

impl Serialize for TurnItem {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Known(item) => item.serialize(serializer),
            Self::Unknown(raw) => raw.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for TurnItem {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = Map::<String, Value>::deserialize(deserializer)?;
        let known = raw
            .get("type")
            .and_then(Value::as_str)
            .is_some_and(|kind| KNOWN_TYPES.contains(&kind));
        if !known {
            return Ok(Self::Unknown(Arc::new(raw)));
        }
        serde_json::from_value(Value::Object(raw))
            .map(|item| Self::Known(Arc::new(item)))
            .map_err(serde::de::Error::custom)
    }
}

/// The fields every turn item has, plus its `type`-specific body.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KnownTurnItem {
    /// Wire-only cursor for collapsed work (`acceptDeferredWork`), kept as sent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deferred_work: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_non_execution_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_surface: Option<String>,
    /// `ToolActivityIcon`, kept as sent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_icon: Option<Value>,
    /// `ToolActivitySource`, kept as sent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_source: Option<Value>,
    pub id: TurnItemId,
    pub thread_id: ThreadId,
    pub run_id: Option<RunId>,
    pub node_id: Option<NodeId>,
    pub provider_thread_id: Option<ProviderThreadId>,
    pub provider_turn_id: Option<ProviderTurnId>,
    pub native_item_ref: Option<ProviderRef>,
    pub parent_item_id: Option<TurnItemId>,
    pub ordinal: u64,
    pub status: ItemStatus,
    pub title: Option<String>,
    pub started_at: Option<Timestamp>,
    pub completed_at: Option<Timestamp>,
    pub updated_at: Timestamp,
    #[serde(flatten)]
    pub body: TurnItemBody,
}

/// Declares [`TurnItemBody`] and the list of known `type`s from one table, so a new variant
/// cannot be mistaken for an unknown type.
macro_rules! turn_item_bodies {
    ($( $variant:ident($payload:ty) = $tag:literal, )*) => {
        #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
        #[serde(tag = "type")]
        #[allow(clippy::large_enum_variant)] // wire DTO; boxing would complicate every match
        pub enum TurnItemBody {
            $( #[serde(rename = $tag)] $variant($payload), )*
        }

        const KNOWN_TYPES: &[&str] = &[$( $tag ),*];
    };
}

turn_item_bodies! {
    Notification(super::records::Notification) = "notification",
    UserMessage(UserMessageItem) = "user_message",
    AssistantMessage(AssistantMessageItem) = "assistant_message",
    Reasoning(ReasoningItem) = "reasoning",
    ProposedPlan(ProposedPlanItem) = "proposed_plan",
    TodoList(TodoListItem) = "todo_list",
    UserInputRequest(UserInputRequestItem) = "user_input_request",
    FileChange(FileChangeItem) = "file_change",
    CommandExecution(CommandExecutionItem) = "command_execution",
    FileSearch(FileSearchItem) = "file_search",
    WebSearch(WebSearchItem) = "web_search",
    ApprovalRequest(ApprovalRequestItem) = "approval_request",
    Checkpoint(CheckpointItem) = "checkpoint",
    RunInterruptRequest(RunInterruptRequestItem) = "run_interrupt_request",
    RunInterruptResult(RunInterruptResultItem) = "run_interrupt_result",
    SystemNotice(SystemNoticeItem) = "system_notice",
    Error(ErrorItem) = "error",
    Compaction(CompactionItem) = "compaction",
    Handoff(HandoffItem) = "handoff",
    Fork(ForkItem) = "fork",
    ThreadCreated(ThreadCreatedItem) = "thread_created",
    SecretRequest(SecretRequestItem) = "secret_request",
    LinkRequest(LinkRequestItem) = "link_request",
    FeedbackRequest(FeedbackRequestItem) = "feedback_request",
    Subagent(SubagentItem) = "subagent",
    DynamicTool(DynamicToolItem) = "dynamic_tool",
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InputIntent {
    TurnStart,
    QueuedTurn,
    Steer,
    PromotedQueuedToSteer,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserMessageItem {
    pub created_by: Actor,
    pub creation_source: CreationSource,
    pub message_id: MessageId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scheduled_task_id: Option<ScheduledTaskId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender_thread_id: Option<ThreadId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub linked_sender: Option<LinkedThread>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_compaction: Option<IdleCompaction>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow_script: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fresh_context: Option<bool>,
    pub input_intent: InputIntent,
    pub text: String,
    /// Deduped-body marker; always `true` when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_omitted: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<Value>,
    pub attachments: Vec<ChatAttachment>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_switch: Option<ModelSwitch>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ModelSwitch {
    pub from: ModelSelection,
    pub to: ModelSelection,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantPhase {
    Commentary,
    PartialAnswer,
    FinalAnswer,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AssistantMessageItem {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<AssistantPhase>,
    /// `"async"`: the provider sent this mid-turn, apart from the turn's answer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery: Option<String>,
    pub message_id: MessageId,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_omitted: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attachments: Option<Vec<ChatAttachment>>,
    pub streaming: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ReasoningItem {
    pub text: String,
    pub streaming: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProposedPlanItem {
    pub plan_id: PlanId,
    pub markdown: String,
    pub streaming: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TodoListItem {
    pub plan_id: PlanId,
    pub steps: Vec<PlanStep>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub explanation: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserInputRequestItem {
    pub request_id: RuntimeRequestId,
    pub questions: Vec<UserInputQuestion>,
    /// `UserInputAttachmentAnswerPayload`, kept as sent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub question_answer: Option<Value>,
    /// `"message"`: the answer is sent as a new message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_mode: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserInputQuestion {
    pub id: String,
    pub header: String,
    pub question: String,
    pub options: Vec<UserInputOption>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub multi_select: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow_custom_answer: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initial_answer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub required: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UserInputOption {
    pub label: String,
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileChangeItem {
    pub file_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub additions: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deletions: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff_str: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old_str: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_str: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changes: Option<Vec<FileChangeDetail>>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileChangeDetail {
    pub operation: String,
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CommandExecutionItem {
    pub input: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
    /// Set on the wire when output was withheld; fetch it with `getTurnItem`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_omitted: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_indicates_failure: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub monitor: Option<bool>,
    /// `"always"`: the provider wakes the agent when this finishes after its turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completion_wake: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FileSearchItem {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pattern: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub results: Option<Vec<FileSearchResult>>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileSearchResult {
    pub file_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub column: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WebSearchItem {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub patterns: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub results: Option<Vec<WebSearchResult>>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WebSearchResult {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snippet: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApprovalRequestItem {
    pub request_id: RuntimeRequestId,
    pub request_kind: ProviderRequestKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Why a full-access thread still asked: `ask_rule` or `provider_check`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub full_access_override: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_name: Option<String>,
    /// `ProviderApprovalPushHooks`, kept as sent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub push_hooks: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub options: Option<Vec<ApprovalOption>>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ApprovalOption {
    pub decision: ApprovalDecision,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CheckpointItem {
    pub checkpoint_id: CheckpointId,
    pub scope_id: CheckpointScopeId,
    pub files: Vec<CheckpointFileSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub files_total: Option<CheckpointFileTotals>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub files_omitted: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunInterruptRequestItem {
    pub message: String,
    /// Set when the provider did not confirm the stop in time; clients then offer Force stop.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unresponsive_at: Option<Timestamp>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RunInterruptResultItem {
    pub message: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoticeLevel {
    Info,
    Warning,
    Error,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SystemNoticeItem {
    pub message: String,
    /// Absent on notices that predate levels; those are warnings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub level: Option<NoticeLevel>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp_sign_in: Option<McpSignIn>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct McpSignIn {
    pub server: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ErrorItem {
    pub failure: ProviderFailure,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry: Option<ProviderRetry>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompactionItem {
    pub driver: Option<ProviderDriverKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before_token_count: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_token_count: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HandoffItem {
    pub context_handoff_id: ContextHandoffId,
    pub from_provider_thread_ids: Vec<ProviderThreadId>,
    pub to_provider_thread_id: ProviderThreadId,
    pub from_provider_instance_ids: Vec<ProviderInstanceId>,
    pub to_provider_instance_id: ProviderInstanceId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_model_selections: Option<Vec<ModelSelection>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_model: Option<String>,
    pub strategy: HandoffStrategy,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
}

/// A fork marker. Its `providerThreadId` shadows the base field of the same name, so a fork item
/// carries the base value there; this struct has no field of its own for it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ForkItem {
    pub source: ThreadForkedFrom,
    pub target_thread_id: ThreadId,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadCreatedItem {
    pub target_thread_id: ThreadId,
    pub target_run_id: Option<RunId>,
    pub target_provider_instance_id: ProviderInstanceId,
    pub target_model: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SecretRequestStatus {
    Pending,
    Saved,
    Declined,
    Cancelled,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SecretRequestItem {
    pub label: String,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placeholder: Option<String>,
    /// `"file"`: the value goes to an owner-only file the agent's commands can read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fields: Option<Vec<SecretRequestField>>,
    pub secret_status: SecretRequestStatus,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SecretRequestField {
    pub name: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placeholder: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret: Option<bool>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LinkRequestStatus {
    Pending,
    Linked,
    Declined,
    Cancelled,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LinkRequestItem {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment_id: Option<EnvironmentId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested_access: Option<String>,
    pub link_status: LinkRequestStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub linked_environment_id: Option<EnvironmentId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub linked_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub linked_access: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<String>,
}

/// A report for the T3 team awaiting the user's approval. The preview and trace are kept as sent.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FeedbackRequestItem {
    pub preview: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation_trace: Option<Value>,
    pub feedback_status: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubagentItem {
    pub subagent_id: NodeId,
    pub origin: SubagentOrigin,
    pub driver: ProviderDriverKind,
    pub provider_instance_id: ProviderInstanceId,
    pub child_thread_id: Option<ThreadId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_child: Option<Value>,
    pub prompt: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress: Option<String>,
    pub result: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_omitted: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_omitted: Option<bool>,
}

/// An MCP or other dynamic tool call. `input` and `output` are arbitrary JSON.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DynamicToolItem {
    pub tool_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub viewed_image_path: Option<String>,
    pub input: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_omitted: Option<bool>,
}
