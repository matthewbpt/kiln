//! Recording a CLI that attaches to its provider's server ([`ProviderInstance::attach_cli`]).
//! There are no hooks to hear from and nothing to read: the provider reports the same
//! [`Step`]s from the conversation itself, and the [`Recorder`] carries them out as it does a
//! hook's. An answer or a stop from elsewhere goes to the conversation too, where the CLI sees
//! it.
//!
//! A turn is held back until its start is recorded, so its baseline is the folder as the prompt
//! found it: the checkpoint that ended the run before, or for the thread's first one a new
//! checkpoint (`effects::capture_baseline`). A turn that began without the CLI asking can't be
//! held, and its first changes may be missing if it is the thread's first.
//!
//! [`ProviderInstance::attach_cli`]: kiln_providers::provider::ProviderInstance::attach_cli

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use kiln_protocol::ids::ThreadId;
use kiln_protocol::orchestration::AppThread;
use kiln_providers::cli::{AttachCli, AttachedCli, CliControl, Reported, Step};
use kiln_providers::events::{PrivateDetails, ProviderEvent, RuntimeRequestStatus};
use kiln_providers::provider::RuntimeRequestResponse;
use kiln_providers::transport::LaunchSpec;
use kiln_store::SessionClaim;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::Instant;

use super::notices;
use super::recording::{Recorder, Steps, Work};
use crate::orchestrator::Orchestrator;
use crate::providers::ProviderInstanceSpec;

/// How often a stop is asked for until the provider takes it. It can't before the turn began.
const ASK_AGAIN: Duration = Duration::from_millis(250);

/// A CLI that runs, for what happens to its thread elsewhere.
pub(super) struct Attached {
    control: Arc<dyn CliControl>,
    work: mpsc::UnboundedSender<Work>,
    stop_limit: Duration,
    /// The requests that wait for an answer, with what the provider told the server alone.
    requests: Mutex<HashMap<String, Option<PrivateDetails>>>,
    /// The turn that runs.
    turn: watch::Sender<Option<String>>,
    /// The turns being stopped.
    stopping: Mutex<HashSet<String>>,
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

impl Attached {
    pub(super) fn waits_for(&self, request_id: &str) -> bool {
        locked(&self.requests).contains_key(request_id)
    }

    pub(super) fn private_details(&self, request_id: &str) -> Option<PrivateDetails> {
        locked(&self.requests).get(request_id)?.clone()
    }

    /// See [`CliControl::claim_answer`].
    pub(super) fn claim(&self, request_id: &str) -> bool {
        self.control.claim_answer(request_id)
    }

    pub(super) fn release(&self, request_id: &str) {
        self.control.release_answer(request_id);
    }

    pub(super) fn answer(self: Arc<Self>, response: RuntimeRequestResponse) {
        let request_id = response.request_id.clone();
        locked(&self.requests).remove(&request_id);
        tokio::spawn(async move {
            if let Err(error) = self.control.respond(response).await {
                tracing::info!(%error, "a request was over before its answer came");
                let _ = self.work.send(Work::AnswerLost { request_id });
            }
        });
    }

    /// Has the turn stopped. It ends when the provider says so; if it doesn't, the user is told.
    pub(super) fn stop(self: Arc<Self>, turn: String) {
        // Asking again while it is being stopped changes nothing.
        if !locked(&self.stopping).insert(turn.clone()) {
            return;
        }
        tokio::spawn(async move {
            let mut running = self.turn.subscribe();
            let over = running.wait_for(|running| running.as_ref() != Some(&turn));
            let asked = async {
                while let Err(error) = self.control.interrupt_turn(&turn).await {
                    tracing::debug!(%error, "a turn could not be stopped yet");
                    tokio::time::sleep(ASK_AGAIN).await;
                }
                std::future::pending::<()>().await
            };
            tokio::select! {
                _ = over => {}
                () = asked => {}
                () = tokio::time::sleep(self.stop_limit) => {
                    let _ = self.work.send(Work::NotStopped {
                        provider_turn_id: turn.clone(),
                        limit: self.stop_limit,
                    });
                }
            }
            locked(&self.stopping).remove(&turn);
        });
    }

