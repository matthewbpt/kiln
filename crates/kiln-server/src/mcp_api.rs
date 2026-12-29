//! The orchestrator behind `/mcp`: [`kiln_mcp::T3Api`] implemented over [`Orchestrator`], so agents
//! can list and read threads and projects, launch and message threads, wait on runs and look at
//! worktrees. Outputs follow upstream's `outputSchema`s (`kiln-mcp`'s `definitions.json`).

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use kiln_mcp::input::*;
use kiln_mcp::{
    CallerContext, FailureCode, McpFailure, Modes, T3Api, ToolResult, assert_target_within_limits,
};
use kiln_protocol::ids::NodeId;
use kiln_protocol::ids::{ProjectId, ThreadId, encode_part};
use kiln_protocol::orchestration::{
    Actor, Command, CreationSource, ItemStatus, ModelSelection, PullRequestLink, RunStatus,
    Subagent, ThreadProjection, ThreadShell, WorkspaceStrategy, thread_links, visible_links,
};
use serde_json::{Value, json};

use crate::orchestrator::{LaunchInput, Orchestrator};
use crate::peer::RemoteDelegation;
use crate::sessions::{self, SessionError};

pub(crate) struct OrchestratorApi {
    pub(crate) orchestrator: Orchestrator,
    /// Tasks for linked environments; without it such a task is refused.
    remote: Option<Arc<RemoteDelegation>>,
    settings: Option<tokio::sync::watch::Receiver<Value>>,
    /// Reads a pull request as a watch starts; without it a watch is recorded unread.
    pub(crate) pull_requests: Option<crate::pull_requests::PullRequestSync>,
    /// Reads and writes issues; without it the issue tools are unsupported.
    pub(crate) issues: Option<crate::issues::IssueService>,
    /// Shows `t3_environment_link`'s card; without it asking is unsupported.
    link_requests: Option<Arc<crate::peer::PeerLinkRequests>>,
    /// Orders watch starts and stops so a start never undoes a later stop.
    pub(crate) watch_calls: crate::pull_requests::WatchCalls,
}

impl OrchestratorApi {
    pub fn new(orchestrator: Orchestrator) -> Self {
        OrchestratorApi {
            orchestrator,
            remote: None,
            settings: None,
            pull_requests: None,
            issues: None,
            link_requests: None,
            watch_calls: Default::default(),
        }
    }

    pub fn with_settings(mut self, settings: tokio::sync::watch::Receiver<Value>) -> Self {
        self.settings = Some(settings);
        self
    }

    pub fn with_issues(mut self, issues: crate::issues::IssueService) -> Self {
        self.issues = Some(issues);
        self
    }

    pub fn with_pull_requests(mut self, sync: crate::pull_requests::PullRequestSync) -> Self {
        self.pull_requests = Some(sync);
        self
    }

    pub fn with_link_requests(mut self, requests: Arc<crate::peer::PeerLinkRequests>) -> Self {
        self.link_requests = Some(requests);
        self
    }

    pub fn with_remote(mut self, remote: Arc<RemoteDelegation>) -> Self {
        self.remote = Some(remote);
        self
    }

    fn remote(&self) -> Result<&Arc<RemoteDelegation>, McpFailure> {
        self.remote.as_ref().ok_or_else(|| {
            McpFailure::capability_denied(kiln_mcp::forward::LINKED_ENVIRONMENTS_OFF)
        })
    }

    pub(crate) fn link(&self, thread_id: &str, title: &str) -> String {
        kiln_protocol::thread_link::format_thread_link(
            self.orchestrator.environment_id(),
            thread_id,
            Some(title),
        )
    }

    /// Held while a tool changes a repository or its worktrees.
    fn git_action(&self) -> Result<crate::work::Held, McpFailure> {
        let git_action = self.orchestrator.inner.work_gate.git_action();
        git_action.ok_or_else(|| McpFailure::orchestration_error(crate::work::CLOSED))
    }

    pub(crate) async fn shell(&self, id: &ThreadId) -> Result<Option<ThreadShell>, McpFailure> {
        let id = id.clone();
        self.orchestrator
            .blocking(move |store| store.thread_shell(&id))
            .await
            .map_err(failure)
    }

    pub(crate) async fn projection(&self, id: &ThreadId) -> Result<ThreadProjection, McpFailure> {
        self.orchestrator
            .projection(id)
            .await
            .map_err(failure)?
            .filter(|p| p.thread.deleted_at.is_none())
            .ok_or_else(|| McpFailure::thread_not_found(format!("Thread {id} was not found.")))
    }

    /// One thread as the list and read tools describe it.
    fn thread_item(&self, shell: &ThreadShell) -> Value {
        let v = serde_json::to_value(shell).unwrap_or(Value::Null);
        let get = |key: &str| v.get(key).cloned().unwrap_or(Value::Null);
        let links = thread_links(
            shell.pull_requests.as_deref(),
            shell.linked_pull_request.as_ref().and_then(|l| l.as_ref()),
        );
        let settled = get("settledOverride") == json!("settled");
        let snoozed = !get("snoozedUntil").is_null();
        json!({
            "threadId": get("id"),
            "projectId": get("projectId"),
            "title": get("title"),
            "link": self.link(shell.id.as_str(), &shell.title),
            "createdBy": get("createdBy"),
            "creationSource": get("creationSource"),
            "status": get("status"),
            "latestRunId": get("latestRunId"),
            "activeRunId": get("activeRunId"),
            "providerInstanceId": get("providerInstanceId"),
            "model": v["modelSelection"]["model"],
            "runtimeMode": get("runtimeMode"),
            "interactionMode": get("interactionMode"),
            "linkedPullRequest": get("linkedPullRequest"),
            "pullRequests": open_pull_requests(shell),
            "pullRequestCount": links.iter().filter(|l| l.is_visible()).count(),
            "openPullRequestCount": links.iter().filter(|l| l.is_visible() && l.is_open()).count(),
            "titleRegeneration": null,
            "branch": get("branch"),
            "worktreePath": get("worktreePath"),
            "settled": settled,
            "settledAt": get("settledAt"),
            "snoozed": snoozed,
            "snoozedUntil": get("snoozedUntil"),
            "parentThreadId": v["lineage"]["parentThreadId"],
            "relationshipToParent": v["lineage"]["relationshipToParent"],
            "itemCount": get("itemCount"),
            "pendingRequestCount": if get("pendingRuntimeRequest").is_null() { 0 } else { 1 },
            "archived": !get("archivedAt").is_null(),
            "createdAt": get("createdAt"),
            "updatedAt": get("updatedAt"),
        })
    }

    fn project_json(&self, project: &kiln_protocol::orchestration::ProjectShell) -> Value {
        let mut v = serde_json::to_value(project).unwrap_or(Value::Null);
        if let Some(object) = v.as_object_mut() {
            // `deletedAt` is a required key upstream, null while the project lives.
            for key in [
                "repositoryIdentity",
                "faviconPath",
                "projectIcon",
                "deletedAt",
            ] {
                object.entry(key).or_insert(Value::Null);
            }
        }
        v
    }
}

