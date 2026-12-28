//! An in-memory [`T3Api`] for tests: records every call with its caller and returns
//! schema-valid results from a few seeded threads.

use std::sync::Mutex;

use async_trait::async_trait;
use kiln_protocol::ids::{NodeId, ProjectId, ThreadId};
use kiln_protocol::orchestration::{CompletionWake, LinkOrigin};
use serde_json::{Value, json};

use crate::access::assert_target_within_limits;
use crate::api::{T3Api, ToolResult};
use crate::caller::{CallerContext, Modes};
use crate::error::McpFailure;
use crate::fence::assert_same_link;
use crate::input::*;

/// One call the fake received.
#[derive(Clone, Debug)]
pub struct Call {
    pub tool: &'static str,
    pub caller: CallerContext,
    /// The typed input, as JSON. `Null` for tools without input.
    pub input: Value,
    /// The modes `thread_launch` was told to start at.
    pub modes: Option<Modes>,
}

#[derive(Clone, Debug)]
pub struct FakeThread {
    pub id: ThreadId,
    pub project_id: ProjectId,
    pub title: String,
    pub modes: Modes,
}

/// A delegated task the fake tracks.
#[derive(Clone, Debug)]
pub struct FakeTask {
    pub id: NodeId,
    /// `starting`, `running`, or a terminal status.
    pub status: String,
    pub summary: Option<String>,
    pub wake: CompletionWake,
    /// A terminal result was read, so it must not wake the parent again.
    pub delivered: bool,
}

struct State {
    /// The link that started a thread, when one did (`linkOrigin`).
    link_origins: std::collections::HashMap<ThreadId, LinkOrigin>,
    tasks: Vec<FakeTask>,
    calls: Vec<Call>,
    threads: Vec<FakeThread>,
    failure: Option<McpFailure>,
    launched: u32,
}

pub struct FakeT3Api {
    environment_id: String,
    state: Mutex<State>,
}

impl FakeT3Api {
    pub fn new(environment_id: impl Into<String>) -> Self {
        FakeT3Api {
            environment_id: environment_id.into(),
            state: Mutex::new(State {
                link_origins: Default::default(),
                tasks: Vec::new(),
                calls: Vec::new(),
                threads: Vec::new(),
                failure: None,
                launched: 0,
            }),
        }
    }

    pub fn add_thread(&self, thread: FakeThread) {
        self.state.lock().unwrap().threads.push(thread);
    }

    /// The thread was started through a peer link.
    pub fn set_link_origin(&self, thread: &str, origin: LinkOrigin) {
        self.state
            .lock()
            .unwrap()
            .link_origins
            .insert(thread.into(), origin);
    }

    /// The `linkOrigin` a thread was stamped with.
    pub fn link_origin(&self, thread: &str) -> Option<LinkOrigin> {
        self.state
            .lock()
            .unwrap()
            .link_origins
            .get(&ThreadId::from(thread))
            .cloned()
    }

    /// Refuses a fenced caller's change to a thread its link did not start.
    fn assert_same_link(
        &self,
        caller: &CallerContext,
        target: &ThreadId,
    ) -> Result<(), McpFailure> {
        let state = self.state.lock().unwrap();
        assert_same_link(caller, state.link_origins.get(target))
    }

    /// The next call, whichever tool, fails with `failure`.
    pub fn fail_next(&self, failure: McpFailure) {
        self.state.lock().unwrap().failure = Some(failure);
    }

    /// The task with `id`, as the fake holds it.
    pub fn task(&self, id: &str) -> FakeTask {
        self.state
            .lock()
            .unwrap()
            .tasks
            .iter()
            .find(|task| task.id.as_str() == id)
            .cloned()
            .unwrap_or_else(|| panic!("no task {id}"))
    }

    /// The child of a task ends with `status` and `summary`.
    pub fn finish_task(&self, id: &str, status: &str, summary: &str) {
        let mut state = self.state.lock().unwrap();
        let task = state
            .tasks
            .iter_mut()
            .find(|task| task.id.as_str() == id)
            .unwrap_or_else(|| panic!("no task {id}"));
        task.status = status.to_owned();
        task.summary = Some(summary.to_owned());
    }

