//! One thread's local projection, kept current from `orchestration.subscribeThread`.

use kiln_protocol::ids::ThreadId;
use kiln_protocol::orchestration::{SubscribeThreadInput, ThreadProjection, ThreadStreamItem};

use crate::reducer::apply_thread_event;
use crate::shell::{Applied, SyncStatus};

#[derive(Debug, Clone, PartialEq)]
pub struct ThreadState {
    pub thread_id: ThreadId,
    pub status: SyncStatus,
    /// Server sequence the projection reflects; the resume cursor.
    pub cursor: Option<u64>,
    /// `None` until the first snapshot.
    pub projection: Option<ThreadProjection>,
    pub error: Option<String>,
}

impl ThreadState {
    pub fn new(thread_id: ThreadId) -> Self {
        ThreadState {
            thread_id,
            status: SyncStatus::Disconnected,
            cursor: None,
            projection: None,
            error: None,
        }
    }

    pub fn subscribe_input(&self) -> SubscribeThreadInput {
        SubscribeThreadInput {
            thread_id: self.thread_id.clone(),
            after_sequence: self.cursor,
            request_completion_marker: Some(true),
            accept_bounded_snapshot: None,
            accept_deferred_work: None,
            accept_compact_turn_items: None,
            accept_deduped_bodies: None,
            accept_compact_ids: None,
        }
    }

    pub fn stream_opened(&mut self) {
        self.status = SyncStatus::Synchronizing;
        self.error = None;
    }

    pub fn stream_closed(&mut self, error: Option<String>) {
        self.status = SyncStatus::Disconnected;
        if error.is_some() {
            self.error = error;
        }
    }

    pub fn forget_cursor(&mut self) {
        self.cursor = None;
    }

    pub fn apply(&mut self, item: ThreadStreamItem) -> Applied {
        match item {
            ThreadStreamItem::Snapshot(snapshot) => {
                self.cursor = Some(snapshot.snapshot_sequence);
                self.projection = Some(snapshot.projection);
            }
            ThreadStreamItem::Synchronized => self.status = SyncStatus::Live,
            ThreadStreamItem::Event { sequence, event } => {
                if self.cursor.is_some_and(|cursor| sequence <= cursor) {
                    return Applied::Continue;
                }
                self.cursor = Some(sequence);
                // An event before any snapshot has nothing to apply to; the cursor still moves,
                // which cannot happen on a well-formed stream (snapshot or resume comes first).
                if let Some(projection) = &mut self.projection {
                    apply_thread_event(projection, &event);
                }
            }
        }
        Applied::Continue
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    fn items() -> Vec<ThreadStreamItem> {
        let text = include_str!("../../../docs/reference/fixtures/ws/mobile-session.json");
        let frames: Vec<Value> = serde_json::from_str::<Vec<Value>>(text)
            .unwrap()
            .into_iter()
            .map(|entry| entry["frame"].clone())
            .collect();
        [&frames[14], &frames[16]]
            .into_iter()
            .flat_map(|frame| frame["values"].as_array().unwrap().clone())
            .map(|value| serde_json::from_value(value).unwrap())
            .collect()
    }

    #[test]
    fn replays_the_real_trace_to_a_live_projection_with_the_approval() {
        let mut state = ThreadState::new(ThreadId::new("thread-v2"));
        state.stream_opened();
        for item in items() {
            state.apply(item);
        }
        assert_eq!(state.status, SyncStatus::Live);
        assert_eq!(state.cursor, Some(6));
        assert_eq!(state.projection.as_ref().unwrap().runtime_requests.len(), 1);
    }

    #[test]
    fn duplicate_events_are_dropped_and_resume_uses_the_cursor() {
        let mut state = ThreadState::new(ThreadId::new("thread-v2"));
        for item in items() {
            state.apply(item);
        }
        let event = items().pop().unwrap();
        let before = state.clone();
        state.apply(event);
        assert_eq!(state, before);
        state.stream_closed(Some("gone".into()));
        let input = state.subscribe_input();
        assert_eq!(input.after_sequence, Some(6));
        assert_eq!(input.request_completion_marker, Some(true));
        // This client never opts into compact wire forms it cannot expand.
        assert_eq!(input.accept_compact_ids, None);
        assert!(
            state.projection.is_some(),
            "stale data stays while disconnected"
        );
    }
}