impl OrchestratorApi {
    /// `isolation: "worktree"`: a new worktree starting from the parent checkout's `HEAD`
    /// (`OrchestratorMcpService.delegateTask`). The base is the parent's branch while it still
    /// points at that commit, else the commit; a checkout with no commit gets `HEAD`.
    /// Uncommitted edits are not copied, and the parent's checkout is only read.
    async fn delegate_worktree_strategy(
        &self,
        parent: &ThreadProjection,
    ) -> Result<WorkspaceStrategy, McpFailure> {
        let cwd = match &parent.thread.worktree_path {
            Some(path) => path.clone(),
            None => self
                .orchestrator
                .workspace_root_of(parent.thread.project_id.as_str())
                .await
                .map_err(failure)?,
        };
        let cwd = std::path::Path::new(&cwd);
        let commit = kiln_git::repo::run_git(cwd, &["rev-parse", "--verify", "HEAD^{commit}"])
            .await
            .ok()
            .filter(|out| out.code == Some(0))
            .map(|out| out.stdout.trim().to_owned())
            .filter(|sha| !sha.is_empty());
        let base_ref = match commit {
            None => "HEAD".to_owned(),
            Some(sha) => {
                let branch = parent.thread.branch.clone();
                let branch = match branch {
                    Some(branch) => Some(branch),
                    None => kiln_git::repo::current_branch(cwd).await,
                };
                let mut base = sha.clone();
                if let Some(branch) = branch {
                    let tip = kiln_git::repo::run_git(
                        cwd,
                        &["rev-parse", "--verify", &format!("refs/heads/{branch}")],
                    )
                    .await
                    .ok()
                    .filter(|out| out.code == Some(0))
                    .map(|out| out.stdout.trim().to_owned());
                    if tip.as_deref() == Some(sha.as_str()) {
                        base = branch;
                    }
                }
                base
            }
        };
        Ok(WorkspaceStrategy::Worktree {
            base_ref,
            branch: None,
            start_from_origin: Some(false),
            repositories: None,
        })
    }

    /// A task as `delegate_task` and `task_status` report it.
    async fn read_task(
        &self,
        parent_id: &ThreadId,
        task_id: &NodeId,
        wait_timed_out: bool,
    ) -> ToolResult {
        let not_found = || {
            McpFailure::new(
                FailureCode::TaskNotFound,
                format!("Delegated task {task_id} was not found."),
            )
        };
        let parent = self.projection(parent_id).await?;
        let task = parent
            .subagents
            .iter()
            .find(|t| &t.id == task_id)
            .ok_or_else(not_found)?;
        if let Some(remote) = kiln_domain::RemoteTaskChild::of(task) {
            // T3: `formatThreadLink(task.remoteChild, …)`: the thread is on that machine.
            let link = kiln_protocol::thread_link::format_thread_link(
                remote.environment_id.as_str(),
                remote.thread_id.as_str(),
                Some(remote_title(task, &remote)),
            );
            let mut result = crate::peer::remote_task_json(task, &remote, &link);
            if result.get("next").is_some() && self.in_terminal(parent_id).await? {
                result["next"] = json!(collect_result(
                    &remote.thread_id,
                    Some(remote.environment_id.as_str())
                ));
            }
            return Ok(result);
        }
        let child_id = task.child_thread_id.clone().ok_or_else(not_found)?;
        let child = self.projection(&child_id).await?;
        let snapshot =
            kiln_domain::task_snapshot(&parent, &child, task_id).ok_or_else(not_found)?;
        let terminal = matches!(
            snapshot.status,
            kiln_domain::TaskStatus::Completed
                | kiln_domain::TaskStatus::Failed
                | kiln_domain::TaskStatus::Cancelled
                | kiln_domain::TaskStatus::Interrupted
        );
        let pending = snapshot
            .pending_approval
            .as_ref()
            .map(|a| json!({"requestId": a.request_id, "kind": a.kind, "runId": a.run_id}));
        let mut result = json!({
            "taskId": snapshot.task_id,
            "childThreadId": child_id,
            "childRunId": snapshot.child_run_id,
            "childNodeId": snapshot.task_id,
            "status": snapshot.status,
            "workState": snapshot.work_state,
            "hasPendingChildRuns": snapshot.has_pending_child_runs,
            "latestTerminalRunId": snapshot.latest_terminal_run_id,
            "latestTerminalStatus": snapshot.latest_terminal_status,
            "latestTerminalSummary": snapshot.summary,
            "latestTerminalResultContextTransferId": null,
            "providerInstanceId": child.thread.provider_instance_id,
            "model": child.thread.model_selection.model,
            "executedModel": snapshot.executed_model,
            "summary": snapshot.summary,
            "resultContextTransferId": null,
            "hasPendingQuestion": snapshot.has_pending_question,
            "pendingApproval": pending,
            "waitTimedOut": wait_timed_out,
            "link": self.link(child_id.as_str(), &child.thread.title),
        });
        if !terminal {
            result["next"] = if self.in_terminal(parent_id).await? {
                json!(collect_result(&child_id, None))
            } else {
                json!(
                    "Completion wakes this thread. Do not wait on it or poll it. Continue other work, and end your turn when none is left."
                )
            };
        }
        Ok(result)
    }

    /// Whether the thread is one no message can wake.
    async fn in_terminal(&self, thread_id: &ThreadId) -> Result<bool, McpFailure> {
        crate::terminal_threads::is_terminal(&self.orchestrator, thread_id)
            .await
            .map_err(McpFailure::orchestration_error)
    }

    /// Reading a finished task's result counts as delivering it, so it never wakes the parent.
    async fn acknowledge_if_terminal(
        &self,
        parent_id: &ThreadId,
        task_id: &NodeId,
        result: &Value,
    ) {
        if !matches!(
            result["status"].as_str(),
            Some("completed" | "failed" | "cancelled" | "interrupted")
        ) {
            return;
        }
        let observed = self.projection(parent_id).await.ok().and_then(|p| {
            p.runs
                .iter()
                .rev()
                .find(|r| !terminal(r.status))
                .map(|r| r.id.clone())
        });
        let command = serde_json::from_value::<Command>(json!({
            "type": "delegated_task.completion-delivery.acknowledge",
            "commandId": format!("mcp:ack:{}:{}", encode_part(task_id.as_str()), uuid::Uuid::new_v4()),
            "parentThreadId": parent_id,
            "taskId": task_id,
            "observedByRunId": observed,
        }));
        if let Ok(command) = command
            && let Err(error) = self.orchestrator.dispatch(command).await
        {
            tracing::debug!(%error, "task result not acknowledged");
        }
    }
}

/// How an agent in a Terminal thread gets the result of a task that still runs.
fn collect_result(child: &ThreadId, environment: Option<&str>) -> String {
    let environment = environment.map_or(String::new(), |id| format!(" and environmentId {id}"));
    format!(
        "Nothing wakes this thread. When you need the result, call t3_thread_wait with threadId {child}{environment}, then task_status."
    )
}

/// The title a remote task's thread was launched with.
fn remote_title<'a>(task: &'a Subagent, remote: &'a kiln_domain::RemoteTaskChild) -> &'a str {
    remote
        .title
        .as_deref()
        .or(task.title.as_deref())
        .unwrap_or("Remote task")
}

/// A status as it reads on the wire.
pub(crate) fn status_name(status: ItemStatus) -> String {
    serde_json::to_value(status)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_default()
}

pub(crate) fn failure(error: impl std::fmt::Display) -> McpFailure {
    McpFailure::orchestration_error(error.to_string())
}

