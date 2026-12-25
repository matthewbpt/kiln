//! The permission requests and questions that can be answered from elsewhere: those whose hook the
//! CLI still waits on. Its own prompt shows all the while, and the first answer counts.
//!
//! [`wait`] keeps one hook. The request is shown as answerable for exactly as long as it is in
//! [`Held`]: when the time runs out, that is recorded before the hook is let go, so no answer is
//! accepted that the CLI would not get. An answer in the terminal shows in the hooks or the title,
//! and then [`Held::keep`] lets the hook go.
//!
//! What a subagent asks is different: Claude shows its prompt only once the hook is over. So that
//! hook is let go as well when someone types in the terminal, who then finds the prompt there.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use kiln_protocol::orchestration::RuntimeRequestStatus;
use kiln_providers::events::{PrivateDetails, RuntimeRequest};
use kiln_providers::provider::RuntimeRequestResponse;
use tokio::sync::{Notify, oneshot, watch};

use super::recording::Launch;
use crate::orchestrator::Orchestrator;

/// How long a request can be answered from elsewhere, by default. The longest Claude Code itself
/// gives a hook that sets no limit of its own.
pub(crate) const ANSWER_HOLD: Duration = Duration::from_secs(600);
/// How long an accepted answer has to reach the hook that is about to be let go. Less than the CLI
/// waits on after [`ANSWER_HOLD`].
const ON_ITS_WAY: Duration = Duration::from_secs(8);

/// One launch's hooks that wait for an answer, by request.
#[derive(Default)]
pub(super) struct Held {
    waiting: Mutex<HashMap<String, Waiting>>,
    /// Someone typed in the terminal.
    pub(super) typed: Notify,
}

struct Waiting {
    answer: oneshot::Sender<RuntimeRequestResponse>,
    /// What the provider told the server alone about it.
    private: Option<PrivateDetails>,
}

/// A request just raised, whose hook is to be kept.
pub(super) struct Asked {
    request_id: String,
    answer: oneshot::Receiver<RuntimeRequestResponse>,
}

impl Held {
    fn waiting(&self) -> MutexGuard<'_, HashMap<String, Waiting>> {
        self.waiting.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(super) fn hold(&self, request: &RuntimeRequest) -> Asked {
        let (send, answer) = oneshot::channel();
        let waiting = Waiting {
            answer: send,
            private: request.private.clone(),
        };
        self.waiting().insert(request.id.clone(), waiting);
        Asked {
            request_id: request.id.clone(),
            answer,
        }
    }

    pub(super) fn has(&self, request_id: &str) -> bool {
        self.waiting().contains_key(request_id)
    }

    pub(super) fn private_details(&self, request_id: &str) -> Option<PrivateDetails> {
        self.waiting().get(request_id)?.private.clone()
    }

    /// Passes the answer to the CLI. `false`: it no longer waits for one.
    pub(super) fn answer(&self, response: RuntimeRequestResponse) -> bool {
        let waiting = self.waiting().remove(&response.request_id);
        waiting.is_some_and(|waiting| waiting.answer.send(response).is_ok())
    }

    /// Lets the other hooks go: the CLI has moved on from them.
    pub(super) fn keep(&self, waits: impl Fn(&str) -> bool) {
        self.waiting().retain(|id, _| waits(id));
    }

    fn let_go(&self, request_id: &str) {
        self.waiting().remove(request_id);
    }
}

/// Ends with the request answerable in the terminal alone, unless [`Self::over`] is set. It is
/// also dropped when the CLI hangs up, as it does after Esc at its prompt.
struct Kept {
    launch: Arc<Launch>,
    request_id: String,
    over: bool,
}

impl Drop for Kept {
    fn drop(&mut self) {
        self.launch.held().let_go(&self.request_id);
        if !self.over {
            self.launch.unanswerable(self.request_id.clone());
        }
    }
}

/// Keeps the hook until its request is answered. `None`: the CLI's own prompt is left to it.
pub(super) async fn wait(
    orchestrator: &Orchestrator,
    launch: Arc<Launch>,
    asked: Asked,
    of_subagent: bool,
    hold: Duration,
    mut stopping: watch::Receiver<bool>,
) -> Option<RuntimeRequestResponse> {
    let Asked {
        request_id,
        mut answer,
    } = asked;
    let at_terminal = launch.clone();
    let mut kept = Kept {
        launch,
        request_id,
        over: false,
    };
    let response = tokio::select! {
        biased;
        answer = &mut answer => answer.ok(),
        // The CLI ends with the server, or keeps its prompt if it does not.
        () = async { let _ = stopping.wait_for(|stop| *stop).await; } => None,
        () = async {
            tokio::select! {
                () = tokio::time::sleep(hold) => {}
                () = at_terminal.held().typed.notified(), if of_subagent => {}
            }
        } => {
            let recorded = kept.launch.unanswerable(kept.request_id.clone());
            tokio::select! {
                biased;
                answer = &mut answer => answer.ok(),
                _ = recorded => {
                    if accepted(orchestrator, &kept).await {
                        tokio::time::timeout(ON_ITS_WAY, answer).await.ok()?.ok()
                    } else {
                        None
                    }
                }
            }
        }
    };
    kept.over = true;
    response
}

/// Whether someone's answer was accepted before the hook was to be let go.
async fn accepted(orchestrator: &Orchestrator, kept: &Kept) -> bool {
    let projection = orchestrator.projection(kept.launch.thread_id()).await;
    projection.ok().flatten().is_some_and(|projection| {
        projection.runtime_requests.iter().any(|request| {
            request.id.as_str() == kept.request_id
                && request.status == RuntimeRequestStatus::Resolved
                && (request.decision.is_some() || request.answers.is_some())
        })
    })
}
