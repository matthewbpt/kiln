//! Checkpoint snapshots cover a whole checkout. Check its isolation both when deciding the
//! command and when applying the effect, using the current projections at each boundary.

use std::collections::{HashMap, HashSet};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use kiln_protocol::ids::ThreadId;
use kiln_protocol::orchestration::{
    AppThread, CreationSource, ItemStatus, ProviderSessionStatus, ProviderThreadStatus, RunStatus,
    ShellThreadStatus, SubagentOrigin, ThreadForkedFrom, ThreadProjection, ThreadRelationship,
    ThreadShell, TurnItemBody,
};
use kiln_store::Store;

use super::{DispatchError, Orchestrator};

impl Orchestrator {
    pub(crate) async fn isolated_restore_cwd(
        &self,
        thread: &AppThread,
        cwd: &str,
    ) -> Result<Option<PathBuf>, DispatchError> {
        let Some(worktree) = thread.worktree_path.clone() else {
            return Ok(None);
        };
        let cwd = PathBuf::from(cwd);
        let id = thread.id.clone();
        self.blocking(move |store| {
            let (Ok(Some(owned)), Ok(Some(restored))) =
                (resolve(Path::new(&worktree)), resolve(&cwd))
            else {
                return Ok(None);
            };
            if owned != restored {
                return Ok(None);
            }

            let shell = store.shell_snapshot()?;
            let threads: HashMap<_, _> = shell
                .threads
                .iter()
                .chain(&shell.archived_threads)
                .map(|thread| (&thread.id, thread))
                .collect();
            let mut checked = HashSet::new();
            for other in shell.threads.iter().chain(&shell.archived_threads) {
                if other.id == id {
                    continue;
                }
                let Some(projection) = store.thread_projection(&other.id)? else {
                    return Ok(None);
                };
                if projection.thread.deleted_at.is_some() {
                    continue;
                }
                if projection.thread.worktree_path.as_deref() == Some(worktree.as_str())
                    && !has_unfinished_runs(&projection)
                {
                    if idle_side_chat(&projection) {
                        continue;
                    }
                    if projection.thread.lineage.relationship_to_parent
                        == Some(ThreadRelationship::Subagent)
                        && settled_subagent(store, &threads, &id, &projection)?
                    {
                        continue;
                    }
                }
                let root = match &projection.thread.worktree_path {
                    Some(path) => path.clone(),
                    None => {
                        let Some((project, _)) =
                            store.project_including_deleted(&other.project_id)?
                        else {
                            return Ok(None);
                        };
                        project.workspace_root
                    }
                };
                let paths = std::iter::once(root.as_str())
                    .chain(
                        projection
                            .checkpoint_scopes
                            .iter()
                            .map(|scope| scope.cwd.as_str()),
                    )
                    .chain(
                        projection
                            .provider_sessions
                            .iter()
                            .filter(|session| {
                                session.status != ProviderSessionStatus::Stopped
                                    && !session
                                        .capabilities
                                        .sessions
                                        .supports_multiple_provider_threads_per_session
                            })
                            .map(|session| session.cwd.as_str()),
                    );
                for path in paths {
                    if checked.insert(path.to_owned()) && overlaps(&restored, Path::new(path)) {
                        return Ok(None);
                    }
                }
            }
            Ok(Some(restored))
        })
        .await
    }
}