/// Up to five open linked pull requests, watched first and then newest (`threadPullRequests`);
/// `list_thread_pull_requests` pages all of them.
fn open_pull_requests(shell: &ThreadShell) -> Vec<Value> {
    let links = thread_links(
        shell.pull_requests.as_deref(),
        shell.linked_pull_request.as_ref().and_then(|l| l.as_ref()),
    );
    let updated = |link: &PullRequestLink| {
        let at = link
            .snapshot
            .as_ref()
            .and_then(|s| s.updated_at.as_deref())
            .unwrap_or(&link.linked_at);
        chrono::DateTime::parse_from_rfc3339(at)
            .map(|at| at.timestamp_millis())
            .unwrap_or(0)
    };
    let mut open: Vec<&PullRequestLink> = visible_links(&links).filter(|l| l.is_open()).collect();
    open.sort_by(|a, b| {
        b.watch
            .is_some()
            .cmp(&a.watch.is_some())
            .then(updated(b).cmp(&updated(a)))
    });
    open.into_iter()
        .take(5)
        .map(|link| {
            json!({
                "host": link.key().normalized().host, "repository": link.repository,
                "number": link.number, "url": link.url, "source": link.source,
                "state": link.state(), "watching": link.watch.is_some(),
                "watchStartedAt": link.watch.as_ref().map(|w| w.started_at.clone()),
            })
        })
        .collect()
}

fn page<T: Clone>(items: &[T], cursor: Option<u64>, limit: Option<u64>) -> (Vec<T>, Value) {
    let start = cursor.unwrap_or(0) as usize;
    let limit = limit.unwrap_or(50).clamp(1, 100) as usize;
    let end = start.saturating_add(limit).min(items.len());
    let slice = items.get(start..end).unwrap_or_default().to_vec();
    let next = (end < items.len()).then(|| json!(end));
    (slice, next.unwrap_or(Value::Null))
}

fn terminal(status: RunStatus) -> bool {
    matches!(
        status,
        RunStatus::Completed
            | RunStatus::Interrupted
            | RunStatus::Failed
            | RunStatus::Cancelled
            | RunStatus::RolledBack
    )
}

pub(crate) fn run_status_name(status: RunStatus) -> Value {
    serde_json::to_value(status).unwrap_or(Value::Null)
}

