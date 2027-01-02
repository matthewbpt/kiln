//! `orchestration.launchThread`: a new thread in a workspace (the project checkout, an existing
//! worktree, or a worktree made for it), optionally with its first message.
//!
//! Upstream creates the run `preparing` and releases it once the worktree is ready. Here the
//! worktree is made first and the thread is created already bound to it, so the first run starts
//! normally; clients see the same thread, branch and worktree path.

use std::path::{Path, PathBuf};

use kiln_git::worktree::{NewBranchRefusal, new_branch_refusal};
use kiln_protocol::ids::ThreadId;
use kiln_protocol::orchestration::{
    Actor, ChatAttachment, Command, CreationSource, InteractionMode, LinkOrigin, LinkedThread,
    ModelSelection, RuntimeMode, ThreadProjection, WorkspaceStrategy,
};
use kiln_store::{AggregateKind, CommandReceipt};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::prepare::run_setup_script;
use super::{CommitPrecondition, DispatchError, Orchestrator};

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LaunchInput {
    pub command_id: String,
    pub creation_source: Option<CreationSource>,
    pub thread_id: Option<String>,
    pub reuse_existing_thread: Option<bool>,
    pub project_id: String,
    pub title: String,
    pub generate_title: Option<bool>,
    pub model_selection: ModelSelection,
    pub runtime_mode: RuntimeMode,
    pub interaction_mode: InteractionMode,
    pub workspace_strategy: WorkspaceStrategy,
    pub initial_message: Option<InitialMessage>,
    /// The peer link that started this thread, stamped once and never changed.
    #[serde(default)]
    pub link_origin: Option<LinkOrigin>,
    /// The thread in a linked environment that delegated this one. Honoured only with
    /// `link_origin`, so a client cannot claim a remote parent.
    #[serde(default)]
    pub delegated_from: Option<LinkedThread>,
    /// Makes the new thread a Terminal thread (see `crate::terminal_threads`). Not on the wire:
    /// neither T3's launch nor an agent's tools can ask for one.
    #[serde(skip)]
    pub terminal: Option<NewTerminal>,
}