    fn task_result(&self, task: &FakeTask, wait_timed_out: bool) -> Value {
        let terminal = !matches!(task.status.as_str(), "starting" | "running");
        let child = format!("child-of-{}", task.id);
        let mut result = json!({
            "taskId": task.id, "childThreadId": child, "childRunId": format!("run-of-{child}"),
            "childNodeId": task.id, "status": task.status,
            "workState": if terminal { "result_available" } else { "working" },
            "hasPendingChildRuns": false,
            "latestTerminalRunId": terminal.then(|| format!("run-of-{child}")),
            "latestTerminalStatus": terminal.then(|| task.status.clone()),
            "latestTerminalSummary": task.summary.clone().filter(|_| terminal),
            "latestTerminalResultContextTransferId": null,
            "providerInstanceId": "claudeAgent", "model": "claude-sonnet-5-5",
            "summary": task.summary.clone().filter(|_| terminal),
            "resultContextTransferId": null, "hasPendingQuestion": false, "pendingApproval": null,
            "waitTimedOut": wait_timed_out,
            "link": format!("[{child}](t3-thread://v2/{}/{child})", self.environment_id),
        });
        if !terminal {
            result["next"] = json!(
                "Completion wakes this thread. Do not wait on it or poll it. Continue other work, and end your turn when none is left."
            );
        }
        result
    }

    fn read_task(&self, id: &NodeId, wait_timed_out: bool) -> Result<Value, McpFailure> {
        let mut state = self.state.lock().unwrap();
        let task = state
            .tasks
            .iter_mut()
            .find(|task| &task.id == id)
            .ok_or_else(|| {
                McpFailure::new(
                    crate::FailureCode::TaskNotFound,
                    format!("Delegated task {id} was not found."),
                )
            })?;
        if !matches!(task.status.as_str(), "starting" | "running") {
            // Reading a terminal result marks it delivered.
            task.delivered = true;
        }
        let task = task.clone();
        drop(state);
        Ok(self.task_result(&task, wait_timed_out))
    }

    pub fn calls(&self) -> Vec<Call> {
        self.state.lock().unwrap().calls.clone()
    }

    pub fn last_call(&self) -> Call {
        self.calls().pop().expect("the fake received no call")
    }

    fn record(
        &self,
        tool: &'static str,
        caller: &CallerContext,
        input: impl serde::Serialize,
        modes: Option<Modes>,
    ) -> Result<(), McpFailure> {
        let mut state = self.state.lock().unwrap();
        state.calls.push(Call {
            tool,
            caller: caller.clone(),
            input: serde_json::to_value(input).unwrap_or(Value::Null),
            modes,
        });
        match state.failure.take() {
            Some(failure) => Err(failure),
            None => Ok(()),
        }
    }

    fn thread(&self, id: &ThreadId) -> Result<FakeThread, McpFailure> {
        self.state
            .lock()
            .unwrap()
            .threads
            .iter()
            .find(|t| &t.id == id)
            .cloned()
            .ok_or_else(|| McpFailure::thread_not_found(format!("Thread {id} was not found.")))
    }

    /// `threadId`, or the calling thread.
    fn target_thread(
        &self,
        caller: &CallerContext,
        thread_id: Option<&ThreadId>,
    ) -> Result<ThreadId, McpFailure> {
        thread_id
            .cloned()
            .or_else(|| caller.thread.as_ref().map(|t| t.thread_id.clone()))
            .ok_or_else(|| McpFailure::target_required("Pass threadId."))
    }

    fn thread_item(thread: &FakeThread) -> Value {
        json!({
            "threadId": thread.id, "projectId": thread.project_id, "title": thread.title,
            "createdBy": "user", "creationSource": "web", "status": "idle",
            "latestRunId": null, "providerInstanceId": "claudeAgent", "model": "claude-sonnet-5-5",
            "runtimeMode": thread.modes.runtime_mode, "interactionMode": thread.modes.interaction_mode,
            "linkedPullRequest": null, "settled": false, "settledAt": null, "snoozed": false,
            "snoozedUntil": null, "parentThreadId": null, "relationshipToParent": null,
            "itemCount": 0, "createdAt": "2026-01-01T00:00:00.000Z", "updatedAt": "2026-01-01T00:00:00.000Z",
        })
    }
}