#[async_trait]
impl T3Api for OrchestratorApi {
    async fn orchestrator_capabilities(
        &self,
        caller: &CallerContext,
        input: CapabilitiesInput,
    ) -> ToolResult {
        let inherited = match &caller.thread {
            Some(t) => self.shell(&t.thread_id).await?,
            None => None,
        };
        let terms = crate::capability_models::search_terms(input.search.as_deref());
        let settings = self
            .settings
            .as_ref()
            .map(|settings| settings.borrow().clone())
            .unwrap_or_default();
        let favorites = settings["favorites"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        let providers: Vec<Value> = self
            .orchestrator
            .inner
            .providers
            .specs()
            .iter()
            .map(|spec| {
                let catalog = self.orchestrator.inner.providers.models(&spec.instance_id);
                let provider = crate::capability_models::CatalogProvider {
                    instance_id: &spec.instance_id,
                    driver: &spec.driver,
                    display_name: &spec.display_name,
                };
                let is_favorite = |model: &kiln_providers::models::ProviderModel| {
                    favorites.iter().any(|favorite| {
                        favorite["provider"].as_str() == Some(&spec.instance_id)
                            && favorite["model"].as_str() == Some(&model.slug)
                    })
                };
                let (listed, omitted) = crate::capability_models::list_capability_models(
                    &provider,
                    &catalog,
                    &settings["providerModelPreferences"][&spec.instance_id],
                    &terms,
                    |model| model.is_custom || is_favorite(model)
                        || inherited.as_ref().is_some_and(|shell| {
                            shell.provider_instance_id.as_str() == spec.instance_id
                                && shell.model_selection.model == model.slug
                        }),
                );
                let models: Vec<Value> = listed.into_iter()
                    .map(|model| crate::capability_models::model_wire(model, is_favorite(model)))
                    .collect();
                let mut wire = json!({
                    "providerInstanceId": spec.instance_id,
                    "driverKind": spec.driver,
                    "displayName": spec.display_name,
                    "models": models,
                    "runtimeModes": ["approval-required", "auto-accept-edits", "auto", "full-access"],
                    "canRunChildTask": true,
                    "canRunCrossProviderChildTask": true,
                    "constraints": [],
                });
                if omitted > 0 {
                    wire["omittedModels"] = json!(omitted);
                }
                wire
            })
            .collect();
        Ok(json!({
            "parentThreadId": caller.thread.as_ref().map(|t| &t.thread_id),
            "inheritedProviderInstanceId": inherited.as_ref().map(|s| &s.provider_instance_id),
            "inheritedModel": inherited.as_ref().map(|s| &s.model_selection.model),
            "runtimeMode": caller.limits.runtime_mode,
            "interactionMode": caller.limits.interaction_mode,
            "providers": providers,
            "features": {
                "appOwnedSubagents": false, "asyncPolling": true, "cancellation": false,
                "batchThreadCreation": false, "threadManagement": true, "incrementalThreadRead": true,
                "scheduledTasks": false, "maxBatchThreads": 1,
            },
        }))
    }

    async fn environment_read(&self, _caller: &CallerContext) -> ToolResult {
        let descriptor =
            serde_json::to_value(&self.orchestrator.inner.descriptor).unwrap_or(Value::Null);
        Ok(json!({
            "environmentId": descriptor["environmentId"],
            "label": descriptor["label"],
            "serverVersion": descriptor["serverVersion"],
            "platform": descriptor["platform"],
            "preferences": {
                "backgroundActivity": {"profile": "balanced"},
                "sourceControlWritingStyle": {
                    "mode": "repo_conventions", "followChangeRequestTemplates": true,
                    "customInstructions": "", "truncated": false,
                },
            },
        }))
    }

    async fn project_list(&self, _caller: &CallerContext, input: ProjectListInput) -> ToolResult {
        let projects = self
            .orchestrator
            .blocking(|store| store.projects())
            .await
            .map_err(failure)?;
        let (slice, next) = page(&projects, input.cursor, input.limit);
        Ok(json!({
            "projects": slice.iter().map(|p| self.project_json(p)).collect::<Vec<_>>(),
            "nextCursor": next,
        }))
    }

    async fn project_read(&self, _caller: &CallerContext, input: ProjectReadInput) -> ToolResult {
        let id = input.project_id.clone();
        let project = self
            .orchestrator
            .blocking(move |store| store.project(&id))
            .await
            .map_err(failure)?
            .ok_or_else(|| {
                McpFailure::invalid_request(format!("Project {} was not found.", input.project_id))
            })?;
        Ok(self.project_json(&project))
    }

    async fn assert_live_caller(&self, caller: &CallerContext) -> Result<(), McpFailure> {
        crate::mcp_projects::assert_live_caller(self, caller).await
    }

    async fn project_mutate(&self, _caller: &CallerContext, mutation: Value) -> ToolResult {
        crate::mcp_projects::mutate(&self.orchestrator, mutation).await
    }

    async fn project_clone(&self, _caller: &CallerContext, input: ProjectCloneInput) -> ToolResult {
        let _git_action = self.git_action()?;
        crate::mcp_projects::clone(input).await
    }

    async fn thread_list(&self, caller: &CallerContext, input: ThreadListInput) -> ToolResult {
        let snapshot = self
            .orchestrator
            .blocking(|store| store.shell_snapshot())
            .await
            .map_err(failure)?;
        let project = input
            .project_id
            .clone()
            .or_else(|| caller.thread.as_ref().map(|t| t.project_id.clone()));
        let all = input.all_projects == Some(true);
        let needle = input.title_contains.as_ref().map(|s| s.to_lowercase());
        let mut threads: Vec<ThreadShell> = snapshot
            .threads
            .into_iter()
            .filter(|t| all || project.as_ref().is_none_or(|p| &t.project_id == p))
            .filter(|t| {
                input.include_subagents == Some(true) || t.lineage.parent_thread_id.is_none()
            })
            .filter(|t| {
                needle
                    .as_ref()
                    .is_none_or(|n| t.title.to_lowercase().contains(n))
            })
            .filter(|t| {
                input.statuses.as_ref().is_none_or(|statuses| {
                    let status = serde_json::to_value(t.status).unwrap_or_default();
                    statuses.iter().any(|s| status == json!(s))
                })
            })
            .collect();
        if let Some(want) = input.settled {
            threads.retain(|t| {
                (t.settled_override == Some(kiln_protocol::orchestration::SettledOverride::Settled))
                    == want
            });
        }
        threads.reverse(); // newest first
        let total = threads.len();
        let (slice, next) = page(&threads, input.cursor, input.limit);
        Ok(json!({
            "projectId": if all { Value::Null } else { json!(project) },
            "currentThreadId": caller.thread.as_ref().map(|t| &t.thread_id),
            "total": total,
            "threads": slice.iter().map(|t| self.thread_item(t)).collect::<Vec<_>>(),
            "nextCursor": next,
        }))
    }

    async fn thread_read(&self, _caller: &CallerContext, input: ThreadReadInput) -> ToolResult {
        let projection = self.projection(&input.thread_id).await?;
        let shell = self.shell(&input.thread_id).await?.ok_or_else(|| {
            McpFailure::thread_not_found(format!("Thread {} was not found.", input.thread_id))
        })?;
        let max_chars = input.max_chars_per_item.unwrap_or(4000).clamp(1, 20_000) as usize;
        let limit = input.limit.unwrap_or(20).clamp(1, 100) as usize;
        let activity = input.view == Some(ThreadView::Activity);

        let describe = |row: &kiln_protocol::orchestration::ProjectedTurnItem, offset: usize| {
            let item = &row.item;
            let known = item.known()?;
            let body = serde_json::to_value(item).ok()?;
            let kind = body["type"].as_str()?.to_owned();
            if !activity && !matches!(kind.as_str(), "user_message" | "assistant_message") {
                return None;
            }
            let full = match kind.as_str() {
                "user_message" | "assistant_message" | "reasoning" => body["text"].as_str(),
                "command_execution" => body["input"].as_str(),
                _ => None,
            }
            .map(str::to_owned);
            let (text, truncated, next_offset) = match full {
                Some(full) => {
                    let chars: Vec<char> = full.chars().collect();
                    let end = offset.saturating_add(max_chars).min(chars.len());
                    let slice: String = chars.get(offset..end).unwrap_or_default().iter().collect();
                    let more = end < chars.len();
                    (
                        json!(slice),
                        more,
                        if more { json!(end) } else { Value::Null },
                    )
                }
                None => (Value::Null, false, Value::Null),
            };
            let message = projection
                .messages
                .iter()
                .find(|m| Some(m.id.as_str()) == body["messageId"].as_str());
            Some(json!({
                "position": row.position,
                "visibility": row.visibility,
                "sourceThreadId": row.source_thread_id,
                "itemId": known.id,
                "subagentId": null,
                "runId": known.run_id,
                "messageId": body["messageId"].as_str().map(|s| json!(s)).unwrap_or(Value::Null),
                "createdBy": message.map(|m| json!(m.created_by)).unwrap_or(Value::Null),
                "creationSource": message.map(|m| json!(m.creation_source)).unwrap_or(Value::Null),
                "senderThreadId": null,
                "type": kind,
                "status": known.status,
                "title": known.title,
                "text": text,
                "textTruncated": truncated,
                "nextTextOffset": next_offset,
                "updatedAt": known.updated_at,
            }))
        };

        let positioned = &projection.visible_turn_items;
        let (items, has_more, next_position, earlier): (Vec<Value>, bool, Value, Value) =
            if let Some(id) = &input.item_id {
                let found = positioned
                    .iter()
                    .find(|row| row.item.known().is_some_and(|k| k.id.as_str() == id))
                    .and_then(|row| describe(row, input.text_offset.unwrap_or(0) as usize));
                (found.into_iter().collect(), false, Value::Null, Value::Null)
            } else if let Some(after) = input.after_position {
                let rest: Vec<_> = positioned
                    .iter()
                    .filter(|row| after < 0 || row.position as i64 > after)
                    .collect();
                let described: Vec<Value> =
                    rest.iter().filter_map(|row| describe(row, 0)).collect();
                let more = described.len() > limit;
                let page: Vec<Value> = described.into_iter().take(limit).collect();
                let next = more
                    .then(|| page.last().map(|v| v["position"].clone()))
                    .flatten()
                    .unwrap_or(Value::Null);
                (page, more, next, Value::Null)
            } else {
                let before = input.before_position;
                let described: Vec<Value> = positioned
                    .iter()
                    .filter(|row| before.is_none_or(|b| row.position < b))
                    .filter_map(|row| describe(row, 0))
                    .collect();
                let skip = described.len().saturating_sub(limit);
                let earlier = if skip > 0 {
                    described[skip]["position"].clone()
                } else {
                    Value::Null
                };
                (
                    described.into_iter().skip(skip).collect(),
                    false,
                    Value::Null,
                    earlier,
                )
            };
        let run_limit = input.run_limit.unwrap_or(5).clamp(1, 50) as usize;
        let runs: Vec<Value> = projection
            .runs
            .iter()
            .rev()
            .take(run_limit)
            .map(|r| {
                json!({
                    "runId": r.id, "ordinal": r.ordinal, "status": r.status,
                    "providerInstanceId": r.provider_instance_id, "model": r.model_selection.model,
                    "executedModel": kiln_domain::executed_model(&projection, r),
                    "requestedAt": r.requested_at,
                    "startedAt": r.started_at, "completedAt": r.completed_at,
                })
            })
            .collect();
        let mut thread = self.thread_item(&shell);
        thread["runCount"] = json!(projection.runs.len());
        Ok(json!({
            "thread": thread,
            "recentRuns": runs,
            "items": items,
            "nextPosition": next_position,
            "hasMore": has_more,
            "earlierPosition": earlier,
        }))
    }

    async fn thread_launch(
        &self,
        caller: &CallerContext,
        input: ThreadLaunchInput,
        modes: Modes,
    ) -> ToolResult {
        if input.scratch == Some(true) {
            return Err(McpFailure::invalid_request(
                "Scratch threads are not supported by this server.",
            ));
        }
        let caller_thread = match &caller.thread {
            Some(t) => self.shell(&t.thread_id).await?,
            None => None,
        };
        let project_id: ProjectId = input
            .project_id
            .clone()
            .or_else(|| caller.thread.as_ref().map(|t| t.project_id.clone()))
            .ok_or_else(|| {
                McpFailure::target_required(
                    "Pass projectId: this MCP client is not running inside a T3 thread.",
                )
            })?;
        let model_selection = match input.model_selection.clone() {
            Some(selection) => selection,
            None => match &caller_thread {
                Some(shell) => shell.model_selection.clone(),
                None => {
                    let spec = self
                        .orchestrator
                        .inner
                        .providers
                        .specs()
                        .into_iter()
                        .next()
                        .ok_or_else(|| {
                            McpFailure::new(
                                kiln_mcp::FailureCode::ProviderUnavailable,
                                "No provider is available.",
                            )
                        })?;
                    let model = self
                        .orchestrator
                        .inner
                        .providers
                        .default_model(&spec.instance_id)
                        .unwrap_or_default();
                    serde_json::from_value(json!({"instanceId": spec.instance_id, "model": model}))
                        .map_err(failure)?
                }
            },
        };
        if self
            .orchestrator
            .inner
            .providers
            .get(model_selection.instance_id.as_str())
            .is_none()
        {
            return Err(McpFailure::new(
                kiln_mcp::FailureCode::ProviderUnavailable,
                format!(
                    "Provider instance {} is not available.",
                    model_selection.instance_id
                ),
            ));
        }
        let workspace_strategy = match (&input.workspace_strategy, input.kiln_isolation.as_deref())
        {
            (Some(strategy), _) => strategy.clone(),
            (None, Some("worktree")) => {
                let root = self
                    .orchestrator
                    .workspace_root_of(project_id.as_str())
                    .await
                    .map_err(failure)?;
                default_branch_worktree(Path::new(&root)).await
            }
            (None, None) => WorkspaceStrategy::Root { branch: None },
            (None, Some(other)) => {
                return Err(McpFailure::invalid_request(format!(
                    "Unknown kilnIsolation \"{other}\": only \"worktree\"."
                )));
            }
        };
        let command_id = match &input.client_request_id {
            Some(id) => format!("mcp:{}:{}", caller.request_namespace, id),
            None => format!("mcp:{}", uuid::Uuid::new_v4()),
        };
        let launch = LaunchInput {
            thread_id: input
                .client_request_id
                .as_ref()
                .map(|_| format!("thread:mcp:{}", encode_part(&command_id))),
            command_id,
            creation_source: Some(CreationSource::Mcp),
            reuse_existing_thread: Some(input.client_request_id.is_some()),
            project_id: project_id.to_string(),
            title: input.title.clone(),
            generate_title: input.generate_title,
            model_selection: model_selection.clone(),
            runtime_mode: modes.runtime_mode,
            interaction_mode: modes.interaction_mode,
            workspace_strategy,
            initial_message: input.message.clone().map(|text| {
                crate::orchestrator::InitialMessage {
                    message_id: None,
                    text,
                    context: None,
                    attachments: Vec::new(),
                    scheduled_task_id: None,
                }
            }),
            // Work a peer link starts here stays within that link.
            link_origin: caller.link_origin(),
            delegated_from: input.delegated_from.clone(),
            terminal: None,
        };
        let outcome = self
            .orchestrator
            .launch(launch, Actor::Agent)
            .await
            .map_err(|e| McpFailure::orchestration_error(e.message))?;
        let latest = outcome.projection.runs.last();
        Ok(json!({
            "threadId": outcome.thread_id,
            "link": self.link(outcome.thread_id.as_str(), &outcome.projection.thread.title),
            "projectId": project_id,
            "modelSelection": model_json(&model_selection),
            "runId": latest.map(|r| &r.id),
            "status": latest.map(|r| run_status_name(r.status)),
        }))
    }

    async fn thread_sent_there(
        &self,
        caller: &CallerContext,
        environment_id: &str,
        send: kiln_mcp::ForwardedSend,
        sent: Value,
    ) -> ToolResult {
        match &self.remote {
            Some(remote) => remote.follow_up(caller, environment_id, send, sent).await,
            None => Ok(sent),
        }
    }

    async fn thread_title(&self, caller: &CallerContext) -> Option<String> {
        let thread = caller.thread.as_ref()?;
        let shell = self.shell(&thread.thread_id).await.ok()??;
        Some(shell.title)
    }

    async fn thread_send(&self, caller: &CallerContext, input: ThreadSendInput) -> ToolResult {
        let projection = self.projection(&input.thread_id).await?;
        assert_target_within_limits(
            caller.limits,
            &input.thread_id,
            Modes {
                runtime_mode: projection.thread.runtime_mode,
                interaction_mode: projection.thread.interaction_mode,
            },
        )?;
        kiln_mcp::fence::assert_same_link(caller, projection.thread.link_origin.as_ref())?;
        let message_id = format!("message:{}", uuid::Uuid::new_v4());
        let command_id = match &input.client_request_id {
            Some(id) => format!("mcp:{}:send:{}", caller.request_namespace, id),
            None => format!("mcp:send:{}", uuid::Uuid::new_v4()),
        };
        let (intent, dispatch_mode) = match input.mode.unwrap_or(SendMode::Auto) {
            SendMode::Auto => (json!("auto"), json!({"type": "start_immediately"})),
            SendMode::Queue => (Value::Null, json!({"type": "queue_after_active"})),
            SendMode::Steer => (json!("steer"), json!({"type": "start_immediately"})),
            SendMode::Restart => (json!("restart"), json!({"type": "start_immediately"})),
        };
        let command: Command = serde_json::from_value(json!({
            "type": "message.dispatch",
            "createdBy": "agent",
            "creationSource": "mcp",
            "commandId": command_id,
            "threadId": input.thread_id,
            "messageId": message_id,
            "text": input.message,
            "attachments": [],
            "senderThreadId": caller.thread.as_ref().map(|t| &t.thread_id),
            "freshContext": input.fresh_context,
            "outputSchema": input.output_schema,
            "deliveryIntent": intent,
            "explicitQueue": (input.mode == Some(SendMode::Queue)).then_some(true),
            "dispatchMode": dispatch_mode,
        }))
        .map_err(failure)?;
        self.orchestrator
            .dispatch(command)
            .await
            .map_err(|e| McpFailure::orchestration_error(e.to_string()))?;
        let after = self.projection(&input.thread_id).await?;
        let run = after
            .runs
            .iter()
            .find(|r| r.user_message_id.as_str() == message_id);
        let (run_id, task_id, status, delivery) = match run {
            Some(run) => (
                run.id.clone(),
                run.delegated_task_id.clone(),
                run_status_name(run.status),
                if run.status == RunStatus::Queued {
                    "queued"
                } else {
                    "started"
                },
            ),
            None => {
                let active = after.runs.iter().rev().find(|r| !terminal(r.status));
                (
                    active.map(|r| r.id.clone()).unwrap_or_else(|| "".into()),
                    active.and_then(|r| r.delegated_task_id.clone()),
                    active
                        .map(|r| run_status_name(r.status))
                        .unwrap_or(json!("running")),
                    "steered",
                )
            }
        };
        let mut result = json!({
            "threadId": input.thread_id,
            "link": self.link(input.thread_id.as_str(), &after.thread.title),
            "messageId": message_id,
            "runId": run_id,
        });
        // A run that works for a delegated task names it; others carry no `taskId` at all.
        if let Some(task_id) = task_id {
            result["taskId"] = json!(task_id);
        }
        result["status"] = status;
        result["delivery"] = json!(delivery);
        Ok(result)
    }

    async fn thread_wait(&self, _caller: &CallerContext, input: ThreadWaitInput) -> ToolResult {
        let mut events = self.orchestrator.subscribe();
        let deadline = tokio::time::Instant::now() + input.timeout;
        loop {
            let projection = self.projection(&input.thread_id).await?;
            let run = match &input.run_id {
                Some(id) => projection.runs.iter().find(|r| &r.id == id),
                None => projection.runs.last(),
            };
            if let (Some(wanted), None) = (&input.run_id, run) {
                return Err(McpFailure::new(
                    kiln_mcp::FailureCode::RunNotFound,
                    format!("Run {wanted} was not found."),
                ));
            }
            // A finished run is settled once its checkpoint has landed (a failed run lands none).
            let settled = run.is_none_or(|r| {
                terminal(r.status) && (r.checkpoint_id.is_some() || r.status == RunStatus::Failed)
            });
            if settled {
                let output = run
                    .and_then(|r| r.output.as_ref())
                    .and_then(|o| serde_json::to_value(o).ok());
                return Ok(json!({
                    "threadId": input.thread_id,
                    "runId": run.map(|r| &r.id),
                    "status": run.map(|r| run_status_name(r.status)).unwrap_or(json!("idle")),
                    "timedOut": false,
                    "next": null,
                    "resultRun": run.map(|r| json!({"runId": r.id, "status": r.status})),
                    "output": output,
                }));
            }
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            let _ = tokio::time::timeout(left.min(Duration::from_secs(1)), events.recv()).await;
            if left.is_zero() {
                return Ok(json!({
                    "threadId": input.thread_id,
                    "runId": run.map(|r| &r.id),
                    "status": run.map(|r| run_status_name(r.status)).unwrap_or(json!("idle")),
                    "timedOut": true,
                    "next": "Call t3_thread_wait again to keep waiting.",
                    "resultRun": null,
                    "output": null,
                }));
            }
        }
    }

    async fn thread_interrupt(
        &self,
        caller: &CallerContext,
        input: ThreadInterruptInput,
    ) -> ToolResult {
        let projection = self.projection(&input.thread_id).await?;
        assert_target_within_limits(
            caller.limits,
            &input.thread_id,
            Modes {
                runtime_mode: projection.thread.runtime_mode,
                interaction_mode: projection.thread.interaction_mode,
            },
        )?;
        kiln_mcp::fence::assert_same_link(caller, projection.thread.link_origin.as_ref())?;
        let key = input
            .client_request_id
            .as_ref()
            .map(|id| format!("mcp:{}:interrupt:{id}", caller.request_namespace))
            .unwrap_or_else(|| format!("mcp:interrupt:{}", uuid::Uuid::new_v4()));
        let active = projection.runs.iter().rev().find(|r| {
            matches!(
                r.status,
                RunStatus::Starting | RunStatus::Running | RunStatus::Waiting
            )
        });
        if input.stop == Some(true) {
            let stop: Command = serde_json::from_value(json!({
                "type": "thread.stop",
                "commandId": key,
                "threadId": input.thread_id,
                "reason": input.reason,
            }))
            .map_err(failure)?;
            self.orchestrator
                .dispatch(stop)
                .await
                .map_err(|e| McpFailure::orchestration_error(e.to_string()))?;
            return Ok(json!({
                "threadId": input.thread_id,
                "runId": active.map(|r| &r.id),
                "status": if active.is_some() { "interrupt_requested" } else { "no_active_run" },
            }));
        }
        let run =
            match &input.run_id {
                Some(id) => Some(projection.runs.iter().find(|r| &r.id == id).ok_or_else(
                    || {
                        McpFailure::new(
                            FailureCode::RunNotFound,
                            format!("Run {id} was not found."),
                        )
                    },
                )?),
                None => active,
            };
        let Some(run) = run else {
            return Ok(
                json!({"threadId": input.thread_id, "runId": null, "status": "no_active_run"}),
            );
        };
        if terminal(run.status) {
            return Ok(json!({
                "threadId": input.thread_id, "runId": run.id,
                "status": run_status_name(run.status),
            }));
        }
        let interrupt: Command = serde_json::from_value(json!({
            "type": "run.interrupt",
            "commandId": key,
            "threadId": input.thread_id,
            "runId": run.id,
            "reason": input.reason,
        }))
        .map_err(failure)?;
        self.orchestrator
            .dispatch(interrupt)
            .await
            .map_err(|e| McpFailure::orchestration_error(e.to_string()))?;
        Ok(json!({"threadId": input.thread_id, "runId": run.id, "status": "interrupt_requested"}))
    }

    async fn worktree_list(&self, caller: &CallerContext, input: WorktreeListInput) -> ToolResult {
        let thread_id = input
            .thread_id
            .clone()
            .or_else(|| caller.thread.as_ref().map(|t| t.thread_id.clone()))
            .ok_or_else(|| {
                McpFailure::target_required(
                    "Pass threadId: this MCP client is not running inside a T3 thread.",
                )
            })?;
        let projection = self.projection(&thread_id).await?;
        let project_id = projection.thread.project_id.clone();
        let root = self
            .orchestrator
            .blocking(move |store| store.project(&project_id))
            .await
            .map_err(failure)?
            .map(|p| p.workspace_root)
            .unwrap_or_default();
        let repo = Path::new(&root);
        let is_repo = git(repo, &["rev-parse", "--git-dir"]).await.is_some();
        if !is_repo {
            return Ok(
                json!({"refs": [], "isRepo": false, "hasPrimaryRemote": false, "nextCursor": null, "totalCount": 0}),
            );
        }
        let worktrees = kiln_git::worktree::list_worktrees(repo)
            .await
            .unwrap_or_default();
        let current = git(repo, &["rev-parse", "--abbrev-ref", "HEAD"])
            .await
            .unwrap_or_default();
        let default = git(
            repo,
            &["symbolic-ref", "--short", "refs/remotes/origin/HEAD"],
        )
        .await
        .map(|s| s.trim_start_matches("origin/").to_owned())
        .unwrap_or_else(|| "main".into());
        let listed = git(
            repo,
            &[
                "for-each-ref",
                "--format=%(refname)",
                "refs/heads",
                "refs/remotes",
            ],
        )
        .await
        .unwrap_or_default();
        let query = input.query.as_ref().map(|q| q.to_lowercase());
        let kind = input.ref_kind.unwrap_or(RefKind::All);
        let mut refs: Vec<Value> = Vec::new();
        for full in listed.lines() {
            let (name, remote) = match full.strip_prefix("refs/heads/") {
                Some(local) => (local.to_owned(), None),
                None => match full.strip_prefix("refs/remotes/") {
                    Some(r) if !r.ends_with("/HEAD") => {
                        (r.to_owned(), r.split('/').next().map(str::to_owned))
                    }
                    _ => continue,
                },
            };
            if (kind == RefKind::Local && remote.is_some())
                || (kind == RefKind::Remote && remote.is_none())
            {
                continue;
            }
            if query
                .as_ref()
                .is_some_and(|q| !name.to_lowercase().contains(q))
            {
                continue;
            }
            let worktree = worktrees.iter().find(|w| {
                remote.is_none() && w.branch.as_deref() == Some(name.as_str()) && w.is_available()
            });
            refs.push(json!({
                "name": name,
                "isRemote": remote.is_some(),
                "remoteName": remote,
                "upstreamRef": null,
                "current": remote.is_none() && name == current,
                "isDefault": remote.is_none() && name == default,
                "worktreePath": worktree.map(|w| w.path.display().to_string()),
            }));
        }
        let total = refs.len();
        let (slice, next) = page(&refs, input.cursor, input.limit.map(|l| l.min(200)));
        Ok(json!({
            "isAtRepositoryRoot": true,
            "refs": slice,
            "isRepo": true,
            "hasPrimaryRemote": git(repo, &["remote"]).await.is_some_and(|r| !r.is_empty()),
            "nextCursor": next,
            "totalCount": total,
        }))
    }

    async fn worktree_status(&self, caller: &CallerContext) -> ToolResult {
        let thread = caller.thread.as_ref().ok_or_else(|| {
            McpFailure::target_required("This MCP client is not running inside a T3 thread.")
        })?;
        let projection = self.projection(&thread.thread_id).await?;
        let project_id = projection.thread.project_id.clone();
        let root = self
            .orchestrator
            .blocking(move |store| store.project(&project_id))
            .await
            .map_err(failure)?
            .map(|p| p.workspace_root)
            .unwrap_or_default();
        Ok(json!({
            "attached": projection.thread.worktree_path.is_some(),
            "worktreePath": projection.thread.worktree_path,
            "branch": projection.thread.branch,
            "projectWorkspaceRoot": root,
            "defaultStartFromOrigin": true,
        }))
    }

    async fn delegate_task(
        &self,
        caller: &CallerContext,
        request: DelegateTaskRequest,
    ) -> ToolResult {
        let thread = caller.thread.as_ref().ok_or_else(|| {
            McpFailure::target_required("Delegating needs a calling thread with a live run.")
        })?;
        let parent = self.projection(&thread.thread_id).await?;
        let run = parent
            .runs
            .iter()
            .rev()
            .find(|r| {
                matches!(
                    r.status,
                    RunStatus::Starting | RunStatus::Running | RunStatus::Waiting
                )
            })
            .ok_or_else(|| {
                McpFailure::new(
                    FailureCode::ParentNotActive,
                    "The calling thread has no live run to delegate from.",
                )
            })?;
        let node = run.root_node_id.clone().ok_or_else(|| {
            McpFailure::new(
                FailureCode::ParentNotActive,
                "The live run has no root node.",
            )
        })?;
        let target = request.target.clone().unwrap_or_default();
        if let Some(environment) = target
            .environment_id
            .as_deref()
            .filter(|environment| *environment != self.orchestrator.environment_id())
        {
            let task_id = self
                .remote()?
                .delegate(caller, &request, &parent, &run.id, &node, environment)
                .await?;
            return self.read_task(&thread.thread_id, &task_id, false).await;
        }
        let instance = target
            .provider_instance_id
            .clone()
            .unwrap_or_else(|| parent.thread.provider_instance_id.to_string());
        if let Err(unavailable) = self.orchestrator.inner.providers.usable(&instance) {
            return Err(McpFailure::new(
                FailureCode::ProviderUnavailable,
                unavailable.message(&instance),
            ));
        }
        let model = target.model.clone().unwrap_or_else(|| {
            if instance == parent.thread.provider_instance_id.as_str() {
                parent.thread.model_selection.model.clone()
            } else {
                self.orchestrator
                    .inner
                    .providers
                    .default_model(&instance)
                    .unwrap_or_default()
            }
        });
        let workspace_strategy = match request.isolation {
            Isolation::Shared => None,
            Isolation::Worktree => Some(self.delegate_worktree_strategy(&parent).await?),
        };
        let command_id = match &request.client_request_id {
            Some(id) => format!("mcp:{}:delegate:{}", caller.request_namespace, id),
            None => format!("mcp:delegate:{}", uuid::Uuid::new_v4()),
        };
        let command: Command = serde_json::from_value(json!({
            "type": "delegated_task.request",
            "createdBy": "agent",
            "creationSource": "mcp",
            "commandId": command_id,
            "parentThreadId": thread.thread_id,
            "parentRunId": run.id,
            "parentNodeId": node,
            "task": request.task,
            "title": request.title,
            "modelSelection": {"instanceId": instance, "model": model, "options": target.selection_options()},
            "runtimeMode": request.modes.runtime_mode,
            "interactionMode": request.modes.interaction_mode,
            "workspaceStrategy": workspace_strategy,
            "completionWake": request.completion_wake,
        }))
        .map_err(failure)?;
        self.orchestrator
            .dispatch(command)
            .await
            .map_err(|e| McpFailure::orchestration_error(e.to_string()))?;
        let task_id = kiln_protocol::ids::delegated_task_node(&command_id.as_str().into());
        self.read_task(&thread.thread_id, &task_id, false).await
    }

    async fn task_status(&self, caller: &CallerContext, input: TaskStatusInput) -> ToolResult {
        let thread = caller
            .thread
            .as_ref()
            .ok_or_else(|| McpFailure::target_required("Tasks belong to the calling thread."))?;
        let result = self
            .read_task(&thread.thread_id, &input.task_id, false)
            .await?;
        self.acknowledge_if_terminal(&thread.thread_id, &input.task_id, &result)
            .await;
        Ok(result)
    }

    async fn task_wait(
        &self,
        caller: &CallerContext,
        task_id: &NodeId,
        timeout: Duration,
    ) -> Result<Option<Value>, McpFailure> {
        let thread = caller
            .thread
            .as_ref()
            .ok_or_else(|| McpFailure::target_required("Tasks belong to the calling thread."))?;
        let mut events = self.orchestrator.subscribe();
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let result = self.read_task(&thread.thread_id, task_id, false).await?;
            let terminal = matches!(
                result["status"].as_str(),
                Some("completed" | "failed" | "cancelled" | "interrupted")
            );
            if terminal
                || result["hasPendingQuestion"] == true
                || !result["pendingApproval"].is_null()
            {
                if terminal {
                    self.acknowledge_if_terminal(&thread.thread_id, task_id, &result)
                        .await;
                }
                return Ok(Some(result));
            }
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            if left.is_zero() {
                return Ok(None);
            }
            let _ = tokio::time::timeout(left.min(Duration::from_secs(1)), events.recv()).await;
        }
    }

