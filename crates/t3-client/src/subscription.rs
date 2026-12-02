//! Keeps a local projection fed from one server stream across reconnects: waits for a ready
//! session, opens the stream (resuming from the projection's cursor), applies items, and starts
//! over when the session or stream ends.

use std::time::Duration;

use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::access::AccessState;
use crate::observable::Observable;
use crate::scheduled::ScheduledTasksState;
use crate::session::{RpcError, RpcSession};
use crate::shell::{Applied, ShellState};
use crate::thread::ThreadState;
use t3_protocol::auth::AuthAccessStreamEvent;
use t3_protocol::orchestration::{ShellStreamItem, ThreadStreamItem};

/// A projection fed by one stream method.
pub(crate) trait Projection: Send + Sync + 'static {
    type Item: DeserializeOwned;
    const TAG: &'static str;
    /// The payload that (re)opens the stream, resuming from the cursor when there is one.
    fn request(&self) -> Value;
    fn stream_opened(&mut self);
    fn stream_closed(&mut self, error: Option<String>);
    fn forget_cursor(&mut self);
    fn apply(&mut self, item: Self::Item) -> Applied;
}

impl Projection for ShellState {
    type Item = ShellStreamItem;
    const TAG: &'static str = "orchestration.subscribeShell";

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
    type Item = t3_protocol::scheduled_task::ListResult;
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
    mut sessions: watch::Receiver<Option<RpcSession>>,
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
                session.stream(P::TAG, request)
            };
            let mut failure = None;
            // A dropped connection leaves the cursor valid; a stream we could not decode or the
            // server refused may have left us out of step.
            let mut invalidate_cursor = false;
            let mut restart_from_scratch = false;
            while let Some(item) = stream.next().await {
                let applied = match item {
                    Ok(value) => serde_json::from_value::<P::Item>(value).map_err(|error| {
                        invalidate_cursor = true;
                        format!("undecodable {} item: {error}", P::TAG)
                    }),
                    Err(error) => {
                        invalidate_cursor = !matches!(error, RpcError::Disconnected(_));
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
            tokio::time::sleep(retry).await;
            retry = (retry * 2).min(RETRY_MAX);
        }
    })
}
