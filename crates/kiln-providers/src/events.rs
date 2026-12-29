//! Provider runtime events: what an adapter session reports on its event stream.
//!
//! These mirror `ProviderAdapterV2Event` (`packages/provider-core/src/server/ProviderAdapter.ts`)
//! at the field level, minus the orchestrator-owned parts (app thread/run/node ids, ordinals,
//! timestamps). Each event is a full snapshot of the thing it names, so the orchestrator can map
//! it onto `OrchestrationV2TurnItem` / `RuntimeRequest` / `ProviderTurn` by adding its own ids.
//! Item ids are derived deterministically from native ids so replays are stable.

use serde::Serialize;
use serde_json::{Map, Value};

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "type")]
pub enum ProviderEvent {
    /// `provider_session.updated`.
    #[serde(rename = "provider_session.updated")]
    SessionUpdated { session: ProviderSessionState },
    /// `provider_turn.updated`.
    #[serde(rename = "provider_turn.updated")]
    TurnUpdated { turn: ProviderTurn },
    /// The final per-turn token counts, distinct from the current context size.
    #[serde(rename = "turn_token_usage.updated")]
    TurnTokenUsageUpdated {
        provider_turn_id: String,
        usage: Value,
    },
    /// `turn_item.updated`: a full snapshot of one item; streaming items re-send it per delta.
    #[serde(rename = "turn_item.updated", rename_all = "camelCase")]
    TurnItemUpdated { turn_item: TurnItem },
    /// `runtime_request.updated`: an approval or question opened, answered or withdrawn.
    #[serde(rename = "runtime_request.updated", rename_all = "camelCase")]
    RuntimeRequestUpdated { runtime_request: RuntimeRequest },
    /// `steer.updated`.
    #[serde(rename = "steer.updated", rename_all = "camelCase")]
    SteerUpdated {
        provider_turn_id: String,
        message_id: String,
        status: SteerStatus,
    },
    /// `turn.terminal`: exactly one per started turn.
    #[serde(rename = "turn.terminal")]
    TurnTerminal(TurnTerminal),
    /// The provider's account allowance changed (Codex `account/rateLimits/updated`). Not tied
    /// to a turn; consumers merge the windows into the instance's usage snapshot by `id`.
    #[serde(rename = "usage_limits.updated")]
    UsageLimitsUpdated { windows: Vec<UsageWindow> },
    /// The reset of the usage limit a finished turn failed on became known afterwards (T3 re-emits
    /// the limited failure item with `resetAt`). `reset_at` is ISO 8601.
    #[serde(rename = "usage_limit_reset.updated", rename_all = "camelCase")]
    UsageLimitResetKnown {
        provider_turn_id: String,
        reset_at: String,
    },
    /// The provider began a turn on its own between turns (background work it ran reported
    /// back). The orchestrator starts a run for it with
    /// [`ProviderSession::start_wake_turn`](crate::provider::ProviderSession::start_wake_turn),
    /// which shows what the provider already did. `detail` is the provider's own words, for the
    /// run's message text.
    #[serde(rename = "wake.requested")]
    WakeRequested {
        notice: crate::background::WakeNotice,
        #[serde(skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
    },
    /// The background work the session still runs past its turns (the provider thread's
    /// `pendingBackgroundTasks`), in full each time it changes.
    #[serde(rename = "background_tasks.updated")]
    BackgroundTasksUpdated {
        tasks: Vec<crate::background::BackgroundTask>,
    },
    /// `subagent.updated`: a subagent the provider started on its own (Claude's `Agent` tool)
    /// changed. A full snapshot; the orchestrator derives the row, its nodes and its child thread.
    #[serde(rename = "subagent.updated")]
    SubagentUpdated { subagent: NativeSubagent },
    /// An item of a native subagent's own conversation. It belongs to the subagent's child
    /// thread, which has no run; `turn_item.provider_turn_id` is the turn that launched it.
    #[serde(rename = "subagent_item.updated", rename_all = "camelCase")]
    SubagentItemUpdated {
        task_id: String,
        turn_item: TurnItem,
    },
    /// A direct child finished after its root turn. The server derives the wake text and ids.
    #[serde(rename = "codex_subagent.wake")]
    CodexSubagentWake { subagent: Box<CodexSubagent> },
    /// A Codex child has its own provider thread and runless provider turns.
    #[serde(rename = "codex_subagent.updated")]
    CodexSubagentUpdated { subagent: Box<CodexSubagent> },
    #[serde(rename = "codex_subagent.item")]
    CodexSubagentItem {
        native_thread_id: String,
        turn_item: TurnItem,
    },
    /// A subagent's request, which waits on the thread itself. `parent_item_id` is the item that
    /// stands for the subagent, `provider_turn_id` the turn that launched it, over or not.
    #[serde(rename = "subagent.request")]
    SubagentRequest {
        parent_item_id: String,
        provider_turn_id: String,
        event: Box<ChildRequestEvent>,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ChildRequestEvent {
    Request(RuntimeRequest),
    Item(TurnItem),
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexSubagent {
    pub native_thread_id: String,
    pub parent_native_thread_id: Option<String>,
    pub parent_provider_turn_id: String,
    pub native_item_id: String,
    pub spawn_item_id: String,
    pub title: Option<String>,
    pub prompt: String,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub status: ItemStatus,
    pub progress: Option<String>,
    pub result: Option<String>,
    pub ordinal: usize,
    pub turn_ordinal: u64,
    pub turn: Option<ProviderTurn>,
    pub turn_token_usage: Option<Value>,
}

/// A provider-native subagent as the adapter last saw it (`OrchestrationV2Subagent` without the
/// orchestrator's ids).
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NativeSubagent {
    /// The provider's task id (Claude's `task_id`).
    pub task_id: String,
    /// The orchestrator's turn that launched it (for a nested one, its owner's).
    pub provider_turn_id: String,
    /// The subagent that launched this one, by task id.
    pub owner_task_id: Option<String>,
    /// The provider's description of the task.
    pub title: Option<String>,
    pub prompt: String,
    pub model: Option<String>,
    /// `running`, then `completed`, `failed`, `cancelled` or `interrupted`.
    pub status: ItemStatus,
    pub progress: Option<String>,
    pub result: Option<String>,
    /// How many subagents the session had seen when this one started (1 for the first): names
    /// an untitled one.
    pub ordinal: usize,
}

/// `ServerProviderUsageWindow` (`providerUsageLimits.ts`), with the reset as epoch seconds.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageWindow {
    pub id: String,
    pub kind: UsageWindowKind,
    pub label: String,
    pub used_percent: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resets_at_epoch_secs: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window_duration_mins: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UsageWindowKind {
    Session,
    Weekly,
    Monthly,
    Other,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderSessionState {
    pub status: SessionStatus,
    /// The provider's own thread id (the Claude session uuid).
    pub native_thread_id: String,
    pub cwd: String,
    pub model: Option<String>,
    /// Free-form startup phase (`"launch"`, `"resume"`, …); `None` once ready.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub startup_phase: Option<String>,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionStatus {
    Starting,
    Ready,
    Running,
    Waiting,
    Stopped,
    Error,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderTurn {
    /// The orchestrator's provider turn id, echoed from `TurnInput`.
    pub id: String,
    pub native_thread_id: String,
    /// The provider's own turn id, for providers that have one (Codex).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub native_turn_id: Option<String>,
    pub status: TurnStatus,
    /// The model the provider reported running, `None` until it does. Never the requested one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// The context window as the provider last measured it (`tokenUsage` of
    /// `OrchestrationV2ProviderTurn`, minus the orchestrator's `updatedAt`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token_usage: Option<TokenUsage>,
}

/// `OrchestrationV2ProviderTurnTokenUsage` without `updatedAt`: how full the context window is.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TokenUsage {
    /// Tokens the next request would start with: input (cache included) plus output.
    pub used_tokens: u64,
    /// The model's context window, when known.
    pub max_tokens: Option<u64>,
    pub input_tokens: u64,
    pub cached_input_tokens: u64,
    pub output_tokens: u64,
    pub reasoning_output_tokens: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt_cache_ttl_ms: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnStatus {
    Pending,
    Running,
    Completed,
    Interrupted,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SteerStatus {
    Pending,
    Completed,
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TurnItem {
    pub id: String,
    pub provider_turn_id: String,
    /// The native id this item came from (a Claude message or tool_use id).
    pub native_item_ref: Option<String>,
    /// The enclosing item, e.g. the subagent tool call a nested item belongs to.
    pub parent_item_id: Option<String>,
    pub status: ItemStatus,
    pub title: Option<String>,
    #[serde(flatten)]
    pub kind: TurnItemKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ItemStatus {
    Idle,
    Pending,
    Running,
    Waiting,
    Completed,
    Failed,
    Cancelled,
    Interrupted,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum TurnItemKind {
    UserMessage {
        message_id: String,
        input_intent: InputIntent,
        text: String,
    },
    AssistantMessage {
        text: String,
        streaming: bool,
        /// `async`: sent beside the turn's work, so it is not the turn's answer.
        #[serde(skip_serializing_if = "Option::is_none")]
        delivery: Option<String>,
    },
    Reasoning {
        text: String,
        streaming: bool,
    },
    ProposedPlan {
        markdown: String,
        streaming: bool,
    },
    TodoList {
        steps: Vec<PlanStep>,
    },
    CommandExecution {
        input: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        output: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        exit_code: Option<i64>,
    },
    FileChange {
        file_name: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        old_str: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        new_str: Option<String>,
        /// A unified diff, when the provider reports one (Codex).
        #[serde(skip_serializing_if = "Option::is_none")]
        diff_str: Option<String>,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        changes: Vec<FileChangeEntry>,
    },
    WebSearch {
        #[serde(skip_serializing_if = "Option::is_none")]
        patterns: Option<Vec<String>>,
    },
    DynamicTool {
        tool_name: String,
        input: Value,
        #[serde(skip_serializing_if = "Option::is_none")]
        output: Option<Value>,
    },
    ApprovalRequest {
        request_id: String,
        request_kind: RequestKind,
        #[serde(skip_serializing_if = "Option::is_none")]
        prompt: Option<String>,
        /// Why the provider is asking, in its own words.
        #[serde(skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        app_name: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        options: Option<Vec<ApprovalOption>>,
    },
    UserInputRequest {
        request_id: String,
        questions: Vec<UserInputQuestion>,
        /// `message`: the answer is sent as a new message and nothing waits for it.
        #[serde(rename = "responseMode", skip_serializing_if = "Option::is_none")]
        response_mode: Option<String>,
    },
    Error {
        failure: ProviderFailure,
    },
    /// A notice for the user (`system_notice`). With `mcp_sign_in`, an MCP server needs a
    /// sign-in the thread can offer.
    SystemNotice {
        message: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        mcp_sign_in: Option<McpSignInNotice>,
    },
    /// The provider compacted the conversation's context (`compaction`).
    Compaction {
        #[serde(skip_serializing_if = "Option::is_none")]
        before_token_count: Option<u64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        after_token_count: Option<u64>,
    },
}

/// `OrchestrationV2McpSignIn`: the MCP server a notice offers to sign in to.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct McpSignInNotice {
    pub server: String,
}

/// One file touched by a `file_change` item.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FileChangeEntry {
    /// `add`, `delete` or `update`.
    pub operation: String,
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub old_path: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum InputIntent {
    TurnStart,
    Steer,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanStep {
    pub id: String,
    pub text: String,
    pub status: PlanStepStatus,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanStepStatus {
    Pending,
    Running,
    Completed,
}

/// `ProviderRequestKind` (`packages/contracts/src/providerPolicy.ts`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum RequestKind {
    #[serde(rename = "command")]
    Command,
    #[serde(rename = "file-read")]
    FileRead,
    #[serde(rename = "file-change")]
    FileChange,
    #[serde(rename = "mcp-elicitation")]
    McpElicitation,
    #[serde(rename = "permission")]
    Permission,
    #[serde(rename = "user_input")]
    UserInput,
}

/// A decision offered by a provider's approval prompt.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ApprovalOption {
    pub decision: ApprovalDecision,
    pub label: String,
}

/// `OrchestrationV2UserInputQuestion`.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UserInputQuestion {
    pub id: String,
    pub header: String,
    pub question: String,
    pub options: Vec<UserInputOption>,
    pub multi_select: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allow_custom_answer: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub required: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UserInputOption {
    pub label: String,
    pub description: String,
    /// The value an answer carries when it differs from the label.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preview: Option<String>,
}

/// `OrchestrationV2RuntimeRequest`, minus the orchestrator's node id and timestamps.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeRequest {
    pub id: String,
    pub provider_turn_id: String,
    pub native_request_ref: Option<String>,
    pub kind: RequestKind,
    pub status: RuntimeRequestStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decision: Option<ApprovalDecision>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub answers: Option<Map<String, Value>>,
    /// What only this process may know about a pending request. It is never serialized, so it
    /// reaches neither the event log nor a client.
    #[serde(skip)]
    pub private: Option<PrivateDetails>,
}

/// Kiln-only: what a surface outside the clients needs before it can offer to answer a request.
#[derive(Debug, Clone, PartialEq)]
pub enum PrivateDetails {
    /// Claude's `can_use_tool` input: exactly what runs if it is allowed.
    ClaudeTool { tool: String, input: Value },
    /// The params of a Codex approval request.
    CodexApproval { method: &'static str, params: Value },
    /// The `toolCall` of an ACP `session/request_permission`.
    AcpPermission { tool_call: Value },
    /// Whether any question of a Codex request asks for a secret (`isSecret`).
    CodexQuestions { secret: bool },
}

impl ProviderEvent {
    /// The permission request or question this is about, the thread's own or a subagent's.
    pub fn request(&self) -> Option<&RuntimeRequest> {
        match self {
            Self::RuntimeRequestUpdated { runtime_request } => Some(runtime_request),
            Self::SubagentRequest { event, .. } => match &**event {
                ChildRequestEvent::Request(request) => Some(request),
                ChildRequestEvent::Item(_) => None,
            },
            _ => None,
        }
    }

    /// Attaches `details` to a request this event opens.
    pub(crate) fn telling(mut self, details: PrivateDetails) -> Self {
        if let Self::RuntimeRequestUpdated { runtime_request } = &mut self {
            runtime_request.private = Some(details);
        }
        self
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeRequestStatus {
    Pending,
    Resolved,
    Expired,
    Cancelled,
}

/// `ProviderApprovalDecision` (`providerPolicy.ts:58-64`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ApprovalDecision {
    Accept,
    AcceptForSession,
    AcceptAlways,
    Decline,
    Cancel,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TurnTerminal {
    pub provider_turn_id: String,
    pub native_thread_id: String,
    pub status: TurnStatus,
    pub failure: Option<ProviderFailure>,
    pub thread_disposition: ThreadDisposition,
    /// The provider's raw usage report for the turn, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<Value>,
    /// Where the provider's conversation stood when the turn ended, for providers that can
    /// resume at a point (Claude: the last assistant message's uuid). A checkpoint rollback
    /// rewinds the conversation to the cursor of the turn it targets.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub native_turn_id: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ThreadDisposition {
    Reusable,
    Broken,
}

/// `OrchestrationV2ProviderFailure`.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderFailure {
    pub class: FailureClass,
    pub message: String,
    pub code: Option<String>,
    pub retryable: Option<bool>,
    /// When a usage limit lifts (ISO 8601), if the provider said.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reset_at: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureClass {
    UsageLimit,
    ProviderError,
    TransportError,
    PermissionError,
    ValidationError,
    Unknown,
}