#[async_trait]
impl T3Api for FakeT3Api {
    async fn orchestrator_capabilities(
        &self,
        caller: &CallerContext,
        input: CapabilitiesInput,
    ) -> ToolResult {
        self.record("orchestrator_capabilities", caller, input, None)?;
        Ok(json!({
            "parentThreadId": caller.thread.as_ref().map(|t| &t.thread_id),
            "inheritedProviderInstanceId": null, "inheritedModel": null,
            "runtimeMode": caller.limits.runtime_mode,
            "interactionMode": caller.limits.interaction_mode,
            "providers": [{
                "providerInstanceId": "claudeAgent", "driverKind": "claudeAgent",
                "displayName": "Claude", "models": [{"id": "claude-sonnet-5-5"}],
                "canRunChildTask": true, "canRunCrossProviderChildTask": true, "constraints": [],
            }],
            "features": {
                "appOwnedSubagents": true, "asyncPolling": true, "cancellation": true,
                "batchThreadCreation": true, "threadManagement": true, "incrementalThreadRead": true,
                "scheduledTasks": false, "maxBatchThreads": 20,
            },
        }))
    }

    async fn environment_read(&self, caller: &CallerContext) -> ToolResult {
        self.record("t3_environment_read", caller, Value::Null, None)?;
        Ok(json!({
            "environmentId": self.environment_id, "label": "Fake", "serverVersion": "0.0.0",
            "platform": {"os": "linux", "arch": "x64"},
            "preferences": {
                "backgroundActivity": {"profile": "balanced"},
                "sourceControlWritingStyle": {
                    "mode": "repo_conventions", "followChangeRequestTemplates": true,
                    "customInstructions": "", "truncated": false,
                },
            },
        }))
    }

    async fn project_list(&self, caller: &CallerContext, input: ProjectListInput) -> ToolResult {
        self.record("t3_project_list", caller, input, None)?;
        Ok(json!({"projects": [], "nextCursor": null}))
    }

    async fn project_read(&self, caller: &CallerContext, input: ProjectReadInput) -> ToolResult {
        self.record("t3_project_read", caller, &input, None)?;
        Err(McpFailure::invalid_request(format!(
            "Project {} was not found.",
            input.project_id
        )))
    }

    async fn assert_live_caller(&self, _caller: &CallerContext) -> Result<(), McpFailure> {
        Ok(())
    }

    async fn project_mutate(&self, caller: &CallerContext, mutation: Value) -> ToolResult {
        let tool = match mutation["type"].as_str() {
            Some("project.create") => "t3_project_create",
            Some("project.update") => "t3_project_update",
            _ => "t3_project_delete",
        };
        self.record(tool, caller, mutation, None)?;
        Ok(Value::Null)
    }

    async fn project_clone(&self, caller: &CallerContext, input: ProjectCloneInput) -> ToolResult {
        self.record("t3_project_clone", caller, input, None)?;
        Ok(Value::Null)
    }

    async fn thread_list(&self, caller: &CallerContext, input: ThreadListInput) -> ToolResult {
        self.record("t3_thread_list", caller, &input, None)?;
        let project = input
            .project_id
            .clone()
            .or_else(|| caller.thread.as_ref().map(|t| t.project_id.clone()));
        let threads: Vec<Value> = self
            .state
            .lock()
            .unwrap()
            .threads
            .iter()
            .filter(|t| input.all_projects == Some(true) || Some(&t.project_id) == project.as_ref())
            .map(Self::thread_item)
            .collect();
        Ok(json!({
            "projectId": project,
            "currentThreadId": caller.thread.as_ref().map(|t| &t.thread_id),
            "total": threads.len(), "threads": threads, "nextCursor": null,
        }))
    }

