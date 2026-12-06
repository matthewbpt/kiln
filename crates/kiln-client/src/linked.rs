//! A thread in a linked environment, read through the environment this client is connected to
//! (`peerLinks.subscribeThread`, `.threadHistoryPage`; T3's `linkedThread.ts`).
//!
//! The client never connects to the linked environment: the one that holds the link reads the
//! thread over it and passes the stream on. The items are the owner's own thread stream (a
//! bounded snapshot, then events), so they are reduced exactly as any thread's are. What differs
//! is the failure: the linked environment may be out of reach, the link gone or the thread
//! deleted, and the user is told which.

use std::sync::Arc;
use std::time::Duration;

use kiln_protocol::ids::ThreadId;
use kiln_protocol::orchestration::{
    ProjectedTurnItem, Subagent, ThreadProjection, ThreadStreamItem, TurnItemVisibility,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::reducer::apply_thread_event;
use crate::session::RpcError;
use crate::shell::{Applied, SyncStatus};

/// How long to wait before asking again for a thread whose environment did not answer
/// (`LINKED_THREAD_RETRY_MS`).
pub const RETRY_AFTER: Duration = Duration::from_secs(15);

/// Why a read failed (`PeerLinkThreadReadError.reason`), or that it failed in some way the peer
/// did not describe (an environment from before this read answers with an unknown method).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReadFailure {
    Disabled,
    UnknownLink,
    Expired,
    Rejected,
    Unreachable,
    ThreadNotFound,
    Incompatible,
    /// Not a `PeerLinkThreadReadError`: the connected environment itself failed the call.
    Other,
}

/// Why the stream stopped, in the server's words.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReadError {
    pub reason: ReadFailure,
    /// What the linked environment is called, when the server said.
    pub label: Option<String>,
    pub message: String,
}

impl ReadError {
    pub fn from_rpc(error: &RpcError) -> Self {
        let RpcError::Fail(value) = error else {
            return ReadError {
                reason: ReadFailure::Other,
                label: None,
                message: match error {
                    RpcError::Die(value) => value
                        .get("message")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                        .unwrap_or_default(),
                    _ => String::new(),
                },
            };
        };
        let text = |key: &str| value.get(key).and_then(Value::as_str).map(str::to_owned);
        let reason = if value.get("_tag").and_then(Value::as_str) == Some("PeerLinkThreadReadError")
        {
            match value.get("reason").and_then(Value::as_str).unwrap_or("") {
                "disabled" => ReadFailure::Disabled,
                "unknown_link" => ReadFailure::UnknownLink,
                "expired" => ReadFailure::Expired,
                "rejected" => ReadFailure::Rejected,
                "unreachable" => ReadFailure::Unreachable,
                "thread_not_found" => ReadFailure::ThreadNotFound,
                "incompatible" => ReadFailure::Incompatible,
                // A reason this build does not know: no better than a failure with no reason.
                _ => ReadFailure::Other,
            }
        } else {
            ReadFailure::Other
        };
        ReadError {
            reason,
            label: text("label"),
            message: text("message").unwrap_or_default(),
        }
    }

    /// Whether the stream is asked for again by itself: the linked environment was only out of
    /// reach. Any other failure ends the stream until the user asks again.
    pub fn retries_by_itself(&self) -> bool {
        self.reason == ReadFailure::Unreachable
    }

    /// Whether reading again can succeed without the user changing something first.
    pub fn retryable(&self) -> bool {
        matches!(self.reason, ReadFailure::Unreachable | ReadFailure::Other)
    }

