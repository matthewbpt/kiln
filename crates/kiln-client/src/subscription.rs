//! Keeps a local projection fed from one server stream across reconnects: waits for a ready
//! session, opens the stream (resuming from the projection's cursor), applies items, and starts
//! over when the session or stream ends.

use std::time::Duration;

use serde::de::DeserializeOwned;
use serde_json::Value;
use std::sync::Arc;
use tokio::sync::{Notify, watch};
use tokio::task::JoinHandle;

use crate::access::AccessState;
use crate::linked::{LinkedThreadState, ReadError};
use crate::observable::Observable;
use crate::scheduled::ScheduledTasksState;
use crate::session::{ItemType, RpcError, RpcSession, decode_stream_item};
use crate::shell::{Applied, ShellState};
use crate::thread::ThreadState;
use kiln_protocol::auth::AuthAccessStreamEvent;
use kiln_protocol::orchestration::{ShellStreamItem, ThreadStreamItem};

/// A projection fed by one stream method.
pub(crate) trait Projection: Send + Sync + 'static {
    type Item: DeserializeOwned + 'static;
    const TAG: &'static str;
    const ITEM_TYPE: ItemType = ItemType::Value;
    /// The payload that (re)opens the stream, resuming from the cursor when there is one.
    fn request(&self) -> Value;
    fn stream_opened(&mut self);
    fn stream_closed(&mut self, error: Option<String>);
    fn forget_cursor(&mut self);
    fn apply(&mut self, item: Self::Item) -> Applied;
    /// The server failed the stream with `error` (not: the connection dropped).
    fn stream_failed(&mut self, _error: &RpcError) {}
    /// How long to wait before asking again after the stream ended on a healthy session, given
    /// the usual backoff; `None` waits until someone asks.
    fn retry_after(&self, backoff: Duration) -> Option<Duration> {
        Some(backoff)
    }
}

impl Projection for ShellState {
    type Item = ShellStreamItem;
    const TAG: &'static str = "orchestration.subscribeShell";
    const ITEM_TYPE: ItemType = ItemType::Shell;

    fn request(&self) -> Value {
        serde_json::to_value(self.subscribe_input()).expect("input serializes")
    }
    fn stream_opened(&mut self) {
        ShellState::stream_opened(self);
    }
    fn stream_closed(&mut self, error: Option<String>) {
        ShellState::stream_closed(self, error);
    }
    fn forget_cursor(&mut self) {
        ShellState::forget_cursor(self);
    }
    fn apply(&mut self, item: ShellStreamItem) -> Applied {
        ShellState::apply(self, item)
    }
}

impl Projection for ThreadState {
    type Item = ThreadStreamItem;
    const TAG: &'static str = "orchestration.subscribeThread";
    const ITEM_TYPE: ItemType = ItemType::Thread;

    fn request(&self) -> Value {
        serde_json::to_value(self.subscribe_input()).expect("input serializes")
    }
    fn stream_opened(&mut self) {
        ThreadState::stream_opened(self);
    }
    fn stream_closed(&mut self, error: Option<String>) {
        ThreadState::stream_closed(self, error);
    }
    fn forget_cursor(&mut self) {
        ThreadState::forget_cursor(self);
    }
    fn apply(&mut self, item: ThreadStreamItem) -> Applied {
        ThreadState::apply(self, item)
    }
}

impl Projection for LinkedThreadState {
    type Item = ThreadStreamItem;
    const TAG: &'static str = "peerLinks.subscribeThread";
    const ITEM_TYPE: ItemType = ItemType::Thread;

    fn request(&self) -> Value {
        self.subscribe_input()
    }
    fn stream_opened(&mut self) {
        LinkedThreadState::stream_opened(self);
    }
    fn stream_closed(&mut self, _error: Option<String>) {
        LinkedThreadState::stream_closed(self);
    }
    // The relay always starts with a snapshot: there is no cursor.
    fn forget_cursor(&mut self) {}
    fn apply(&mut self, item: ThreadStreamItem) -> Applied {
        LinkedThreadState::apply(self, item)
    }
    fn stream_failed(&mut self, error: &RpcError) {
        LinkedThreadState::stream_failed(self, ReadError::from_rpc(error));
    }
    /// An environment that was only out of reach is asked again after a wait; any other failure
    /// ends the stream until the user asks.
    fn retry_after(&self, _backoff: Duration) -> Option<Duration> {
        match &self.error {
            Some(error) if !error.retries_by_itself() => None,
            _ => Some(crate::linked::RETRY_AFTER),
        }
    }
}

impl Projection for AccessState {
    type Item = AuthAccessStreamEvent;
    const TAG: &'static str = "subscribeAuthAccess";

