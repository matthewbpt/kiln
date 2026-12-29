//! What stopping the server now would cut off, and stopping it only when that is nothing.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};

use kiln_domain::Effect;
use kiln_domain::pull_request_watch::WATCH_TASK_PREFIX;
use kiln_protocol::ids::ThreadId;
use kiln_protocol::orchestration::{
    CreationSource, PendingBackgroundTaskKind, RunStatus, ShellThreadStatus, ThreadRelationship,
    ThreadShell,
};
use kiln_store::Store;

use crate::ServerState;
use crate::control::Work;
use crate::orchestrator::{DispatchError, Orchestrator};
use crate::rpc::Registry;

/// Closed once the server has decided to stop because nothing ran: from then on no work starts, as
/// it would be cut off. Whoever asks for some is told so, and can ask the next server.
#[derive(Clone, Default)]
pub(crate) struct Gate(Arc<Mutex<GateState>>);

#[derive(Clone, Copy, Default)]
struct GateState {
    closed: bool,
    /// Work on its way that neither the store nor a terminal shows yet.
    starting: usize,
    /// Changes to repositories that a client or an agent has asked for.
    git_actions: usize,
    scripts: usize,
    provider_updates: usize,
    access_requests: usize,
    /// What is about to follow from something that has just ended.
    follow_ups: usize,
}

impl GateState {
    fn add_to(&self, work: &mut Work) {
        work.git_actions += self.git_actions;
        work.scripts += self.scripts;
        work.provider_updates += self.provider_updates;
        work.access_requests += self.access_requests;
        work.starting |= self.starting > 0;
        // Otherwise what it follows from is named already.
        work.starting |= self.follow_ups > 0 && work.is_empty();
    }
}

/// Work that only the gate knows of, which stays open while this is held.
pub(crate) struct Held {
    gate: Gate,
    count: fn(&mut GateState) -> &mut usize,
}

pub(crate) const CLOSED: &str = "Kiln's server is restarting. Try again in a moment.";

impl Gate {
    fn lock(&self) -> MutexGuard<'_, GateState> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// To be held from before the first step of work that takes several, such as a launch, until
    /// the store or a terminal shows it. `None`: closed.
    pub fn starting(&self) -> Option<Held> {
        self.hold(|state| &mut state.starting)
    }

    /// To be held from before the first step of a change to a repository or its worktrees until it
    /// is over, however it ends: a Git that is killed leaves its `index.lock`. `None`: closed.
    pub fn git_action(&self) -> Option<Held> {
        self.hold(|state| &mut state.git_actions)
    }

    /// To be held until a script of a project has ended that nobody waits for. What it left
    /// running doesn't count.
    pub fn script(&self) -> Option<Held> {
        self.hold(|state| &mut state.scripts)
    }

    /// To be held until a CLI's update is over: one that is cut off can leave no working CLI.
    pub fn provider_update(&self) -> Option<Held> {
        self.hold(|state| &mut state.provider_updates)
    }

    /// To be held until another machine has answered: only this process can fetch the answer.
    pub fn access_request(&self) -> Option<Held> {
        self.hold(|state| &mut state.access_requests)
    }

    /// To be held from before a turn or its background work ends until what follows from that has
    /// happened, or won't.
    pub fn follow_up(&self) -> Option<Held> {
        self.hold(|state| &mut state.follow_ups)
    }

    fn hold(&self, count: fn(&mut GateState) -> &mut usize) -> Option<Held> {
        let mut state = self.lock();
        if state.closed {
            return None;
        }
        *count(&mut state) += 1;
        Some(Held {
            gate: self.clone(),
            count,
        })
    }

    pub fn is_closed(&self) -> bool {
        self.lock().closed
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        *(self.count)(&mut self.gate.lock()) -= 1;
    }
}

/// The RPC methods that change a repository or its worktrees. `projects.createNew` is held by
/// [`Orchestrator::create_named_project`](crate::orchestrator::Orchestrator::create_named_project),
/// which agents get to as well. `projects.writeFile` is none: a file that is being written is
/// finished whatever becomes of the request.
const GIT_ACTIONS: [&str; 7] = [
    "git.runStackedAction",
    "vcs.createRef",
    "vcs.createWorktree",
    "vcs.init",
    "vcs.pull",
    "vcs.removeWorktree",
    "vcs.switchRef",
];

/// Makes [`GIT_ACTIONS`] work, and refuses them once the gate is closed.
pub(crate) fn hold_for_git_actions(registry: &mut Registry, gate: &Gate) {
    for method in GIT_ACTIONS {
        let gate = gate.clone();
        registry.hold_during(method, move |payload| {
            let cwd = payload["cwd"].as_str().unwrap_or_default();
            gate.git_action()
                .ok_or_else(|| crate::vcs_rpc::git_error(method, cwd, CLOSED))
        });
    }
}

/// Rollbacks that restore files, which run after the command that asks for them was answered.
fn restoring_files(store: &Store) -> Result<usize, DispatchError> {
    let rollbacks = store.unsettled_effects("provider-thread.rollback")?;
    let restores = |payload| {
        !matches!(
            serde_json::from_value(payload),
            Ok(Effect::ProviderThreadRollback {
                restore_files: Some(false),
                ..
            })
        )
    };
    let restoring = rollbacks
        .into_iter()
        .filter(|r| restores(r.payload.clone()));
    Ok(restoring.count())
}

