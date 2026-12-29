//! What stopping the server now would cut off.

use kiln_protocol::orchestration::ShellThreadStatus;

use crate::ServerState;
use crate::control::Work;

/// A turn that waits for an approval or an answer counts as that alone. A Terminal thread's counts
/// as its CLI, which reports its turns itself.
pub(crate) async fn current(state: &ServerState) -> anyhow::Result<Work> {
    let (shells, terminal) = state
        .orchestrator
        .blocking(|store| Ok((store.shell_snapshot()?, store.terminal_ids()?)))
        .await?;
    let mut work = Work {
        agents: state.terminals.running_agents(),
        commands: state.terminals.running_commands(),
        ..Work::default()
    };
    for thread in shells.threads.iter().chain(&shells.archived_threads) {
        if terminal.contains(&thread.id) {
            continue;
        }
        if thread.pending_runtime_request.is_some() {
            work.waiting += 1;
        } else if thread.active_run_id.is_some() || thread.status == ShellThreadStatus::Queued {
            work.turns += 1;
        }
    }
    Ok(work)
}
