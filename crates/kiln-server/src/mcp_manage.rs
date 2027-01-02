//! The thread-management MCP tools: `create_threads`, `t3_thread_update`, `t3_thread_organize`
//! and `t3_worktree_handoff`, over the orchestrator. Outputs follow upstream's `outputSchema`s.

use std::path::{Path, PathBuf};
use std::time::Duration;

use kiln_mcp::input::*;
use kiln_mcp::{CallerContext, McpFailure, Modes, ToolResult, assert_target_within_limits};
use kiln_protocol::ids::{ProjectId, ThreadId, encode_part};
use kiln_protocol::orchestration::{
    Actor, Command, CreationSource, ModelSelection, RunStatus, ThreadProjection, WorkspaceStrategy,
};
use serde_json::{Value, json};

use crate::mcp_api::{OrchestratorApi, failure, run_status_name};
use crate::orchestrator::{DispatchError, InitialMessage, LaunchInput};

pub(crate) const UNAVAILABLE: &str = "The operation could not be completed.";

/// A command the thread tools could not dispatch: the rejection's own text (cut off at 1000
/// characters), else the generic one (`threadAccess.ts`).
pub(crate) fn dispatch_failure(error: DispatchError) -> McpFailure {
    match error {
        DispatchError::Rejected(text) => {
            McpFailure::orchestration_error(text.chars().take(1000).collect::<String>())
        }
        DispatchError::ProviderBusy(text) => McpFailure::invalid_request(text),
        DispatchError::McpDenied(failure) => failure,
        _ => McpFailure::orchestration_error(UNAVAILABLE),
    }
}

/// The first line of a title that says something, as upstream stores it (`firstLineTitle`);
/// empty if none does.
pub(crate) fn first_line(title: &str) -> String {
    title
        .split(['\r', '\n', '\u{2028}', '\u{2029}'])
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_default()
        .to_owned()
}

/// The caller may act on this thread: it is within the caller's mode limits and, for a fenced
/// peer link, was started by the same link.
pub(crate) fn within_limits(
    caller: &CallerContext,
    projection: &ThreadProjection,
) -> Result<(), McpFailure> {
    kiln_mcp::fence::assert_same_link(caller, projection.thread.link_origin.as_ref())?;
    assert_target_within_limits(
        caller.limits,
        &projection.thread.id,
        Modes {
            runtime_mode: projection.thread.runtime_mode,
            interaction_mode: projection.thread.interaction_mode,
        },
    )
}

pub(crate) fn target_thread(
    caller: &CallerContext,
    asked: Option<&ThreadId>,
) -> Result<ThreadId, McpFailure> {
    asked
        .cloned()
        .or_else(|| caller.thread.as_ref().map(|t| t.thread_id.clone()))
        .ok_or_else(|| {
            McpFailure::target_required(
                "Pass threadId: this MCP client is not running inside a T3 thread.",
            )
        })
}

