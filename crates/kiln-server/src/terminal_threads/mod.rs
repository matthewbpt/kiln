//! Terminal threads (Kiln-only, #109): threads whose agent is the provider's own CLI, which the
//! server runs in the thread's reserved terminal.
//!
//! This module creates them, tells a client what surface a thread has, and ends the CLI with the
//! thread; [`cli`] starts the CLI, [`recording`] turns its hooks into runs, and [`watch`] finds out
//! what the hooks don't say. That a thread is one is a row in the store, written with the thread
//! itself. What such a thread refuses, the domain decides
//! (`kiln_domain::Caps::terminal`), and the session module opens no session for one.

mod cli;
mod held;
mod recording;
mod watch;

use kiln_protocol::auth::AuthScope;
use kiln_protocol::ids::ThreadId;
use kiln_protocol::orchestration::{Actor, EventBody, ThreadChange};
use kiln_protocol::terminal_thread::{
    ERROR_TAG, LAUNCH, LaunchInput, Launched, SURFACE, Surface, SurfaceInput, SurfaceResult,
};
use kiln_providers::provider::{NativeThread, TERMINAL_THREAD_DRIVERS};
use kiln_store::{LoggedEvent, NewEvent};
use serde_json::json;

use crate::orchestrator::{self, Orchestrator};
use crate::rpc::{Registry, RpcError};

pub(crate) use cli::{ending, remove_stale_files};
pub(crate) use held::ANSWER_HOLD;
pub(crate) use recording::{HOLD, Recordings, serve as listen_for_hooks};
pub(crate) use watch::STOP_LIMIT;

const UNSUPPORTED: &str = "Terminal threads are not available for this provider.";

pub(crate) fn register(registry: &mut Registry, orchestrator: &Orchestrator) {
    let failed = |message: String| RpcError::Fail(json!({"_tag": ERROR_TAG, "message": message}));
    let o = orchestrator.clone();
    registry.register_unary(
        LAUNCH,
        AuthScope::OrchestrationOperate,
        move |_, input: LaunchInput| {
            let o = o.clone();
            async move { launch(&o, input).await.map_err(failed) }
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
    let instance_id = input.model_selection.instance_id.as_str();
    let instance = orchestrator
        .inner
        .providers
        .usable(instance_id)
        .map_err(|unavailable| unavailable.message(instance_id))?;
    if !TERMINAL_THREAD_DRIVERS.contains(&instance.driver.as_str()) {
        return Err(UNSUPPORTED.into());
    }
    let session_id = uuid::Uuid::new_v4().to_string();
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
                // The CLI is given it, not the thread: the thread records what the CLI reports.
                initial_message: None,
                link_origin: None,
                delegated_from: None,
                terminal_session: Some(session_id.clone()),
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
        return Ok(Launched {
            thread_id,
            resumed: true,
            start_error: None,
        });
    }
    let started = cli::start(
        orchestrator,
        &thread_id,
        NativeThread::Start(session_id),
        prompt,
    )
    .await;
    if let Err(error) = &started {
        tracing::warn!(%thread_id, %error, "a Terminal thread's CLI did not start");
    }
    Ok(Launched {
        thread_id,
        resumed: false,
        start_error: started.err(),
    })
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
