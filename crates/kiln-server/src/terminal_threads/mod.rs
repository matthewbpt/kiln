//! Terminal threads (Kiln-only, #109): threads whose agent is the provider's own CLI, which the
//! server runs in the thread's reserved terminal.
//!
//! This module creates them, tells a client what surface a thread has, and ends the CLI with the
//! thread; [`launches`] carries that out for clients, who may leave meanwhile, [`cli`] starts the
//! CLI, the first time and again ([`resume`]), [`reopen`] does so after
//! the server restarted, [`recording`] turns its hooks into runs ([`attached`]: what its provider's
//! server reports, for a CLI that attaches to that), [`held`] keeps those that can be
//! answered from elsewhere, [`watch`] finds out what the hooks don't say, and [`conversations`]
//! keeps two threads out of one conversation. That a thread is one
//! is a row in the store, written with the thread itself. What such a thread refuses, the domain decides
//! (`kiln_domain::Caps::terminal`), and the session module opens no session for one.

mod attached;
mod cli;
mod conversations;
mod held;
mod launches;
#[cfg(test)]
mod lost_answer_tests;
mod notices;
mod recording;
mod reopen;
mod watch;

use kiln_protocol::auth::AuthScope;
use kiln_protocol::ids::ThreadId;
use kiln_protocol::orchestration::{Actor, EventBody, ThreadChange};
use kiln_protocol::terminal_thread::{
    ERROR_TAG, LAUNCH, LaunchInput, Launched, RESUME, ResumeInput, Resumed, SURFACE, Surface,
    SurfaceInput, SurfaceResult,
};
use kiln_store::{LoggedEvent, NewEvent};
use serde_json::json;

use crate::orchestrator::{self, Orchestrator};
use crate::rpc::{Registry, RpcError};

use cli::StartError;
pub(crate) use cli::{ending, remove_stale_files};
pub(crate) use conversations::open_elsewhere;
pub use recording::TerminalWaits;
pub(crate) use recording::{Recordings, answer_lost, serve as listen_for_hooks};
pub(crate) use reopen::{PAUSE as REOPEN_PAUSE, cut_short, spawn as reopen_clis};

const UNSUPPORTED: &str = "Terminal threads are not available for this provider.";

pub(crate) fn register(registry: &mut Registry, orchestrator: &Orchestrator) {
    let failed = |message: String| RpcError::Fail(json!({"_tag": ERROR_TAG, "message": message}));
    let o = orchestrator.clone();
    registry.register_unary(
        LAUNCH,
        AuthScope::OrchestrationOperate,
        move |_, input: LaunchInput| {
            let o = o.clone();
            async move { launches::launch(&o, input).await.map_err(failed) }
        },
    );
    let o = orchestrator.clone();
    registry.register_unary(
        RESUME,
        AuthScope::OrchestrationOperate,
        move |_, input: ResumeInput| {
            let o = o.clone();
            async move { launches::resume(&o, input).await.map_err(failed) }
        },
    );
    let o = orchestrator.clone();
    registry.register_unary(
        SURFACE,
        AuthScope::OrchestrationRead,
        move |_, input: SurfaceInput| {
            let o = o.clone();
            async move { surface(&o, &input.thread_id).await.map_err(failed) }
        },
    );
}

async fn surface(
    orchestrator: &Orchestrator,
    thread_id: &ThreadId,
) -> Result<SurfaceResult, String> {
    let id = thread_id.clone();
    let shell = orchestrator
        .blocking(move |store| store.thread_shell(&id))
        .await
        .map_err(|error| error.to_string())?;
    if shell.is_none() {
        return Err(format!("Thread {thread_id} was not found."));
    }
    let surface = if is_terminal(orchestrator, thread_id).await? {
        Surface::Terminal
    } else {
        Surface::Chat
    };
    Ok(SurfaceResult { surface })
}

/// Whether the thread runs in its provider's CLI.
pub(crate) async fn is_terminal(
    orchestrator: &Orchestrator,
    thread_id: &ThreadId,
) -> Result<bool, String> {
    let id = thread_id.clone();
    orchestrator
        .blocking(move |store| store.terminal_thread(&id))
        .await
        .map(|thread| thread.is_some())
        .map_err(|error| error.to_string())
}

