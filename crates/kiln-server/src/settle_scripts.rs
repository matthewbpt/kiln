//! Settle scripts: when a thread settles (by hand, by auto-settle or on merge, all
//! `thread.settled`), its `stopOnSettle` terminals stop and the project's `runOnSettle` script runs
//! in the thread's own worktree. T3's `ThreadSettlementService.cleanUpSettledThread` and
//! `runSettleScript` (`docs/reference/orchestration.md` §5.2).
//!
//! The script runs as Kiln runs setup scripts ([`kiln_git::scripts::run_project_script`]), one
//! at a time server-wide, at most once per settlement (keyed on `settledAt`). A script still
//! running after [`SLOT_TIMEOUT`] keeps running but stops holding back the next one.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use kiln_protocol::ids::ThreadId;
use kiln_protocol::orchestration::{EventBody, SettledOverride, ThreadChange, ThreadShell};
use kiln_protocol::time::Timestamp;
use kiln_store::NewEvent;
use tokio::sync::{broadcast, mpsc, watch};

use crate::orchestrator::Orchestrator;
use crate::terminal::TerminalManager;

/// How long one settle script holds the slot (T3's `SETTLE_SCRIPT_SLOT_TIMEOUT`).
pub const SLOT_TIMEOUT: Duration = Duration::from_secs(5 * 60);

#[derive(Clone)]
struct SettleScripts {
    inner: Arc<Inner>,
}

struct Inner {
    orchestrator: Orchestrator,
    terminals: TerminalManager,
    /// Settle scripts wait here, in settlement order, for the one runner: a script may clean up
    /// across the repository, so only one runs at a time (T3's `Semaphore(1)`).
    queue: mpsc::UnboundedSender<(ThreadId, String)>,
    slot_timeout: Duration,
    /// The settlement each thread last ran its script for.
    ran_at: Mutex<HashMap<ThreadId, Timestamp>>,
}

/// Reacts to `thread.settled` until the server stops.
pub fn spawn(
    orchestrator: Orchestrator,
    terminals: TerminalManager,
    slot_timeout: Duration,
    mut shutdown: watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    let mut events = orchestrator.subscribe();
    let (queue, mut queued) = mpsc::unbounded_channel();
    let scripts = SettleScripts {
        inner: Arc::new(Inner {
            orchestrator,
            terminals,
            queue,
            slot_timeout,
            ran_at: Mutex::new(HashMap::new()),
        }),
    };
    let runner = scripts.clone();
    let mut stopping = shutdown.clone();
    tokio::spawn(async move {
        loop {
            let (thread_id, worktree) = tokio::select! {
                next = queued.recv() => match next {
                    Some(next) => next,
                    None => return,
                },
                _ = stopping.wait_for(|stop| *stop) => return,
            };
            runner.run_settle_script(&thread_id, &worktree).await;
        }
    });
    tokio::spawn(async move {
        loop {
            let batch = tokio::select! {
                received = events.recv() => match received {
                    Ok(batch) => batch,
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => return,
                },
                _ = shutdown.wait_for(|stop| *stop) => return,
            };
            for logged in batch.iter() {
                if let NewEvent::Thread(event) = &logged.event
                    && let EventBody::ThreadChanged(ThreadChange::Settled, thread) = &event.body
                {
                    scripts.clean_up_settled_thread(&thread.id).await;
                }
            }
        }
    })
}

fn is_settled(thread: &ThreadShell) -> bool {
    thread.settled_override == Some(SettledOverride::Settled)
}

impl SettleScripts {
    async fn thread(&self, thread_id: &ThreadId) -> Option<ThreadShell> {
        let id = thread_id.clone();
        match self
            .inner
            .orchestrator
            .blocking(move |store| store.thread_shell(&id))
            .await
        {
            Ok(thread) => thread,
            Err(error) => {
                tracing::warn!(thread = %thread_id, %error, "reading a settled thread failed");
                None
            }
        }
    }