    async fn task_wake_always(
        &self,
        caller: &CallerContext,
        task_id: &NodeId,
    ) -> Result<(), McpFailure> {
        let thread = caller
            .thread
            .as_ref()
            .ok_or_else(|| McpFailure::target_required("Tasks belong to the calling thread."))?;
        let command: Command = serde_json::from_value(json!({
            "type": "delegated_task.wake-policy",
            "commandId": format!("mcp:wake:{}:{}", encode_part(task_id.as_str()), uuid::Uuid::new_v4()),
            "parentThreadId": thread.thread_id,
            "taskId": task_id,
            "completionWake": "always",
        }))
        .map_err(failure)?;
        self.orchestrator
            .dispatch(command)
            .await
            .map(|_| ())
            .map_err(|e| McpFailure::orchestration_error(e.to_string()))
    }

    async fn create_threads(
        &self,
        caller: &CallerContext,
        input: CreateThreadsInput,
    ) -> ToolResult {
        self.create_threads_impl(caller, input).await
    }

    async fn worktree_handoff(
        &self,
        caller: &CallerContext,
        input: WorktreeHandoffInput,
    ) -> ToolResult {
        let _git_action = self.git_action()?;
        self.worktree_handoff_impl(caller, input).await
    }

    async fn thread_organize(
        &self,
        caller: &CallerContext,
        input: ThreadOrganizeInput,
    ) -> ToolResult {
        self.thread_organize_impl(caller, input).await
    }

