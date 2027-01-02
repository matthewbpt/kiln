//! Plain data types of the view-model, kept close to T3's client shell types
//! (`EnvironmentThreadShell`, orchestration messages/activities) but only with
//! what the desktop UI renders.

use chrono::{DateTime, Utc};
pub use kiln_protocol::composer_context::{
    Excerpt, TerminalExcerpt, review_comment::ReviewComment,
};

pub use super::attachments::{AttachmentKind, MessageAttachment};
pub use super::pull_requests::ThreadPullRequests;
pub use super::question::{Question, QuestionOption};

macro_rules! string_id {
    ($($(#[$doc:meta])* $name:ident),* $(,)?) => {$(
        $(#[$doc])*
        #[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub struct $name(pub String);

        impl $name {
            pub fn new(id: impl Into<String>) -> Self {
                Self(id.into())
            }

            pub fn as_str(&self) -> &str {
                &self.0
            }
        }
    )*};
}

string_id!(
    /// A T3 environment (a server the client is connected to).
    EnvironmentId,
    ProjectId,
    ThreadId,
    /// Id of one transcript item (message id, activity id, …).
    ItemId,
    /// Id of a pending approval request.
    RequestId,
);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EnvironmentKind {
    /// This computer's own server.
    Local,
    /// A remote T3 server reached over the network.
    Remote,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConnectionState {
    Connected,
    Connecting,
    /// Waiting to retry after a failure.
    Backoff,
    /// The server refused our credentials; nothing retries until re-paired.
    AuthFailed,
    Disconnected,
}

impl ConnectionState {
    pub fn label(self) -> &'static str {
        match self {
            Self::Connected => "Connected",
            Self::Connecting => "Connecting…",
            Self::Backoff => "Reconnecting…",
            Self::AuthFailed => "Sign-in failed",
            Self::Disconnected => "Offline",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Environment {
    pub id: EnvironmentId,
    pub label: String,
    pub kind: EnvironmentKind,
    pub connection: ConnectionState,
    /// Where this server keeps its "No project" threads (`scratchWorkspaceRoot` in its config):
    /// `Some` means it can start a thread without a project, and the project whose folder this
    /// is *is* that "No project" project.
    pub scratch_root: Option<String>,
    /// It wakes agents from pull request watches (`threadPullRequestWatch` in its descriptor),
    /// so its threads offer Watch for changes / Stop watching.
    pub pull_request_watch: bool,
    /// It reads a pull request's checks by themselves (`pullRequestChecks` in its descriptor).
    pub pull_request_checks: bool,
    /// Whether this server offers Kiln’s Telegram configuration RPCs.
    pub telegram: bool,
    /// Which providers' own CLIs this server can run a thread in (Terminal threads). `None` on
    /// real T3 servers and older Kiln ones.
    pub terminal_threads: Option<kiln_protocol::terminal_thread::Support>,
    /// What this server's scheduled tasks can do.
    pub scheduled_tasks: TaskSupport,
}

/// The scheduled-task capabilities a server advertises. Older T3 servers have neither.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TaskSupport {
    /// `oneTimeSchedules`: it accepts a schedule that runs once.
    pub once: bool,
    /// `scheduledTaskThreadModes`: its tasks can keep to one thread.
    pub thread_modes: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Project {
    pub id: ProjectId,
    pub environment_id: EnvironmentId,
    pub name: String,
    pub workspace_root: String,
    /// Archived projects leave the sidebar (and every picker); their threads and files are kept.
    pub archived: bool,
    /// What the same repository is called on every machine (T3's `repositoryGroupingKeyOf`: the
    /// canonical key of the fork's origin, else of the repository). `None` when the server did
    /// not resolve one (no git remote, or a server that never does).
    pub repository_key: Option<String>,
    /// The repository's `owner/name`, for naming a group whose folders are named differently.
    pub repository_name: Option<String>,
    /// The project's folder is its repository's top level (not a sub-folder of it).
    pub repository_at_root: bool,
    /// The project's own `defaultThreadEnvMode`: where a new thread starts. `None` leaves it to
    /// the default (the current checkout).
    pub default_workspace: Option<DefaultWorkspace>,
    /// Pinned projects lead the by-project list and every project picker.
    pub pinned: bool,
    /// What the project settings page edits.
    pub settings: ProjectSettings,
}

/// `ThreadEnvMode`: where a new thread works by default.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DefaultWorkspace {
    /// The project's own folder.
    Local,
    /// A worktree of its own.
    Worktree,
}

impl DefaultWorkspace {
    pub fn label(self) -> &'static str {
        match self {
            Self::Local => "Current checkout",
            Self::Worktree => "New worktree",
        }
    }
}

/// A command the project can run from a thread (T3's `ProjectScript`).
#[derive(Clone, Debug, PartialEq)]
pub struct ProjectScript {
    pub id: String,
    pub name: String,
    pub command: String,
    /// `play`, `test`, `lint`, `configure`, `build` or `debug`.
    pub icon: String,
    pub run_on_worktree_create: bool,
    /// Keys this app does not edit (`runOnSettle`, `stopOnSettle`, `async`, `previewUrl`, …),
    /// sent back as they came so editing a script never drops them.
    pub extra: serde_json::Map<String, serde_json::Value>,
}

/// The editable settings of a project (T3's project settings page) beyond what the list needs.
/// Where new threads start is [`Project::default_workspace`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ProjectSettings {
    /// The model new threads start with (`None`: follow the app's last pick).
    pub default_model: Option<ModelSelection>,
    /// Fast-forward the default branch from its upstream when it is clean.
    pub auto_pull: bool,
    pub scripts: Vec<ProjectScript>,
}

/// The folders a server found under a partly typed path (`filesystem.browse`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DirectoryListing {
    /// The folder the entries are in.
    pub parent_path: String,
    pub entries: Vec<DirectoryEntry>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirectoryEntry {
    pub name: String,
    pub full_path: String,
}

/// Provider driver kinds (wire values from `ProviderDriverKind`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ProviderKind {
    Codex,
    ClaudeAgent,
    Antigravity,
    Vibe,
}

impl ProviderKind {
    pub const ALL: [ProviderKind; 4] = [
        Self::Codex,
        Self::ClaudeAgent,
        Self::Antigravity,
        Self::Vibe,
    ];

    pub fn default_instance_id(self) -> &'static str {
        match self {
            Self::Codex => "codex",
            Self::ClaudeAgent => "claudeAgent",
            Self::Antigravity => "antigravity",
            Self::Vibe => "vibe",
        }
    }

    /// The driver a provider instance (or driver) id belongs to. Instance ids are
    /// user-chosen (`codex`, `claudeAgent`, `codex_work`, …), so this goes by what they mention.
    pub fn from_instance(instance_id: &str) -> Self {
        let id = instance_id.to_ascii_lowercase();
        if id.contains("claude") {
            Self::ClaudeAgent
        } else if id.contains("antigravity") || id.contains("gemini") {
            Self::Antigravity
        } else if id.contains("vibe") || id.contains("mistral") {
            Self::Vibe
        } else {
            Self::Codex
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Codex => "Codex",
            Self::ClaudeAgent => "Claude",
            Self::Antigravity => "Antigravity",
            Self::Vibe => "Vibe",
        }
    }

    /// Models offered by the picker for this provider (demo list until the
    /// server's provider snapshot is wired in).
    pub fn models(self) -> &'static [&'static str] {
        match self {
            Self::Codex => &["gpt-5.5-codex", "gpt-5.5"],
            Self::ClaudeAgent => &["claude-opus-5-5", "claude-sonnet-5-5", "claude-haiku-5-5"],
            Self::Antigravity => &["gemini-3-pro"],
            Self::Vibe => &["mistral-large-4-0"],
        }
    }
}

