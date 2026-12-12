//! Runs an [`ImportPlan`]: reads each selected thread from the source and writes it into the
//! target environment (ours) through `import.applyThread`.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, Ordering};

use base64::Engine as _;
use kiln_protocol::ids::{ProjectId, ThreadId};
use kiln_protocol::import::{
    ApplyOutcome, ApplyThreadInput, ApplyThreadResult, ImportCatalog, ImportNote, OnExisting,
    PathRemap, PutAttachmentInput,
};
use kiln_protocol::orchestration::{ChatAttachment, ThreadProjection};
use serde_json::json;

use super::plan::{ImportPlan, ProjectTarget, with_children};
use super::{ImportError, ImportSource};
use crate::environment::EnvironmentClient;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Progress {
    Project {
        title: String,
        created: bool,
    },
    Thread {
        done: usize,
        total: usize,
        title: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ThreadOutcome {
    Imported,
    Updated,
    /// Already here (an earlier import), left as it is.
    Skipped,
    Failed(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThreadResult {
    pub thread_id: ThreadId,
    pub title: String,
    pub outcome: ThreadOutcome,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ImportReport {
    pub projects_created: Vec<String>,
    pub projects_reused: Vec<String>,
    /// Projects that could not be set up or were left undecided, with the reason.
    pub projects_failed: Vec<(String, String)>,
    pub threads: Vec<ThreadResult>,
    pub notes: Vec<ImportNote>,
    pub attachments_copied: usize,
    /// Attachments the source no longer had, by file name.
    pub attachments_missing: Vec<String>,
    pub cancelled: bool,
}

impl ImportReport {
    pub fn count(&self, wanted: fn(&ThreadOutcome) -> bool) -> usize {
        self.threads.iter().filter(|t| wanted(&t.outcome)).count()
    }
}

fn attachments_of(projection: &ThreadProjection) -> Vec<ChatAttachment> {
    let mut seen = BTreeSet::new();
    projection
        .messages
        .iter()
        .flat_map(|m| m.attachments.iter())
        .filter(|a| matches!(a.kind.as_str(), "image" | "file"))
        .filter(|a| seen.insert(a.id.to_string()))
        .cloned()
        .collect()
}

fn command_failed(error: impl std::fmt::Display) -> ImportError {
    ImportError::Target(error.to_string())
}

/// The target project a source project goes to, creating it when the plan says to.
async fn resolve_project(
    target: &EnvironmentClient,
    plan: &ImportPlan,
    source_project: &ProjectId,
    title: &str,
    choice: &ProjectTarget,
) -> Result<(ProjectId, String, bool), ImportError> {
    match choice {
        ProjectTarget::Existing(id) => {
            let root = target
                .shell()
                .read()
                .projects
                .get(id)
                .map(|p| p.workspace_root.clone())
                .ok_or_else(|| {
                    command_failed(format!("Project {id} is not in this environment."))
                })?;
            Ok((id.clone(), root, false))
        }
        ProjectTarget::Create { workspace_root } => {
            // An earlier import already made it.
            if let Some(existing) = target.shell().read().projects.get(source_project) {
                return Ok((existing.id.clone(), existing.workspace_root.clone(), false));
            }
            target
                .call(
                    "projects.mutate",
                    json!({
                        "type": "project.create",
                        "commandId": format!("import-project:{}:{source_project}", plan.source_id),
                        "projectId": source_project, "title": title,
                        "workspaceRoot": workspace_root,
                    }),
                )
                .await
                .map_err(command_failed)?;
            Ok((source_project.clone(), workspace_root.clone(), true))
        }
        ProjectTarget::Unmapped | ProjectTarget::Skip => Err(command_failed("no folder chosen")),
    }
}

pub async fn run(
    plan: &ImportPlan,
    catalog: &ImportCatalog,
    source: &dyn ImportSource,
    target: &EnvironmentClient,
    cancel: &AtomicBool,
    progress: &(dyn Fn(Progress) + Send + Sync),
) -> ImportReport {
    let mut report = ImportReport::default();
    let chosen: Vec<_> = plan
        .projects
        .iter()
        .filter(|p| !matches!(p.target, ProjectTarget::Skip))
        .filter_map(|p| {
            let project = catalog.projects.iter().find(|c| c.id == p.source_project)?;
            Some((p, project, with_children(project, &p.thread_ids)))
        })
        .collect();
    let total: usize = chosen.iter().map(|(_, _, ids)| ids.len()).sum();
    let mut done = 0usize;
    for (project_plan, project, thread_ids) in chosen {
        if cancel.load(Ordering::Relaxed) {
            report.cancelled = true;
            break;
        }
        let resolved = resolve_project(
            target,
            plan,
            &project.id,
            &project.title,
            &project_plan.target,
        )
        .await;
        let (target_project, target_root, created) = match resolved {
            Ok(found) => found,
            Err(error) => {
                report
                    .projects_failed
                    .push((project.title.clone(), error.to_string()));
                done += thread_ids.len();
                continue;
            }
        };
        if created {
            report.projects_created.push(project.title.clone());
        } else {
            report.projects_reused.push(project.title.clone());
        }
        progress(Progress::Project {
            title: project.title.clone(),
            created,
        });
        let path_map = vec![PathRemap {
            from: project.workspace_root.clone(),
            to: target_root,
        }];
        for thread_id in thread_ids {
            if cancel.load(Ordering::Relaxed) {
                report.cancelled = true;
                break;
            }
            let title = project
                .threads
                .iter()
                .find(|t| t.id == thread_id)
                .map(|t| t.title.clone())
                .unwrap_or_default();
            progress(Progress::Thread {
                done,
                total,
                title: title.clone(),
            });
            done += 1;
            let known_here = {
                let shell = target.shell().read();
                shell.threads.contains_key(&thread_id)
                    || shell.archived_threads.contains_key(&thread_id)
            };
            let outcome = if known_here && !plan.update_existing {
                Ok(ThreadOutcome::Skipped)
            } else {
                import_thread(
                    plan,
                    source,
                    target,
                    &thread_id,
                    &target_project,
                    &path_map,
                    &mut report,
                )
                .await
            };
            report.threads.push(ThreadResult {
                thread_id,
                title,
                outcome: outcome.unwrap_or_else(|e| ThreadOutcome::Failed(e.to_string())),
            });
        }
    }
    report
}

async fn import_thread(
    plan: &ImportPlan,
    source: &dyn ImportSource,
    target: &EnvironmentClient,
    thread_id: &ThreadId,
    target_project: &ProjectId,
    path_map: &[PathRemap],
    report: &mut ImportReport,
) -> Result<ThreadOutcome, ImportError> {
    let projection = source.thread(thread_id).await?;
    report.notes.extend(source.drain_notes());
    for attachment in attachments_of(&projection) {
        match source.attachment(&attachment).await? {
            Some(bytes) => {
                let input = PutAttachmentInput {
                    attachment: attachment.clone(),
                    data_base64: base64::engine::general_purpose::STANDARD.encode(bytes),
                };
                let payload = serde_json::to_value(input).map_err(command_failed)?;
                if target
                    .call("import.putAttachment", payload)
                    .await
                    .map_err(command_failed)?
                    == json!(true)
                {
                    report.attachments_copied += 1;
                }
            }
            None => report.attachments_missing.push(attachment.name.clone()),
        }
    }
    let input = ApplyThreadInput {
        source_id: plan.source_id.clone(),
        projection,
        target_project_id: target_project.clone(),
        path_map: path_map.to_vec(),
        same_machine: plan.same_machine,
        on_existing: if plan.update_existing {
            OnExisting::Update
        } else {
            OnExisting::Skip
        },
    };
    let payload = serde_json::to_value(input).map_err(command_failed)?;
    let answer = target
        .call("import.applyThread", payload)
        .await
        .map_err(command_failed)?;
    let result: ApplyThreadResult = serde_json::from_value(answer).map_err(command_failed)?;
    report.notes.extend(result.notes);
    Ok(match result.outcome {
        ApplyOutcome::Imported => ThreadOutcome::Imported,
        ApplyOutcome::Updated => ThreadOutcome::Updated,
        ApplyOutcome::Skipped => ThreadOutcome::Skipped,
    })
}
