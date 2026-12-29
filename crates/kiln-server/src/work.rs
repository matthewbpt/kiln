//! What stopping the server now would cut off, and stopping it only when that is nothing.

use std::sync::{Arc, Mutex, MutexGuard};

use kiln_domain::Effect;
use kiln_protocol::orchestration::ShellThreadStatus;
use kiln_store::Store;

use crate::ServerState;
use crate::control::Work;
use crate::orchestrator::DispatchError;
use crate::rpc::Registry;

/// Closed once the server has decided to stop because nothing ran: from then on no work starts, as
/// it would be cut off. Whoever asks for some is told so, and can ask the next server.
#[derive(Clone, Default)]
pub(crate) struct Gate(Arc<Mutex<GateState>>);

#[derive(Default)]
struct GateState {
    closed: bool,
    /// Work on its way that neither the store nor a terminal shows yet.
    starting: usize,
    /// Changes to repositories that a client or an agent has asked for.
    git_actions: usize,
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

/// A turn that waits for an approval or an answer counts as that alone. A Terminal thread's counts
/// as its CLI, which reports its turns itself.
fn of_threads(store: &Store) -> Result<Work, DispatchError> {
    let shells = store.shell_snapshot()?;
    let terminal = store.terminal_ids()?;
    let mut work = Work {
        git_actions: restoring_files(store)?,
        ..Work::default()
    };
    for thread in shells.threads.iter().chain(&shells.archived_threads) {
        if terminal.contains(&thread.id) {
            continue;
        }
        if thread.pending_runtime_request.is_some() {
            work.waiting += 1;
        } else if thread.active_run_id.is_some()
            || thread.running_subagent_count.unwrap_or(0) > 0
            // A subagent that its provider runs has no run of its own.
            || matches!(
                thread.status,
                ShellThreadStatus::Queued
                    | ShellThreadStatus::Running
                    | ShellThreadStatus::Waiting
            )
        {
            work.turns += 1;
        }
    }
    Ok(work)
}

pub(crate) async fn current(state: &ServerState) -> anyhow::Result<Work> {
    let threads = state
        .orchestrator
        .blocking_dispatch(|orchestrator| {
            // Before the store: what has started by then shows there.
            let (starting, git_actions) = {
                let gate = orchestrator.inner.work_gate.lock();
                (gate.starting > 0, gate.git_actions)
            };
            let mut work = of_threads(orchestrator.store())?;
            work.starting = starting;
            work.git_actions += git_actions;
            Ok(work)
        })
        .await?;
    Ok(Work {
        agents: state.terminals.running_agents(),
        commands: state.terminals.running_commands(),
        ..threads
    })
}

/// Closes the gate if nothing runs, and says so with `None`; the caller then stops the server.
/// Otherwise what runs, which is empty while a shell may be about to start a command.
pub(crate) async fn close_if_idle(state: &ServerState) -> anyhow::Result<Option<Work>> {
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
            let mut work = of_threads(orchestrator.store())?;
            work.agents = terminals.running_agents();
            work.commands = terminals.running_commands();
            work.starting = gate.starting > 0;
            work.git_actions += gate.git_actions;
            // The terminals last: they close by themselves.
            if !work.is_empty() || !terminals.close_if_idle() {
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