    async fn queue(&self, caller: &CallerContext, input: QueueInput) -> ToolResult {
        self.queue_impl(caller, input).await
    }

    async fn pending_request(
        &self,
        caller: &CallerContext,
        input: PendingRequestInput,
    ) -> ToolResult {
        self.pending_request_impl(caller, input).await
    }

    async fn thread_configure(
        &self,
        caller: &CallerContext,
        input: ThreadConfigureInput,
    ) -> ToolResult {
        self.thread_configure_impl(caller, input).await
    }

    async fn thread_transfer(
        &self,
        caller: &CallerContext,
        input: ThreadTransferInput,
    ) -> ToolResult {
        self.thread_transfer_impl(caller, input).await
    }

    async fn thread_update(&self, caller: &CallerContext, input: ThreadUpdateInput) -> ToolResult {
        self.thread_update_impl(caller, input).await
    }

    async fn thread_pull_requests(
        &self,
        caller: &CallerContext,
        call: PullRequestCall,
    ) -> ToolResult {
        self.thread_pull_requests_impl(caller, call).await
    }

    async fn issues(&self, caller: &CallerContext, call: IssueCall) -> ToolResult {
        self.issue_tools_impl(caller, call).await
    }

    async fn background_wait(
        &self,
        caller: &CallerContext,
        input: BackgroundWaitInput,
    ) -> ToolResult {
        let thread = caller
            .thread
            .as_ref()
            .ok_or_else(|| McpFailure::target_required("Background work belongs to a thread."))?;
        let awaited = input.waiting.unwrap_or(true);
        // `ThreadManagementBackgroundWaitError` messages.
        let matched = match sessions::await_background_tasks(
            &self.orchestrator,
            &thread.thread_id,
            input.task_ids.clone(),
            awaited,
        )
        .await
        {
            Ok(matched) => matched,
            Err(SessionError::NoSession) => {
                return Err(McpFailure::new(
                    FailureCode::OrchestrationError,
                    "This thread has no live provider session.",
                ));
            }
            Err(SessionError::Provider(kiln_providers::error::ProviderError::Unsupported {
                ..
            })) => {
                return Err(McpFailure::new(
                    FailureCode::InvalidRequest,
                    "This provider cannot mark background work as awaited.",
                ));
            }
            Err(_) => {
                return Err(McpFailure::new(
                    FailureCode::OrchestrationError,
                    "Failed to update the awaited background work.",
                ));
            }
        };
        if awaited && matched.is_empty() {
            return Err(McpFailure::new(
                FailureCode::InvalidRequest,
                "None of these IDs is running background work on this thread, so this request registers no wait for them. If the task already finished, read its output now. Otherwise pass the task ID of a background command or Monitor you started. Subagent, Agent tool, and Workflow runs already keep the thread working until they finish, and delegate_task IDs don't go here either.",
            ));
        }
        let unmatched: Vec<&String> = input
            .task_ids
            .iter()
            .filter(|id| !matched.contains(id))
            .collect();
        Ok(json!({"matched": matched, "unmatched": unmatched}))
    }

