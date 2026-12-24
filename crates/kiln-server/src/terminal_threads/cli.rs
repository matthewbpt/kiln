//! Starting a Terminal thread's CLI. Every launch comes through [`start`], which gathers what the
//! provider needs to know of it; the provider turns that into arguments and private files
//! ([`ProviderInstance::terminal_launch`]).
//!
//! [`ProviderInstance::terminal_launch`]: kiln_providers::provider::ProviderInstance::terminal_launch

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

use kiln_protocol::ids::ThreadId;
use kiln_providers::provider::{NativeThread, RuntimePolicy, TerminalLaunch};
use tokio::task::JoinSet;

use crate::orchestrator::Orchestrator;
use crate::sessions::{interaction_mode, provider_model_selection, runtime_mode};
use crate::terminal::AgentLaunch;

use super::recording;

/// What clients call the terminal.
const LABEL: &str = "Claude Code";

/// Starts the thread's CLI in its reserved terminal. An error is for the user to read; one from
/// the program itself is in the terminal too.
pub(super) async fn start(
    orchestrator: &Orchestrator,
    thread_id: &ThreadId,
    native_thread: NativeThread,
    first_prompt: Option<String>,
) -> Result<(), String> {
    // Held until the CLI runs, so that archiving or deleting the thread cannot miss it.
    let _guard = orchestrator.lock_thread(thread_id.as_str()).await;
    let thread = orchestrator
        .projection(thread_id)
        .await
        .map_err(|error| error.to_string())?
        .map(|projection| projection.thread)
        .filter(|thread| thread.deleted_at.is_none() && thread.archived_at.is_none())
        .ok_or("The thread was archived or deleted.")?;
    let instance_id = thread.provider_instance_id.as_str();
    let provider = orchestrator
        .inner
        .providers
        .usable(instance_id)
        .map_err(|unavailable| unavailable.message(instance_id))?;
    let cwd = match &thread.worktree_path {
        Some(path) => path.clone(),
        None => orchestrator
            .workspace_root_of(thread.project_id.as_str())
            .await
            .map_err(|error| error.to_string())?,
    };
    let files = private_dir(&orchestrator.inner.home)
        .map_err(|error| format!("Could not make a folder for the launch: {error}"))?;
    let (recording, hooks) = recording::begin(
        orchestrator,
        &thread,
        &provider.driver,
        provider.instance.clone(),
        cwd.clone().into(),
    )?;
    let spec = provider
        .instance
        .terminal_launch(&TerminalLaunch {
            cwd: cwd.into(),
            model_selection: provider_model_selection(&thread.model_selection),
            runtime_policy: RuntimePolicy {
                runtime_mode: runtime_mode(thread.runtime_mode),
                interaction_mode: interaction_mode(thread.interaction_mode),
            },
            native_thread,
            first_prompt,
            private_dir: files.path().to_owned(),
            hooks,
        })
        .map_err(|error| error.to_string())?;
    let run = orchestrator
        .inner
        .terminals
        .start_agent(AgentLaunch {
            thread_id: thread_id.to_string(),
            label: LABEL.into(),
            worktree_path: thread.worktree_path,
            spec,
        })
        .map_err(|error| error.to_string())?;
    let thread_id = thread_id.clone();
    let mut running = orchestrator.inner.recordings.running();
    while running.try_join_next().is_some() {}
    running.spawn(async move {
        let exit = run.exited().await;
        tracing::info!(%thread_id, ?exit, "a Terminal thread's CLI ended");
        recording.finish(exit).await;
        drop(files);
    });
    Ok(())
}

/// What is still to be recorded of the CLIs that run, or have just been ended. For the shutdown.
pub(crate) fn ending(orchestrator: &Orchestrator) -> JoinSet<()> {
    std::mem::take(&mut *orchestrator.inner.recordings.running())
}

fn launches_dir(home: &Path) -> PathBuf {
    home.join("terminal-launches")
}

/// A new folder that only the user can read, removed when dropped.
fn private_dir(home: &Path) -> std::io::Result<tempfile::TempDir> {
    let parent = launches_dir(home);
    std::fs::create_dir_all(&parent)?;
    tempfile::Builder::new()
        .prefix("launch-")
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir_in(parent)
}

/// Removes the files of launches that a crash left behind. For startup, before any CLI runs.
pub(crate) fn remove_stale_files(home: &Path) {
    if let Err(error) = std::fs::remove_dir_all(launches_dir(home))
        && error.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!(%error, "could not remove the files of earlier CLI launches");
    }
}
