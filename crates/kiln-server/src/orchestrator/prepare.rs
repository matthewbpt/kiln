//! Preparing a run's workspace: a run created `preparing` (a launch into a new worktree) gets
//! its worktree, a generated branch name and its setup script, then is released to start.
//! Mirrors `ThreadLaunchService.schedulePreparation`; a failure ends the run `failed` with
//! `workspace_preparation_failed` and removes a worktree no thread has taken.

use std::path::{Path, PathBuf};
use std::time::Duration;

use kiln_domain::{ProviderInput, TurnOutcome};
use kiln_git::scripts::{ProjectScript, ScriptContext};
use kiln_protocol::ids::{RunId, ThreadId};
use kiln_protocol::orchestration::{
    Command, ProviderFailure, ProviderFailureClass, RunStatus, WorkspaceStrategy,
};
use serde_json::{Value, json};
use tokio::task::JoinSet;

use super::Orchestrator;
use crate::branch_names::{NameRequest, Named};

/// A setup script that runs longer than this fails the launch.
const SETUP_TIMEOUT: Duration = Duration::from_secs(15 * 60);
const FAILURE_CODE: &str = "workspace_preparation_failed";

struct Prepared {
    worktree: PathBuf,
    branch: String,
    /// The thread has been told about the worktree, so a failure leaves it for a retry.
    recorded: bool,
}

impl Orchestrator {
    /// Starts the preparation of every run that was just created `preparing`.
    pub(crate) fn schedule_preparations(&self, runs: Vec<(ThreadId, RunId)>) {
        for (thread_id, run_id) in runs {
            // Closed: the next server ends the run.
            let Some(starting) = self.inner.work_gate.starting() else {
                return;
            };
            let this = self.clone();
            tokio::spawn(async move {
                // To the end: it goes on for a while when the run is interrupted.
                let _starting = starting;
                this.prepare_run(thread_id, run_id).await
            });
        }
    }