    async fn environment_link(
        &self,
        caller: &CallerContext,
        input: kiln_mcp::input::EnvironmentLinkInput,
    ) -> ToolResult {
        match &self.link_requests {
            Some(requests) => requests.request(caller, input).await,
            None => Err(McpFailure::new(
                kiln_mcp::FailureCode::OrchestrationError,
                "Asking the user to link an environment is not supported by this server.",
            )),
        }
    }

    async fn request_secret(
        &self,
        caller: &CallerContext,
        input: RequestSecretInput,
    ) -> ToolResult {
        crate::mcp_secrets::request_secret(&self.orchestrator, caller, input).await
    }

    async fn task_cancel(&self, caller: &CallerContext, input: TaskCancelInput) -> ToolResult {
        let thread = caller
            .thread
            .as_ref()
            .ok_or_else(|| McpFailure::target_required("Tasks belong to the calling thread."))?;
        let parent = self.projection(&thread.thread_id).await?;
        let task = parent
            .subagents
            .iter()
            .find(|t| t.id == input.task_id)
            .ok_or_else(|| {
                McpFailure::new(
                    FailureCode::TaskNotFound,
                    format!("Delegated task {} was not found.", input.task_id),
                )
            })?;
        let before = self
            .read_task(&thread.thread_id, &input.task_id, false)
            .await?;
        let status = before["status"].as_str().unwrap_or("running").to_owned();
        if matches!(
            status.as_str(),
            "completed" | "failed" | "cancelled" | "interrupted"
        ) {
            return Ok(json!({"taskId": input.task_id, "status": status}));
        }
        if task.remote_child.is_some() {
            self.remote()?
                .cancel(caller, &parent, task, input.reason.clone())
                .await?;
            return Ok(json!({"taskId": input.task_id, "status": "cancel_requested"}));
        }
        let dispose: Command = serde_json::from_value(json!({
            "type": "delegated_task.completion-delivery.dispose",
            "commandId": format!("mcp:dispose:{}:{}", encode_part(input.task_id.as_str()), uuid::Uuid::new_v4()),
            "parentThreadId": thread.thread_id,
            "taskId": input.task_id,
        }))
        .map_err(failure)?;
        self.orchestrator
            .dispatch(dispose)
            .await
            .map_err(|e| McpFailure::orchestration_error(e.to_string()))?;
        if let Some(child) = &task.child_thread_id {
            let stop: Command = serde_json::from_value(json!({
                "type": "thread.stop",
                "commandId": format!("mcp:stop:{}:{}", encode_part(child.as_str()), uuid::Uuid::new_v4()),
                "threadId": child,
                "reason": input.reason,
            }))
            .map_err(failure)?;
            self.orchestrator
                .dispatch(stop)
                .await
                .map_err(|e| McpFailure::orchestration_error(e.to_string()))?;
        }
        Ok(json!({"taskId": input.task_id, "status": "cancel_requested"}))
    }
}

