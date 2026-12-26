use kiln_protocol::ids::{RunId, RuntimeRequestId, ThreadId};
use kiln_protocol::orchestration::RuntimeRequestStatus;

/// Why a command was refused. `Display` is the message the wire carries in
/// `OrchestrationV2DispatchCommandError.message`.
#[derive(Clone, Debug, PartialEq, thiserror::Error)]
pub enum Rejection {
    #[error("Thread {0} was not found.")]
    ThreadNotFound(ThreadId),
    #[error("Thread {0} already exists.")]
    ThreadAlreadyExists(ThreadId),
    #[error("Thread {0} is deleted.")]
    ThreadDeleted(ThreadId),
    #[error("Thread {0} is archived.")]
    ThreadArchived(ThreadId),
    #[error("Thread {0} is already archived.")]
    ThreadAlreadyArchived(ThreadId),
    #[error("Thread {0} is not archived.")]
    ThreadNotArchived(ThreadId),
    #[error("Thread {0} is not active.")]
    ThreadNotActive(ThreadId),
    #[error("Thread {0} {1}")]
    ThreadBusy(ThreadId, &'static str),
    /// Another provider was picked while a turn runs (`ProviderSelectionBusyError`).
    #[error(
        "Thread {0} has an active turn. Wait for it to finish, then retry the provider selection change."
    )]
    ProviderSelectionBusy(ThreadId),
    #[error("Thread {0} worktree changed before the metadata update could be applied.")]
    WorktreeChanged(ThreadId),
    #[error("Thread {0} branch changed before the metadata update could be applied.")]
    BranchChanged(ThreadId),
    #[error("Thread {0} is no longer empty.")]
    ThreadNotEmpty(ThreadId),
    /// `delegated_task.request` from a run that is over (`parent_not_active` in the MCP tool).
    #[error("Parent run {0} is not active.")]
    ParentNotActive(RunId),
    #[error("Run {0} was not found.")]
    RunNotFound(RunId),
    #[error("Run {0} is not interruptible.")]
    RunNotInterruptible(RunId),
    #[error("Run {0} is not queued.")]
    RunNotQueued(RunId),
    #[error("Target run {run} is {status} and cannot be steered.")]
    CannotSteer { run: RunId, status: String },
    #[error("Runtime request {0} was not found.")]
    RequestNotFound(RuntimeRequestId),
    #[error("Runtime request {id} is {status}.")]
    RequestNotPending {
        id: RuntimeRequestId,
        status: &'static str,
    },
    /// The provider cannot take this answer after a restart; the string is its own reason.
    #[error("{0}")]
    RequestNotResumable(String),
    #[error("Feedback requires a live approval that supports it and a decline decision.")]
    InvalidFeedback,
    /// A `user_input` answer is a string, a list of strings, or `{answers: [strings]}`.
    #[error("Answers must be strings, lists of strings or {{answers: [strings]}}.")]
    InvalidAnswers,
    #[error("{0}")]
    Invalid(String),
    /// A provider-native subagent thread takes no messages (`OrchestratorSubagentThreadReadOnlyError`).
    #[error(
        "This subagent is run by its provider and cannot take messages. Message the parent thread instead."
    )]
    SubagentReadOnly(ThreadId),
    /// A Terminal thread does this in its terminal alone; the string tells the user so.
    #[error("{0}")]
    TerminalThread(&'static str),
    /// A command, mode or field this build does not implement yet.
    #[error("{0} is not supported yet.")]
    Unsupported(String),
}

pub(crate) fn request_status_name(status: RuntimeRequestStatus) -> &'static str {
    match status {
        RuntimeRequestStatus::Pending => "pending",
        RuntimeRequestStatus::Resolved => "resolved",
        RuntimeRequestStatus::Expired => "expired",
        RuntimeRequestStatus::Cancelled => "cancelled",
    }
}
