//! Access requests (Kiln-only), kept current from `kiln.accessRequests.subscribe`: whether this
//! environment takes them, the ones waiting for its user, and the ones it sent. A server without
//! the stream (T3) is never asked again.

use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;
use tokio::task::JoinHandle;

use crate::observable::Observable;
use crate::session::RpcError;
use crate::shell::Applied;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct AccessRequestsState {
    /// `{enabled, incoming, outgoing}`; `None` until the first snapshot.
    pub snapshot: Option<Value>,
    /// The server has no such stream.
    pub unsupported: bool,
}

impl crate::subscription::Projection for AccessRequestsState {
    type Item = Value;
    const TAG: &'static str = "kiln.accessRequests.subscribe";

    fn request(&self) -> Value {
        serde_json::json!({})
    }
    fn stream_opened(&mut self) {}
    fn stream_closed(&mut self, _error: Option<String>) {}
    fn forget_cursor(&mut self) {}
    fn apply(&mut self, item: Value) -> Applied {
        self.snapshot = Some(item);
        Applied::Continue
    }
    fn stream_failed(&mut self, _error: &RpcError) {
        self.unsupported = true;
    }
    fn retry_after(&self, backoff: Duration) -> Option<Duration> {
        (!self.unsupported).then_some(backoff)
    }
}

pub(crate) struct AccessRequestsInner {
    pub state: Observable<AccessRequestsState>,
    pub task: JoinHandle<()>,
}

impl Drop for AccessRequestsInner {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// A live subscription; the stream ends when the last clone is dropped.
#[derive(Clone)]
pub struct AccessRequestsSubscription {
    pub(crate) inner: Arc<AccessRequestsInner>,
}

impl AccessRequestsSubscription {
    pub fn state(&self) -> &Observable<AccessRequestsState> {
        &self.inner.state
    }
}
