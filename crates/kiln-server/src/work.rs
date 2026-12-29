//! What stopping the server now would cut off, and stopping it only when that is nothing.

use std::sync::{Arc, Mutex, MutexGuard};

use kiln_protocol::orchestration::ShellThreadStatus;
use kiln_store::Store;

use crate::ServerState;
use crate::control::Work;
use crate::orchestrator::DispatchError;

/// Closed once the server has decided to stop because nothing ran: from then on no work starts, as
/// it would be cut off. Whoever asks for some is told so, and can ask the next server.
#[derive(Clone, Default)]
pub(crate) struct Gate(Arc<Mutex<GateState>>);

#[derive(Default)]
struct GateState {
    closed: bool,
    /// Work on its way that neither the store nor a terminal shows yet.
    starting: usize,
}

/// Work on its way: the gate stays open while this is held.
pub(crate) struct Starting(Gate);

pub(crate) const CLOSED: &str = "Kiln's server is restarting. Try again in a moment.";

impl Gate {
    fn lock(&self) -> MutexGuard<'_, GateState> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// To be held from before the first step of work that takes several, such as a launch, until
    /// the store or a terminal shows it. `None`: closed.
    pub fn starting(&self) -> Option<Starting> {
        let mut state = self.lock();
        if state.closed {
            return None;
        }
        state.starting += 1;
        Some(Starting(self.clone()))
    }

    pub fn is_closed(&self) -> bool {
        self.lock().closed
    }
}

impl Drop for Starting {
    fn drop(&mut self) {
        self.0.lock().starting -= 1;
    }
}

/// A turn that waits for an approval or an answer counts as that alone. A Terminal thread's counts
/// as its CLI, which reports its turns itself. The app's `AppState::threads_in_a_turn_here` goes by
/// the same rules, with Terminal threads among them.
fn of_threads(store: &Store) -> Result<Work, DispatchError> {
    let shells = store.shell_snapshot()?;
    let terminal = store.terminal_ids()?;
    let mut work = Work::default();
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
            let starting = orchestrator.inner.work_gate.lock().starting > 0;
            let threads = of_threads(orchestrator.store())?;
            Ok(Work {
                starting,
                ..threads
            })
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
