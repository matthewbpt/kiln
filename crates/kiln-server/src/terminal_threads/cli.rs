//! Starting a Terminal thread's CLI. Every launch comes through [`start`], which gathers what the
//! provider needs to know of it; the provider turns that into arguments and private files
//! ([`ProviderInstance::terminal_launch`]), or opens the conversation on its server for the CLI to
//! attach to ([`ProviderInstance::attach_cli`]).
//!
//! [`ProviderInstance::terminal_launch`]: kiln_providers::provider::ProviderInstance::terminal_launch
//! [`ProviderInstance::attach_cli`]: kiln_providers::provider::ProviderInstance::attach_cli

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use kiln_protocol::ids::ThreadId;
use kiln_protocol::orchestration::AppThread;
use kiln_providers::claude::hooks::SESSIONS;
use kiln_providers::cli::AttachCli;
use kiln_providers::provider::{McpServerConfig, NativeThread, RuntimePolicy, TerminalLaunch};
use tokio::task::JoinSet;

use crate::import::sessions::claude_transcript;
use crate::orchestrator::Orchestrator;
use crate::sessions::{interaction_mode, mcp_grant, provider_model_selection, runtime_mode};
use crate::terminal::{AgentExit, AgentLaunch};

use super::attached;
use super::conversations::{self, Conversations};
use super::notices::{self, cli_name};
use super::recording::{self, Unfinished};
use super::reopen;

/// [`cli_name`] for a thread.
pub(super) async fn cli_of(orchestrator: &Orchestrator, thread_id: &ThreadId) -> &'static str {
    let id = thread_id.clone();
    let shell = orchestrator
        .blocking(move |store| store.thread_shell(&id))
        .await;
    let provider = shell.ok().flatten().and_then(|shell| {
        let instance = shell.provider_instance_id;
        orchestrator.inner.providers.get(instance.as_str())
    });
    cli_name(provider.as_ref().map_or("", |provider| &provider.driver))
}

/// How a CLI's doings reach Kiln.
enum Recording {
    Hooks(recording::Recording),
    Attached(attached::Recording),
}

impl Recording {
    async fn finish(self, exit: AgentExit, stopping: bool) {
        match self {
            Recording::Hooks(recording) => recording.finish(exit, stopping).await,
            Recording::Attached(recording) => recording.finish(stopping).await,
        }
    }
}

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

/// Why a CLI was not started.
#[derive(Debug, thiserror::Error)]
pub(super) enum StartError {
    /// The thread's CLI runs, or its end is still being recorded.
    #[error("The thread's CLI is already running.")]
    Busy(Unfinished),
    /// For the user to read. One from the program itself is in the terminal too.
    #[error("{0}")]
    Failed(String),
}

impl From<String> for StartError {
    fn from(why: String) -> Self {
        StartError::Failed(why)
    }
}