    fn request(&self) -> Value {
        serde_json::json!({})
    }
    fn stream_opened(&mut self) {
        AccessState::stream_opened(self);
    }
    fn stream_closed(&mut self, error: Option<String>) {
        AccessState::stream_closed(self, error);
    }
    // The stream always starts with a snapshot: there is no cursor.
    fn forget_cursor(&mut self) {}
    fn apply(&mut self, item: AuthAccessStreamEvent) -> Applied {
        AccessState::apply(self, item)
    }
}

impl Projection for ScheduledTasksState {
    type Item = kiln_protocol::scheduled_task::ListResult;
    const TAG: &'static str = "scheduledTasks.subscribe";

    fn request(&self) -> Value {
        serde_json::json!({})
    }
    fn stream_opened(&mut self) {
        ScheduledTasksState::stream_opened(self);
    }
    fn stream_closed(&mut self, error: Option<String>) {
        ScheduledTasksState::stream_closed(self, error);
    }
    // Every item is the whole list: there is no cursor.
    fn forget_cursor(&mut self) {}
    fn apply(&mut self, item: Self::Item) -> Applied {
        ScheduledTasksState::apply(self, item)
    }
}

const RETRY_START: Duration = Duration::from_secs(1);
const RETRY_MAX: Duration = Duration::from_secs(30);

/// Spawns the feeding task. Aborting the handle drops the stream, which interrupts it.
pub(crate) fn spawn<P: Projection>(
    state: Observable<P>,
    sessions: watch::Receiver<Option<RpcSession>>,
) -> JoinHandle<()> {
    spawn_with(state, sessions, None)
}

/// [`spawn`], where `retry` cuts a wait short and restarts a stream that gave up.
pub(crate) fn spawn_with<P: Projection>(
    state: Observable<P>,
    mut sessions: watch::Receiver<Option<RpcSession>>,
    retry_now: Option<Arc<Notify>>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut retry = RETRY_START;
        loop {
            // Wait for a live session (a closed one may linger until the supervisor replaces it).
            let session = match sessions
                .wait_for(|s| s.as_ref().is_some_and(|s| !s.is_closed()))
                .await
            {
                Ok(session) => session.clone().expect("checked by the predicate"),
                Err(_) => return,
            };

            let mut stream = {
                let request = state.update(|s| {
                    s.stream_opened();
                    (true, s.request())
                });
                session.typed_stream(P::TAG, request, P::ITEM_TYPE)
            };
            let mut failure = None;
            // A dropped connection leaves the cursor valid; a stream we could not decode or the
            // server refused may have left us out of step.
            let mut invalidate_cursor = false;
            let mut restart_from_scratch = false;
            while let Some(item) = stream.next_item().await {
                let applied = match item {
                    Ok(value) => decode_stream_item::<P::Item>(value).map_err(|error| {
                        invalidate_cursor = true;
                        format!("undecodable {} item: {error}", P::TAG)
                    }),
                    Err(error) => {
                        invalidate_cursor = !matches!(error, RpcError::Disconnected(_));
                        if !matches!(error, RpcError::Disconnected(_)) {
                            state.update(|s| {
                                s.stream_failed(&error);
                                (true, ())
                            });
                        }
                        Err(error.to_string())
                    }
                };
                match applied {
                    Ok(item) => {
                        retry = RETRY_START;
                        let outcome = state.update(|s| (true, s.apply(item)));
                        if outcome == Applied::ResubscribeFromScratch {
                            restart_from_scratch = true;
                            break;
                        }
                    }
                    Err(error) => {
                        failure = Some(error);
                        break;
                    }
                }
            }
            drop(stream);

            state.update(|s| {
                s.stream_closed(failure.clone());
                if invalidate_cursor || restart_from_scratch {
                    s.forget_cursor();
                }
                (true, ())
            });
            if let Some(error) = &failure {
                tracing::warn!(tag = P::TAG, %error, "stream ended");
            }
            if session.is_closed() {
                // Reconnect: the loop head waits for the supervisor's next session.
                continue;
            }
            // The server ended or refused the stream (or cannot resume it) on a healthy session:
            // retry slowly, so a server that always answers `snapshot-required` cannot spin us.
            let wait = state.read().retry_after(retry);
            match (wait, &retry_now) {
                (Some(wait), Some(now)) => {
                    let _ = tokio::time::timeout(wait, now.notified()).await;
                }
                (Some(wait), None) => tokio::time::sleep(wait).await,
                (None, Some(now)) => now.notified().await,
                (None, None) => return,
            }
            retry = (retry * 2).min(RETRY_MAX);
        }
    })
}
