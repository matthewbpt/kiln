//! `delegate_task` with a linked environment as the target (`RemoteDelegation.ts`).
//!
//! The task runs there as a thread of its own: `t3_thread_launch` is forwarded with
//! `delegatedFrom`, and the task is recorded on the parent here with `remoteChild` set. A
//! *follower* per open task waits on the thread there (`t3_thread_wait`, re-armed within the
//! 45 s cap, backing off while the machine is unreachable) and, once its run ends, completes the
//! task here with the thread's last reply. The completion wakes the parent exactly as a local
//! child's does. Everything the follower needs is in the stored task, so a restarted server
//! follows its open tasks again ([`RemoteDelegation::resume`]).
//!
//! `isolation: "worktree"` (Kiln-only, LINK2) is sent only to a peer advertising
//! `kilnRemoteWorktreeTasks`; it starts the thread there in a new worktree from that project's
//! default branch on its origin. Any other peer refuses it here, as T3 does.
//!
//! A `t3_thread_send` from the parent to the thread of a finished task there records a follow-up
//! task here ([`RemoteDelegation::follow_up`]), followed and waking the parent like the first.
//!
//! Not built: the stop a cancel owes a peer that was unreachable when it was asked
//! (`stoppedThere`/`stopCount`).

use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use kiln_domain::{RemoteTaskChild, RemoteTaskRequest, with_executed_model_note};
use kiln_mcp::forward::{self, LINKED_ENVIRONMENTS_OFF};
use kiln_mcp::input::{DelegateTaskRequest, Isolation};
use kiln_mcp::{
    CallerContext, Capability, FailureCode, McpFailure, Modes, PeerForwarder, ToolResult,
};
use kiln_protocol::ids::{CommandId, NodeId, RunId, ThreadId, encode_part};
use kiln_protocol::orchestration::{ItemStatus, ModelSelection, Subagent, ThreadProjection};
use serde_json::{Map, Value, json};
use tokio::sync::watch;

use crate::mcp_api::OrchestratorApi;
use crate::orchestrator::{DispatchError, Orchestrator};

/// How long one wait on the thread there lasts: the cap forwarded waits are held to.
const FOLLOW_WAIT_MS: u64 = 45_000;
/// Reply pages scanned backwards for the run's answer before giving up.
const REPLY_PAGES: usize = 8;
/// What a task whose thread ended without any reply reports.
const NO_REPLY: &str = "The thread in the linked environment ended without a reply.";

/// How long the follower waits before asking an unreachable machine again.
#[derive(Clone, Copy, Debug)]
pub struct RetrySchedule {
    pub initial: Duration,
    pub max: Duration,
}

impl Default for RetrySchedule {
    fn default() -> Self {
        RetrySchedule {
            initial: Duration::from_secs(2),
            max: Duration::from_secs(5 * 60),
        }
    }
}

pub struct RemoteDelegation {
    orchestrator: Orchestrator,
    forwarder: Arc<dyn PeerForwarder>,
    /// Names the calling thread's title when a call is forwarded.
    api: OrchestratorApi,
    following: Mutex<HashSet<NodeId>>,
    shutdown: watch::Receiver<bool>,
    retry: RetrySchedule,
}

/// A refusal that retrying never changes: the link is gone or refuses us, or the thread there
/// is. Anything else (the machine asleep, a dropped route) is worth another try.
fn is_final(failure: &McpFailure) -> bool {
    matches!(
        failure.code,
        FailureCode::CapabilityDenied | FailureCode::ThreadNotFound | FailureCode::RunNotFound
    ) || failure
        .message
        .starts_with("This environment is not linked to")
}

fn terminal(status: &str) -> Option<ItemStatus> {
    match status {
        "completed" => Some(ItemStatus::Completed),
        "failed" => Some(ItemStatus::Failed),
        "cancelled" => Some(ItemStatus::Cancelled),
        "interrupted" => Some(ItemStatus::Interrupted),
        _ => None,
    }
}