impl OrchestratorApi {
    pub(crate) async fn create_threads_impl(
        &self,
        caller: &CallerContext,
        input: CreateThreadsInput,
    ) -> ToolResult {
        let own = caller.thread.as_ref().ok_or_else(|| {
            McpFailure::target_required("This MCP client is not running inside a T3 thread.")
        })?;
        let parent = self.projection(&own.thread_id).await?;
        let mut created = Vec::new();
        for (index, spec) in input.threads.iter().enumerate() {
            let target = spec.target.clone().unwrap_or_default();
            let project_id: ProjectId = target
                .project_id
                .clone()
                .unwrap_or_else(|| parent.thread.project_id.clone());
            let selection = self.selection_for(&target, &parent.thread.model_selection)?;
            // The new thread inherits the caller's checkout: its worktree, else its branch.
            let strategy = match (
                &parent.thread.worktree_path,
                project_id == parent.thread.project_id,
            ) {
                (Some(path), true) => WorkspaceStrategy::ExistingWorktree {
                    worktree_path: path.clone(),
                    branch: parent.thread.branch.clone(),
                },
                _ => WorkspaceStrategy::Root { branch: None },
            };
            let key = input
                .client_request_id
                .clone()
                .map(|id| format!("{id}:{index}"));
            let command_id = match &key {
                Some(id) => format!("mcp:{}:create-threads:{id}", caller.request_namespace),
                None => format!("mcp:create-threads:{}", uuid::Uuid::new_v4()),
            };
            let title = spec
                .title
                .clone()
                .or_else(|| spec.prompt.as_deref().map(crate::effects::title_from))
                .unwrap_or_else(|| "New thread".to_owned());
            let launch = LaunchInput {
                thread_id: key
                    .as_ref()
                    .map(|_| format!("thread:mcp:{}", encode_part(&command_id))),
                command_id,
                creation_source: Some(CreationSource::Mcp),
                reuse_existing_thread: Some(key.is_some()),
                project_id: project_id.to_string(),
                title,
                generate_title: Some(spec.title.is_none() && spec.prompt.is_some()),
                model_selection: selection.clone(),
                runtime_mode: spec.modes.runtime_mode,
                interaction_mode: spec.modes.interaction_mode,
                workspace_strategy: strategy,
                initial_message: spec.prompt.clone().map(|text| InitialMessage {
                    message_id: None,
                    text,
                    context: None,
                    attachments: Vec::new(),
                    scheduled_task_id: None,
                }),
                link_origin: caller.link_origin(),
                delegated_from: None,
                terminal: None,
            };
            let outcome = self
                .orchestrator
                .launch(launch, Actor::Agent)
                .await
                .map_err(|e| McpFailure::orchestration_error(e.message))?;
            let latest = outcome.projection.runs.last();
            created.push(json!({
                "threadId": outcome.thread_id,
                "link": self.link(outcome.thread_id.as_str(), &outcome.projection.thread.title),
                "runId": latest.map(|r| &r.id),
                "status": latest.map_or(json!("idle"), |r| run_status_name(r.status)),
                "title": outcome.projection.thread.title,
                "createdBy": "agent",
                "creationSource": "mcp",
                "providerInstanceId": selection.instance_id,
                "model": selection.model,
            }));
        }
        Ok(json!({"threads": created}))
    }

    /// The provider and model a new thread runs on: the target's, else the caller's.
    fn selection_for(
        &self,
        target: &TaskTarget,
        inherited: &ModelSelection,
    ) -> Result<ModelSelection, McpFailure> {
        let instance = target
            .provider_instance_id
            .clone()
            .unwrap_or_else(|| inherited.instance_id.to_string());
        let spec = self
            .orchestrator
            .inner
            .providers
            .get(&instance)
            .ok_or_else(|| {
                McpFailure::new(
                    kiln_mcp::FailureCode::ProviderUnavailable,
                    format!("Provider instance {instance} is not available."),
                )
            })?;
        let model = match &target.model {
            Some(model) => model.clone(),
            None if spec.instance_id == inherited.instance_id.as_str() => inherited.model.clone(),
            None => self
                .orchestrator
                .inner
                .providers
                .default_model(&instance)
                .unwrap_or_default(),
        };
        serde_json::from_value(json!({"instanceId": instance, "model": model})).map_err(failure)
    }

    pub(crate) async fn thread_update_impl(
        &self,
        caller: &CallerContext,
        input: ThreadUpdateInput,
    ) -> ToolResult {
        let thread_id = target_thread(caller, input.thread_id.as_ref())?;
        let projection = self.projection(&thread_id).await?;
        within_limits(caller, &projection)?;
        let (action, patch) = match input.action {
            UpdateAction::Rename => {
                let title = input
                    .title
                    .as_deref()
                    .map(first_line)
                    .filter(|t| !t.is_empty())
                    .ok_or_else(|| McpFailure::invalid_request("rename requires a title."))?;
                ("rename", json!({"title": title}))
            }
            UpdateAction::RegenerateTitle => ("regenerate_title", json!({"regenerateTitle": true})),
        };
        let request_key = input
            .client_request_id
            .clone()
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let command_id = format!(
            "command:mcp:{}:thread-update:{}:{action}:{}",
            encode_part(&caller.request_namespace),
            encode_part(thread_id.as_str()),
            encode_part(&request_key)
        );
        let mut command = json!({
            "type": "thread.metadata.update", "commandId": command_id, "threadId": thread_id,
        });
        for (key, value) in patch.as_object().into_iter().flatten() {
            command[key] = value.clone();
        }
        let command: Command = serde_json::from_value(command).map_err(failure)?;
        let done = self
            .orchestrator
            .dispatch(command)
            .await
            .map_err(|e| McpFailure::orchestration_error(e.to_string()))?;
        let after = self.projection(&thread_id).await?;
        let wire = serde_json::to_value(&after.thread).unwrap_or(Value::Null);
        Ok(json!({
            "threadId": thread_id,
            "action": action,
            "commandId": command_id,
            "sequence": done.sequence,
            "title": after.thread.title,
            "titleRegeneration": wire.get("titleRegeneration").filter(|v| !v.is_null()).map(|r| json!({
                "requestId": r["requestId"], "startedAt": r["startedAt"],
            })),
            "linkedPullRequest": wire.get("linkedPullRequest").cloned().filter(|v| !v.is_null()),
            "updatedAt": wire["updatedAt"],
        }))
    }

