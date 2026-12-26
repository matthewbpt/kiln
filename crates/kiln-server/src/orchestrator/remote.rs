//! Tasks delegated to a linked environment (`delegated_task.remote.*`): server-only commands, so
//! they are decided here from the domain's functions rather than through `dispatch`.

use kiln_domain::{RemoteTaskRequest, remote_complete, remote_request};
use kiln_protocol::ids::{CommandId, NodeId, ThreadId};
use kiln_protocol::orchestration::{ItemStatus, Subagent};

use super::{DispatchError, Orchestrator, UuidIds};

impl Orchestrator {
    /// Records a task running in a linked environment on the parent's live run. A retry of the
    /// same command id records nothing new.
    pub(crate) async fn record_remote_task(
        &self,
        parent_id: &ThreadId,
        request: RemoteTaskRequest,
    ) -> Result<(), DispatchError> {
        let _guard = self.lock_thread(parent_id.as_str()).await;
        let parent = self.require_projection(parent_id).await?;
        let caps = self.caps_of(&parent).await?;
        let plan = remote_request(&parent, &request, &caps, self.now(), &mut UuidIds)
            .map_err(|rejection| DispatchError::Rejected(rejection.to_string()))?;
        if !plan.events.is_empty() || !plan.effects.is_empty() {
            self.commit(Self::plan_commit(plan, parent_id, None))
                .await?;
        }
        Ok(())
    }

    /// Completes a remote task with what its thread there ended as, waking the parent as a
    /// finished child does. The first result stands.
    pub(crate) async fn complete_remote_task(
        &self,
        parent_id: &ThreadId,
        task_id: &NodeId,
        status: ItemStatus,
        result: String,
        executed_model: Option<String>,
    ) -> Result<(), DispatchError> {
        let _guard = self.lock_thread(parent_id.as_str()).await;
        let parent = self.require_projection(parent_id).await?;
        let caps = self.caps_of(&parent).await?;
        let command_id = CommandId::new(format!(
            "command:system:remote-task-completion:{}",
            kiln_protocol::ids::encode_part(task_id.as_str())
        ));
        let plan = remote_complete(
            &parent,
            task_id,
            status,
            result,
            executed_model,
            command_id,
            &caps,
            self.now(),
            &mut UuidIds,
        )
        .map_err(|rejection| DispatchError::Rejected(rejection.to_string()))?;
        if !plan.events.is_empty() || !plan.effects.is_empty() {
            self.commit(Self::plan_commit(plan, parent_id, None))
                .await?;
        }
        Ok(())
    }

    /// The remote tasks that still wait for a result, after a restart.
    pub(crate) async fn open_remote_tasks(
        &self,
    ) -> Result<Vec<(ThreadId, Subagent)>, DispatchError> {
        self.blocking(|store| store.open_remote_tasks()).await
    }

    async fn require_projection(
        &self,
        thread_id: &ThreadId,
    ) -> Result<kiln_protocol::orchestration::ThreadProjection, DispatchError> {
        self.projection(thread_id)
            .await?
            .ok_or_else(|| DispatchError::Rejected(format!("Thread {thread_id} was not found.")))
    }
}
