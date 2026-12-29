//! Starting CLIs again after the server restarted: those that are *meant to run*, which the store
//! keeps. A CLI that is started is ([`super::cli::start`]). Kiln's own end leaves it so, whether a
//! shutdown or a crash; the CLI ending otherwise ([`ended`]), or the thread being archived or
//! deleted (in the store, with the same commit), does not.
//!
//! None of this is particular to a provider.

use std::time::Duration;

use futures::StreamExt as _;
use kiln_domain::ProviderInput;
use kiln_protocol::ids::{RunId, ThreadId};
use tokio::sync::watch;

use super::cli::cli_of;
use super::resume;
use crate::orchestrator::Orchestrator;
use crate::terminal::AgentExit;

/// How many CLIs start at the same time. Each loads its settings, plugins and MCP servers.
const AT_ONCE: usize = 3;
/// How long a CLI is taken to be starting, by default.
pub(crate) const PAUSE: Duration = Duration::from_secs(2);
/// A logout or a service manager may end the CLI a moment before it tells Kiln to stop. Longer than
/// a shutdown takes to be announced.
const KILN_MAY_FOLLOW: Duration = Duration::from_secs(6);
const LOOK_AGAIN: Duration = Duration::from_millis(250);

/// Shown when Kiln stopped during a turn.
fn while_working(cli: &str) -> String {
    format!(
        "Kiln stopped while {cli} was working, which interrupted this turn. It isn't continued by \
         itself. To go on with it, say so in the terminal."
    )
}

type Stopping = watch::Receiver<bool>;

async fn stopped(stopping: &Stopping) {
    let _ = stopping.clone().wait_for(|stop| *stop).await;
}

/// Starts the CLIs that are meant to run, a few at a time. For after recovery, which ends what is
/// left of them and the runs they were in.
pub(crate) fn spawn(
    orchestrator: Orchestrator,
    pause: Duration,
    stopping: Stopping,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let threads = match orchestrator
            .blocking(|store| store.terminals_meant_to_run())
            .await
        {
            Ok(threads) => threads,
            Err(error) => {
                tracing::error!(%error, "could not list the CLIs to start again");
                return;
            }
        };
        if threads.is_empty() {
            return;
        }
        tokio::select! {
            () = left_alone(&orchestrator) => {}
            () = stopped(&stopping) => return,
        }
        futures::stream::iter(threads)
            .for_each_concurrent(AT_ONCE, |thread_id| {
                reopen(&orchestrator, thread_id, pause, &stopping)
            })
            .await;
    })
}

/// Waits until no other server of this home has processes. One that is still shutting down has
/// already given up its port, and its CLIs may still be in the conversations.
async fn left_alone(orchestrator: &Orchestrator) {
    let processes = orchestrator.inner.providers.processes();
    let mut told = false;
    while processes.others_running().await {
        if !std::mem::replace(&mut told, true) {
            tracing::warn!("CLIs start again once another Kiln server has ended its processes");
        }
        tokio::time::sleep(LOOK_AGAIN).await;
        processes.recover().await;
    }
}

/// Starts one CLI, once, and returns when the next one may start.
async fn reopen(
    orchestrator: &Orchestrator,
    thread_id: ThreadId,
    pause: Duration,
    stopping: &Stopping,
) {
    // The user may have come first, and exited it again. In this order: a CLI that has ended is
    // unfinished until it is no longer meant to run.
    let recordings = &orchestrator.inner.recordings;
    if recordings.unfinished(&thread_id).is_some() {
        return;
    }
    if *stopping.borrow() || !is_meant_to_run(orchestrator, &thread_id).await {
        return;
    }
    // The next server starts it.
    let Some(starting) = orchestrator.inner.work_gate.starting() else {
        return;
    };
    let resumed = resume(orchestrator, &thread_id).await;
    drop(starting);
    let Err(why) = resumed else {
        let ended = async {
            if let Some(launch) = orchestrator.inner.recordings.unfinished(&thread_id) {
                launch.recorded().await;
            }
        };
        tokio::select! {
            () = tokio::time::sleep(pause) => {}
            () = ended => {}
            () = stopped(stopping) => {}
        }
        return;
    };
    // Archived or deleted meanwhile: nobody expects it back.
    if *stopping.borrow() || !is_meant_to_run(orchestrator, &thread_id).await {
        return;
    }
    set_meant_to_run(orchestrator, &thread_id, false).await;
    let cli = cli_of(orchestrator, &thread_id).await;
    let notice = ProviderInput::ThreadNotice {
        id: format!("cli-not-reopened:{}", uuid::Uuid::new_v4()).into(),
        message: format!("{cli} did not start again after Kiln restarted: {why}"),
    };
    if let Err(error) = orchestrator.ingest(&thread_id, notice).await {
        tracing::warn!(%thread_id, %error, "a CLI that did not start again was not reported");
    }
}