fn model_json(selection: &ModelSelection) -> Value {
    let mut value = json!({"instanceId": selection.instance_id, "model": selection.model});
    if let Some(options) = &selection.options {
        value["options"] = options.clone();
    }
    value
}

/// Runs `git` in `cwd`; stdout (trimmed) on success.
async fn git(cwd: &Path, args: &[&str]) -> Option<String> {
    let output = tokio::process::Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(args)
        .output()
        .await
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

/// Kiln-only `kilnIsolation: "worktree"` (LINK2): a new worktree from the project's default
/// branch on its primary remote, fetched fresh (`origin/main`, `startFromOrigin`), as
/// `t3_thread_launch` would be asked for by hand. Without a remote, from the checkout's `HEAD`.
async fn default_branch_worktree(root: &Path) -> WorkspaceStrategy {
    let remote = kiln_git::actions::primary_remote(root).await.ok().flatten();
    let base = match &remote {
        Some(remote) => kiln_git::actions::default_branch_name(root, remote)
            .await
            .ok()
            .flatten()
            .map(|branch| format!("{remote}/{branch}")),
        None => None,
    };
    WorkspaceStrategy::Worktree {
        start_from_origin: Some(base.is_some()),
        base_ref: base.unwrap_or_else(|| "HEAD".to_owned()),
        branch: None,
        repositories: None,
    }
}
