//! An in-memory [`T3Api`] for tests: records every call with its caller and returns
//! schema-valid results from a few seeded threads.

use std::sync::Mutex;

use async_trait::async_trait;
use serde_json::{Value, json};
use t3_protocol::ids::{ProjectId, ThreadId};

use crate::access::assert_target_within_limits;
use crate::api::{T3Api, ToolResult};
use crate::caller::{CallerContext, Modes};
use crate::error::McpFailure;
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

struct State {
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

    /// The next call, whichever tool, fails with `failure`.
    pub fn fail_next(&self, failure: McpFailure) {
        self.state.lock().unwrap().failure = Some(failure);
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

    fn thread_item(thread: &FakeThread) -> Value {
        json!({
            "threadId": thread.id, "projectId": thread.project_id, "title": thread.title,
            "createdBy": "user", "creationSource": "user", "status": "idle",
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

    async fn worktree_status(&self, caller: &CallerContext) -> ToolResult {
        self.record("t3_worktree_status", caller, Value::Null, None)?;
        Ok(json!({
            "attached": false, "worktreePath": null, "branch": null,
            "projectWorkspaceRoot": "/work/project", "defaultStartFromOrigin": true,
        }))
    }
}