/// The value of one model option (reasoning effort, fast mode, …).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OptionValue {
    Choice(String),
    Flag(bool),
}

/// What the composer sends with a message: a provider instance, one of its models and any
/// option values picked for that model.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelSelection {
    /// Which driver the instance runs (labels and fallbacks only; routing uses `instance_id`).
    pub provider: ProviderKind,
    /// The configured provider instance (`codex`, `claudeAgent`, `codex_work`, …).
    pub instance_id: String,
    pub model: String,
    pub options: Vec<(String, OptionValue)>,
}

impl ModelSelection {
    /// A selection on the driver's default instance, with no options.
    pub fn new(provider: ProviderKind, model: impl Into<String>) -> Self {
        Self {
            provider,
            instance_id: provider.default_instance_id().to_owned(),
            model: model.into(),
            options: Vec::new(),
        }
    }
}

/// Wire values from `RuntimeMode` in `packages/contracts/src/providerPolicy.ts`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum RuntimeMode {
    ApprovalRequired,
    AutoAcceptEdits,
    Auto,
    #[default]
    FullAccess,
}

impl RuntimeMode {
    pub const ALL: [RuntimeMode; 4] = [
        Self::ApprovalRequired,
        Self::AutoAcceptEdits,
        Self::Auto,
        Self::FullAccess,
    ];