    pub(crate) async fn thread_organize_impl(
        &self,
        caller: &CallerContext,
        input: ThreadOrganizeInput,
    ) -> ToolResult {
        let thread_id = target_thread(caller, input.thread_id.as_ref())?;
        let projection = self.projection(&thread_id).await?;
        within_limits(caller, &projection)?;
        let own = caller
            .thread
            .as_ref()
            .is_some_and(|t| t.thread_id == thread_id);
        let command_id = format!("command:mcp:thread-organize:{}", uuid::Uuid::new_v4());
        let common = json!({"commandId": command_id, "threadId": thread_id});
        let with = |kind: &str, extra: Value| {
            let mut command = common.clone();
            command["type"] = json!(kind);
            for (key, value) in extra.as_object().into_iter().flatten() {
                command[key] = value.clone();
            }
            command
        };
        let command = match input.action {
            OrganizeAction::Pin => with("thread.pin", json!({})),
            OrganizeAction::Unpin => with("thread.unpin", json!({})),
            OrganizeAction::Snooze => {
                let until = input
                    .snoozed_until
                    .clone()
                    .ok_or_else(|| McpFailure::invalid_request("snooze requires snoozedUntil."))?;
                with("thread.snooze", json!({"snoozedUntil": until}))
            }
            OrganizeAction::Unsnooze => with("thread.unsnooze", json!({"reason": "user"})),
            OrganizeAction::Unsettle => with("thread.unsettle", json!({"reason": "user"})),
            OrganizeAction::MarkUnread => with("thread.mark-unread", json!({})),
            OrganizeAction::Archive => with("thread.archive", json!({})),
            OrganizeAction::Unarchive => with("thread.unarchive", json!({})),
            OrganizeAction::Settle => {
                let running = projection.runs.iter().any(|r| {
                    matches!(
                        r.status,
                        RunStatus::Preparing
                            | RunStatus::Starting
                            | RunStatus::Running
                            | RunStatus::Waiting
                    )
                });
                if own && running {
                    // Settling the thread you are running in applies when your turn ends.
                    self.settle_after_turn(thread_id.clone());
                    let id = thread_id.clone();
                    let head = self
                        .orchestrator
                        .blocking(move |store| store.thread_snapshot(&id))
                        .await
                        .map(|(head, _)| head)
                        .unwrap_or_default();
                    return Ok(json!({"sequence": head}));
                }
                with("thread.settle", json!({}))
            }
        };
        let command: Command = serde_json::from_value(command).map_err(failure)?;
        let done = self
            .orchestrator
            .dispatch(command)
            .await
            .map_err(|e| McpFailure::orchestration_error(e.to_string()))?;
        Ok(json!({"sequence": done.sequence}))
    }