    /// The failure in the user's words (`linkedThreadFailure`). `via` is the environment that
    /// reads the thread, `label` the linked one, as this client names them; the server's own
    /// label wins once it has answered with one.
    pub fn describe(&self, via: &str, label: &str) -> Failure {
        let label = self.label.as_deref().unwrap_or(label);
        let (title, detail) = match self.reason {
            ReadFailure::Other => (
                format!("Could not read this thread through {via}"),
                if self.message.is_empty() {
                    format!("{via} may need an update before it can read linked threads.")
                } else {
                    self.message.clone()
                },
            ),
            ReadFailure::Disabled => (
                format!("Linked environments is off on {via}"),
                format!(
                    "Turn it on in {via}'s Settings → Labs to read threads on the machines it links to."
                ),
            ),
            ReadFailure::UnknownLink => (
                format!("{via} is no longer linked to {label}"),
                format!(
                    "Link it again in {via}'s Settings → Connections to read its threads from here."
                ),
            ),
            ReadFailure::Expired => (
                format!("The link from {via} to {label} expired"),
                format!("Link it again in {via}'s Settings → Connections with a new pairing code."),
            ),
            ReadFailure::Rejected => (format!("{label} refused the read"), self.message.clone()),
            ReadFailure::ThreadNotFound => (
                format!("This thread is no longer on {label}"),
                "It may have been deleted there.".to_owned(),
            ),
            ReadFailure::Incompatible => (format!("{label} needs an update"), self.message.clone()),
            ReadFailure::Unreachable => (
                format!("{label} is not answering {via}"),
                self.message.clone(),
            ),
        };
        Failure {
            title,
            detail,
            retryable: self.retryable(),
        }
    }
}

/// A failed read as the user is told of it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Failure {
    pub title: String,
    pub detail: String,
    /// Whether reading again can succeed without the user changing something first.
    pub retryable: bool,
}

/// Where the turns before the window stand.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HistoryLoad {
    #[default]
    Idle,
    Loading,
    /// The last page could not be read; asking again tries it again.
    Failed,
}

/// `OrchestrationV2ThreadHistoryPage`: the turns before a bounded snapshot's window.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryPage {
    pub snapshot_sequence: u64,
    pub items: Vec<ProjectedTurnItem>,
    pub next_cursor: Option<String>,
    pub has_more_history: bool,
    /// Records of the page's subagent items, which a bounded snapshot can omit.
    #[serde(default)]
    pub subagents: Vec<Subagent>,
}

/// One linked thread's local projection.
#[derive(Debug, Clone, PartialEq)]
pub struct LinkedThreadState {
    /// The linked environment the thread lives in.
    pub environment_id: String,
    pub thread_id: ThreadId,
    pub status: SyncStatus,
    /// The server sequence the projection reflects.
    pub sequence: u64,
    /// `None` until the first snapshot.
    pub projection: Option<ThreadProjection>,
    /// Where "Load earlier turns" continues; `None` once the whole thread is held.
    pub history_cursor: Option<String>,
    pub history: HistoryLoad,
    /// Why the stream stopped, until the next item clears it.
    pub error: Option<ReadError>,
}

impl LinkedThreadState {
    pub fn new(environment_id: impl Into<String>, thread_id: ThreadId) -> Self {
        LinkedThreadState {
            environment_id: environment_id.into(),
            thread_id,
            status: SyncStatus::Disconnected,
            sequence: 0,
            projection: None,
            history_cursor: None,
            history: HistoryLoad::Idle,
            error: None,
        }
    }

    /// The payload of `peerLinks.subscribeThread`. The relay always starts with a snapshot, so
    /// there is no cursor to resume from.
    pub fn subscribe_input(&self) -> Value {
        json!({"environmentId": self.environment_id, "threadId": self.thread_id})
    }

    pub fn stream_opened(&mut self) {
        self.status = SyncStatus::Synchronizing;
    }

    pub fn stream_closed(&mut self) {
        self.status = SyncStatus::Disconnected;
    }

    pub fn stream_failed(&mut self, error: ReadError) {
        self.error = Some(error);
    }