fn orchestration(error: DispatchError) -> McpFailure {
    McpFailure::orchestration_error(error.to_string())
}

impl RemoteDelegation {
    pub(crate) fn new(
        orchestrator: Orchestrator,
        forwarder: Arc<dyn PeerForwarder>,
        shutdown: watch::Receiver<bool>,
        retry: RetrySchedule,
    ) -> Arc<Self> {
        Arc::new(RemoteDelegation {
            api: OrchestratorApi::new(orchestrator.clone()),
            orchestrator,
            forwarder,
            following: Mutex::new(HashSet::new()),
            shutdown,
            retry,
        })
    }

    fn enabled(&self) -> Result<(), McpFailure> {
        if self.forwarder.enabled() {
            Ok(())
        } else {
            Err(McpFailure::capability_denied(LINKED_ENVIRONMENTS_OFF))
        }
    }

    async fn call(
        &self,
        caller: &CallerContext,
        tool: &str,
        environment: &str,
        arguments: Value,
    ) -> ToolResult {
        let Value::Object(arguments) = arguments else {
            return Err(McpFailure::invalid_request("arguments must be an object"));
        };
        forward::forward(
            &self.api,
            Some(&*self.forwarder),
            caller,
            tool,
            environment,
            arguments,
        )
        .await
    }