    /// Settles `thread_id` once its turn is over, unless that turn failed or work is queued.
    fn settle_after_turn(&self, thread_id: ThreadId) {
        let orchestrator = self.orchestrator.clone();
        let settling = orchestrator.inner.work_gate.follow_up();
        tokio::spawn(async move {
            let _settling = settling;
            for _ in 0..1200 {
                tokio::time::sleep(Duration::from_millis(500)).await;
                let Ok(Some(projection)) = orchestrator.projection(&thread_id).await else {
                    return;
                };
                let busy = projection.runs.iter().any(|r| {
                    matches!(
                        r.status,
                        RunStatus::Preparing
                            | RunStatus::Starting
                            | RunStatus::Running
                            | RunStatus::Waiting
                            | RunStatus::Queued
                    )
                });
                if busy {
                    continue;
                }
                let ended_well = projection
                    .runs
                    .iter()
                    .max_by_key(|r| r.ordinal)
                    .is_some_and(|r| {
                        matches!(r.status, RunStatus::Completed | RunStatus::Interrupted)
                    });
                if ended_well
                    && let Ok(command) = serde_json::from_value::<Command>(json!({
                        "type": "thread.settle",
                        "commandId": format!("command:mcp:thread-settle:{}", uuid::Uuid::new_v4()),
                        "threadId": thread_id,
                    }))
                {
                    let _ = orchestrator.dispatch(command).await;
                }
                return;
            }
        });
    }