    pub fn apply(&mut self, item: ThreadStreamItem) -> Applied {
        self.error = None;
        match item {
            ThreadStreamItem::Snapshot(snapshot) => {
                self.sequence = snapshot.snapshot_sequence;
                self.projection = Some(snapshot.projection);
                self.history_cursor = match (
                    snapshot.has_more_history == Some(true),
                    snapshot.history_cursor.flatten(),
                ) {
                    (true, cursor) => cursor,
                    _ => None,
                };
                self.history = HistoryLoad::Idle;
                // The link's stream carries no completion marker: the snapshot is the catch-up.
                self.status = SyncStatus::Live;
            }
            ThreadStreamItem::Synchronized => self.status = SyncStatus::Live,
            ThreadStreamItem::Event { sequence, event } => {
                if sequence <= self.sequence {
                    return Applied::Continue;
                }
                self.sequence = sequence;
                if let Some(projection) = &mut self.projection {
                    apply_thread_event(projection, &event);
                }
            }
        }
        Applied::Continue
    }

    /// The cursor a "load earlier" would read from, unless one is already being read.
    pub fn next_page(&mut self) -> Option<String> {
        if self.history == HistoryLoad::Loading || self.projection.is_none() {
            return None;
        }
        let cursor = self.history_cursor.clone()?;
        self.history = HistoryLoad::Loading;
        Some(cursor)
    }

    /// Takes the page read from `cursor`. A snapshot since the request replaced the thread and
    /// its cursor, so a page for any other cursor is stale.
    pub fn apply_page(&mut self, cursor: &str, page: Result<HistoryPage, ()>) {
        if self.history_cursor.as_deref() != Some(cursor) {
            return;
        }
        let Ok(page) = page else {
            self.history = HistoryLoad::Failed;
            return;
        };
        // A page that points back at itself would loop; it counts as a failed read.
        if page.has_more_history && page.next_cursor.as_deref() == Some(cursor) {
            self.history = HistoryLoad::Failed;
            return;
        }
        if let Some(projection) = &mut self.projection {
            merge_older(projection, page.items, page.subagents);
        }
        self.history_cursor = if page.has_more_history {
            page.next_cursor
        } else {
            None
        };
        self.history = HistoryLoad::Idle;
    }
}

fn row_key(row: &ProjectedTurnItem) -> (String, String) {
    (
        row.source_thread_id.as_str().to_owned(),
        row.source_item_id.as_str().to_owned(),
    )
}

