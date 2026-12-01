//! Finding the pull request a thread's branch has, and reacting to thread events
//! (`ThreadPullRequestService.ts`, the link-creating half of `PullRequestSyncReactor.ts`).
//!
//! Discovery sets a thread's `branchPullRequest`; it does not link it. The thread's links are the
//! ones the user or the agent made (or an agent's `gh pr create`, which is linked as `created`).

use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;

use chrono::DateTime;
use futures::StreamExt as _;
use t3_protocol::ids::{CommandId, ProjectId, ThreadId};
use t3_protocol::orchestration::{
    Command, EventBody, ItemStatus, LinkSource, LinkedPullRequest, PullRequestState,
    PullRequestSyncExpected, RunStatus, ThreadChange, ThreadShell, TurnItem, TurnItemBody,
    legacy_key, visible_links,
};
use t3_store::NewEvent;
use tokio::sync::watch;

use super::created::pull_requests_created_by;
use super::source::BranchPullRequest;
use super::sync::{PullRequestSync, is_unsettled, stopped};

const LOOKUP_CONCURRENCY: usize = 4;

/// What one thread needs looked up.
struct Candidate {
    thread: ThreadShell,
    cwd: PathBuf,
    root: String,
}

fn terminal_at_ms(pull_request: &BranchPullRequest) -> Option<i64> {
    let at = match pull_request.state {
        PullRequestState::Merged => pull_request.merged_at.as_deref(),
        PullRequestState::Closed => pull_request.closed_at.as_deref(),
        PullRequestState::Open => None,
    }?;
    DateTime::parse_from_rfc3339(at)
        .ok()
        .map(|at| at.timestamp_millis())
}

impl PullRequestSync {
    /// Looks up the pull request of each unarchived thread's branch (`scope`: only that thread,
    /// settled or not; else every unsettled thread) and records what changed.
    /// Returns how many threads' `branchPullRequest` changed.
    pub async fn discover(&self, scope: Option<&ThreadId>) -> usize {
        let orchestrator = &self.inner.orchestrator;
        let snapshot = match orchestrator.blocking(|s| s.shell_snapshot()).await {
            Ok(snapshot) => snapshot,
            Err(error) => {
                tracing::warn!(%error, "pull request discovery could not read the threads");
                return 0;
            }
        };
        let roots: HashMap<ProjectId, String> = snapshot
            .projects
            .iter()
            .map(|p| (p.id.clone(), p.workspace_root.clone()))
            .collect();
        let mut groups: HashMap<(ProjectId, PathBuf, String), Vec<Candidate>> = HashMap::new();
        for thread in snapshot.threads.iter().filter(|t| {
            t.deleted_at.is_none()
                && t.archived_at.is_none()
                && (t.branch.is_some()
                    || t.branch_pull_request.as_ref().is_some_and(|b| b.is_some()))
                && match scope {
                    Some(id) => &t.id == id,
                    None => is_unsettled(t),
                }
        }) {
            let Some(root) = roots.get(&thread.project_id) else {
                continue;
            };
            let project_dir = PathBuf::from(crate::workspace::expand_home(root));
            // A worktree folder can outlive its `.git`; the project's folder answers for it.
            let cwd = match &thread.worktree_path {
                Some(worktree) if std::path::Path::new(worktree).join(".git").exists() => {
                    PathBuf::from(worktree)
                }
                _ => project_dir,
            };
            let Some(branch) = thread.branch.clone() else {
                continue;
            };
            groups
                .entry((thread.project_id.clone(), cwd.clone(), branch))
                .or_default()
                .push(Candidate {
                    thread: thread.clone(),
                    cwd,
                    root: root.clone(),
                });
        }
        let changed = futures::stream::iter(groups)
            .map(|((project, _, branch), group)| async move {
                self.discover_group(&project, &branch, group, snapshot.snapshot_sequence)
                    .await
            })
            .buffer_unordered(LOOKUP_CONCURRENCY)
            .collect::<Vec<usize>>()
            .await;
        changed.into_iter().sum()
    }