    /// The remote project the task runs in: the one named, the parent's own id when the peer has
    /// it, or the peer's only project. (Matching by repository identity is not built here.)
    async fn resolve_project(
        &self,
        caller: &CallerContext,
        environment: &str,
        parent_project: &str,
        requested: Option<&str>,
    ) -> Result<String, McpFailure> {
        if let Some(requested) = requested {
            return Ok(requested.to_owned());
        }
        let mut projects: Vec<(String, String)> = Vec::new();
        let mut cursor = Value::from(0);
        while !cursor.is_null() {
            let listed = self
                .call(
                    caller,
                    "t3_project_list",
                    environment,
                    json!({"cursor": cursor, "limit": 100}),
                )
                .await?;
            for project in listed["projects"].as_array().into_iter().flatten() {
                projects.push((
                    project["id"].as_str().unwrap_or_default().to_owned(),
                    project["title"].as_str().unwrap_or_default().to_owned(),
                ));
            }
            cursor = listed["nextCursor"].clone();
        }
        if let Some((id, _)) = projects.iter().find(|(id, _)| id == parent_project) {
            return Ok(id.clone());
        }
        match projects.as_slice() {
            [(id, _)] => Ok(id.clone()),
            [] => Err(McpFailure::invalid_request(
                "The linked environment has no project to run the task in. Create one there first, or use t3_project_create with this environmentId.",
            )),
            many => Err(McpFailure::target_required(format!(
                "Pass target.projectId: the linked environment has several projects ({}). t3_project_list with this environmentId lists them.",
                many.iter()
                    .map(|(id, title)| format!("{title} ({id})"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ))),
        }
    }

    /// The instance there of the driver the caller named, preferring the one this thread runs on.
    async fn resolve_instance(
        &self,
        caller: &CallerContext,
        environment: &str,
        driver_kind: &str,
        named: Option<&str>,
        inherited: &str,
    ) -> Result<String, McpFailure> {
        let capabilities = self
            .call(caller, "orchestrator_capabilities", environment, json!({}))
            .await?;
        let providers = capabilities["providers"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        if let Some(named) = named {
            let found = providers
                .iter()
                .find(|p| p["providerInstanceId"].as_str() == Some(named));
            if let Some(found) = found
                && found["driverKind"].as_str() != Some(driver_kind)
            {
                return Err(McpFailure::invalid_request(format!(
                    "Provider instance {named} there uses driver {}, not {driver_kind}.",
                    found["driverKind"].as_str().unwrap_or("unknown")
                )));
            }
            return Ok(named.to_owned());
        }
        let candidates: Vec<&Value> = providers
            .iter()
            .filter(|p| {
                p["driverKind"].as_str() == Some(driver_kind) && p["canRunChildTask"] == true
            })
            .collect();
        candidates
            .iter()
            .find(|p| p["providerInstanceId"].as_str() == Some(inherited))
            .or(candidates.first())
            .and_then(|p| p["providerInstanceId"].as_str())
            .map(str::to_owned)
            .ok_or_else(|| {
                McpFailure::new(
                    FailureCode::ProviderUnavailable,
                    format!(
                        "No instance of driver {driver_kind} there can run a child task. orchestrator_capabilities with this environmentId lists its providers."
                    ),
                )
            })
    }

    /// Launches the task in `environment`, records it on the parent and follows it. Returns the
    /// task's id.
    pub(crate) async fn delegate(
        self: &Arc<Self>,
        caller: &CallerContext,
        request: &DelegateTaskRequest,
        parent: &ThreadProjection,
        parent_run: &RunId,
        parent_node: &NodeId,
        environment: &str,
    ) -> Result<NodeId, McpFailure> {
        self.enabled()?;
        let link = self.forwarder.link_info(environment).await.ok_or_else(|| {
            McpFailure::invalid_request(format!(
                "This environment is not linked to {environment}. t3_environment_links lists the linked ones."
            ))
        })?;
        let worktree = request.isolation == Isolation::Worktree;
        if worktree
            && !self
                .forwarder
                .peer_capability(environment, forward::KILN_REMOTE_WORKTREE_TASKS)
                .await?
        {
            return Err(McpFailure::invalid_request(format!(
                "{} does not support tasks in a worktree of their own (it is a T3 Code server or an older Kiln), so a task there runs in that project's checkout. Omit isolation, or use t3_thread_launch with environmentId ({environment}) and a worktree workspaceStrategy (that thread is not a task: its completion will not wake you).",
                link.label
            )));
        }
        let target = request.target.clone().unwrap_or_default();
        let inherited = &parent.thread.model_selection;
        let instance = match target.driver_kind.as_deref() {
            None => target
                .provider_instance_id
                .clone()
                .unwrap_or_else(|| inherited.instance_id.to_string()),
            Some(kind) => {
                self.resolve_instance(
                    caller,
                    environment,
                    kind,
                    target.provider_instance_id.as_deref(),
                    inherited.instance_id.as_str(),
                )
                .await?
            }
        };
        let same_instance = instance == inherited.instance_id.as_str();
        let model = target
            .model
            .clone()
            .or_else(|| same_instance.then(|| inherited.model.clone()))
            .ok_or_else(|| {
                McpFailure::target_required(
                    "Pass target.model from orchestrator_capabilities with this environmentId.",
                )
            })?;
        // The other side cannot see that this thread already runs in an agent's own mode, so
        // inherited options (which may pick one) travel only between full-access ends.
        let both_full = parent.thread.runtime_mode
            == kiln_protocol::orchestration::RuntimeMode::FullAccess
            && link.access == kiln_protocol::peer::McpClientAccess::FullAccess;
        let options = target.selection_options().or_else(|| {
            (same_instance && model == inherited.model && both_full)
                .then(|| inherited.options.clone())
                .flatten()
        });
        let mut selection = json!({"instanceId": instance, "model": model});
        if let Some(options) = options {
            selection["options"] = options;
        }
        let project = self
            .resolve_project(
                caller,
                environment,
                parent.thread.project_id.as_str(),
                target.project_id.as_ref().map(|id| id.as_str()),
            )
            .await?;
        let key = request
            .client_request_id
            .clone()
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let title = request
            .title
            .clone()
            .unwrap_or_else(|| parent.thread.title.clone());
        let mut launch = json!({
            "projectId": project,
            "title": title,
            "modelSelection": selection,
            "message": request.task,
            "clientRequestId": format!("delegate:{}:{key}", parent.thread.id),
            // The thread there shows it is this thread's subagent, with a way back.
            "delegatedFrom": {
                "environmentId": self.orchestrator.environment_id(),
                "threadId": parent.thread.id,
                "title": parent.thread.title,
            },
        });
        if worktree {
            // Kiln-only (LINK2): the peer picks its project's default branch on its origin.
            // This checkout's commits are not there, so it cannot branch from them.
            launch[forward::KILN_ISOLATION_FIELD] = json!("worktree");
        }
        let launched = self
            .call(caller, "t3_thread_launch", environment, launch)
            .await?;
        let remote_thread = launched["threadId"]
            .as_str()
            .ok_or_else(|| McpFailure::orchestration_error("The launch there returned no thread."))?
            .to_owned();
        let remote = RemoteTaskChild {
            environment_id: environment.into(),
            thread_id: remote_thread.as_str().into(),
            label: link.label.clone(),
            title: Some(title),
            run_id: launched["runId"].as_str().map(RunId::from),
        };
        let model_selection =
            serde_json::from_value::<ModelSelection>(launched["modelSelection"].clone())
                .or_else(|_| serde_json::from_value(selection))
                .map_err(|e| McpFailure::orchestration_error(e.to_string()))?;
        let command_id = CommandId::new(format!(
            "command:mcp:{}:remote-delegate:{}",
            encode_part(&caller.request_namespace),
            encode_part(&key)
        ));
        let record = RemoteTaskRequest {
            command_id: command_id.clone(),
            parent_run_id: parent_run.clone(),
            parent_node_id: parent_node.clone(),
            task: request.task.clone(),
            title: request.title.clone(),
            driver: "remote".into(),
            model_selection,
            remote_child: remote.clone(),
            completion_wake: Some(request.completion_wake),
        };
        if let Err(error) = self
            .orchestrator
            .record_remote_task(&parent.thread.id, record)
            .await
        {
            tracing::warn!(parent = %parent.thread.id, %error, "recording a remote task failed");
            // Nothing here follows a thread the task was never recorded for.
            let stopped = self
                .call(
                    caller,
                    "t3_thread_interrupt",
                    environment,
                    json!({"threadId": remote_thread, "stop": true}),
                )
                .await;
            if let Err(failure) = stopped {
                tracing::warn!(?failure, "could not stop the thread of an unrecorded task");
            }
            return Err(McpFailure::orchestration_error(
                "Unable to record the delegated task.",
            ));
        }
        let task_id = kiln_protocol::ids::delegated_task_node(&command_id);
        self.follow(parent.thread.id.clone(), task_id.clone());
        Ok(task_id)
    }

    /// After `t3_thread_send` to `environment` answered `sent` (`RemoteDelegation.followUp`): a
    /// send from a thread here that started or queued a run on a thread there whose task here has
    /// finished records a new task for that run, as a send to a finished local child does, and
    /// follows it. Returns `sent`, with the task's `taskId` when one was recorded. A steer joins
    /// a run that is already some task's, or no one's, so it records nothing.
    pub(crate) async fn follow_up(
        self: &Arc<Self>,
        caller: &CallerContext,
        environment: &str,
        send: kiln_mcp::ForwardedSend,
        mut sent: Value,
    ) -> ToolResult {
        let Some(thread) = &caller.thread else {
            return Ok(sent);
        };
        if !matches!(sent["delivery"].as_str(), Some("started" | "queued")) {
            return Ok(sent);
        }
        let (Some(remote_thread), Some(message_id)) =
            (sent["threadId"].as_str(), sent["messageId"].as_str())
        else {
            return Ok(sent);
        };
        let parent_id = thread.thread_id.clone();
        let Ok(Some(parent)) = self.orchestrator.projection(&parent_id).await else {
            return Ok(sent);
        };
        let is_there = |child: &RemoteTaskChild| {
            child.environment_id.as_str() == environment
                && child.thread_id.as_str() == remote_thread
        };
        let Some((finished, child)) = parent.subagents.iter().find_map(|task| {
            let child = RemoteTaskChild::of(task).filter(is_there)?;
            task.result.is_some().then_some((task, child))
        }) else {
            return Ok(sent);
        };
        // Bound as a follow-up is: the caller's own run may have ended (a background caller).
        let (Some(parent_run), Some(model)) = (
            kiln_domain::follow_up_owner_run(&parent.runs),
            finished.model.clone(),
        ) else {
            return Ok(sent);
        };
        let Some(parent_node) = parent_run.root_node_id.clone() else {
            return Ok(sent);
        };
        // The message id there is the send's, so a retry that reached the same send records once.
        let command_id = CommandId::new(format!(
            "command:remote-followup:{}:{}:{}",
            encode_part(parent_id.as_str()),
            encode_part(environment),
            encode_part(message_id)
        ));
        let record = RemoteTaskRequest {
            command_id: command_id.clone(),
            parent_run_id: parent_run.id.clone(),
            parent_node_id: parent_node,
            task: send.message,
            title: finished.title.clone(),
            driver: finished.driver.clone(),
            model_selection: ModelSelection {
                instance_id: finished.provider_instance_id.clone(),
                model,
                options: None,
            },
            remote_child: RemoteTaskChild {
                environment_id: environment.into(),
                thread_id: remote_thread.into(),
                label: child.label,
                title: None,
                run_id: sent["runId"].as_str().map(RunId::from),
            },
            completion_wake: Some(kiln_protocol::orchestration::CompletionWake::Always),
        };
        if let Err(error) = self
            .orchestrator
            .record_remote_task(&parent_id, record)
            .await
        {
            tracing::warn!(parent = %parent_id, %error, "recording a remote follow-up failed");
            return Err(McpFailure::orchestration_error(
                if send.client_request_id.is_none() {
                    "The message was sent, but its task was not recorded; read the thread for its answer instead of sending it again."
                } else {
                    "The message was sent, but its task was not recorded; send it again with the same clientRequestId to record it."
                },
            ));
        }
        let task_id = kiln_protocol::ids::delegated_task_node(&command_id);
        self.follow(parent_id, task_id.clone());
        sent["taskId"] = json!(task_id);
        Ok(sent)
    }

    /// Stops a task that has no result yet: its wake is disposed, its thread there is stopped,
    /// and the task ends as cancelled here.
    pub(crate) async fn cancel(
        &self,
        caller: &CallerContext,
        parent: &ThreadProjection,
        task: &Subagent,
        reason: Option<String>,
    ) -> Result<(), McpFailure> {
        let remote = RemoteTaskChild::of(task)
            .ok_or_else(|| McpFailure::invalid_request("The task is not remote."))?;
        let dispose: kiln_protocol::orchestration::Command = serde_json::from_value(json!({
            "type": "delegated_task.completion-delivery.dispose",
            "commandId": format!("mcp:dispose:{}:{}", encode_part(task.id.as_str()), uuid::Uuid::new_v4()),
            "parentThreadId": parent.thread.id,
            "taskId": task.id,
        }))
        .map_err(|e| McpFailure::orchestration_error(e.to_string()))?;
        self.orchestrator
            .dispatch(dispose)
            .await
            .map_err(orchestration)?;
        let mut arguments = json!({"threadId": remote.thread_id, "stop": true});
        if let Some(reason) = &reason {
            arguments["reason"] = json!(reason);
        }
        // With Linked environments off the stop cannot be sent; the task still ends here.
        let stopped = match self.enabled() {
            Ok(()) => {
                self.call(
                    caller,
                    "t3_thread_interrupt",
                    remote.environment_id.as_str(),
                    arguments,
                )
                .await
            }
            Err(failure) => Err(failure),
        };
        if let Err(failure) = stopped {
            // The task still ends here; a stop that did not arrive is not retried (see module docs).
            tracing::warn!(task = %task.id, ?failure, "could not stop the thread of a cancelled task");
        }
        self.orchestrator
            .complete_remote_task(
                &parent.thread.id,
                &task.id,
                ItemStatus::Cancelled,
                reason.unwrap_or_else(|| "The task was stopped.".into()),
                None,
            )
            .await
            .map_err(orchestration)
    }

    /// Follows every task a previous run left open.
    pub(crate) async fn resume(self: &Arc<Self>) {
        match self.orchestrator.open_remote_tasks().await {
            Ok(tasks) => {
                for (parent, task) in tasks {
                    self.follow(parent, task.id);
                }
            }
            Err(error) => tracing::warn!(%error, "could not list open remote tasks"),
        }
    }

    /// Starts the task's follower unless one runs.
    pub(crate) fn follow(self: &Arc<Self>, parent: ThreadId, task: NodeId) {
        if !self.following.lock().unwrap().insert(task.clone()) {
            return;
        }
        let this = self.clone();
        tokio::spawn(async move {
            let mut shutdown = this.shutdown.clone();
            tokio::select! {
                () = this.follow_until_done(&parent, &task) => {}
                _ = shutdown.wait_for(|stop| *stop) => {}
            }
            this.following.lock().unwrap().remove(&task);
        });
    }

    /// The acting identity of a follower: the parent thread, at its own modes.
    fn follow_caller(&self, parent: &ThreadProjection) -> CallerContext {
        CallerContext {
            environment_id: self.orchestrator.environment_id().into(),
            thread: Some(kiln_mcp::ThreadCaller {
                thread_id: parent.thread.id.clone(),
                project_id: parent.thread.project_id.clone(),
                provider_session_id: format!("remote-task:{}", parent.thread.id),
            }),
            client: None,
            link_origin: None,
            links_enabled: true,
            limits: Modes {
                runtime_mode: parent.thread.runtime_mode,
                interaction_mode: parent.thread.interaction_mode,
            },
            capabilities: Capability::defaults(),
            request_namespace: format!("remote-task:{}", parent.thread.id),
        }
    }

    async fn open_task(
        &self,
        parent_id: &ThreadId,
        task_id: &NodeId,
    ) -> Option<(ThreadProjection, Subagent)> {
        let parent = self.orchestrator.projection(parent_id).await.ok()??;
        let task = parent.subagents.iter().find(|t| &t.id == task_id)?.clone();
        Some((parent, task))
    }

    async fn follow_until_done(&self, parent_id: &ThreadId, task_id: &NodeId) {
        let mut delay = self.retry.initial;
        loop {
            let Some((parent, task)) = self.open_task(parent_id, task_id).await else {
                return;
            };
            if task.result.is_some() || parent.thread.deleted_at.is_some() {
                return;
            }
            let Some(remote) = RemoteTaskChild::of(&task) else {
                return;
            };
            let caller = self.follow_caller(&parent);
            match self.follow_once(&caller, parent_id, &task, &remote).await {
                Step::Again => delay = self.retry.initial,
                Step::Done => return,
                Step::Retry(failure) => {
                    tracing::debug!(task = %task_id, ?failure, ?delay, "remote task unreachable");
                    tokio::time::sleep(delay).await;
                    delay = (delay * 2).min(self.retry.max);
                }
            }
        }
    }

    /// One wait on the thread there.
    async fn follow_once(
        &self,
        caller: &CallerContext,
        parent_id: &ThreadId,
        task: &Subagent,
        remote: &RemoteTaskChild,
    ) -> Step {
        let environment = remote.environment_id.as_str();
        let mut arguments = json!({
            "threadId": remote.thread_id,
            "timeoutMs": FOLLOW_WAIT_MS,
            // A thread there whose run ended may still wait on its own tasks to wake it for
            // the answer, which a task here waits for too. An older peer ignores this.
            "untilDelegatedWorkSettled": true,
        });
        if let Some(run) = &remote.run_id {
            arguments["runId"] = json!(run);
        }
        let waited = match self
            .call(caller, "t3_thread_wait", environment, arguments)
            .await
        {
            Ok(waited) => waited,
            Err(failure) if is_final(&failure) => {
                return self
                    .finish(parent_id, task, ItemStatus::Failed, failure.message, None)
                    .await;
            }
            Err(failure) => return Step::Retry(failure),
        };
        if waited["timedOut"] == true {
            return Step::Again;
        }
        let status = waited["status"].as_str().unwrap_or_default();
        let Some(status) = terminal(status) else {
            // A peer that answered without a result (say it ignored the wait) is not hammered.
            tokio::time::sleep(Duration::from_secs(1)).await;
            return Step::Again;
        };
        let result_run = waited["resultRun"]["runId"]
            .as_str()
            .or_else(|| waited["runId"].as_str())
            .map(RunId::from);
        let failed = status == ItemStatus::Failed;
        let LastReply { text, ran } = match self
            .last_reply(caller, remote, result_run.as_ref(), failed)
            .await
        {
            Ok(reply) => reply,
            Err(failure) if is_final(&failure) => LastReply::default(),
            Err(failure) => return Step::Retry(failure),
        };
        let executed_model = ran.as_ref().and_then(|ran| ran.executed_model.clone());
        let text = match text {
            Some(text) => match &ran {
                Some(ran) => with_executed_model_note(
                    text,
                    &ran.requested_model,
                    ran.executed_model.as_deref(),
                ),
                None => text,
            },
            None if failed => "The run in the linked environment failed.".into(),
            None => NO_REPLY.into(),
        };
        self.finish(parent_id, task, status, text, executed_model)
            .await
    }

    async fn finish(
        &self,
        parent_id: &ThreadId,
        task: &Subagent,
        status: ItemStatus,
        text: String,
        executed_model: Option<String>,
    ) -> Step {
        match self
            .orchestrator
            .complete_remote_task(parent_id, &task.id, status, text, executed_model)
            .await
        {
            Ok(()) | Err(DispatchError::Rejected(_)) => Step::Done,
            Err(error) => Step::Retry(orchestration(error)),
        }
    }

    /// The last assistant message `run` gave on the thread there, which is its result, read
    /// whole however long it is. Scans the newest page first, then earlier ones. A failed run
    /// reports its error (from the activity view) in preference to an earlier reply.
    async fn last_reply(
        &self,
        caller: &CallerContext,
        remote: &RemoteTaskChild,
        run: Option<&RunId>,
        failed: bool,
    ) -> Result<LastReply, McpFailure> {
        let environment = remote.environment_id.as_str();
        let mut before: Option<Value> = None;
        let mut ran = None;
        for _ in 0..REPLY_PAGES {
            let mut arguments = Map::new();
            arguments.insert("threadId".into(), json!(remote.thread_id));
            arguments.insert(
                "view".into(),
                json!(if failed { "activity" } else { "messages" }),
            );
            arguments.insert("limit".into(), json!(100));
            arguments.insert("runLimit".into(), json!(50));
            arguments.insert("maxCharsPerItem".into(), json!(20_000));
            if let Some(before) = &before {
                arguments.insert("beforePosition".into(), before.clone());
            }
            let read = self
                .call(
                    caller,
                    "t3_thread_read",
                    environment,
                    Value::Object(arguments),
                )
                .await?;
            ran = ran.or_else(|| run_models(&read, run?));
            let items = read["items"].as_array().cloned().unwrap_or_default();
            let of_run =
                |item: &&Value| run.is_none_or(|run| item["runId"].as_str() == Some(run.as_str()));
            let found = failed
                .then(|| {
                    items
                        .iter()
                        .rev()
                        .filter(of_run)
                        .find(|item| item["type"] == "error" && item["text"].is_string())
                })
                .flatten()
                .or_else(|| {
                    items
                        .iter()
                        .rev()
                        .filter(of_run)
                        .find(|item| item["type"] == "assistant_message")
                });
            if let Some(item) = found {
                let mut text = item["text"].as_str().unwrap_or_default().to_owned();
                let mut next = item["nextTextOffset"].clone();
                // A reply longer than one read comes back in pieces.
                while let (Some(offset), Some(id)) = (next.as_u64(), item["itemId"].as_str()) {
                    let more = self
                        .call(
                            caller,
                            "t3_thread_read",
                            environment,
                            json!({"threadId": remote.thread_id, "itemId": id,
                                   "textOffset": offset, "maxCharsPerItem": 20_000}),
                        )
                        .await?;
                    let piece = &more["items"][0];
                    text.push_str(piece["text"].as_str().unwrap_or_default());
                    next = piece["nextTextOffset"].clone();
                }
                return Ok(LastReply {
                    text: Some(text),
                    ran,
                });
            }
            match read["earlierPosition"].clone() {
                Value::Null => break,
                position => before = Some(position),
            }
        }
        Ok(LastReply { text: None, ran })
    }
}

/// What a run on the thread there answered, and the models `t3_thread_read` says of it.
#[derive(Default)]
struct LastReply {
    text: Option<String>,
    ran: Option<RunModels>,
}

struct RunModels {
    requested_model: String,
    /// `None` also from a peer that does not say.
    executed_model: Option<String>,
}

fn run_models(read: &Value, run: &RunId) -> Option<RunModels> {
    let runs = read["recentRuns"].as_array()?;
    let run = runs
        .iter()
        .find(|r| r["runId"].as_str() == Some(run.as_str()))?;
    Some(RunModels {
        requested_model: run["model"].as_str()?.to_owned(),
        executed_model: run["executedModel"].as_str().map(str::to_owned),
    })
}

enum Step {
    /// Wait again.
    Again,
    /// The task has its result (or cannot get one).
    Done,
    /// The machine did not answer, or the result could not be written; try again later.
    Retry(McpFailure),
}

/// What a recorded task shows `delegate_task` and `task_status` callers (the shape a local
/// child's result has, built from the stored task alone).
pub(crate) fn task_json(task: &Subagent, remote: &RemoteTaskChild, link: &str) -> Value {
    let status = crate::mcp_api::status_name(task.status);
    let is_terminal = terminal(&status).is_some();
    let status = match status.as_str() {
        "pending" => "queued".to_owned(),
        "idle" => "waiting".to_owned(),
        _ => status,
    };
    let mut result = json!({
        "taskId": task.id,
        "childThreadId": null,
        "remoteChild": {
            "environmentId": remote.environment_id,
            "threadId": remote.thread_id,
            "label": remote.label,
        },
        "link": link,
        "childRunId": remote.run_id,
        "childNodeId": task.id,
        "status": status,
        "workState": if is_terminal { "result_available" } else { "working" },
        "hasPendingChildRuns": false,
        "latestTerminalRunId": null,
        "latestTerminalStatus": if is_terminal { json!(status) } else { Value::Null },
        "latestTerminalSummary": task.result,
        "latestTerminalResultContextTransferId": null,
        "providerInstanceId": task.provider_instance_id,
        "model": task.model,
        "executedModel": task.executed_model,
        "summary": task.result,
        "resultContextTransferId": null,
        "hasPendingQuestion": false,
        "pendingApproval": null,
        "waitTimedOut": false,
    });
    if !is_terminal {
        result["next"] = json!(
            "Completion wakes this thread. Do not wait on it or poll it. Continue other work, and end your turn when none is left."
        );
    }
    result
}
