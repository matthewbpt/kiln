//! Carrying out what a client asked for whether or not it stays connected. A request ends with its
//! connection, and one that ended half way would leave a worktree without a thread, a thread
//! without its CLI, or a CLI that nobody records. So the work is a task of its own, which the
//! request only waits for, and a client that comes back asks for the same command and waits for the
//! same task.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use kiln_protocol::terminal_thread::{LaunchInput, Launched, ResumeInput, Resumed};
use tokio::sync::watch;

use crate::orchestrator::Orchestrator;

type Outcome = Result<Launched, String>;

/// The launches under way, by their command.
#[derive(Clone, Default)]
pub(super) struct Launching(Arc<Mutex<HashMap<String, watch::Receiver<Option<Outcome>>>>>);

/// Takes a launch off the list, also if it panicked.
struct Listed(Launching, String);

impl Drop for Listed {
    fn drop(&mut self) {
        let mut launching = self.0.0.lock().unwrap_or_else(|e| e.into_inner());
        launching.remove(&self.1);
    }
}

/// Creates a Terminal thread and starts its CLI, or waits for the same command's earlier attempt.
pub(super) async fn launch(orchestrator: &Orchestrator, input: LaunchInput) -> Outcome {
    let launching = orchestrator.inner.recordings.launching.clone();
    let command = input.command_id.clone();
    let (mut finished, joined) = {
        let mut running = launching.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(finished) = running.get(&command) {
            (finished.clone(), true)
        } else {
            let (outcome, finished) = watch::channel(None);
            running.insert(command.clone(), finished.clone());
            let listed = Listed(launching.clone(), command);
            let orchestrator = orchestrator.clone();
            tokio::spawn(async move {
                let done = super::launch(&orchestrator, input).await;
                // First, so that whoever asks from now on is told how things stand by then.
                drop(listed);
                let _ = outcome.send(Some(done));
            });
            (finished, false)
        }
    };
    let outcome = finished.wait_for(Option::is_some).await;
    let outcome = outcome.ok().and_then(|outcome| outcome.clone());
    let mut launched = outcome.unwrap_or_else(|| Err("The launch failed inside Kiln.".into()))?;
    launched.resumed |= joined;
    Ok(launched)
}

/// Starts the thread's CLI again.
pub(super) async fn resume(
    orchestrator: &Orchestrator,
    input: ResumeInput,
) -> Result<Resumed, String> {
    let orchestrator = orchestrator.clone();
    let work = async move { super::resume(&orchestrator, &input.thread_id).await };
    let done = tokio::spawn(work).await;
    done.unwrap_or_else(|error| Err(format!("Resuming failed inside Kiln: {error}")))
}