    async fn thread_read(&self, caller: &CallerContext, input: ThreadReadInput) -> ToolResult {
        self.record("t3_thread_read", caller, &input, None)?;
        let thread = self.thread(&input.thread_id)?;
        let mut item = Self::thread_item(&thread);
        let object = item.as_object_mut().unwrap();
        for (key, value) in [
            ("activeRunId", Value::Null),
            ("titleRegeneration", Value::Null),
            ("branch", Value::Null),
            ("worktreePath", Value::Null),
            ("runCount", json!(0)),
            ("pendingRequestCount", json!(0)),
            ("archived", json!(false)),
        ] {
            object.insert(key.into(), value);
        }
        Ok(json!({
            "thread": item, "recentRuns": [], "items": [], "nextPosition": null, "hasMore": false,
        }))
    }

    async fn thread_launch(
        &self,
        caller: &CallerContext,
        input: ThreadLaunchInput,
        modes: Modes,
    ) -> ToolResult {
        self.record("t3_thread_launch", caller, &input, Some(modes))?;
        let project = input
            .project_id
            .clone()
            .or_else(|| caller.thread.as_ref().map(|t| t.project_id.clone()))
            .ok_or_else(|| {
                McpFailure::target_required(
                    "Pass projectId: this MCP client is not running inside a T3 thread.",
                )
            })?;
        let mut state = self.state.lock().unwrap();
        state.launched += 1;
        let id = ThreadId::new(format!("mcp:launch:{}", state.launched));
        if let Some(origin) = caller.link_origin() {
            state.link_origins.insert(id.clone(), origin);
        }
        state.threads.push(FakeThread {
            id: id.clone(),
            project_id: project.clone(),
            title: input.title.clone(),
            modes,
        });
        let started = input.message.is_some();
        Ok(json!({
            "threadId": id, "link": format!("[{}](t3-thread://v2/{}/{id})", input.title, self.environment_id),
            "projectId": project,
            "modelSelection": input.model_selection.as_ref().map(|m| json!({"instanceId": m.instance_id, "model": m.model}))
                .unwrap_or_else(|| json!({"instanceId": "claudeAgent", "model": "claude-sonnet-5-5"})),
            "runId": started.then(|| format!("run-{}", state.launched)),
            "status": if started { json!("starting") } else { Value::Null },
        }))
    }

    async fn thread_send(&self, caller: &CallerContext, input: ThreadSendInput) -> ToolResult {
        self.record("t3_thread_send", caller, &input, None)?;
        let target = self.thread(&input.thread_id)?;
        assert_target_within_limits(caller.limits, &target.id, target.modes)?;
        self.assert_same_link(caller, &target.id)?;
        Ok(json!({
            "threadId": target.id, "link": null, "messageId": "msg-1", "runId": "run-1",
            "taskId": null, "status": "starting", "delivery": "started",
        }))
    }

    async fn thread_wait(&self, caller: &CallerContext, input: ThreadWaitInput) -> ToolResult {
        self.record("t3_thread_wait", caller, &input, None)?;
        let thread = self.thread(&input.thread_id)?;
        Ok(json!({"threadId": thread.id, "runId": null, "status": "idle", "timedOut": false}))
    }

    async fn worktree_list(&self, caller: &CallerContext, input: WorktreeListInput) -> ToolResult {
        self.record("t3_worktree_list", caller, &input, None)?;
        Ok(json!({
            "refs": [{"name": "main", "current": true, "isDefault": true, "worktreePath": null}],
            "isRepo": true, "hasPrimaryRemote": false, "nextCursor": null, "totalCount": 1,
        }))
    }

    async fn delegate_task(
        &self,
        caller: &CallerContext,
        request: DelegateTaskRequest,
    ) -> ToolResult {
        self.record("delegate_task", caller, &request, Some(request.modes))?;
        let task = {
            let mut state = self.state.lock().unwrap();
            let task = FakeTask {
                id: NodeId::new(format!("task-{}", state.tasks.len() + 1)),
                status: "running".into(),
                summary: None,
                wake: request.completion_wake,
                delivered: false,
            };
            state.tasks.push(task.clone());
            task
        };
        Ok(self.task_result(&task, false))
    }