    pub(crate) async fn worktree_handoff_impl(
        &self,
        caller: &CallerContext,
        input: WorktreeHandoffInput,
    ) -> ToolResult {
        let own = caller.thread.as_ref().ok_or_else(|| {
            McpFailure::target_required(
                "Worktree handoff acts as the calling T3 thread, so it needs an agent running inside T3 Code.",
            )
        })?;
        let projection = self.projection(&own.thread_id).await?;
        within_limits(caller, &projection)?;
        if let Some(path) = &projection.thread.worktree_path {
            return Err(McpFailure::invalid_request(format!(
                "This thread already works in the worktree '{path}'."
            )));
        }
        let project_id = projection.thread.project_id.clone();
        let project = self
            .orchestrator
            .blocking(move |store| store.project(&project_id))
            .await
            .map_err(failure)?
            .ok_or_else(|| McpFailure::invalid_request("The thread's project was not found."))?;
        let root = PathBuf::from(&project.workspace_root);
        if kiln_git::repo::repository_root(&root).await.is_none() {
            return Err(McpFailure::invalid_request(format!(
                "Project workspace '{}' is not a git repository.",
                root.display()
            )));
        }
        let existing = kiln_git::repo::list_refs(
            &root,
            &kiln_git::repo::ListRefs {
                query: Some(input.branch.clone()),
                kind: kiln_git::repo::RefKind::Local,
                limit: Some(200),
                ..Default::default()
            },
        )
        .await
        .map_err(failure)?;
        if let Some(found) = existing.refs.iter().find(|r| r.name == input.branch) {
            return Err(McpFailure::invalid_request(format!(
                "Branch '{}' already exists{}. Choose a different branch name, or delete the existing branch{} first.",
                input.branch,
                found
                    .worktree_path
                    .as_ref()
                    .map_or(String::new(), |p| format!(" and is checked out at '{p}'")),
                if found.worktree_path.is_some() {
                    " and its worktree"
                } else {
                    ""
                },
            )));
        }
        let base_ref = match input.base_ref.clone() {
            Some(base) => base,
            None => kiln_git::repo::current_branch(&root).await.ok_or_else(|| {
                McpFailure::invalid_request(
                    "Could not determine the current branch of the project workspace (detached HEAD?). Pass baseRef explicitly.",
                )
            })?,
        };
        let start_from_origin = input.start_from_origin.unwrap_or(true);
        let manager = self
            .orchestrator
            .worktree_manager_for(own.thread_id.as_str());
        let created = kiln_git::worktree::create_worktree(kiln_git::worktree::CreateWorktree {
            repo: &root,
            base_ref: &base_ref,
            branch: Some(&input.branch),
            branch_prefix: &crate::server_settings::worktree_branch_prefix(
                &self.orchestrator.inner.home,
            ),
            worktrees_dir: &self.orchestrator.inner.worktrees_dir,
            start_from_origin,
            manager: &manager,
        })
        .await
        .map_err(|e| {
            McpFailure::orchestration_error(format!("Unable to create the worktree: {e}"))
        })?;

        let bind: Command = serde_json::from_value(json!({
            "type": "thread.metadata.update",
            "commandId": format!("command:mcp:{}:worktree-handoff:{}", encode_part(&caller.request_namespace), encode_part(own.thread_id.as_str())),
            "threadId": own.thread_id,
            "branch": created.branch,
            "worktreePath": created.path.display().to_string(),
            "expectedWorktreePath": null,
        }))
        .map_err(failure)?;
        let bound = self.orchestrator.dispatch(bind).await;
        if let Err(error) = bound {
            // Nothing points at the worktree, so it must not outlive the failure.
            let _ = kiln_git::worktree::remove_worktree(&root, &created.path, true, &manager).await;
            let _ = kiln_git::repo::run_git(&root, &["branch", "-D", "--", &created.branch]).await;
            return Err(McpFailure::orchestration_error(format!(
                "Unable to re-point the thread at the worktree: {error}"
            )));
        }

        let continuation = match &input.continuation_prompt {
            None => json!({"status": "skipped"}),
            Some(prompt) => {
                let running = projection.runs.iter().any(|r| {
                    matches!(
                        r.status,
                        RunStatus::Preparing
                            | RunStatus::Starting
                            | RunStatus::Running
                            | RunStatus::Waiting
                    )
                });
                let message: Command = serde_json::from_value(json!({
                    "type": "message.dispatch", "createdBy": "agent", "creationSource": "mcp",
                    "commandId": format!("command:mcp:worktree-handoff-continuation:{}", encode_part(own.thread_id.as_str())),
                    "threadId": own.thread_id,
                    "messageId": format!("message:mcp:worktree-handoff:{}", uuid::Uuid::new_v4()),
                    "text": prompt, "attachments": [],
                    "dispatchMode": {"type": if running { "queue_after_active" } else { "start_immediately" }},
                }))
                .map_err(failure)?;
                match self.orchestrator.dispatch(message).await {
                    Ok(_) => json!({
                        "status": "scheduled",
                        "delivery": if running { "queued" } else { "started" },
                    }),
                    Err(error) => json!({"status": "failed", "detail": error.to_string()}),
                }
            }
        };

        let setup_script = if input.run_setup_script == Some(false) {
            json!({"status": "skipped"})
        } else {
            run_handoff_setup(&root, &created.path, &project).await
        };
        let scheduled = continuation["status"] == "scheduled";
        Ok(json!({
            "worktreePath": created.path.display().to_string(),
            "branch": created.branch,
            "baseRef": base_ref,
            "startedFromOrigin": start_from_origin
                && kiln_git::repo::run_git(&root, &["remote"]).await.is_ok_and(|o| !o.stdout.trim().is_empty()),
            "setupScript": setup_script,
            "continuation": continuation,
            "note": if scheduled {
                "Handoff recorded. Changing the workspace detaches this provider session, so the current turn ends shortly after this call; the queued continuation prompt then starts the next turn inside the worktree with the conversation preserved. The worktree is not removed automatically when the thread is deleted."
            } else {
                "Handoff recorded. Changing the workspace detaches this provider session, so the current turn ends shortly after this call; the conversation continues inside the worktree when the thread receives its next message. Pass continuationPrompt to resume automatically. The worktree is not removed automatically when the thread is deleted."
            },
        }))
    }
}

/// Runs the project's worktree-create script (project script, else `t3.json`'s) to completion.
async fn run_handoff_setup(
    root: &Path,
    worktree: &Path,
    project: &kiln_protocol::orchestration::ProjectShell,
) -> Value {
    let Some(script) = crate::orchestrator::setup_script(root, project).await else {
        return json!({"status": "no-script"});
    };
    let context = kiln_git::scripts::ScriptContext {
        project_root: root,
        worktree_path: Some(worktree),
        extra_env: Default::default(),
    };
    match kiln_git::scripts::run_project_script(&script, &context).await {
        Ok(run) if run.exit_code == Some(0) => json!({
            "status": "started",
            "scriptName": script.name,
            "terminalId": format!("setup-script:{}", uuid::Uuid::new_v4()),
        }),
        Ok(run) => json!({
            "status": "failed",
            "detail": format!("Setup script exited with {}.", run.exit_code.map_or("no exit code".to_owned(), |c| c.to_string())),
        }),
        Err(error) => json!({"status": "failed", "detail": error.to_string()}),
    }
}
