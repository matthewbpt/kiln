//! The seam to the rest of the server: what the tools need from the orchestrator.
//!
//! Each method is one MCP tool. By the time it is called, the transport has authenticated the
//! caller, checked access and capability, validated the arguments against upstream's input
//! schema and routed `environmentId`. A method returns the tool's result as JSON in upstream's
//! output shape (`outputSchema` in `definitions.json`), or a declared [`McpFailure`].

use async_trait::async_trait;
use serde_json::Value;

use crate::caller::{CallerContext, Modes};
use crate::error::{FailureCode, McpFailure};
use crate::input::*;

pub type ToolResult = Result<Value, McpFailure>;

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

    async fn worktree_list(&self, caller: &CallerContext, input: WorktreeListInput) -> ToolResult;

    /// The calling thread's worktree.
    async fn worktree_status(&self, caller: &CallerContext) -> ToolResult;
}
