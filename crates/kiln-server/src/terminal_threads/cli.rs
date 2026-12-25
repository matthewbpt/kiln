//! Starting a Terminal thread's CLI. Every launch comes through [`start`], which gathers what the
//! provider needs to know of it; the provider turns that into arguments and private files
//! ([`ProviderInstance::terminal_launch`]).
//!
//! [`ProviderInstance::terminal_launch`]: kiln_providers::provider::ProviderInstance::terminal_launch

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

use kiln_protocol::ids::ThreadId;
use kiln_protocol::orchestration::AppThread;
use kiln_providers::provider::{McpServerConfig, NativeThread, RuntimePolicy, TerminalLaunch};
use tokio::task::JoinSet;

use crate::orchestrator::Orchestrator;
use crate::sessions::{interaction_mode, mcp_grant, provider_model_selection, runtime_mode};
use crate::terminal::AgentLaunch;

use super::recording;

/// What clients call the terminal.
const LABEL: &str = "Claude Code";

/// Appended to the CLI's system prompt. Tools describe results as arriving by message, which a
/// Terminal thread refuses.
const COLLECT_RESULTS: &str = "\
This session runs in a terminal, and Kiln (the `t3-code` MCP server) cannot send messages to it. \
When a task you started with `delegate_task`, or a thread you launched, finishes, nothing wakes \
you, even where a tool's description or result says that completion will.

Collect results yourself:
1. Call `t3_thread_wait` with the task's `childThreadId` as `threadId`. For a task in another \
environment, also pass its `environmentId`. If it times out, call it again.
2. Read the result with `task_status` and the `taskId`, or, for a thread you \
launched, with `t3_thread_read`.

Do other work first if you have any, but do not end your turn while you still need a result. If \
you must end it with a task still running, tell the user, and check `task_status` when they next \
write.";

/// One launch's MCP token, which stops working when this is dropped.
struct LaunchToken {
    tokens: kiln_mcp::McpTokens,
    token: String,
}

impl Drop for LaunchToken {
    fn drop(&mut self) {
        self.tokens.revoke(&self.token);
    }
}

/// Kiln's MCP server for one launch of the thread's CLI. The token lasts as long as the CLI, which
/// may sit unused for days.
fn mcp_server(
    orchestrator: &Orchestrator,
    thread: &AppThread,
) -> Option<(McpServerConfig, LaunchToken)> {
    let endpoint = orchestrator.inner.mcp_endpoint.get()?.clone();
    let session =
        Orchestrator::provider_session_id(&thread.id, thread.provider_instance_id.as_str());
    let grant = mcp_grant(orchestrator, thread, session.as_str())
        .without_capability(kiln_mcp::Capability::LiveSession)
        .until_revoked();
    let tokens = orchestrator.mcp_tokens().clone();
    let issued = tokens.issue(grant);
    let config = McpServerConfig {
        endpoint,
        authorization_header: issued.authorization_header,
    };
    let token = issued.token;
    Some((config, LaunchToken { tokens, token }))
}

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
    let (NativeThread::Start(session_id) | NativeThread::Resume(session_id)) = &native_thread;
    let session_id = session_id.clone();
    let (mut recording, hooks) = recording::begin(
        orchestrator,
        &thread,
        &provider.driver,
        provider.instance.clone(),
        cwd.clone().into(),
    )?;
    let (mcp, token) = mcp_server(orchestrator, &thread).unzip();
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
            append_system_prompt: mcp.is_some().then(|| COLLECT_RESULTS.to_owned()),
            mcp,
            private_dir: files.path().to_owned(),
            hooks,
        })
        .map_err(|error| error.to_string())?;
    let mut run = orchestrator
        .inner
        .terminals
        .start_agent(AgentLaunch {
            thread_id: thread_id.to_string(),
            label: LABEL.into(),
            worktree_path: thread.worktree_path,
            spec,
        })
        .map_err(|error| error.to_string())?;
    if let Some(titles) = run.titles() {
        recording.watch(titles, instance_id.to_owned(), session_id);
    }
    let thread_id = thread_id.clone();
    let mut running = orchestrator.inner.recordings.running();
    while running.try_join_next().is_some() {}
    running.spawn(async move {
        let exit = run.exited().await;
        tracing::info!(%thread_id, ?exit, "a Terminal thread's CLI ended");
        drop((files, token));
        recording.finish(exit).await;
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