    pub fn wire(self) -> &'static str {
        match self {
            Self::ApprovalRequired => "approval-required",
            Self::AutoAcceptEdits => "auto-accept-edits",
            Self::Auto => "auto",
            Self::FullAccess => "full-access",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::ApprovalRequired => "Supervised",
            Self::AutoAcceptEdits => "Auto-accept edits",
            Self::Auto => "Auto",
            Self::FullAccess => "Full access",
        }
    }
}

/// Provider session status of a thread (subset of T3's session statuses).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionStatus {
    Starting,
    Running,
    /// Session alive, turn finished.
    Ready,
    Interrupted,
    Stopped,
    Error,
}

/// What the sidebar dot and header show, derived from the shell (see
/// [`ThreadShell::status`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThreadStatus {
    /// A turn is running.
    Running,
    /// The agent is waiting on the user (approval / input).
    Waiting,
    Idle,
    Error,
}

/// The shell timestamps and flags that place a thread in the sidebar (T3's `Sidebar.logic.ts`
/// and `threadSort.ts` read the same fields).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ThreadActivity {
    /// How often and from which searches the user opened the thread (ranks search results).
    pub opens: Option<kiln_search::ThreadOpens>,
    pub run_requested_at: Option<DateTime<Utc>>,
    pub activity_run_started_at: Option<DateTime<Utc>>,
    pub subagent_status: Option<super::TaskStatus>,
    pub run_started_at: Option<DateTime<Utc>>,
    /// When the latest run reached a terminal status.
    pub run_completed_at: Option<DateTime<Utc>>,
    /// What the user last wrote (agent-authored "user" messages excluded when the server says).
    pub last_user_message_at: Option<DateTime<Utc>>,
    /// The read watermark: a completion newer than this is unseen. `None` on servers that never
    /// record visits, which then never show a thread as done.
    pub last_visited_at: Option<DateTime<Utc>>,
    /// `settledOverride == "settled"`: the thread sits in the Settled section.
    pub settled: bool,
    pub settled_at: Option<DateTime<Utc>>,
    /// When the user last brought the thread back from Settled (it re-enters the list there).
    pub unsettled_at: Option<DateTime<Utc>>,
    /// Pinned threads sit in their own section at the top, in `pin_order_key` order.
    pub pinned_at: Option<DateTime<Utc>>,
    pub pin_order_key: Option<String>,
    /// Hidden until this time (see [`super::snooze`]).
    pub snoozed_until: Option<DateTime<Utc>>,
    pub snoozed_at: Option<DateTime<Utc>>,
    /// When the thread was archived.
    pub archived_at: Option<DateTime<Utc>>,
    /// The server is writing a new title (`titleRegeneration`).
    pub regenerating_title: bool,
    /// The user opted this thread out of automatic settlement.
    pub auto_settle_disabled: bool,
    /// The thread's oldest open request, when it has one.
    pub pending_request: Option<PendingRequest>,
    /// Guests have written to the thread and the owner has not answered.
    pub pending_guest_messages: u64,
    /// Plan mode with a proposed plan to act on: the user's move, not the agent's.
    pub plan_ready: bool,
    /// A run is going (preparing, starting, running or waiting), as the server counts it.
    pub run_active: bool,
    pub running_subagent_count: Option<u64>,
    /// A run is still preparing its workspace.
    pub preparing: bool,
    /// What desktop notifications key on (T3's `ThreadNotificationCoordinator`):
    /// the id of the thread's oldest open request, so a new request is told from the same one.
    pub pending_request_id: Option<String>,
    /// The thread's latest run, so a failure is told from an earlier one.
    pub latest_run_id: Option<String>,
    /// The latest run completed (not failed, stopped or rolled back; an idle thread is waiting).
    pub latest_run_ok: bool,
    /// The user asked the latest run to stop: its ending is not worth a notification.
    pub stop_requested: bool,
    /// The latest run answers a background-work wake (a monitor line), not the user.
    pub background_wake: bool,
    /// Background work (an awaited task, a subagent) keeps the thread from being done.
    pub background_hold: bool,
    /// A monitor still runs behind a wake run, so that run's completion is not final.
    pub monitor_holds_wake: bool,
    /// The failure is a provider usage limit.
    pub usage_limited: bool,
    /// When the provider says the limit lifts (`usageLimitResetAt`).
    pub usage_limit_reset_at: Option<DateTime<Utc>>,
    /// When the server will resume the thread by itself after its usage limit (an armed
    /// `limitRecovery`), or a later snooze that holds the resume back.
    pub resumes_at: Option<DateTime<Utc>>,
}

