//! The seam to the rest of the server: what the tools need from the orchestrator.
//!
//! Each method is one MCP tool. By the time it is called, the transport has authenticated the
//! caller, checked access and capability, validated the arguments against upstream's input
//! schema and routed `environmentId`. A method returns the tool's result as JSON in upstream's
//! output shape (`outputSchema` in `definitions.json`), or a declared [`McpFailure`].

use std::time::Duration;

use async_trait::async_trait;
use kiln_protocol::ids::NodeId;
use serde_json::Value;

use crate::caller::{CallerContext, Modes};
use crate::error::{FailureCode, McpFailure};
use crate::input::*;

pub type ToolResult = Result<Value, McpFailure>;

/// What a forwarded `t3_thread_send` asked for, as the caller wrote it (before forwarding scoped
/// its `clientRequestId`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ForwardedSend {
    pub message: String,
    pub client_request_id: Option<String>,
}

#[async_trait]
pub trait T3Api: Send + Sync + 'static {
    async fn orchestrator_capabilities(
        &self,
        caller: &CallerContext,
        input: CapabilitiesInput,
    ) -> ToolResult;

    async fn environment_read(&self, caller: &CallerContext) -> ToolResult;

    async fn project_list(&self, caller: &CallerContext, input: ProjectListInput) -> ToolResult;

    async fn project_read(&self, caller: &CallerContext, input: ProjectReadInput) -> ToolResult;

    /// Project writes and `t3_pending_request respond` require a live calling thread (outside
    /// clients have none and pass), on both the local and forwarding paths.
    async fn assert_live_caller(&self, _caller: &CallerContext) -> Result<(), McpFailure> {
        Ok(())
    }

    /// A schema-validated project mutation; preserves omitted fields and explicit nulls.
    async fn project_mutate(&self, _caller: &CallerContext, _mutation: Value) -> ToolResult {
        Err(McpFailure::orchestration_error(
            "The operation could not be completed.",
        ))
    }

    async fn project_clone(
        &self,
        _caller: &CallerContext,
        _input: ProjectCloneInput,
    ) -> ToolResult {
        Err(McpFailure::orchestration_error(
            "The operation could not be completed.",
        ))
    }

    async fn thread_list(&self, caller: &CallerContext, input: ThreadListInput) -> ToolResult;

    async fn thread_read(&self, caller: &CallerContext, input: ThreadReadInput) -> ToolResult;

    /// Optional: servers without search return a failure.
    async fn thread_search(
        &self,
        _caller: &CallerContext,
        _input: ThreadSearchInput,
    ) -> ToolResult {
        Err(McpFailure::new(
            FailureCode::OrchestrationError,
            "Thread search is not supported by this server.",
        ))
    }

    /// Starts a top-level thread. `modes` are the runtime and interaction modes it must run
    /// at: the requested ones, or the caller's own, already checked to be no broader than the
    /// caller's limits.
    async fn thread_launch(
        &self,
        caller: &CallerContext,
        input: ThreadLaunchInput,
        modes: Modes,
    ) -> ToolResult;

    /// Sends to a thread. The implementation must refuse a target running above
    /// `caller.limits` (see [`crate::assert_target_within_limits`]).
    async fn thread_send(&self, caller: &CallerContext, input: ThreadSendInput) -> ToolResult;

    async fn thread_wait(&self, caller: &CallerContext, input: ThreadWaitInput) -> ToolResult;

    /// Interrupts a thread's running turn, or with `stop` stops it as its Stop button does. The
    /// implementation refuses a target running above `caller.limits` and one a link may not
    /// touch (see [`crate::assert_target_within_limits`], [`crate::fence`]).
    async fn thread_interrupt(
        &self,
        _caller: &CallerContext,
        _input: ThreadInterruptInput,
    ) -> ToolResult {
        Err(unsupported("Interrupting threads"))
    }

    async fn worktree_list(&self, caller: &CallerContext, input: WorktreeListInput) -> ToolResult;

    /// The calling thread's worktree.
    async fn worktree_status(&self, caller: &CallerContext) -> ToolResult;

    // --- delegation and thread management -------------------------------------------------
    // These have "unsupported" defaults so a server adopts them one at a time.

    /// Starts one child agent for the calling thread's live run. Fails with `parent_not_active`
    /// when the caller has no live run. Returns the task's result in `delegate_task`'s output
    /// shape (`status` `starting`/`running`, `taskId`, `childThreadId`, ...).
    ///
    /// The request's `modes` are already checked against the caller's limits. With
    /// `completion_wake` `always`, the child's completion queues a wake message into the
    /// caller; `settled_only` leaves delivery to the blocking [`T3Api::task_wait`].
    async fn delegate_task(
        &self,
        _caller: &CallerContext,
        _request: DelegateTaskRequest,
    ) -> ToolResult {
        Err(unsupported("Delegating tasks"))
    }

    /// Reads one task the caller started, in `delegate_task`'s output shape. Reading a
    /// terminal result marks it delivered, so it is never woken again.
    async fn task_status(&self, _caller: &CallerContext, _input: TaskStatusInput) -> ToolResult {
        Err(unsupported("Reading delegated tasks"))
    }

    /// Waits until the task has a terminal result or a pending question or approval, and
    /// returns it as [`T3Api::task_status`] would (acknowledging a terminal result). `None`
    /// when `timeout` passed first. The tool layer also cuts the wait off at `timeout`.
    async fn task_wait(
        &self,
        _caller: &CallerContext,
        _task_id: &NodeId,
        _timeout: Duration,
    ) -> Result<Option<Value>, McpFailure> {
        Ok(None)
    }

    /// Makes a task wake its parent when it finishes, even if the parent's run is still live
    /// (`delegated_task.wake-policy`). Used when a `wait` ends without a result.
    async fn task_wake_always(
        &self,
        _caller: &CallerContext,
        _task_id: &NodeId,
    ) -> Result<(), McpFailure> {
        Ok(())
    }

    /// Stops one task: disposes its completion delivery, stops its child thread and its
    /// delegates, and cancels the child's queued turns.
    async fn task_cancel(&self, _caller: &CallerContext, _input: TaskCancelInput) -> ToolResult {
        Err(unsupported("Cancelling delegated tasks"))
    }

    /// Marks the calling thread's background tasks as waited on, so it shows as Working until
    /// they end (`ThreadManagementService.awaitBackgroundTasks`). `{matched, unmatched}`.
    async fn background_wait(
        &self,
        _caller: &CallerContext,
        _input: BackgroundWaitInput,
    ) -> ToolResult {
        Err(unsupported("Waiting on background work"))
    }

    /// Shows a private card for a secret in the calling thread's run and waits for the user
    /// (`OrchestratorMcpService.requestSecret`).
    async fn request_secret(
        &self,
        _caller: &CallerContext,
        _input: RequestSecretInput,
    ) -> ToolResult {
        Err(unsupported("Asking for secrets"))
    }

    /// Creates top-level threads in the caller's checkout, starting each one that has a prompt.
    async fn create_threads(
        &self,
        _caller: &CallerContext,
        _input: CreateThreadsInput,
    ) -> ToolResult {
        Err(unsupported("Creating threads in a batch"))
    }

    /// Moves the calling thread into a new git worktree on a new branch.
    async fn worktree_handoff(
        &self,
        _caller: &CallerContext,
        _input: WorktreeHandoffInput,
    ) -> ToolResult {
        Err(unsupported("Worktree handoff"))
    }

    /// Pins, snoozes, settles, archives or marks a thread unread. The implementation checks the
    /// target against `caller.limits`.
    async fn thread_organize(
        &self,
        _caller: &CallerContext,
        _input: ThreadOrganizeInput,
    ) -> ToolResult {
        Err(unsupported("Organizing threads"))
    }

    /// Runs after a `t3_thread_send` was forwarded to `environment_id` and answered `sent`
    /// (T3's `McpToolAccess.afterForwarding`): the thread's parent is here, so only this side can
    /// make the send a task. A send that started or queued a run on a thread whose task here has
    /// finished records a follow-up task (`RemoteDelegation.followUp`) and returns `sent` with its
    /// `taskId`. `sent` is returned unchanged otherwise.
    async fn thread_sent_there(
        &self,
        _caller: &CallerContext,
        _environment_id: &str,
        _sent_message: ForwardedSend,
        sent: Value,
    ) -> ToolResult {
        Ok(sent)
    }

    /// The calling thread's title, sent with calls forwarded to a linked environment
    /// (`T3-Sender-Thread`) so the peer can name where a message came from.
    async fn thread_title(&self, _caller: &CallerContext) -> Option<String> {
        None
    }

    /// `t3_environment_link`: puts a card in the calling thread asking the user to link another
    /// machine. Returns `{status:"pending", turnItemId}`; the outcome arrives as a message.
    async fn environment_link(
        &self,
        _caller: &CallerContext,
        _input: EnvironmentLinkInput,
    ) -> ToolResult {
        Err(unsupported("Asking the user to link an environment"))
    }

    /// Links, unlinks, lists and watches a thread's pull requests. The result is the tool's
    /// output (see `definitions.json`); the implementation checks the target thread against
    /// `caller.limits` for the tools that write.
    async fn thread_pull_requests(
        &self,
        _caller: &CallerContext,
        _call: PullRequestCall,
    ) -> ToolResult {
        Err(unsupported("Pull request tracking"))
    }

    /// Reads and writes issues in a project's tracker, and links them to a thread. The
    /// implementation checks the target thread against `caller.limits` for the link tools.
    async fn issues(&self, _caller: &CallerContext, _call: IssueCall) -> ToolResult {
        Err(unsupported("Issue tracking"))
    }

    /// `t3_pending_request` after access checks and required-field checks. Returns the action's
    /// result (`{requestIds}`, `{requestId, questions}` or `{sequence}`).
    async fn pending_request(
        &self,
        _caller: &CallerContext,
        _input: PendingRequestInput,
    ) -> ToolResult {
        Err(unsupported("Answering pending requests"))
    }

    /// `t3_queue` after access and write-field checks. Returns `{items, nextCursor}`, one
    /// entry or `{sequence}`.
    async fn queue(&self, _caller: &CallerContext, _input: QueueInput) -> ToolResult {
        Err(unsupported("Managing queued messages"))
    }

    /// `t3_thread_configure` after access and argument checks. `{threadId, modelSelection,
    /// runtimeMode, interactionMode}` for a read, `{sequence}` for a set.
    async fn thread_configure(
        &self,
        _caller: &CallerContext,
        _input: ThreadConfigureInput,
    ) -> ToolResult {
        Err(unsupported("Configuring threads"))
    }

    /// `t3_thread_transfer` after access and argument checks. Returns `{transfers}` or
    /// `{sequence, targetThreadId}`.
    async fn thread_transfer(
        &self,
        _caller: &CallerContext,
        _input: ThreadTransferInput,
    ) -> ToolResult {
        Err(unsupported("Moving context between threads"))
    }

    /// Renames a thread or regenerates its title.
    async fn thread_update(
        &self,
        _caller: &CallerContext,
        _input: ThreadUpdateInput,
    ) -> ToolResult {
        Err(unsupported("Updating threads"))
    }
}

fn unsupported(what: &str) -> McpFailure {
    McpFailure::new(
        FailureCode::OrchestrationError,
        format!("{what} is not supported by this server."),
    )
}
