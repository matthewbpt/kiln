//! `t3_thread_transfer`: a thread forked with the command a client would send, and the context
//! transfers a thread is part of.

use kiln_mcp::input::{ThreadTransferInput, TransferAction};
use kiln_mcp::{CallerContext, McpFailure, Modes, ToolResult, assert_turn_within_limits};
use kiln_protocol::ids::ThreadId;
use kiln_protocol::orchestration::{Command, ForkSourcePoint, ThreadProjection};
use serde_json::{Value, json};

use crate::mcp_api::OrchestratorApi;
use crate::mcp_manage::{UNAVAILABLE, dispatch_failure, first_line, target_thread, within_limits};

impl OrchestratorApi {
    pub(crate) async fn thread_transfer_impl(
        &self,
        caller: &CallerContext,
        input: ThreadTransferInput,
    ) -> ToolResult {
        if input.action == TransferAction::Status {
            let thread_id = target_thread(caller, input.thread_id.as_ref())?;
            let projection = self.live_thread(&thread_id).await?;
            let transfers: Vec<Value> = projection
                .context_transfers
                .iter()
                .map(|transfer| {
                    json!({
                        "id": transfer.id,
                        "sourceThreadId": transfer.source_thread_id,
                        "targetThreadId": transfer.target_thread_id,
                        "status": transfer.status,
                    })
                })
                .collect();
            return Ok(json!({"transfers": transfers}));
        }

        // A write may not reach above the caller's limits, whichever thread it names.
        let own = caller.thread.as_ref().map(|t| &t.thread_id);
        for named in [&input.thread_id, &input.target_thread_id]
            .into_iter()
            .flatten()
            .filter(|named| Some(*named) != own)
        {
            if let Ok(projection) = self.live_thread(named).await {
                within_limits(caller, &projection)?;
            }
        }
        let source_id = target_thread(caller, input.thread_id.as_ref())?;
        let source = self.live_thread(&source_id).await?;
        let command_id = format!("mcp:{}", uuid::Uuid::new_v4());
        let source_point = input.source_point.unwrap_or(ForkSourcePoint::LatestStable);
        let mut command = json!({
            "commandId": command_id,
            "sourceThreadId": source_id,
            "sourcePoint": source_point,
            "createdBy": "agent",
            "creationSource": "mcp",
        });
        let target_id = if input.action == TransferAction::MergeBack {
            let target_id = input.target_thread_id.ok_or_else(|| {
                McpFailure::invalid_request("This action needs `targetThreadId`.")
            })?;
            self.live_thread(&target_id).await?;
            command["type"] = json!("thread.merge_back");
            target_id
        } else {
            command["type"] = json!("thread.fork");
            if let Some(title) = input
                .title
                .as_deref()
                .map(first_line)
                .filter(|title| !title.is_empty())
            {
                command["title"] = json!(title);
            }
            ThreadId::new(format!("{command_id}:fork"))
        };
        command["targetThreadId"] = json!(target_id);
        let command: Command = serde_json::from_value(command)
            .map_err(|_| McpFailure::orchestration_error(UNAVAILABLE))?;
        // Its user may have raised the source (the caller's own thread too) since the caller
        // began. The source supplies the context in either action.
        let thread = &self.live_thread(&source_id).await?.thread;
        assert_turn_within_limits(
            caller.limits,
            &source.thread.id,
            Modes {
                runtime_mode: thread.runtime_mode,
                interaction_mode: thread.interaction_mode,
            },
        )?;
        let dispatched = if input.action == TransferAction::MergeBack {
            self.orchestrator.dispatch_mcp_merge(command, caller).await
        } else {
            self.orchestrator.dispatch(command).await
        };
        match dispatched {
            Ok(done) => Ok(json!({"sequence": done.sequence, "targetThreadId": target_id})),
            Err(error) => Err(dispatch_failure(error)),
        }
    }

    /// The thread, if it exists and is not deleted.
    async fn live_thread(&self, thread_id: &ThreadId) -> Result<ThreadProjection, McpFailure> {
        self.orchestrator
            .projection(thread_id)
            .await
            .map_err(|_| McpFailure::orchestration_error(UNAVAILABLE))?
            .filter(|projection| projection.thread.deleted_at.is_none())
            .ok_or_else(|| McpFailure::thread_not_found("The thread was not found."))
    }
}

/// Check the same projections the merge decision reads, after checkpoint waiting and locking.
pub(crate) fn check_merge_access(
    caller: &CallerContext,
    source: Option<&ThreadProjection>,
    target: Option<&ThreadProjection>,
) -> Result<(), McpFailure> {
    let (Some(source), Some(target)) = (
        source.filter(|p| p.thread.deleted_at.is_none()),
        target.filter(|p| p.thread.deleted_at.is_none()),
    ) else {
        return Err(McpFailure::thread_not_found("The thread was not found."));
    };
    let own = caller.thread.as_ref().map(|thread| &thread.thread_id);
    for projection in [source, target] {
        let thread = &projection.thread;
        if Some(&thread.id) != own {
            within_limits(caller, projection)?;
        }
    }
    let source = &source.thread;
    assert_turn_within_limits(
        caller.limits,
        &source.id,
        Modes {
            runtime_mode: source.runtime_mode,
            interaction_mode: source.interaction_mode,
        },
    )
}