/// A request the agent is waiting on.
#[derive(Clone, Debug, PartialEq)]
pub struct PendingRequest {
    /// A question for the user, as opposed to an approval.
    pub is_question: bool,
    pub created_at: DateTime<Utc>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ThreadShell {
    pub id: ThreadId,
    pub project_id: ProjectId,
    pub title: String,
    pub session: Option<SessionStatus>,
    pub has_pending_approval: bool,
    pub last_error: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub branch: Option<String>,
    pub worktree_path: Option<String>,
    pub model: ModelSelection,
    pub runtime_mode: RuntimeMode,
    pub archived: bool,
    pub activity: ThreadActivity,
    /// Linked pull requests and the one the branch has (empty when the thread has none).
    pub pull_requests: ThreadPullRequests,
    /// The issues linked to the thread (empty when it has none).
    pub issues: super::issues::ThreadIssues,
    /// Whose child this thread is, if anyone's (wire `lineage` and `delegatedFrom`).
    pub lineage: Lineage,
}

/// Where a thread sits relative to others. T3 lists only threads that nobody else drives:
/// subagents (delegated tasks and provider-native ones), side chats and workflow steps live
/// inside their parent's view (`isListedThreadLineage`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Lineage {
    /// The thread this one was forked or spawned from.
    pub parent: Option<ThreadId>,
    /// `relationshipToParent == "subagent"`: a task or subagent of `parent`.
    pub subagent: bool,
    pub launcher_node: Option<String>,
    pub side_chat: bool,
    pub workflow_step: bool,
    /// `creationSource == "provider"`: the provider made the thread itself.
    pub provider_created: bool,
    /// Set when a thread in a linked environment delegated this one.
    pub delegated_from: Option<DelegatedFrom>,
}

/// The thread in a linked environment that delegated a task (`delegatedFrom`).
#[derive(Clone, Debug, PartialEq)]
pub struct DelegatedFrom {
    pub environment_id: EnvironmentId,
    pub thread_id: ThreadId,
    pub title: String,
}

impl Lineage {
    /// T3's `isListedThreadLineage`: whether the thread has its own row in thread lists.
    pub fn is_listed(&self) -> bool {
        !self.subagent && !self.side_chat && !self.workflow_step
    }

    /// T3's `isProviderNativeSubagentThread`: a subagent its provider runs, which takes no
    /// messages.
    pub fn provider_native(&self) -> bool {
        self.subagent && self.provider_created
    }
}

impl ThreadShell {
    /// Status precedence follows T3's `resolveSidebarThreadStatus`: requests
    /// for the user first, then a running turn, then failures.
    pub fn status(&self) -> ThreadStatus {
        self.status_given(self.has_pending_approval)
    }

    /// [`Self::status`] with the pending approval decided by the caller (the loaded transcript
    /// knows better than the shell's flag).
    pub fn status_given(&self, pending_approval: bool) -> ThreadStatus {
        if pending_approval {
            return ThreadStatus::Waiting;
        }
        match self.session {
            Some(SessionStatus::Starting | SessionStatus::Running) => ThreadStatus::Running,
            Some(SessionStatus::Error) => ThreadStatus::Error,
            _ if self.last_error.is_some() => ThreadStatus::Error,
            _ => ThreadStatus::Idle,
        }
    }

