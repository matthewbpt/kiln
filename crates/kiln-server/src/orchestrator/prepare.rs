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
    Command, ProviderFailure, ProviderFailureClass, Run, RunStatus, WorkspaceStrategy,
};
use serde_json::{Value, json};

use super::Orchestrator;

/// A setup script that runs longer than this fails the launch.
const SETUP_TIMEOUT: Duration = Duration::from_secs(15 * 60);
const FAILURE_CODE: &str = "workspace_preparation_failed";

/// The name a temporary worktree branch is renamed to: `<prefix>/<slug>`, as T3's
/// `formatGeneratedBranchName` in its default `static` mode makes `t3/<slug>`. T3 has a model
/// name the branch from the first message (2-6 words); its first words stand in for that here.
/// [`kiln_git::worktree::rename_branch`] then avoids a taken name, as T3 does.
pub(crate) fn generated_branch_name(prefix: &str, message: &str) -> String {
    format!("{prefix}/{}", branch_fragment(message))
}

/// `sanitizeBranchFragment`: a slug of the first words of the message.
fn branch_fragment(text: &str) -> String {
    let lowered = text.to_lowercase();
    let mut slug = String::new();
    for word in lowered.split_whitespace().take(5) {
        let cleaned: String = word
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect();
        let cleaned = cleaned.trim_matches('-');
        if !cleaned.is_empty() {
            if !slug.is_empty() {
                slug.push('-');
            }
            slug.push_str(cleaned);
        }
    }
    let slug: String = slug.chars().take(48).collect();
    let slug = slug.trim_matches('-').to_owned();
    if slug.is_empty() {
        "update".into()
    } else {
        slug
    }
}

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
            let this = self.clone();
            tokio::spawn(async move { this.prepare_run(thread_id, run_id).await });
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
        let manager = crate::server_settings::worktree_manager(&self.inner.home);
        let _ = kiln_git::worktree::remove_worktree(
            Path::new(&root),
            &prepared.worktree,
            true,
            &manager,
        )
        .await;
        let _ =
            kiln_git::repo::run_git(Path::new(&root), &["branch", "-D", "--", &prepared.branch])
                .await;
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
        let message = projection
            .messages
            .iter()
            .find(|m| m.id == run.user_message_id)
            .map(|m| m.text.clone())
            .unwrap_or_default();
        let key = |step: &str| format!("{}:{step}", run_id);

        let mut worktree = projection.thread.worktree_path.clone().map(PathBuf::from);
        let mut branch = projection.thread.branch.clone();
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
                manager: &crate::server_settings::worktree_manager(&self.inner.home),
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
        let prefix = crate::server_settings::worktree_branch_prefix(&self.inner.home);
        if let (Some(cwd), Some(old)) = (worktree.as_deref(), branch.clone())
            && kiln_git::worktree::is_temporary_worktree_branch(&old, &prefix)
            && !message.trim().is_empty()
        {
            let wanted = generated_branch_name(&prefix, &message);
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
            run_setup_script(&root, cwd, &project, run).await?;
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

async fn run_setup_script(
    root: &Path,
    worktree: &Path,
    project: &kiln_protocol::orchestration::ProjectShell,
    _run: &Run,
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
        let script = script.clone();
        let (root, worktree) = (root.to_path_buf(), worktree.to_path_buf());
        tokio::spawn(async move {
            let context = ScriptContext {
                project_root: &root,
                worktree_path: Some(&worktree),
                extra_env: Default::default(),
            };
            if let Err(error) = kiln_git::scripts::run_project_script(&script, &context).await {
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

#[cfg(test)]
mod tests {
    use super::generated_branch_name;

    #[test]
    fn a_generated_name_is_the_prefix_then_a_slug_of_the_message() {
        // T3: `formatGeneratedBranchName(<slug of the first message>, {mode: "static", prefix})`.
        assert_eq!(
            generated_branch_name("kiln", "Ticket ORC2 for the Kiln repo: resumed delegate"),
            "kiln/ticket-orc2-for-the-kiln"
        );
        assert_eq!(
            generated_branch_name("team", "Fix the login bug"),
            "team/fix-the-login-bug"
        );
    }

    #[test]
    fn a_generated_name_falls_back_to_update_and_stays_short() {
        assert_eq!(generated_branch_name("kiln", "!!! ???"), "kiln/update");
        let long = "a".repeat(200);
        let name = generated_branch_name("kiln", &long);
        assert!(name.starts_with("kiln/a"), "{name}");
        // `sanitizeBranchFragment` keeps at most 64 characters after the prefix.
        assert!(name.len() <= "kiln/".len() + 64, "{name}");
    }
}