    async fn discover_group(
        &self,
        project: &ProjectId,
        branch: &str,
        group: Vec<Candidate>,
        _snapshot_sequence: u64,
    ) -> usize {
        let first = &group[0];
        let Some(identity) = t3_git::identity::resolve_repository_identity(&PathBuf::from(
            crate::workspace::expand_home(&first.root),
        ))
        .await
        else {
            return 0;
        };
        let detected = match self
            .inner
            .source
            .branch_pull_request(&first.cwd, branch)
            .await
        {
            Ok(detected) => detected,
            Err(error) => {
                tracing::debug!(%error, branch, "branch pull request lookup failed");
                return 0;
            }
        };
        // A pull request in some other repository (a fork's upstream, say) is not this project's.
        let detected = detected.filter(|found| {
            found
                .repository_key()
                .is_some_and(|key| key.eq_ignore_ascii_case(&identity.canonical_key))
        });
        let repository = detected.as_ref().and_then(|found| {
            t3_protocol::orchestration::parse_pull_request_url(&found.url).map(|k| k.repository)
        });
        let mut changed = 0;
        for candidate in group {
            let thread = &candidate.thread;
            let reference =
                detected
                    .as_ref()
                    .zip(repository.as_ref())
                    .map(|(found, repository)| LinkedPullRequest {
                        project_id: project.clone(),
                        repository: repository.clone(),
                        number: found.number,
                        url: found.url.clone(),
                    });
            let previous = thread.branch_pull_request.clone().flatten();
            // A new association is refused for a pull request that ended before the thread
            // began; a thread keeps one it already saved.
            let historical = detected.as_ref().is_some_and(|found| {
                terminal_at_ms(found)
                    .is_some_and(|at| at < thread.created_at.as_datetime().timestamp_millis())
            }) && previous != reference;
            let mut next = if historical { None } else { reference };
            if next.is_none()
                && thread.worktree_path.is_none()
                && let Some(kept) = &previous
            {
                // A branch whose pull request ended may no longer list it; keep it while it is
                // still this branch's.
                let key = legacy_key(kept);
                if let Ok(summary) = self
                    .inner
                    .source
                    .summary(&candidate.cwd, &key, &kept.url)
                    .await
                    && summary.head_branch == branch
                    && summary.state != PullRequestState::Open
                {
                    next = previous.clone();
                }
            }
            if next == previous {
                continue;
            }
            let command = Command::ThreadPullRequestSync {
                command_id: CommandId::new(format!(
                    "server:thread-pull-request:{}:{}",
                    thread.id,
                    uuid::Uuid::new_v4()
                )),
                thread_id: thread.id.clone(),
                project_id: project.clone(),
                snapshot_sequence: 0,
                expected: PullRequestSyncExpected {
                    workspace_root: candidate.root.clone(),
                    branch: thread.branch.clone(),
                    worktree_path: thread.worktree_path.clone(),
                    linked_pull_request: thread.linked_pull_request.clone().flatten(),
                    branch_pull_request: previous,
                },
                branch_pull_request: next,
                linked_pull_request: None,
            };
            match self.inner.orchestrator.dispatch(command).await {
                Ok(_) => changed += 1,
                // The thread moved while the host was asked: a later trigger looks again.
                Err(error) => {
                    tracing::debug!(thread = %thread.id, %error, "pull request discovery skipped")
                }
            }
        }
        changed
    }

    /// Reacts to thread events until `shutdown`: new links are read at once, a settled thread's
    /// links are read fresh, an agent's `gh pr create` is linked, and a thread whose branch or
    /// work changed is looked up again.
    pub fn watch_events(self, mut shutdown: watch::Receiver<bool>) -> tokio::task::JoinHandle<()> {
        let mut events = self.inner.orchestrator.subscribe();
        tokio::spawn(async move {
            let mut lookups: BTreeSet<ThreadId> = BTreeSet::new();
            loop {
                let batch = tokio::select! {
                    received = events.recv() => match received {
                        Ok(batch) => batch,
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(_) => return,
                    },
                    _ = stopped(&mut shutdown) => return,
                };
                for logged in batch.iter() {
                    let NewEvent::Thread(event) = &logged.event else {
                        continue;
                    };
                    self.on_event(event, &mut lookups).await;
                }
                for thread_id in std::mem::take(&mut lookups) {
                    self.discover(Some(&thread_id)).await;
                }
            }
        })
    }

    async fn on_event(
        &self,
        event: &t3_protocol::orchestration::DomainEvent,
        lookups: &mut BTreeSet<ThreadId>,
    ) {
        match &event.body {
            EventBody::ThreadChanged(change, thread) => match change {
                ThreadChange::PullRequestSynced => {
                    // A link nothing has read yet is read now.
                    let links = thread.links();
                    for link in visible_links(&links).filter(|l| l.snapshot.is_none()) {
                        self.request_sync(&link.key());
                    }
                }
                ThreadChange::Settled => {
                    // Settled threads are not swept: read their links once more so the thread's
                    // rules see fresh state.
                    let links = thread.links();
                    for link in visible_links(&links)
                        .filter(|l| l.state() != Some(PullRequestState::Merged))
                    {
                        self.request_sync(&link.key());
                    }
                }
                ThreadChange::Unarchived
                | ThreadChange::MetadataUpdated
                | ThreadChange::Unsettled => {
                    lookups.insert(thread.id.clone());
                }
                _ => {}
            },
            EventBody::ThreadCreated(thread) => {
                lookups.insert(thread.id.clone());
            }
            EventBody::CheckpointCaptured(_) => {
                lookups.insert(event.thread_id.clone());
            }
            EventBody::RunUpdated(run) => {
                if matches!(
                    run.status,
                    RunStatus::Completed
                        | RunStatus::Failed
                        | RunStatus::Cancelled
                        | RunStatus::Interrupted
                ) {
                    lookups.insert(event.thread_id.clone());
                }
            }
            EventBody::TurnItemUpdated(TurnItem::Known(item)) => {
                let TurnItemBody::CommandExecution(command) = &item.body else {
                    return;
                };
                if matches!(
                    item.status,
                    ItemStatus::Idle
                        | ItemStatus::Pending
                        | ItemStatus::Running
                        | ItemStatus::Waiting
                ) {
                    return;
                }
                let output = command.output.as_deref().unwrap_or("");
                for created in pull_requests_created_by(&command.input, output) {
                    // Stable per command, so a repeated settlement cannot relink one the user
                    // unlinked.
                    let command = Command::ThreadPullRequestLink {
                        command_id: CommandId::new(format!(
                            "server:pr-created-link:{}:{}:{}",
                            event.thread_id,
                            item.id,
                            created.key.id()
                        )),
                        thread_id: event.thread_id.clone(),
                        host: created.key.host.clone(),
                        repository: created.key.repository.clone(),
                        number: created.key.number,
                        url: created.url.clone(),
                        source: LinkSource::Created,
                        repository_web_url: None,
                    };
                    if let Err(error) = self.inner.orchestrator.dispatch(command).await {
                        tracing::debug!(%error, "linking a pull request a command created failed");
                    }
                }
            }
            _ => {}
        }
    }
}