    /// A run finished that the user has not looked at yet (T3's `hasUnseenCompletion`): the
    /// latest run completed after the read watermark. Interrupted and stopped runs never count.
    pub fn has_unseen_completion(&self) -> bool {
        let a = &self.activity;
        if matches!(
            self.session,
            Some(SessionStatus::Interrupted | SessionStatus::Stopped)
        ) {
            return false;
        }
        match (a.run_completed_at, a.last_visited_at) {
            (Some(completed), Some(visited)) => completed > visited,
            _ => false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolStatus {
    Running,
    Completed,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApprovalDecision {
    Approve,
    ApproveForSession,
    ApproveAlways,
    Deny,
    Cancel,
}

impl ApprovalDecision {
    pub fn is_approved(self) -> bool {
        matches!(
            self,
            Self::Approve | Self::ApproveForSession | Self::ApproveAlways
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApprovalOption {
    pub decision: ApprovalDecision,
    pub label: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApprovalState {
    Pending,
    Resolved(ApprovalDecision),
    /// Answered in the provider's own interface, which does not say how.
    Answered,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QuestionState {
    Pending,
    Answered,
    /// Cancelled, expired or dismissed without an answer.
    Dismissed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlanStepStatus {
    Pending,
    InProgress,
    Completed,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PlanStep {
    pub text: String,
    pub status: PlanStepStatus,
}

#[derive(Clone, Debug, PartialEq)]
pub enum ItemKind {
    /// Where a forked conversation's own turns begin: the rows above came from `source`.
    Fork {
        source: ThreadId,
    },
    UserMessage {
        text: String,
        /// Images and files sent with it.
        attachments: Vec<MessageAttachment>,
        /// The terminal output and diff comments in it: the records its `[label](t3-context://…)` links
        /// name, kept with the text so the excerpt shows however the terminal has changed.
        context: Vec<Excerpt>,
    },
    AssistantMessage {
        markdown: String,
        streaming: bool,
    },
    Reasoning {
        text: String,
        streaming: bool,
    },
    ToolCall {
        name: String,
        summary: String,
        status: ToolStatus,
        detail: String,
        /// What the call is, for its label in the conversation (see `model::timeline::tools`).
        call: ToolCallKind,
    },
    Approval {
        request_id: RequestId,
        summary: String,
        detail: String,
        app_name: Option<String>,
        options: Vec<ApprovalOption>,
        state: ApprovalState,
        /// Why it can't be answered from here.
        unanswerable: Option<String>,
        /// A subagent asks, not the thread's own agent.
        by_subagent: bool,
    },
    /// The agent asks the user one or more questions (`user_input_request`).
    Question {
        request_id: RequestId,
        questions: Vec<Question>,
        state: QuestionState,
        /// `(question header, answer)` once answered.
        answers: Vec<(String, String)>,
        /// The turn did not wait for the answer (`responseMode: "message"`): the choices sit
        /// in the timeline and the composer stays the user's.
        by_message: bool,
        /// Why it can't be answered from here.
        unanswerable: Option<String>,
        /// A subagent asks, not the thread's own agent.
        by_subagent: bool,
    },
    Plan {
        steps: Vec<PlanStep>,
    },
    Error {
        message: String,
        /// A usage-limit failure, which T3 shows as a warning saying when to retry.
        usage_limit: Option<UsageLimitHit>,
    },
    /// What a turn changed in the workspace (T3's `checkpoint` turn item): the files, and the
    /// way to open that turn's diff.
    TurnChanges(TurnChanges),
    /// A one-line lifecycle row: a context compaction, or the notification a provider-started
    /// turn answers (a background task finished, a delegated task reported back).
    Notice {
        text: String,
        tone: NoticeTone,
        /// A notification (background work reporting back), which starts a response of its own;
        /// otherwise a compaction.
        notification: bool,
    },
    /// The thread's history went to another provider here (T3's `HandoffRow`). Never folded.
    Handoff {
        title: Option<String>,
        endpoints: Handoff,
        failed: bool,
    },
    /// A plan the agent proposes (`proposed_plan`). Never folded into its turn.
    ProposedPlan {
        markdown: String,
        streaming: bool,
    },
    /// A delegated task or subagent, as T3's inline task card shows it.
    Task(TaskCard),
    /// The user stopped the turn (`run_interrupt_request` / `run_interrupt_result`): never shown,
    /// but the turn stays open.
    Interrupted,
    /// An agent asks for a secret in a private card.
    SecretRequest(SecretCard),
    /// An agent asks the user to link another machine (`t3_environment_link`).
    LinkRequest(super::LinkCard),
    /// An MCP server needs a sign-in (`system_notice` with `mcpSignIn`).
    McpSignIn(super::McpSignInCard),
    /// A page the agent showed with `html_render` (chart, diagram, mockup). GPUI cannot run
    /// HTML, so the card draws a picture of the page taken with headless Chrome, and opens the
    /// live page in the browser. Never folded into its turn, as T3 keeps it above the reply.
    HtmlRender(kiln_html::HtmlRenderReference),
}

/// A run stopped on a usage limit (`failure.class == "usage_limit"`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UsageLimitHit {
    /// When the limit lifts, if the provider said.
    pub reset_at: Option<DateTime<Utc>>,
}

/// The private card `request_secret` shows (`secret_request`). It never holds the value: what
/// the user types goes straight to the server (`secrets.answerRequest`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SecretCard {
    /// The turn item the answer names.
    pub turn_item_id: String,
    pub label: String,
    pub reason: String,
    /// A sign-in or setup page, shown as a button.
    pub url: Option<String>,
    /// The agent's commands will read the value from a file.
    pub to_file: bool,
    /// One input per value; a card without fields has one unnamed input.
    pub fields: Vec<SecretCardField>,
    pub status: SecretCardStatus,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SecretCardField {
    /// `None` for the single value of a card without fields.
    pub name: Option<String>,
    pub label: String,
    pub placeholder: Option<String>,
    /// Typed text is masked unless `false` (an email).
    pub secret: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SecretCardStatus {
    Pending,
    Saved,
    Declined,
    Cancelled,
}

/// The user's answer to a [`SecretCard`].
#[derive(Clone, PartialEq, Eq)]
pub enum SecretAnswer {
    /// One value per field (`None` names a card's single value).
    Save(Vec<(Option<String>, String)>),
    Decline,
}

impl std::fmt::Debug for SecretAnswer {
    /// Never prints the values.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Save(values) => write!(f, "Save({} values)", values.len()),
            Self::Decline => write!(f, "Decline"),
        }
    }
}

/// Who worked on a thread before a change of provider, and who does after it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Handoff {
    pub from: Vec<HandoffEndpoint>,
    pub to: HandoffEndpoint,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HandoffEndpoint {
    pub instance_id: String,
    pub model: Option<String>,
}

/// How a [`ItemKind::Notice`] reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoticeTone {
    Info,
    Error,
}

/// The files one turn changed, from its checkpoint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TurnChanges {
    /// The turn count the server's diffs address it by (the run's ordinal).
    pub turn: u64,
    /// A prefix of the changed files when `total_files` is larger.
    pub files: Vec<ChangedFile>,
    pub total_files: u64,
    pub additions: u64,
    pub deletions: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChangedFile {
    pub path: String,
    pub additions: u64,
    pub deletions: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TranscriptItem {
    pub id: ItemId,
    pub created_at: DateTime<Utc>,
    /// The turn the item belongs to.
    pub turn: TurnRef,
    pub kind: ItemKind,
}

/// Which turn (run) an item belongs to, and when it last changed: what folds a finished turn and
/// times it ("Worked for 23s").
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TurnRef {
    pub run_id: Option<String>,
    pub updated_at: Option<DateTime<Utc>>,
}

/// What a tool call is, beyond the name and text it shows.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum ToolCallKind {
    #[default]
    Other,
    /// A shell command.
    Command {
        command: String,
    },
    /// A file the call changed.
    FileChange {
        path: String,
    },
    /// A code search.
    FileSearch {
        pattern: String,
    },
    WebSearch {
        query: String,
    },
    /// A provider or MCP tool, with its input and output as sent.
    Dynamic {
        tool_name: String,
        input: serde_json::Value,
        output: Option<serde_json::Value>,
    },
}

/// A delegated task or subagent in the conversation (T3's `SubagentTimelineLink`).
#[derive(Clone, Debug, PartialEq)]
pub struct TaskCard {
    pub subagent_id: String,
    pub title: String,
    pub status: SubagentStatus,
    /// The thread it runs in, when it has one here: what clicking the card opens.
    pub child: Option<ThreadId>,
    /// Started by `delegate_task` (not by the provider itself).
    pub app_owned: bool,
    pub started_at: Option<DateTime<Utc>>,
    pub completed_at: Option<DateTime<Utc>>,
    /// Its latest progress or result line.
    pub detail: Option<String>,
}

/// A task card's status, as the wire item status reads (`STATUS_VISUALS`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubagentStatus {
    Queued,
    Running,
    Waiting,
    Idle,
    Completed,
    Failed,
    Stopped,
}

impl SubagentStatus {
    pub fn label(self) -> &'static str {
        match self {
            Self::Queued => "Queued",
            Self::Running => "Running",
            Self::Waiting => "Waiting",
            Self::Idle => "Idle · resumable",
            Self::Completed => "Completed",
            Self::Failed => "Failed",
            Self::Stopped => "Stopped",
        }
    }

    /// Still going (`isOrchestrationV2WorkActive`).
    pub fn is_active(self) -> bool {
        matches!(self, Self::Queued | Self::Running | Self::Waiting)
    }
}

impl TranscriptItem {
    /// An approval or a question the agent is waiting on.
    pub fn is_awaiting_user(&self) -> bool {
        self.is_pending_approval()
            || matches!(
                self.kind,
                ItemKind::Question {
                    state: QuestionState::Pending,
                    ..
                }
            )
    }

    pub fn is_pending_approval(&self) -> bool {
        matches!(
            self.kind,
            ItemKind::Approval {
                state: ApprovalState::Pending,
                ..
            }
        )
    }
}

/// A server's usage-limit settings (T3's Settings → Threads → Usage limits).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LimitRecoverySettings {
    /// `autoResumeLimitedThreads`: resume threads when their usage limits reset.
    pub auto_resume: bool,
    /// `snoozeLimitedThreads`: snooze threads until their usage limits reset.
    pub snooze: bool,
}

impl LimitRecoverySettings {
    /// Reads them from a server's `settings`; `None` when it has neither.
    pub fn from_settings(settings: &serde_json::Value) -> Option<Self> {
        let flag = |key: &str| settings.get(key).and_then(serde_json::Value::as_bool);
        let (auto_resume, snooze) = (
            flag("autoResumeLimitedThreads"),
            flag("snoozeLimitedThreads"),
        );
        (auto_resume.is_some() || snooze.is_some()).then(|| Self {
            auto_resume: auto_resume.unwrap_or(false),
            snooze: snooze.unwrap_or(false),
        })
    }
}

/// One of [`LimitRecoverySettings`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LimitRecoverySetting {
    AutoResume,
    Snooze,
}

impl LimitRecoverySetting {
    /// The server setting's key.
    pub fn key(self) -> &'static str {
        match self {
            Self::AutoResume => "autoResumeLimitedThreads",
            Self::Snooze => "snoozeLimitedThreads",
        }
    }

    /// T3's label for it.
    pub fn label(self) -> &'static str {
        match self {
            Self::AutoResume => "Resume after usage limits",
            Self::Snooze => "Snooze until limits reset",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::ProviderKind;

    #[test]
    fn vibe_instances_are_vibe_not_codex() {
        for id in ["vibe", "vibe_work", "mistral"] {
            assert_eq!(ProviderKind::from_instance(id), ProviderKind::Vibe, "{id}");
        }
        assert_eq!(
            ProviderKind::from_instance("codex_work"),
            ProviderKind::Codex
        );
        assert!(ProviderKind::ALL.contains(&ProviderKind::Vibe));
        assert_eq!(ProviderKind::Vibe.default_instance_id(), "vibe");
        assert_eq!(ProviderKind::Vibe.label(), "Vibe");
    }
}