    async fn task_status(&self, caller: &CallerContext, input: TaskStatusInput) -> ToolResult {
        self.record("task_status", caller, &input, None)?;
        self.read_task(&input.task_id, false)
    }

    async fn task_wait(
        &self,
        caller: &CallerContext,
        task_id: &NodeId,
        timeout: std::time::Duration,
    ) -> Result<Option<Value>, McpFailure> {
        self.record(
            "task_wait",
            caller,
            json!({"taskId": task_id, "timeout": timeout}),
            None,
        )?;
        let deadline = std::time::Instant::now() + timeout;
        loop {
            let status = self.task(task_id.as_str()).status;
            if !matches!(status.as_str(), "starting" | "running") {
                return self.read_task(task_id, false).map(Some);
            }
            if std::time::Instant::now() >= deadline {
                return Ok(None);
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    }

    async fn task_wake_always(
        &self,
        caller: &CallerContext,
        task_id: &NodeId,
    ) -> Result<(), McpFailure> {
        self.record("task_wake_always", caller, json!({"taskId": task_id}), None)?;
        let mut state = self.state.lock().unwrap();
        if let Some(task) = state.tasks.iter_mut().find(|task| &task.id == task_id) {
            task.wake = CompletionWake::Always;
        }
        Ok(())
    }

    async fn task_cancel(&self, caller: &CallerContext, input: TaskCancelInput) -> ToolResult {
        self.record("task_cancel", caller, &input, None)?;
        let mut state = self.state.lock().unwrap();
        let task = state
            .tasks
            .iter_mut()
            .find(|task| task.id == input.task_id)
            .ok_or_else(|| {
                McpFailure::new(
                    crate::FailureCode::TaskNotFound,
                    format!("Delegated task {} was not found.", input.task_id),
                )
            })?;
        let status = if matches!(task.status.as_str(), "starting" | "running") {
            task.status = "cancelled".into();
            "cancel_requested".to_owned()
        } else {
            task.status.clone()
        };
        Ok(json!({"taskId": input.task_id, "status": status}))
    }

    async fn create_threads(
        &self,
        caller: &CallerContext,
        input: CreateThreadsInput,
    ) -> ToolResult {
        self.record("create_threads", caller, &input, None)?;
        let project = caller
            .thread
            .as_ref()
            .map(|t| t.project_id.clone())
            .expect("a thread-only tool");
        let mut state = self.state.lock().unwrap();
        let mut created = Vec::new();
        for spec in &input.threads {
            state.launched += 1;
            let id = ThreadId::new(format!("mcp:launch:{}", state.launched));
            let title = spec.title.clone().unwrap_or_else(|| "New thread".into());
            state.threads.push(FakeThread {
                id: id.clone(),
                project_id: project.clone(),
                title: title.clone(),
                modes: spec.modes,
            });
            let started = spec.prompt.is_some();
            created.push(json!({
                "threadId": id, "link": format!("[{title}](t3-thread://v2/{}/{id})", self.environment_id),
                "runId": started.then(|| format!("run-{}", state.launched)),
                "status": if started { "starting" } else { "idle" },
                "title": title, "createdBy": "agent", "creationSource": "mcp",
                "providerInstanceId": "claudeAgent", "model": "claude-sonnet-5-5",
            }));
        }
        Ok(json!({"threads": created}))
    }

    async fn worktree_handoff(
        &self,
        caller: &CallerContext,
        input: WorktreeHandoffInput,
    ) -> ToolResult {
        self.record("t3_worktree_handoff", caller, &input, None)?;
        Ok(json!({
            "worktreePath": format!("/work/worktrees/{}", input.branch), "branch": input.branch,
            "baseRef": input.base_ref.clone().unwrap_or_else(|| "main".into()),
            "startedFromOrigin": input.start_from_origin.unwrap_or(false),
            "setupScript": {"status": "no-script"},
            "continuation": if input.continuation_prompt.is_some() {
                json!({"status": "scheduled", "delivery": "queued"})
            } else {
                json!({"status": "skipped"})
            },
            "note": "The thread moved to the new worktree.",
        }))
    }

    async fn thread_title(&self, caller: &CallerContext) -> Option<String> {
        let id = &caller.thread.as_ref()?.thread_id;
        self.thread(id).ok().map(|t| t.title)
    }

    async fn thread_organize(
        &self,
        caller: &CallerContext,
        input: ThreadOrganizeInput,
    ) -> ToolResult {
        self.record("t3_thread_organize", caller, &input, None)?;
        let id = self.target_thread(caller, input.thread_id.as_ref())?;
        let target = self.thread(&id)?;
        assert_target_within_limits(caller.limits, &target.id, target.modes)?;
        self.assert_same_link(caller, &target.id)?;
        Ok(json!({"commandId": "cmd-organize", "sequence": 1}))
    }

    async fn thread_configure(
        &self,
        caller: &CallerContext,
        input: ThreadConfigureInput,
    ) -> ToolResult {
        self.record("t3_thread_configure", caller, &input, None)?;
        Ok(match input.model_selection {
            Some(_) => json!({"sequence": 1}),
            None => json!({
                "threadId": input.thread_id,
                "modelSelection": {"instanceId": "claudeAgent", "model": "claude-sonnet-5-5"},
                "runtimeMode": "full-access", "interactionMode": "default",
            }),
        })
    }

    async fn thread_transfer(
        &self,
        caller: &CallerContext,
        input: ThreadTransferInput,
    ) -> ToolResult {
        self.record("t3_thread_transfer", caller, &input, None)?;
        Ok(match input.action {
            TransferAction::Status => json!({"transfers": []}),
            _ => json!({"sequence": 1, "targetThreadId": "thread-fork"}),
        })
    }

    async fn pending_request(
        &self,
        caller: &CallerContext,
        input: PendingRequestInput,
    ) -> ToolResult {
        self.record("t3_pending_request", caller, &input, None)?;
        Ok(match input {
            PendingRequestInput::List { .. } => json!({"requestIds": []}),
            PendingRequestInput::Read { request_id, .. } => {
                json!({"requestId": request_id, "questions": []})
            }
            PendingRequestInput::Respond { .. } => json!({"sequence": 1}),
        })
    }

    async fn queue(&self, caller: &CallerContext, input: QueueInput) -> ToolResult {
        self.record("t3_queue", caller, &input, None)?;
        Ok(match input.action {
            QueueAction::List => json!({"items": [], "nextCursor": null}),
            QueueAction::Read => {
                json!({"queuedRunId": input.queued_run_id, "text": "", "truncated": false})
            }
            _ => json!({"sequence": 1}),
        })
    }

    async fn thread_update(&self, caller: &CallerContext, input: ThreadUpdateInput) -> ToolResult {
        self.record("t3_thread_update", caller, &input, None)?;
        let id = self.target_thread(caller, input.thread_id.as_ref())?;
        let target = self.thread(&id)?;
        assert_target_within_limits(caller.limits, &target.id, target.modes)?;
        self.assert_same_link(caller, &target.id)?;
        Ok(json!({
            "threadId": id, "action": input.action, "commandId": "cmd-update", "sequence": 1,
            "title": input.title.unwrap_or(target.title),
            "titleRegeneration": null, "linkedPullRequest": null,
            "updatedAt": "2026-01-01T00:00:00.000Z",
        }))
    }

    async fn thread_pull_requests(
        &self,
        caller: &CallerContext,
        call: PullRequestCall,
    ) -> ToolResult {
        self.record("thread_pull_requests", caller, &call, None)?;
        Ok(json!({"recorded": true}))
    }

    async fn issues(&self, caller: &CallerContext, call: IssueCall) -> ToolResult {
        self.record("issues", caller, &call, None)?;
        Ok(json!({"recorded": true}))
    }

    async fn worktree_status(&self, caller: &CallerContext) -> ToolResult {
        self.record("t3_worktree_status", caller, Value::Null, None)?;
        Ok(json!({
            "attached": false, "worktreePath": null, "branch": null,
            "projectWorkspaceRoot": "/work/project", "defaultStartFromOrigin": true,
        }))
    }
}