fn resolve(path: &Path) -> std::io::Result<Option<PathBuf>> {
    match path.canonicalize() {
        Ok(path) => Ok(Some(path)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn overlaps(restored: &Path, candidate: &Path) -> bool {
    match resolve(candidate) {
        Ok(Some(path)) => restored.starts_with(&path) || path.starts_with(restored),
        Ok(None) => false,
        Err(_) => true,
    }
}

fn idle_side_chat(projection: &ThreadProjection) -> bool {
    projection.thread.lineage.side_chat == Some(true)
        && !projection.turn_items.iter().any(|item| {
            item.known().is_none_or(|item| {
                matches!(
                    item.body,
                    TurnItemBody::CommandExecution(_)
                        | TurnItemBody::FileChange(_)
                        | TurnItemBody::DynamicTool(_)
                )
            })
        })
}

fn has_unfinished_runs(projection: &ThreadProjection) -> bool {
    projection.runs.iter().any(|run| {
        matches!(
            run.status,
            RunStatus::Queued
                | RunStatus::Preparing
                | RunStatus::Starting
                | RunStatus::Running
                | RunStatus::Waiting
        )
    })
}

fn settled_subagent(
    store: &Store,
    threads: &HashMap<&ThreadId, &ThreadShell>,
    restoring: &ThreadId,
    projection: &ThreadProjection,
) -> kiln_store::Result<bool> {
    let shell = kiln_domain::thread_shell(projection);
    let native = shell.creation_source == CreationSource::Provider;
    let stopped = matches!(
        shell.status,
        ShellThreadStatus::Completed
            | ShellThreadStatus::Interrupted
            | ShellThreadStatus::Cancelled
    );
    let runless_native =
        native && shell.status == ShellThreadStatus::Idle && projection.runs.is_empty();
    if !(stopped || runless_native)
        || shell.active_run_id.is_some()
        || shell.activity_run_status.flatten().is_some()
        || shell.pending_runtime_request.is_some()
        || shell
            .pending_background_tasks
            .as_ref()
            .is_some_and(|tasks| !tasks.is_empty())
    {
        return Ok(false);
    }
    let (Some(parent), Some(ThreadForkedFrom::Node { node_id })) =
        (&shell.lineage.parent_thread_id, &shell.forked_from)
    else {
        return Ok(false);
    };
    let Some(ancestors) = subagent_ancestors(threads, &shell, restoring) else {
        return Ok(false);
    };
    let Some(parent) = store.thread_projection(parent)? else {
        return Ok(false);
    };
    let origin = if native {
        SubagentOrigin::ProviderNative
    } else {
        SubagentOrigin::AppOwned
    };
    let Some(task) = parent.subagents.iter().find(|task| {
        &task.id == node_id
            && task.child_thread_id.as_ref() == Some(&shell.id)
            && task.origin == origin
    }) else {
        return Ok(false);
    };
    if !matches!(
        task.status,
        ItemStatus::Completed | ItemStatus::Interrupted | ItemStatus::Cancelled
    ) {
        return Ok(false);
    }
    let completed_owned = !native && task.status == ItemStatus::Completed;
    if projection.turn_items.iter().any(|item| {
        item.known().is_none_or(|item| {
            matches!(
                item.status,
                ItemStatus::Pending | ItemStatus::Running | ItemStatus::Waiting
            ) && matches!(
                item.body,
                TurnItemBody::CommandExecution(_)
                    | TurnItemBody::FileChange(_)
                    | TurnItemBody::DynamicTool(_)
                    | TurnItemBody::Subagent(_)
            )
        })
    }) || projection.provider_threads.iter().any(|provider| {
        // Kiln keeps the provider thread active after an app-owned turn completes.
        (!completed_owned && provider.status == ProviderThreadStatus::Active)
            || provider
                .pending_background_tasks
                .as_ref()
                .is_some_and(|tasks| !tasks.is_empty())
    }) {
        return Ok(false);
    }
    if completed_owned {
        return Ok(true);
    }
    // Native background work may be attributed to an ancestor's provider session.
    for ancestor in ancestors {
        let loaded;
        let ancestor = if ancestor == &parent.thread.id {
            &parent
        } else {
            let Some(projection) = store.thread_projection(ancestor)? else {
                return Ok(false);
            };
            loaded = projection;
            &loaded
        };
        if ancestor.provider_threads.iter().any(|provider| {
            provider.provider_instance_id == task.provider_instance_id
                && provider
                    .pending_background_tasks
                    .as_ref()
                    .is_some_and(|tasks| !tasks.is_empty())
        }) {
            return Ok(false);
        }
    }
    Ok(true)
}

fn subagent_ancestors<'a>(
    threads: &HashMap<&ThreadId, &'a ThreadShell>,
    mut child: &'a ThreadShell,
    restoring: &ThreadId,
) -> Option<Vec<&'a ThreadId>> {
    let mut ancestors = Vec::new();
    while child.lineage.relationship_to_parent == Some(ThreadRelationship::Subagent) {
        let parent = child.lineage.parent_thread_id.as_ref()?;
        if parent == restoring {
            ancestors.push(parent);
            return Some(ancestors);
        }
        if ancestors.contains(&parent) {
            break;
        }
        ancestors.push(parent);
        child = threads.get(parent)?;
    }
    None
}