/// Starts the thread's CLI in its reserved terminal, in the conversation the thread is in. It is
/// given the thread's first message until it has taken it.
pub(super) async fn start(
    orchestrator: &Orchestrator,
    thread_id: &ThreadId,
) -> Result<(), StartError> {
    // Held until the CLI runs, so that archiving or deleting the thread cannot miss it, and two
    // clients cannot start two.
    let guard = orchestrator.lock_thread(thread_id.as_str()).await;
    let recordings = &orchestrator.inner.recordings;
    if let Some(launch) = recordings.unfinished(thread_id) {
        return Err(StartError::Busy(launch));
    }
    let thread = orchestrator
        .projection(thread_id)
        .await
        .map_err(|error| error.to_string())?
        .map(|projection| projection.thread)
        .filter(|thread| thread.deleted_at.is_none() && thread.archived_at.is_none())
        .ok_or_else(|| "The thread was archived or deleted.".to_owned())?;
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
    let attaches = provider.instance.cli_attaches();
    let (native_thread, first_prompt) =
        conversation(orchestrator, thread_id, instance_id, attaches).await?;
    let (NativeThread::Start(session_id) | NativeThread::Resume(session_id)) = &native_thread;
    let session_id = session_id.clone();
    if let Some(visitor) = conversations::open_elsewhere(orchestrator, thread_id, &session_id).await
    {
        return Err(notices::occupied(&visitor).into());
    }
    let files = private_dir(&orchestrator.inner.home)
        .map_err(|error| format!("Could not make a folder for the launch: {error}"))?;
    let (mcp, token) = mcp_server(orchestrator, &thread).unzip();
    let instructions = mcp.is_some().then(|| COLLECT_RESULTS.to_owned());
    let model_selection = provider_model_selection(&thread.model_selection);
    let runtime_policy = RuntimePolicy {
        runtime_mode: runtime_mode(thread.runtime_mode),
        interaction_mode: interaction_mode(thread.interaction_mode),
    };
    let (mut recording, spec) = if attaches {
        let input = AttachCli {
            thread_id: thread.id.to_string(),
            title: thread.title.clone(),
            cwd: cwd.clone().into(),
            model_selection,
            runtime_policy,
            native_thread,
            first_prompt,
            mcp,
            instructions,
            private_dir: files.path().to_owned(),
            hold: recordings.waits().start,
            owners: Arc::new(Conversations {
                orchestrator: orchestrator.clone(),
                thread_id: thread.id.clone(),
            }),
        };
        let (recording, spec) =
            attached::begin(orchestrator, &thread, &provider, cwd.into(), input).await?;
        (Recording::Attached(recording), spec)
    } else {
        let (recording, hooks) = recording::begin(
            orchestrator,
            &thread,
            &provider.driver,
            provider.instance.clone(),
            cwd.clone().into(),
            &session_id,
        )?;
        let launch = TerminalLaunch {
            cwd: cwd.into(),
            model_selection,
            runtime_policy,
            native_thread,
            first_prompt,
            append_system_prompt: instructions,
            mcp,
            private_dir: files.path().to_owned(),
            hooks,
        };
        let spec = provider.instance.terminal_launch(&launch);
        let spec = spec.map_err(|error| error.to_string())?;
        (Recording::Hooks(recording), spec)
    };
    let started = orchestrator.inner.terminals.start_agent(AgentLaunch {
        thread_id: thread_id.to_string(),
        label: cli_name(&provider.driver).into(),
        worktree_path: thread.worktree_path,
        spec,
    });
    let mut run = match started {
        Ok(run) => run,
        Err(error) => {
            // What is still to be recorded needs the thread's lock.
            let launch = recordings.reserve(thread_id);
            drop(guard);
            recording.finish(AgentExit::Stopped, false).await;
            drop(launch);
            return Err(error.to_string().into());
        }
    };
    if let Recording::Hooks(recording) = &mut recording
        && let Some(news) = run.news()
    {
        let sessions = files.path().join(SESSIONS);
        recording.watch(news, instance_id.to_owned(), session_id, sessions);
    }
    reopen::set_meant_to_run(orchestrator, thread_id, true).await;
    let thread_id = thread_id.clone();
    let orchestrator = orchestrator.clone();
    let launch = recordings.launched(&thread_id);
    let mut running = recordings.running();
    while running.try_join_next().is_some() {}
    running.spawn(async move {
        let exit = run.exited().await;
        tracing::info!(%thread_id, ?exit, "a Terminal thread's CLI ended");
        drop((files, token));
        let undecided = reopen::ended(&orchestrator, &thread_id, exit).await;
        let recordings = &orchestrator.inner.recordings;
        recording.finish(exit, recordings.stopping()).await;
        drop(launch);
        if undecided && let Some(stopping) = recordings.until_stopping() {
            reopen::ended_by_signal(&orchestrator, &thread_id, stopping).await;
        }
    });
    Ok(())
}

/// The conversation the thread is in, and the first message if the CLI is still to be given it.
/// Claude keeps a conversation from its first prompt on: before that there is nothing to resume, and
/// after it the id cannot be used for a new one. A provider whose CLI `attaches` names its
/// conversations itself: there is none before the first launch.
async fn conversation(
    orchestrator: &Orchestrator,
    thread_id: &ThreadId,
    instance_id: &str,
    attaches: bool,
) -> Result<(NativeThread, Option<String>), String> {
    let id = thread_id.clone();
    let thread = orchestrator
        .blocking(move |store| store.terminal_thread(&id))
        .await
        .map_err(|error| error.to_string())?
        .ok_or_else(|| format!("Thread {thread_id} is a Chat thread."))?;
    let first_message = thread.first_message;
    if attaches {
        let native_thread = match thread.native_session_id {
            Some(session) => NativeThread::Resume(session),
            None => NativeThread::start_new(),
        };
        return Ok((native_thread, first_message));
    }
    let session = thread
        .native_session_id
        .ok_or_else(|| format!("Thread {thread_id} has no conversation."))?;
    let saved = claude_transcript(orchestrator, instance_id, &session).await;
    Ok(if saved.is_some() {
        // It took the message, even if no hook said so.
        (NativeThread::Resume(session), None)
    } else {
        (NativeThread::Start(session), first_message)
    })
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