/// Creates a Terminal thread and starts its CLI. Only a person comes here: the tools agents have
/// create threads through [`Orchestrator::launch`], without a terminal session.
async fn launch(orchestrator: &Orchestrator, input: LaunchInput) -> Result<Launched, String> {
    // Until its CLI runs.
    let starting = orchestrator.inner.work_gate.starting();
    let _starting = starting.ok_or(crate::work::CLOSED)?;
    let instance_id = input.model_selection.instance_id.as_str();
    let instance = orchestrator
        .inner
        .providers
        .usable(instance_id)
        .map_err(|unavailable| unavailable.message(instance_id))?;
    if !instance.instance.terminal_threads() {
        return Err(UNSUPPORTED.into());
    }
    let prompt = input.initial_message.filter(|text| !text.trim().is_empty());
    let outcome = orchestrator
        .launch(
            orchestrator::LaunchInput {
                command_id: input.command_id,
                creation_source: input.creation_source,
                thread_id: input.thread_id.map(|id| id.to_string()),
                reuse_existing_thread: None,
                project_id: input.project_id,
                title: input.title,
                generate_title: input.generate_title,
                model_selection: input.model_selection,
                runtime_mode: input.runtime_mode,
                interaction_mode: input.interaction_mode,
                workspace_strategy: input.workspace_strategy,
                initial_message: None,
                link_origin: None,
                delegated_from: None,
                terminal: Some(orchestrator::NewTerminal {
                    native_session_id: (!instance.instance.cli_attaches())
                        .then(|| uuid::Uuid::new_v4().to_string()),
                    first_message: prompt,
                }),
            },
            Actor::User,
        )
        .await
        .map_err(|error| error.message)?;
    let thread_id = outcome.thread_id;
    if outcome.resumed {
        // The command may have made a Chat thread, through T3's own launch.
        if !is_terminal(orchestrator, &thread_id).await? {
            return Err(format!("Thread {thread_id} is a Chat thread."));
        }
        let start_error = not_started(orchestrator, &thread_id).await;
        return Ok(Launched {
            thread_id,
            resumed: true,
            start_error,
        });
    }
    let start_error = match cli::start(orchestrator, &thread_id).await {
        // Someone resumed it first.
        Ok(()) | Err(StartError::Busy(_)) => None,
        Err(StartError::Failed(error)) => {
            tracing::warn!(%thread_id, %error, "a Terminal thread's CLI did not start");
            // It was from the moment the thread was there.
            reopen::set_meant_to_run(orchestrator, &thread_id, false).await;
            Some(error)
        }
    };
    let recordings = &orchestrator.inner.recordings;
    recordings.start_failed(&thread_id, start_error.clone());
    Ok(Launched {
        thread_id,
        resumed: false,
        start_error,
    })
}

/// Why the CLI of a thread that an earlier attempt created did not start, if it didn't. One that
/// Kiln's end kept from starting is started now.
async fn not_started(orchestrator: &Orchestrator, thread_id: &ThreadId) -> Option<String> {
    let recordings = &orchestrator.inner.recordings;
    if recordings.unfinished(thread_id).is_some() {
        return None;
    }
    if let Some(error) = recordings.start_error(thread_id) {
        return Some(error);
    }
    if reopen::is_meant_to_run(orchestrator, thread_id).await {
        return resume(orchestrator, thread_id).await.err();
    }
    None
}

/// Starts the thread's CLI again after it ended, in the conversation it was last in, and leaves
/// one that runs alone. It is tried once: a CLI that ends straight away is for the user to see.
pub(crate) async fn resume(
    orchestrator: &Orchestrator,
    thread_id: &ThreadId,
) -> Result<Resumed, String> {
    if surface(orchestrator, thread_id).await?.surface != Surface::Terminal {
        return Err(format!("Thread {thread_id} is a Chat thread."));
    }
    let starting = orchestrator.inner.work_gate.starting();
    let _starting = starting.ok_or(crate::work::CLOSED)?;
    loop {
        match cli::start(orchestrator, thread_id).await {
            Ok(()) => {
                return Ok(Resumed {
                    already_running: false,
                });
            }
            Err(StartError::Busy(_))
                if orchestrator
                    .inner
                    .terminals
                    .agent_running(thread_id.as_str()) =>
            {
                return Ok(Resumed {
                    already_running: true,
                });
            }
            // It has ended, or is being ended. What it last said may name the conversation.
            Err(StartError::Busy(launch)) => launch.recorded().await,
            Err(StartError::Failed(error)) => {
                tracing::warn!(%thread_id, %error, "a Terminal thread's CLI did not start again");
                return Err(error);
            }
        }
    }
}

/// Ends the CLI of a thread that was archived (its last output stays) or deleted. Called with the
/// thread still locked, so a CLI being started ([`cli::start`]) is either seen here or refused.
pub(crate) fn after_commit(orchestrator: &Orchestrator, events: &[LoggedEvent]) {
    let terminals = &orchestrator.inner.terminals;
    for logged in events {
        let NewEvent::Thread(event) = &logged.event else {
            continue;
        };
        match &event.body {
            EventBody::ThreadChanged(ThreadChange::Archived, thread) => {
                terminals.stop_agent(thread.id.as_str());
            }
            EventBody::ThreadChanged(ThreadChange::Deleted, thread) => {
                terminals.close_agent(thread.id.as_str());
            }
            _ => {}
        }
    }
}