/// What a new Terminal thread's CLI starts with.
#[derive(Debug, Clone)]
pub struct NewTerminal {
    /// `None`: the provider names it once the CLI starts.
    pub native_session_id: Option<String>,
    /// The CLI is given it, not the thread: the thread records what the CLI reports.
    pub first_message: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InitialMessage {
    pub message_id: Option<String>,
    pub text: String,
    pub context: Option<Value>,
    #[serde(default)]
    pub attachments: Vec<ChatAttachment>,
    /// The scheduled task that sent this message (`scheduledTaskId`).
    #[serde(default)]
    pub scheduled_task_id: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LaunchOutcome {
    pub thread_id: ThreadId,
    pub projection: ThreadProjection,
    pub resumed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sequence: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
#[error("{message}")]
pub struct LaunchError {
    pub command_id: String,
    pub project_id: String,
    pub message: String,
}

impl Orchestrator {
    pub async fn launch(
        &self,
        input: LaunchInput,
        created_by: Actor,
    ) -> Result<LaunchOutcome, LaunchError> {
        self.launch_if(input, created_by, None).await
    }

    pub(crate) async fn launch_if(
        &self,
        input: LaunchInput,
        created_by: Actor,
        precondition: Option<CommitPrecondition>,
    ) -> Result<LaunchOutcome, LaunchError> {
        let fail = |message: String| LaunchError {
            command_id: input.command_id.clone(),
            project_id: input.project_id.clone(),
            message,
        };
        let dispatch_failed = |e: DispatchError| fail(e.to_string());
        let starting = self.inner.work_gate.starting();
        let _starting = starting.ok_or_else(|| fail(crate::work::CLOSED.into()))?;
        let thread_id = ThreadId::new(match &input.thread_id {
            Some(id) => id.clone(),
            None => {
                let command_id = input.command_id.as_str().into();
                self.blocking(move |store| store.accepted_thread_create_id(&command_id))
                    .await
                    .map_err(dispatch_failed)?
                    .unwrap_or_else(|| uuid::Uuid::new_v4().to_string())
            }
        });
        let receipt = CommandReceipt {
            command_id: input.command_id.as_str().into(),
            aggregate_kind: AggregateKind::Thread,
            aggregate_id: thread_id.to_string(),
            command_type: "thread.create".into(),
        };
        // A retry (or a reused thread) must not make a second worktree.
        let replay = receipt.clone();
        let replayed = self
            .blocking(move |store| store.replay_command(&replay))
            .await
            .map_err(dispatch_failed)?;
        let existing = self.projection(&thread_id).await.map_err(dispatch_failed)?;
        if let Some(existing) = existing
            && (replayed.is_some() || input.reuse_existing_thread == Some(true))
        {
            // An earlier attempt may have created the thread and died before its first message
            // went out; the message has its own idempotency key, so sending again is safe.
            if replayed.is_some() && input.initial_message.is_some() {
                // The earlier attempt's own message command replays; only a missing one is new.
                let strategy = match &input.workspace_strategy {
                    strategy @ WorkspaceStrategy::Worktree { .. } => Some(strategy),
                    _ => None,
                };
                self.dispatch_initial_message(
                    &input,
                    &thread_id,
                    created_by,
                    strategy,
                    precondition,
                )
                .await
                .map_err(dispatch_failed)?;
                let projection = self
                    .projection(&thread_id)
                    .await
                    .map_err(dispatch_failed)?
                    .unwrap_or(existing);
                return Ok(LaunchOutcome {
                    thread_id,
                    projection,
                    resumed: true,
                    sequence: None,
                });
            }
            return Ok(LaunchOutcome {
                thread_id,
                projection: existing,
                resumed: true,
                sequence: None,
            });
        }

        let project_id: kiln_protocol::ids::ProjectId = input.project_id.as_str().into();
        let project = self
            .blocking(move |store| store.project(&project_id))
            .await
            .map_err(dispatch_failed)?
            .ok_or_else(|| fail(format!("Project {} was not found.", input.project_id)))?;
        self.inner
            .launch_pauses
            .reach(crate::telegram::pauses::WORKSPACE)
            .await;
        // A "No project" thread works in a folder of its own, never in a worktree.
        let mut strategy = input.workspace_strategy.clone();
        // The folder claimed for a scratch thread, until the thread exists to own it.
        let mut claimed_folder: Option<PathBuf> = None;
        if self.is_scratch_project(&project.id).await {
            if matches!(strategy, WorkspaceStrategy::Worktree { .. }) {
                strategy = WorkspaceStrategy::Root { branch: None };
            }
            if matches!(strategy, WorkspaceStrategy::Root { .. }) {
                let text = input
                    .initial_message
                    .as_ref()
                    .map_or(input.title.as_str(), |m| m.text.as_str());
                if let Some(folder) = self
                    .folder_for_thread(&project.id, &thread_id, text)
                    .await
                    .map_err(fail)?
                {
                    strategy = WorkspaceStrategy::ExistingWorktree {
                        worktree_path: folder.display().to_string(),
                        branch: None,
                    };
                    claimed_folder = Some(folder);
                }
            }
        } else if let WorkspaceStrategy::Worktree {
            branch: Some(branch),
            ..
        } = &strategy
            && let Some(refusal) = new_branch_refusal(
                Path::new(&project.workspace_root),
                branch,
                &crate::server_settings::worktree_branch_prefix(&self.inner.home),
            )
            .await
        {
            let title = &project.title;
            return Err(fail(match refusal {
                NewBranchRefusal::Invalid => {
                    format!("Branch \"{branch}\" is not a valid Git branch name.")
                }
                NewBranchRefusal::Exists => {
                    format!("Branch \"{branch}\" already exists in project \"{title}\".")
                }
                NewBranchRefusal::Conflicts(existing) => format!(
                    "Branch \"{branch}\" cannot be created in project \"{title}\": branch \"{existing}\" exists."
                ),
            }));
        }
        // A launch with a message into a new worktree starts its run `preparing`: the thread
        // exists at once and the worktree, branch name and setup script follow in the background.
        let deferred = input.initial_message.is_some()
            && matches!(strategy, WorkspaceStrategy::Worktree { .. });
        let (branch, worktree_path) = if deferred {
            let WorkspaceStrategy::Worktree { branch, .. } = &strategy else {
                unreachable!("deferred launches use a worktree strategy")
            };
            (
                Some(branch.clone().unwrap_or_else(|| {
                    kiln_git::worktree::temporary_worktree_branch_name(
                        &crate::server_settings::worktree_branch_prefix(&self.inner.home),
                    )
                })),
                None,
            )
        } else {
            match self
                .prepare_workspace(Path::new(&project.workspace_root), &strategy, &thread_id)
                .await
            {
                Ok(bound) => bound,
                Err(message) => {
                    release_claimed_folder(claimed_folder.as_deref()).await;
                    return Err(fail(message));
                }
            }
        };

        // A Chat thread's worktree is set up before its first run; a CLI has no run to wait for.
        if input.terminal.is_some()
            && matches!(strategy, WorkspaceStrategy::Worktree { .. })
            && let (Some(branch), Some(path)) = (&branch, &worktree_path)
        {
            let root = Path::new(&project.workspace_root);
            if let Err(message) =
                run_setup_script(&self.inner.work_gate, root, Path::new(path), &project).await
            {
                self.remove_new_worktree(&thread_id, root, Path::new(path), branch)
                    .await;
                return Err(fail(message));
            }
        }

        let created: Command = serde_json::from_value(json!({
            "type": "thread.create",
            "createdBy": created_by,
            "creationSource": input.creation_source.unwrap_or(CreationSource::Web),
            "commandId": input.command_id,
            "threadId": thread_id,
            "projectId": input.project_id,
            "title": input.title,
            "titleRenamed": (input.generate_title == Some(false)).then_some(true),
            "modelSelection": input.model_selection,
            "runtimeMode": input.runtime_mode,
            "interactionMode": input.interaction_mode,
            "branch": branch,
            "worktreePath": worktree_path,
            "linkOrigin": input.link_origin,
            "delegatedFrom": input.delegated_from,
        }))
        .map_err(|e| fail(e.to_string()))?;
        let mut sequence = match self
            .dispatch_creating(created, precondition.clone(), input.terminal.clone(), None)
            .await
        {
            Ok(done) => done.sequence,
            Err(error) => {
                release_claimed_folder(claimed_folder.as_deref()).await;
                // The thread never existed, so the worktree made for it must not outlive the call.
                if matches!(strategy, WorkspaceStrategy::Worktree { .. })
                    && let Some(path) = &worktree_path
                {
                    let _ = kiln_git::worktree::remove_worktree(
                        Path::new(&project.workspace_root),
                        Path::new(path),
                        true,
                        &self.worktree_manager_for(thread_id.as_str()),
                    )
                    .await;
                }
                return Err(dispatch_failed(error));
            }
        };

        if input.initial_message.is_some() {
            sequence = self
                .dispatch_initial_message(
                    &input,
                    &thread_id,
                    created_by,
                    deferred.then_some(&strategy),
                    precondition,
                )
                .await
                .map_err(dispatch_failed)?;
        }
        let projection = self
            .projection(&thread_id)
            .await
            .map_err(dispatch_failed)?
            .ok_or_else(|| fail("The thread was not created.".into()))?;
        Ok(LaunchOutcome {
            thread_id,
            projection,
            resumed: false,
            sequence: Some(sequence),
        })
    }

    /// Sends the launch's first message. Its command id derives from the launch's, so a retry
    /// replays rather than sending twice. Returns the committed sequence.
    async fn dispatch_initial_message(
        &self,
        input: &LaunchInput,
        thread_id: &ThreadId,
        created_by: Actor,
        defer_into: Option<&WorkspaceStrategy>,
        precondition: Option<CommitPrecondition>,
    ) -> Result<u64, DispatchError> {
        let Some(message) = &input.initial_message else {
            return Err(DispatchError::Internal("no initial message".into()));
        };
        let seed =
            (input.generate_title == Some(true)).then(|| crate::effects::title_from(&message.text));
        let dispatch: Command = serde_json::from_value(json!({
            "type": "message.dispatch",
            "createdBy": created_by,
            "creationSource": input.creation_source.unwrap_or(CreationSource::Web),
            "commandId": format!("{}:message", input.command_id),
            "threadId": thread_id,
            // Stable across retries, or a replay would not find the message it stored.
            "messageId": message.message_id.clone()
                .unwrap_or_else(|| format!("message:{}:initial", input.command_id)),
            "text": message.text,
            "context": message.context,
            "attachments": message.attachments,
            "scheduledTaskId": message.scheduled_task_id,
            "titleSeed": seed,
            "dispatchMode": match defer_into {
                Some(strategy) => json!({"type": "defer_start", "workspaceStrategy": strategy}),
                None => json!({"type": "start_immediately"}),
            },
        }))
        .map_err(|e| DispatchError::Rejected(e.to_string()))?;
        Ok(self.dispatch_if(dispatch, precondition).await?.sequence)
    }

    /// The branch and worktree path a thread is bound to.
    async fn prepare_workspace(
        &self,
        root: &Path,
        strategy: &WorkspaceStrategy,
        thread_id: &ThreadId,
    ) -> Result<(Option<String>, Option<String>), String> {
        match strategy {
            WorkspaceStrategy::Root { branch } => Ok((branch.clone(), None)),
            WorkspaceStrategy::ExistingWorktree {
                worktree_path,
                branch,
            } => {
                if !Path::new(worktree_path).is_dir() {
                    return Err(format!("Worktree {worktree_path} does not exist."));
                }
                Ok((branch.clone(), Some(worktree_path.clone())))
            }
            WorkspaceStrategy::Worktree {
                base_ref,
                branch,
                start_from_origin,
                ..
            } => {
                let created =
                    kiln_git::worktree::create_worktree(kiln_git::worktree::CreateWorktree {
                        repo: root,
                        base_ref,
                        branch: branch.as_deref(),
                        branch_prefix: &crate::server_settings::worktree_branch_prefix(
                            &self.inner.home,
                        ),
                        worktrees_dir: &self.inner.worktrees_dir,
                        start_from_origin: start_from_origin.unwrap_or(false),
                        manager: &self.worktree_manager_for(thread_id.as_str()),
                    })
                    .await
                    .map_err(|e| format!("Could not create a worktree: {e}"))?;
                Ok((
                    Some(created.branch),
                    Some(created.path.display().to_string()),
                ))
            }
        }
    }
}

/// Gives back a scratch folder claimed for a thread that was never created. Only an empty folder
/// goes (a plain `remove_dir`): nothing has run in it yet, and anything else is not ours to delete.
async fn release_claimed_folder(folder: Option<&Path>) {
    if let Some(folder) = folder {
        let _ = tokio::fs::remove_dir(folder).await;
    }
}