    /// Keeps up with what is about to be recorded, before it shows anywhere.
    fn observe(&self, step: &Step) {
        match step {
            Step::StartTurn {
                provider_turn_id, ..
            } => {
                self.turn.send_replace(Some(provider_turn_id.clone()));
            }
            Step::RequestOver { request_id, .. } => {
                locked(&self.requests).remove(request_id);
            }
            Step::Event(event) => {
                if let ProviderEvent::TurnTerminal(end) = &**event {
                    self.turn.send_if_modified(|turn| {
                        let over = turn.as_ref() == Some(&end.provider_turn_id);
                        if over {
                            *turn = None;
                        }
                        over
                    });
                }
                if let Some(request) = event.request() {
                    let mut requests = locked(&self.requests);
                    if request.status == RuntimeRequestStatus::Pending {
                        requests.insert(request.id.clone(), request.private.clone());
                    } else {
                        requests.remove(&request.id);
                    }
                }
            }
            _ => {}
        }
    }
}

/// One launch being recorded.
pub(super) struct Recording {
    orchestrator: Orchestrator,
    thread_id: ThreadId,
    attached: Arc<Attached>,
    /// Kiln lets go of the conversation, so the reports end as they should.
    closing: Arc<AtomicBool>,
    pump: JoinHandle<()>,
    recorder: JoinHandle<()>,
}

/// Opens the conversation of a launch, and records what happens in it from now on.
pub(super) async fn begin(
    orchestrator: &Orchestrator,
    thread: &AppThread,
    provider: &ProviderInstanceSpec,
    cwd: PathBuf,
    input: AttachCli,
) -> Result<(Recording, LaunchSpec), String> {
    let hold = input.hold;
    let AttachedCli {
        launch,
        native_thread_id,
        steps,
        control,
    } = provider
        .instance
        .attach_cli(input)
        .await
        .map_err(|error| error.to_string())?;
    // Now, as nothing says so later: the provider named it.
    let thread_id = thread.id.clone();
    let stored = orchestrator
        .blocking(move |store| store.claim_terminal_session(&thread_id, &native_thread_id))
        .await;
    let refused = match stored {
        Ok(SessionClaim::Claimed | SessionClaim::Kept) => None,
        Ok(SessionClaim::Refused(owner)) => {
            Some(format!("its conversation belongs to the thread {owner}"))
        }
        Err(error) => Some(error.to_string()),
    };
    if let Some(why) = refused {
        control.close().await;
        return Err(why);
    }
    let recordings = &orchestrator.inner.recordings;
    let (work, queue) = mpsc::unbounded_channel();
    let attached = Arc::new(Attached {
        control,
        work,
        stop_limit: recordings.waits().stop,
        requests: Mutex::default(),
        turn: watch::Sender::new(None),
        stopping: Mutex::default(),
    });
    recordings.attached(&thread.id, Some(attached.clone()));
    let recorder = Recorder::new(
        orchestrator,
        thread,
        &provider.driver,
        provider.instance.clone(),
        cwd,
    );
    let closing = Arc::new(AtomicBool::new(false));
    let pump = pump(
        orchestrator.clone(),
        thread.id.clone(),
        attached.clone(),
        steps,
        hold,
        closing.clone(),
    );
    let recording = Recording {
        orchestrator: orchestrator.clone(),
        thread_id: thread.id.clone(),
        attached,
        closing,
        pump: tokio::spawn(pump),
        recorder: tokio::spawn(recorder.run(queue)),
    };
    Ok((recording, launch))
}

async fn pump(
    orchestrator: Orchestrator,
    thread_id: ThreadId,
    attached: Arc<Attached>,
    mut steps: mpsc::UnboundedReceiver<Reported>,
    hold: Duration,
    closing: Arc<AtomicBool>,
) {
    while let Some(Reported { step, recorded }) = steps.recv().await {
        attached.observe(&step);
        let _ = attached.work.send(Work::Steps(Steps {
            steps: vec![step],
            until: Instant::now() + hold,
            done: recorded,
        }));
    }
    if closing.load(Ordering::Relaxed) || orchestrator.inner.recordings.stopping() {
        return;
    }
    // The CLI would wait for the server for ever.
    let _ = attached
        .work
        .send(Work::Notice(notices::SERVER_GONE.into()));
    orchestrator.inner.terminals.stop_agent(thread_id.as_str());
}

impl Recording {
    /// The CLI is gone: ends what it left open, and returns once that is stored. `stopping`: so
    /// is Kiln.
    pub(super) async fn finish(self, stopping: bool) {
        self.closing.store(true, Ordering::Relaxed);
        let open = self.attached.turn.borrow().clone();
        // While the turn is still known.
        if stopping && let Some(provider_turn_id) = open {
            let _ = self.attached.work.send(Work::CutShort { provider_turn_id });
        }
        self.attached.control.close().await;
        let _ = self.pump.await;
        let recordings = &self.orchestrator.inner.recordings;
        recordings.attached(&self.thread_id, None);
        let _ = self.attached.work.send(Work::Over);
        let _ = self.recorder.await;
    }
}

#[cfg(test)]
mod tests {
    use async_trait::async_trait;
    use kiln_providers::error::{ProviderError, Result};

    use super::*;

    /// A CLI whose turn is over before the answer gets there.
    struct Over;

    #[async_trait]
    impl CliControl for Over {
        async fn interrupt_turn(&self, _: &str) -> Result<()> {
            Ok(())
        }
        fn claim_answer(&self, _: &str) -> bool {
            true
        }
        fn release_answer(&self, _: &str) {}
        async fn respond(&self, response: RuntimeRequestResponse) -> Result<()> {
            Err(ProviderError::UnknownRuntimeRequest(response.request_id))
        }
        async fn close(&self) {}
    }

    #[tokio::test]
    async fn an_answer_the_provider_refuses_is_reported_as_lost() {
        let (work, mut queue) = mpsc::unbounded_channel();
        let attached = Arc::new(Attached {
            control: Arc::new(Over),
            work,
            stop_limit: Duration::ZERO,
            requests: Mutex::default(),
            turn: watch::Sender::new(None),
            stopping: Mutex::default(),
        });
        attached.answer(RuntimeRequestResponse {
            request_id: "rr-1".into(),
            decision: None,
            answers: None,
            feedback: None,
        });
        let lost = tokio::time::timeout(Duration::from_secs(20), queue.recv()).await;
        assert!(matches!(
            lost,
            Ok(Some(Work::AnswerLost { request_id })) if request_id == "rr-1"
        ));
    }
}