/// Puts the older rows of a history page in front of the rows held, as T3's
/// `mergeOlderHistoryIntoProjection` does: a row already held stays (it may be newer), and the
/// positions run on from the first.
fn merge_older(
    projection: &mut ThreadProjection,
    older: Vec<ProjectedTurnItem>,
    subagents: Vec<Subagent>,
) {
    let held: std::collections::HashSet<_> =
        projection.visible_turn_items.iter().map(row_key).collect();
    let mut seen = std::collections::HashSet::new();
    let mut page: Vec<ProjectedTurnItem> = older
        .into_iter()
        .filter(|row| !held.contains(&row_key(row)) && seen.insert(row_key(row)))
        .collect();
    if !page.is_empty() {
        // The thread's own items also belong in `turn_items`, where events find them.
        let own: Vec<_> = page
            .iter()
            .filter(|row| {
                row.visibility == TurnItemVisibility::Local
                    || row.source_thread_id == projection.thread.id
            })
            .map(|row| row.item.clone())
            .collect();
        Arc::make_mut(&mut projection.turn_items).splice(0..0, own);
        match Arc::try_unwrap(std::mem::take(&mut projection.visible_turn_items)) {
            Ok(rows) => page.extend(rows),
            Err(rows) => page.extend(rows.iter().cloned()),
        }
        for (position, row) in page.iter_mut().enumerate() {
            row.position = position as u64;
        }
        projection.visible_turn_items = Arc::new(page);
    }
    let have: std::collections::HashSet<_> = projection
        .subagents
        .iter()
        .map(|agent| agent.id.clone())
        .collect();
    let added: Vec<_> = subagents
        .into_iter()
        .filter(|agent| !have.contains(&agent.id))
        .collect();
    projection.subagents.splice(0..0, added);
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn fail(value: Value) -> RpcError {
        RpcError::Fail(value)
    }

    #[test]
    fn a_typed_refusal_names_its_reason_and_what_the_user_can_do() {
        let error = ReadError::from_rpc(&fail(json!({
            "_tag": "PeerLinkThreadReadError",
            "reason": "unreachable",
            "label": "Studio",
            "message": "Studio did not answer.",
        })));
        assert_eq!(error.reason, ReadFailure::Unreachable);
        assert!(error.retries_by_itself());
        let failure = error.describe("Laptop", "Mac");
        assert_eq!(failure.title, "Studio is not answering Laptop");
        assert_eq!(failure.detail, "Studio did not answer.");
        assert!(failure.retryable);

        let gone = ReadError::from_rpc(&fail(json!({
            "_tag": "PeerLinkThreadReadError",
            "reason": "thread_not_found",
            "label": null,
            "message": "That thread is no longer on Mac.",
        })));
        assert!(!gone.retries_by_itself() && !gone.retryable());
        assert_eq!(
            gone.describe("Laptop", "Mac").title,
            "This thread is no longer on Mac"
        );
    }

    #[test]
    fn an_untyped_failure_reads_as_an_environment_that_needs_an_update() {
        let error = ReadError::from_rpc(&RpcError::Die(json!("Unknown request tag")));
        assert_eq!(error.reason, ReadFailure::Other);
        assert!(!error.retries_by_itself(), "it ends the stream");
        assert!(error.retryable(), "the user may still ask again");
        let failure = error.describe("Laptop", "Mac");
        assert_eq!(failure.title, "Could not read this thread through Laptop");
        assert_eq!(
            failure.detail,
            "Laptop may need an update before it can read linked threads."
        );
    }

    #[test]
    fn every_reason_has_its_own_title() {
        let title = |reason: &str| {
            ReadError::from_rpc(&fail(json!({
                "_tag": "PeerLinkThreadReadError",
                "reason": reason,
                "label": "Mac",
                "message": "m",
            })))
            .describe("Laptop", "Mac")
            .title
        };
        assert_eq!(title("disabled"), "Linked environments is off on Laptop");
        assert_eq!(title("unknown_link"), "Laptop is no longer linked to Mac");
        assert_eq!(title("expired"), "The link from Laptop to Mac expired");
        assert_eq!(title("rejected"), "Mac refused the read");
        assert_eq!(title("incompatible"), "Mac needs an update");
    }

    /// A real snapshot (25 visible rows), cut to a bounded window of its newest 15 rows: the
    /// stream item, and the page of the 10 older rows a "load earlier" reads.
    fn window() -> (Value, Value, usize) {
        let text = include_str!("../../kiln-protocol/tests/fixtures/thread_snapshots.json");
        let mut snapshot = serde_json::from_str::<Vec<Value>>(text).unwrap().remove(1);
        let rows = snapshot["projection"]["visibleTurnItems"]
            .as_array()
            .unwrap()
            .clone();
        let total = rows.len();
        snapshot["projection"]["visibleTurnItems"] = json!(rows[10..]);
        snapshot["historyCursor"] = json!("cursor-1");
        snapshot["hasMoreHistory"] = json!(true);
        snapshot["latestLocalTurnOrdinal"] = Value::Null;
        let thread_id = snapshot["projection"]["thread"]["id"].clone();
        assert!(thread_id.is_string());
        let page = json!({
            "snapshotSequence": snapshot["snapshotSequence"],
            "items": rows[..10],
            "nextCursor": null,
            "hasMoreHistory": false,
        });
        (snapshot, page, total)
    }

    fn state() -> LinkedThreadState {
        LinkedThreadState::new("env-b", ThreadId::new("thread-1"))
    }

    fn feed(state: &mut LinkedThreadState, value: Value) {
        state.apply(serde_json::from_value(value).unwrap());
    }

    #[test]
    fn the_request_names_the_linked_environment_and_never_resumes() {
        assert_eq!(
            state().subscribe_input(),
            json!({"environmentId": "env-b", "threadId": "thread-1"})
        );
    }

    #[test]
    fn a_bounded_snapshot_keeps_its_cursor_and_loading_earlier_turns_prepends_them() {
        let (snapshot, page, total) = window();
        let mut state = state();
        state.stream_opened();
        feed(&mut state, snapshot);
        feed(&mut state, json!({"kind": "synchronized"}));
        assert_eq!(state.status, SyncStatus::Live);
        assert_eq!(state.history_cursor.as_deref(), Some("cursor-1"));
        assert_eq!(
            state.projection.as_ref().unwrap().visible_turn_items.len(),
            15
        );

        let cursor = state.next_page().expect("a page to read");
        assert_eq!(cursor, "cursor-1");
        assert_eq!(state.history, HistoryLoad::Loading);
        assert_eq!(state.next_page(), None, "one page at a time");

        state.apply_page(&cursor, Ok(serde_json::from_value(page).unwrap()));
        let rows = &state.projection.as_ref().unwrap().visible_turn_items;
        assert_eq!(rows.len(), total);
        assert_eq!(
            rows.iter().map(|r| r.position).collect::<Vec<_>>(),
            (0..total as u64).collect::<Vec<_>>(),
            "positions run on from the first"
        );
        assert_eq!(state.history_cursor, None, "the whole thread is held");
        assert_eq!(state.history, HistoryLoad::Idle);
        assert_eq!(state.next_page(), None);
    }

    #[test]
    fn a_failed_page_can_be_asked_for_again_and_a_stale_page_is_ignored() {
        let (snapshot, page, _) = window();
        let mut state = state();
        feed(&mut state, snapshot.clone());
        let cursor = state.next_page().unwrap();
        state.apply_page(&cursor, Err(()));
        assert_eq!(state.history, HistoryLoad::Failed);
        assert_eq!(
            state.next_page().as_deref(),
            Some("cursor-1"),
            "asked again"
        );

        // A snapshot since the request replaced the thread: the page belongs to an old window.
        let mut moved = snapshot;
        moved["historyCursor"] = json!("cursor-2");
        feed(&mut state, moved);
        state.apply_page("cursor-1", Ok(serde_json::from_value(page).unwrap()));
        assert_eq!(
            state.projection.as_ref().unwrap().visible_turn_items.len(),
            15
        );
        assert_eq!(state.history_cursor.as_deref(), Some("cursor-2"));
    }

    #[test]
    fn a_page_that_points_back_at_itself_is_a_failed_read() {
        let (snapshot, _, _) = window();
        let mut state = state();
        feed(&mut state, snapshot);
        let cursor = state.next_page().unwrap();
        let looping = json!({
            "snapshotSequence": 1, "items": [], "nextCursor": "cursor-1", "hasMoreHistory": true,
        });
        state.apply_page(&cursor, Ok(serde_json::from_value(looping).unwrap()));
        assert_eq!(state.history, HistoryLoad::Failed);
    }

    #[test]
    fn the_next_item_clears_the_failure_and_what_was_read_stays_meanwhile() {
        let (snapshot, _, _) = window();
        let mut state = state();
        feed(&mut state, snapshot.clone());
        state.stream_closed();
        state.stream_failed(ReadError::from_rpc(&fail(json!({
            "_tag": "PeerLinkThreadReadError", "reason": "unreachable",
            "label": "Mac", "message": "Mac did not answer.",
        }))));
        assert!(state.projection.is_some(), "the old read stays up");
        assert!(state.error.is_some());
        feed(&mut state, snapshot);
        assert!(state.error.is_none());
    }
}