    async fn command(&self, value: Value) -> Result<(), String> {
        let command: Command = serde_json::from_value(value).map_err(|e| e.to_string())?;
        self.dispatch(command)
            .await
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    async fn prepare_run(&self, thread_id: ThreadId, run_id: RunId) {
        let mut prepared: Option<Prepared> = None;
        if let Err(message) = self.prepare_steps(&thread_id, &run_id, &mut prepared).await {
            tracing::warn!(%thread_id, %run_id, %message, "workspace preparation failed");
            // A run the user interrupted (or that restart recovery ended) while it was
            // preparing is already over: there is nothing left to fail.
            let still_preparing = self
                .projection(&thread_id)
                .await
                .ok()
                .flatten()
                .is_some_and(|p| {
                    p.runs
                        .iter()
                        .any(|r| r.id == run_id && r.status == RunStatus::Preparing)
                });
            if !still_preparing {
                if let Some(unclaimed) = prepared.filter(|p| !p.recorded) {
                    self.remove_abandoned_worktree(&thread_id, &unclaimed).await;
                }
                return;
            }
            if let Some(unclaimed) = prepared.filter(|p| !p.recorded) {
                self.remove_abandoned_worktree(&thread_id, &unclaimed).await;
            }
            let input = ProviderInput::TurnCompleted {
                run_id: run_id.clone(),
                outcome: TurnOutcome::Failed(ProviderFailure {
                    class: ProviderFailureClass::ValidationError,
                    message,
                    code: Some(FAILURE_CODE.to_owned()),
                    retryable: Some(false),
                    reset_at: None,
                    verification_url: None,
                }),
            };
            if let Err(error) = self.ingest(&thread_id, input).await {
                tracing::warn!(%thread_id, %error, "could not record a preparation failure");
            }
        }
    }

    async fn remove_abandoned_worktree(&self, thread_id: &ThreadId, prepared: &Prepared) {
        let Ok(Some(projection)) = self.projection(thread_id).await else {
            return;
        };
        let root = self
            .workspace_root_of(projection.thread.project_id.as_str())
            .await
            .unwrap_or_default();
        self.remove_new_worktree(
            thread_id,
            Path::new(&root),
            &prepared.worktree,
            &prepared.branch,
        )
        .await;
    }

    /// Removes a worktree made for the thread, and its branch, before anything worked in it.
    pub(super) async fn remove_new_worktree(
        &self,
        thread_id: &ThreadId,
        root: &Path,
        worktree: &Path,
        branch: &str,
    ) {
        let manager = self.worktree_manager_for(thread_id.as_str());
        let _ = kiln_git::worktree::remove_worktree(root, worktree, true, &manager).await;
        let _ = kiln_git::repo::run_git(root, &["branch", "-D", "--", branch]).await;
    }

    async fn prepare_steps(
        &self,
        thread_id: &ThreadId,
        run_id: &RunId,
        prepared: &mut Option<Prepared>,
    ) -> Result<(), String> {
        let projection = self
            .projection(thread_id)
            .await
            .map_err(|e| e.to_string())?
            .ok_or("The thread no longer exists.")?;
        let Some(run) = projection
            .runs
            .iter()
            .find(|r| &r.id == run_id && r.status == RunStatus::Preparing)
        else {
            return Ok(()); // already released, failed or interrupted
        };
        let project_id = projection.thread.project_id.clone();
        let project = self
            .blocking(move |store| store.project(&project_id))
            .await
            .map_err(|e| e.to_string())?
            .ok_or("The project no longer exists.")?;
        let root = PathBuf::from(&project.workspace_root);
        let (message, has_attachments) = projection
            .messages
            .iter()
            .find(|m| m.id == run.user_message_id)
            .map(|m| (m.text.clone(), !m.attachments.is_empty()))
            .unwrap_or_default();
        let key = |step: &str| format!("{}:{step}", run_id);

        let mut worktree = projection.thread.worktree_path.clone().map(PathBuf::from);
        let mut branch = projection.thread.branch.clone();
        let prefix = crate::server_settings::worktree_branch_prefix(&self.inner.home);
        // Asked now, so that the model thinks while the worktree is made. Dropping `naming`
        // stops the request.
        let mut naming = JoinSet::new();
        let creating = worktree.is_none()
            && matches!(
                run.workspace_preparation,
                Some(WorkspaceStrategy::Worktree { .. })
            );
        let temporary = branch.as_deref().map_or(creating, |branch| {
            kiln_git::worktree::is_temporary_worktree_branch(branch, &prefix)
        });
        if temporary
            && (creating || worktree.is_some())
            && (!message.trim().is_empty() || has_attachments)
            && let Some(namer) = self.inner.branch_namer.get().cloned()
        {
            let this = self.clone();
            let request = NameRequest {
                thread_id: thread_id.clone(),
                run_id: run_id.clone(),
            };
            naming.spawn(async move { namer.name(this, request).await });
        }
        if let Some(WorkspaceStrategy::Worktree {
            base_ref,
            start_from_origin,
            ..
        }) = &run.workspace_preparation
            && worktree.is_none()
        {
            self.command(json!({
                "type": "prepared-run.progress", "commandId": key("progress:worktree"),
                "threadId": thread_id, "runId": run_id, "phase": "worktree",
            }))
            .await?;
            let created = kiln_git::worktree::create_worktree(kiln_git::worktree::CreateWorktree {
                repo: &root,
                base_ref,
                branch: branch.as_deref(),
                branch_prefix: &crate::server_settings::worktree_branch_prefix(&self.inner.home),
                worktrees_dir: &self.inner.worktrees_dir,
                start_from_origin: start_from_origin.unwrap_or(false),
                manager: &self.worktree_manager_for(thread_id.as_str()),
            })
            .await
            .map_err(|e| format!("Could not create a worktree: {e}"))?;
            *prepared = Some(Prepared {
                worktree: created.path.clone(),
                branch: created.branch.clone(),
                recorded: false,
            });
            self.command(json!({
                "type": "thread.metadata.update", "commandId": key("workspace"),
                "threadId": thread_id, "branch": created.branch,
                "worktreePath": created.path.display().to_string(),
            }))
            .await?;
            if let Some(p) = prepared.as_mut() {
                p.recorded = true;
            }
            branch = Some(created.branch);
            worktree = Some(created.path);
        }

        // A generated `kiln/<hex>` (or T3's `t3/<hex>`) branch gets a name that says what the
        // thread is for, under the same prefix.
        let named = match naming.join_next().await {
            Some(Ok(Named::Cancelled)) => return Ok(()),
            Some(Ok(Named::As(fragment))) => Some(fragment),
            Some(Ok(Named::Unnamed)) => None,
            Some(Err(error)) => {
                tracing::warn!(%error, "naming a worktree branch failed");
                None
            }
            None => None,
        };
        if let (Some(cwd), Some(old), Some(fragment)) = (worktree.as_deref(), branch.clone(), named)
        {
            let wanted = format!("{prefix}/{fragment}");
            match kiln_git::worktree::rename_branch(cwd, &old, &wanted).await {
                Ok(renamed) if renamed != old => {
                    let update = self
                        .command(json!({
                            "type": "thread.metadata.update", "commandId": key("branch-rename"),
                            "threadId": thread_id, "branch": renamed,
                            "worktreePath": cwd.display().to_string(),
                            "expectedBranch": old,
                            "expectedWorktreePath": cwd.display().to_string(),
                        }))
                        .await;
                    if let Err(error) = update {
                        // Git and the thread must agree on the branch: put the old name back.
                        tracing::warn!(%error, "recording a branch rename failed");
                        let _ =
                            kiln_git::repo::run_git(cwd, &["branch", "-m", "--", &renamed, &old])
                                .await;
                    }
                }
                Ok(_) => {}
                // A name that cannot be used leaves the temporary one in place.
                Err(error) => tracing::warn!(%error, "renaming a worktree branch failed"),
            }
        }

        if let Some(cwd) = worktree.as_deref() {
            self.command(json!({
                "type": "prepared-run.progress", "commandId": key("progress:setup"),
                "threadId": thread_id, "runId": run_id, "phase": "setup",
            }))
            .await?;
            run_setup_script(&self.inner.work_gate, &root, cwd, &project).await?;
        }

        self.command(json!({
            "type": "prepared-run.release", "commandId": key("release"),
            "threadId": thread_id, "runId": run_id,
        }))
        .await
    }
}

/// The project's scripts: its own, or `t3.json`'s when it has none (ids `t3-json-<n>`).
pub(crate) async fn project_scripts(
    root: &Path,
    project: &kiln_protocol::orchestration::ProjectShell,
) -> Vec<ProjectScript> {
    let stored: Vec<ProjectScript> = project
        .scripts
        .iter()
        .filter_map(|s| serde_json::to_value(s).ok())
        .filter_map(|v| serde_json::from_value(v).ok())
        .collect();
    if !stored.is_empty() {
        return stored;
    }
    let Some(file) = kiln_git::project_file::load_t3_project_file(root).await else {
        return Vec::new();
    };
    file.scripts
        .unwrap_or_default()
        .into_iter()
        .enumerate()
        .map(|(index, s)| ProjectScript {
            id: format!("t3-json-{}", index + 1),
            name: s.name,
            command: s.command,
            icon: s.icon.unwrap_or_default(),
            run_on_worktree_create: s.run_on_worktree_create == Some(true),
            run_on_settle: s.run_on_settle,
            stop_on_settle: s.stop_on_settle,
            r#async: s.r#async,
            preview_url: s.preview_url,
            auto_open_preview: s.auto_open_preview,
        })
        .collect()
}

/// The script that runs when a worktree is created: the project's own, or `t3.json`'s.
pub(crate) async fn setup_script(
    root: &Path,
    project: &kiln_protocol::orchestration::ProjectShell,
) -> Option<ProjectScript> {
    kiln_git::scripts::setup_project_script(&project_scripts(root, project).await).cloned()
}

/// The script that runs when a thread settles: the project's own, or `t3.json`'s.
pub(crate) async fn settle_script(
    root: &Path,
    project: &kiln_protocol::orchestration::ProjectShell,
) -> Option<ProjectScript> {
    kiln_git::scripts::settle_project_script(&project_scripts(root, project).await).cloned()
}

pub(super) async fn run_setup_script(
    gate: &crate::work::Gate,
    root: &Path,
    worktree: &Path,
    project: &kiln_protocol::orchestration::ProjectShell,
) -> Result<(), String> {
    let Some(script) = setup_script(root, project).await else {
        return Ok(());
    };
    let context = ScriptContext {
        project_root: root,
        worktree_path: Some(worktree),
        extra_env: Default::default(),
    };
    if script.r#async == Some(true) {
        // Not waited for: it runs beside the agent.
        let running = gate.script();
        let script = script.clone();
        let (root, worktree) = (root.to_path_buf(), worktree.to_path_buf());
        tokio::spawn(async move {
            let context = ScriptContext {
                project_root: &root,
                worktree_path: Some(&worktree),
                extra_env: Default::default(),
            };
            let run = match kiln_git::scripts::start_project_script(&script, &context) {
                Ok(child) => kiln_git::scripts::wait_project_script(child, || drop(running)).await,
                Err(error) => Err(error),
            };
            if let Err(error) = run {
                tracing::warn!(%error, "async setup script failed to run");
            }
        });
        return Ok(());
    }
    let run = tokio::time::timeout(
        SETUP_TIMEOUT,
        kiln_git::scripts::run_project_script(&script, &context),
    )
    .await
    .map_err(|_| "Setup script timed out.".to_owned())?
    .map_err(|e| format!("Setup script could not run: {e}"))?;
    match run.exit_code {
        Some(0) => Ok(()),
        code => {
            let tail: String = run
                .output
                .lines()
                .rev()
                .take(10)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect::<Vec<_>>()
                .join("\n");
            Err(format!(
                "Setup script exited with {}.{}",
                code.map_or("no exit code".to_owned(), |c| c.to_string()),
                if tail.is_empty() {
                    String::new()
                } else {
                    format!("\n{tail}")
                }
            ))
        }
    }
}