pub(super) async fn is_meant_to_run(orchestrator: &Orchestrator, thread_id: &ThreadId) -> bool {
    let id = thread_id.clone();
    let threads = orchestrator.blocking(|store| store.terminals_meant_to_run());
    threads.await.is_ok_and(|threads| threads.contains(&id))
}

pub(super) async fn set_meant_to_run(orchestrator: &Orchestrator, thread_id: &ThreadId, on: bool) {
    let id = thread_id.clone();
    if let Err(error) = orchestrator
        .blocking(move |store| store.set_terminal_meant_to_run(&id, on))
        .await
    {
        tracing::warn!(%thread_id, %error, "whether a CLI is meant to run was not stored");
    }
}

/// Whether a signal ended it. Claude catches most, and exits with 128 and the signal's number.
fn by_signal(exit: AgentExit) -> bool {
    matches!(exit, AgentExit::Exited { code, signal } if signal != 0 || code > 128)
}

/// The thread's CLI ended. Called before its end is recorded, so while no other can be started.
/// Returns whether [`ended_by_signal`] is to decide.
pub(super) async fn ended(
    orchestrator: &Orchestrator,
    thread_id: &ThreadId,
    exit: AgentExit,
) -> bool {
    if exit == AgentExit::Stopped || orchestrator.inner.recordings.stopping() {
        return false;
    }
    if by_signal(exit) {
        return true;
    }
    set_meant_to_run(orchestrator, thread_id, false).await;
    false
}

/// A signal ended the CLI: it is meant to run only if Kiln is stopped along with it.
pub(super) async fn ended_by_signal(
    orchestrator: &Orchestrator,
    thread_id: &ThreadId,
    stopping: Stopping,
) {
    tokio::select! {
        () = tokio::time::sleep(KILN_MAY_FOLLOW) => {}
        () = stopped(&stopping) => return,
    }
    let _guard = orchestrator.lock_thread(thread_id.as_str()).await;
    // The user may have started it again.
    if orchestrator
        .inner
        .recordings
        .unfinished(thread_id)
        .is_none()
    {
        set_meant_to_run(orchestrator, thread_id, false).await;
    }
}

/// Tells the user of a turn that Kiln's end interrupted. Telling twice shows once.
pub(crate) async fn cut_short(orchestrator: &Orchestrator, thread_id: &ThreadId, run_id: &RunId) {
    let notice = ProviderInput::ThreadNotice {
        id: format!("cli-cut-short:{run_id}").into(),
        message: while_working(cli_of(orchestrator, thread_id).await),
    };
    if let Err(error) = orchestrator.ingest(thread_id, notice).await {
        tracing::warn!(%thread_id, %error, "an interrupted turn has no notice");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session_harness::SessionHarness;

    /// The user started it before its turn came. Once it ends, that is for good.
    #[tokio::test]
    async fn a_cli_that_this_server_started_already_is_left_alone() {
        let harness = SessionHarness::new().await;
        harness.create_thread("t-1").await;
        let thread = ThreadId::new("t-1");
        let commit = kiln_store::Commit {
            terminal_thread: Some(kiln_store::TerminalThread {
                thread_id: thread.clone(),
                native_session_id: Some("session-1".into()),
                first_message: None,
            }),
            ..Default::default()
        };
        harness.orchestrator.store().commit(commit).unwrap();
        assert!(is_meant_to_run(&harness.orchestrator, &thread).await);
        // It has exited, but what it did is still being recorded.
        let _launch = harness.orchestrator.inner.recordings.reserve(&thread);
        let (_stop, stopping) = watch::channel(false);

        let left = reopen(&harness.orchestrator, thread, PAUSE, &stopping);

        let left = tokio::time::timeout(Duration::from_secs(1), left).await;
        assert!(left.is_ok(), "it waits for the end, to start it again");
    }
}