/// The thread whose provider session works for `thread`: a subagent that a provider runs has none
/// of its own.
fn session_owner<'a>(
    threads: &HashMap<&ThreadId, &'a ThreadShell>,
    thread: &'a ThreadShell,
) -> &'a ThreadShell {
    let mut owner = thread;
    // Bounded, should the parents ever form a circle.
    for _ in 0..threads.len() {
        let lineage = &owner.lineage;
        let native = lineage.relationship_to_parent == Some(ThreadRelationship::Subagent)
            && owner.creation_source == CreationSource::Provider;
        let parent = lineage.parent_thread_id.as_ref();
        match parent.and_then(|parent| threads.get(parent)) {
            Some(parent) if native => owner = parent,
            _ => break,
        }
    }
    owner
}

/// A turn that waits for an approval or an answer counts as that alone. A Terminal thread's counts
/// as its CLI, which reports its turns itself. What a session left behind that is gone counts for
/// nothing: nobody works on it any more.
fn of_threads(orchestrator: &Orchestrator) -> Result<Work, DispatchError> {
    let store = orchestrator.store();
    let shells = store.shell_snapshot()?;
    let terminal = store.terminal_ids()?;
    let mut work = Work {
        git_actions: restoring_files(store)?,
        ..Work::default()
    };
    let threads = || shells.threads.iter().chain(&shells.archived_threads);
    let by_id = threads().map(|thread| (&thread.id, thread)).collect();
    for thread in threads() {
        if terminal.contains(&thread.id) {
            continue;
        }
        let owner = session_owner(&by_id, thread);
        let session =
            crate::sessions::is_open_on(orchestrator, &owner.id, &owner.provider_instance_id);
        let run = thread.active_run_id.is_some();
        // A subagent that its provider runs has no run of its own.
        let unfinished = (session || thread.latest_run_id.is_some())
            && matches!(
                thread.status,
                ShellThreadStatus::Queued | ShellThreadStatus::Running | ShellThreadStatus::Waiting
            );
        if thread.pending_runtime_request.is_some() && (run || session) {
            work.waiting += 1;
        } else if thread.activity_run_status == Some(Some(RunStatus::Preparing)) {
            work.starting = true;
        } else if run || unfinished || session && thread.running_subagent_count.unwrap_or(0) > 0 {
            work.turns += 1;
        }
        if session {
            let tasks = thread.pending_background_tasks.iter().flatten();
            let counts = tasks.filter(|task| {
                // Subagents are counted above, and the next server goes on watching.
                task.kind != PendingBackgroundTaskKind::Subagent
                    && !task.task_id.starts_with(WATCH_TASK_PREFIX)
            });
            work.background_tasks += counts.count();
        }
    }
    Ok(work)
}

pub(crate) async fn current(state: &ServerState) -> anyhow::Result<Work> {
    let (mut work, gate) = state
        .orchestrator
        .blocking_dispatch(|orchestrator| {
            // Before the store: what has started by then shows there.
            let gate = *orchestrator.inner.work_gate.lock();
            Ok((of_threads(orchestrator)?, gate))
        })
        .await?;
    work.agents = state.terminals.running_agents();
    work.commands = state.terminals.running_commands();
    gate.add_to(&mut work);
    Ok(work)
}

/// Closes the gate if nothing runs, and says so with `None`; the caller then stops the server.
/// Otherwise what runs, which is empty while a shell may be about to start a command, and when
/// nobody is `asking` any more.
pub(crate) async fn close_if_idle(
    state: &ServerState,
    asking: impl Fn() -> bool + Send + 'static,
) -> anyhow::Result<Option<Work>> {
    let terminals = state.terminals.clone();
    let busy = state
        .orchestrator
        .blocking_dispatch(move |orchestrator| {
            // Nothing is committed meanwhile, and what comes after finds the gate closed.
            let _lane = orchestrator.lock_lane();
            let mut gate = orchestrator.inner.work_gate.lock();
            if gate.closed {
                return Ok(None);
            }
            let mut work = of_threads(orchestrator)?;
            work.agents = terminals.running_agents();
            work.commands = terminals.running_commands();
            gate.add_to(&mut work);
            // The terminals last: they close by themselves.
            if !work.is_empty() || !asking() || !terminals.close_if_idle() {
                return Ok(Some(work));
            }
            gate.closed = true;
            Ok(None)
        })
        .await?;
    Ok(busy)
}

#[cfg(test)]
mod tests {
    use kiln_protocol::auth::AuthScope;

    use super::GIT_ACTIONS;
    use crate::providers::ProviderSetup;
    use crate::{App, ServerOptions};

    /// So that a new one is not forgotten.
    #[tokio::test]
    async fn every_method_that_writes_source_control_is_a_git_action_or_about_an_issue() {
        let home = tempfile::tempdir().unwrap();
        let mut options = ServerOptions::new(home.path().to_path_buf());
        options.providers = ProviderSetup::Explicit(Vec::new());
        let registry = App::open(options).unwrap().default_registry();

        let mut found = registry.methods_with(AuthScope::SourceControlWrite);
        // They change the code host alone.
        found.retain(|method| !method.starts_with("issues."));
        found.sort_unstable();

        assert_eq!(found, GIT_ACTIONS);
    }
}