    /// `cleanUpSettledThread`: stops the thread's `stopOnSettle` terminals, then queues its
    /// settle script when it has a worktree.
    async fn clean_up_settled_thread(&self, thread_id: &ThreadId) {
        let Some(settled) = self.thread(thread_id).await.filter(is_settled) else {
            return;
        };
        self.inner.terminals.close_on_settle(thread_id.as_str());
        let Some(worktree) = settled.worktree_path else {
            return;
        };
        let _ = self.inner.queue.send((thread_id.clone(), worktree));
    }

    /// `runSettleScript`, on the runner: the thread may have re-engaged, moved or gone
    /// while queued, so everything is read again.
    async fn run_settle_script(&self, thread_id: &ThreadId, worktree: &str) {
        let Some(thread) = self.thread(thread_id).await.filter(is_settled) else {
            return;
        };
        if thread.worktree_path.as_deref() != Some(worktree) {
            return;
        }
        let Some(settled_at) = thread.settled_at else {
            return;
        };
        if self.inner.ran_at.lock().unwrap().get(thread_id) == Some(&settled_at) {
            return;
        }
        // A shared-worktree child (subagent, fork, side chat) leaves the parent's worktree be.
        if let Some(parent_id) = &thread.lineage.parent_thread_id
            && let Some(parent) = self.thread(parent_id).await
            && parent.worktree_path.as_deref() == Some(worktree)
        {
            return;
        }
        // A thread from a fenced link runs nothing here (`runForThread`'s `skipped-for-link`).
        if thread
            .link_origin
            .as_ref()
            .is_some_and(kiln_mcp::fence::is_fenced)
        {
            return;
        }
        let project_id = thread.project_id.clone();
        let project = match self
            .inner
            .orchestrator
            .blocking(move |store| store.project(&project_id))
            .await
        {
            Ok(Some(project)) => project,
            Ok(None) => return,
            Err(error) => {
                tracing::warn!(thread = %thread_id, %error, "reading a settled thread's project failed");
                return;
            }
        };
        let root = PathBuf::from(&project.workspace_root);
        let Some(script) = crate::orchestrator::settle_script(&root, &project).await else {
            return;
        };
        if !Path::new(worktree).is_dir() {
            // A settle script that tears something down would otherwise be skipped with no trace.
            tracing::warn!(
                thread = %thread_id, worktree,
                "settle script skipped: the thread's worktree no longer exists"
            );
            return;
        }
        self.inner
            .ran_at
            .lock()
            .unwrap()
            .insert(thread_id.clone(), settled_at);
        // Each settle gets a fresh id: an earlier settle's script may still be running.
        let terminal_id = format!(
            "settle-{}-{}",
            script.id,
            &uuid::Uuid::new_v4().simple().to_string()[..8]
        );
        let worktree = PathBuf::from(worktree);
        let run = {
            let (thread_id, terminal_id) = (thread_id.clone(), terminal_id.clone());
            tokio::spawn(async move {
                let context = kiln_git::scripts::ScriptContext {
                    project_root: &root,
                    worktree_path: Some(&worktree),
                    extra_env: Default::default(),
                };
                match kiln_git::scripts::run_project_script(&script, &context).await {
                    Ok(run) if run.exit_code == Some(0) => {}
                    Ok(run) => tracing::warn!(
                        thread = %thread_id, terminal_id, exit_code = ?run.exit_code,
                        output = %run.output, "settle script failed"
                    ),
                    Err(error) => tracing::warn!(
                        thread = %thread_id, terminal_id, %error, "settle script could not run"
                    ),
                }
            })
        };
        // Only the wait is bounded: a script that never finishes keeps running.
        if tokio::time::timeout(self.inner.slot_timeout, run)
            .await
            .is_err()
        {
            tracing::warn!(
                thread = %thread_id, terminal_id,
                "settle script still running; starting the next one"
            );
        }
    }
}
