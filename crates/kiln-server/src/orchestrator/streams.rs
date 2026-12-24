//! `orchestration.subscribeShell` and `orchestration.subscribeThread`: a snapshot (or a replay
//! from the client's cursor), an optional `synchronized` marker, then live updates.
//! See `docs/reference/orchestration.md` §4.

use std::collections::{BTreeMap, VecDeque};
use std::time::Duration;

use futures::Stream;
use futures::stream;
use kiln_protocol::ids::{ProjectId, ThreadId};
use kiln_protocol::orchestration::{
    ShellLocation, ShellStreamItem, SubscribeShellInput, SubscribeThreadInput, ThreadSnapshot,
    ThreadStreamItem,
};
use kiln_store::{LoggedEvent, NewEvent, ShellResume, ThreadResume};
use serde_json::json;
use tokio::sync::broadcast;

use super::{DispatchError, EventBatch, Orchestrator};
use crate::rpc::{RpcError, RpcResult};

/// Shell updates are coalesced over this window (`ws.ts` groups 50 ms / 512 events).
const SHELL_WINDOW: Duration = Duration::from_millis(50);
const SHELL_WINDOW_EVENTS: usize = 512;

/// A cursor over the bus that never loses an event: when it lags it reads the log instead.
struct Tail {
    rx: broadcast::Receiver<EventBatch>,
    orchestrator: Orchestrator,
    last: u64,
}

impl Tail {
    fn new(orchestrator: &Orchestrator) -> Self {
        Tail {
            rx: orchestrator.subscribe(),
            orchestrator: orchestrator.clone(),
            last: 0,
        }
    }

    async fn next_batch(&mut self) -> Option<Vec<LoggedEvent>> {
        loop {
            match self.rx.recv().await {
                Ok(batch) => {
                    let fresh: Vec<_> = batch
                        .iter()
                        .filter(|e| e.sequence > self.last)
                        .cloned()
                        .collect();
                    if let Some(last) = fresh.last() {
                        self.last = last.sequence;
                        return Some(fresh);
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    let after = self.last;
                    match self
                        .orchestrator
                        .blocking(move |store| store.read_events_after(after, None, None))
                        .await
                    {
                        Ok(events) => {
                            if let Some(last) = events.last() {
                                self.last = last.sequence;
                                return Some(events);
                            }
                        }
                        // `last` stays put, so the next lag (or the next batch) re-reads the gap.
                        Err(error) => tracing::warn!(%error, "re-reading a lagged stream failed"),
                    }
                }
                Err(broadcast::error::RecvError::Closed) => return None,
            }
        }
    }

    /// The first batch, then whatever else arrives within the window.
    async fn next_window(&mut self) -> Option<Vec<LoggedEvent>> {
        let mut events = self.next_batch().await?;
        let deadline = tokio::time::Instant::now() + SHELL_WINDOW;
        while events.len() < SHELL_WINDOW_EVENTS {
            match tokio::time::timeout_at(deadline, self.next_batch()).await {
                Ok(Some(more)) => events.extend(more),
                _ => break,
            }
        }
        Some(events)
    }
}

fn internal(error: DispatchError) -> RpcError {
    RpcError::defect(error)
}

// ---- shell -------------------------------------------------------------------------------

struct ShellState {
    orchestrator: Orchestrator,
    input: SubscribeShellInput,
    queue: VecDeque<RpcResult<ShellStreamItem>>,
    tail: Tail,
    init: bool,
    done: bool,
}

pub(crate) fn shell_stream(
    orchestrator: Orchestrator,
    input: SubscribeShellInput,
) -> impl Stream<Item = RpcResult<ShellStreamItem>> + Send + 'static {
    let state = ShellState {
        tail: Tail::new(&orchestrator),
        orchestrator,
        input,
        queue: VecDeque::new(),
        init: false,
        done: false,
    };
    stream::unfold(state, |mut state| async move {
        loop {
            if let Some(item) = state.queue.pop_front() {
                if item.is_err() {
                    state.done = true;
                }
                return Some((item, state));
            }
            if state.done {
                return None;
            }
            if !state.init {
                state.init = true;
                if let Err(error) = shell_init(&mut state).await {
                    state.queue.push_back(Err(error));
                }
                continue;
            }
            let events = state.tail.next_window().await?;
            match shell_updates(&state.orchestrator, &events).await {
                Ok(items) => state.queue.extend(items.into_iter().map(Ok)),
                Err(error) => state.queue.push_back(Err(internal(error))),
            }
        }
    })
}

async fn shell_init(state: &mut ShellState) -> Result<(), RpcError> {
    let orchestrator = state.orchestrator.clone();
    let after = state.input.after_sequence;
    let resume = match after {
        Some(after) => orchestrator
            .blocking(move |store| store.shell_resume(after))
            .await
            .map_err(internal)?,
        None => ShellResume::Snapshot,
    };
    match resume {
        ShellResume::Replay(events) => {
            state.tail.last = events
                .last()
                .map(|e| e.sequence)
                .or(after)
                .unwrap_or_default();
            let items = shell_updates(&orchestrator, &events)
                .await
                .map_err(internal)?;
            state.queue.extend(items.into_iter().map(Ok));
        }
        ShellResume::Snapshot => {
            if after.is_some() && state.input.http_snapshot_fallback == Some(true) {
                state.queue.push_back(Ok(ShellStreamItem::SnapshotRequired));
                return Ok(());
            }
            let mut snapshot = orchestrator
                .blocking(|store| store.shell_snapshot())
                .await
                .map_err(internal)?;
            crate::repository_identity::enrich(&mut snapshot.projects).await;
            state.tail.last = snapshot.snapshot_sequence;
            state.queue.push_back(Ok(ShellStreamItem::Snapshot {
                snapshot: Box::new(snapshot),
                resolved_repository_identity_roots: None,
            }));
        }
    }
    if state.input.request_completion_marker == Some(true) {
        state.queue.push_back(Ok(ShellStreamItem::Synchronized));
    }
    Ok(())
}

enum Touched {
    Thread(ThreadId),
    Project(ProjectId),
}

/// One update per touched thread or project, carrying the newest sequence that touched it, in
/// the order of those sequences.
async fn shell_updates(
    orchestrator: &Orchestrator,
    events: &[LoggedEvent],
) -> Result<Vec<ShellStreamItem>, DispatchError> {
    let mut touched: BTreeMap<String, (u64, Touched)> = BTreeMap::new();
    for logged in events {
        match &logged.event {
            NewEvent::Thread(event) => {
                touched.insert(
                    format!("thread:{}", event.thread_id),
                    (logged.sequence, Touched::Thread(event.thread_id.clone())),
                );
            }
            NewEvent::Project(event) => {
                touched.insert(
                    format!("project:{}", event.project_id),
                    (logged.sequence, Touched::Project(event.project_id.clone())),
                );
            }
        }
    }
    let mut ordered: Vec<(u64, Touched)> = touched.into_values().collect();
    ordered.sort_by_key(|(sequence, _)| *sequence);
    let mut items = Vec::new();
    for (sequence, what) in ordered {
        match what {
            Touched::Thread(thread_id) => {
                let id = thread_id.clone();
                let shell = orchestrator
                    .blocking(move |store| store.thread_shell(&id))
                    .await?;
                items.push(match shell {
                    Some(thread) if thread.archived_at.is_none() => {
                        ShellStreamItem::ThreadUpdated {
                            sequence,
                            location: ShellLocation::Active,
                            thread: Box::new(thread),
                        }
                    }
                    _ => ShellStreamItem::ThreadRemoved {
                        sequence,
                        location: ShellLocation::Active,
                        thread_id,
                    },
                });
            }
            Touched::Project(project_id) => {
                let id = project_id.clone();
                let project = orchestrator
                    .blocking(move |store| store.project(&id))
                    .await?;
                items.push(match project {
                    Some(mut project) => {
                        crate::repository_identity::enrich(std::slice::from_mut(&mut project))
                            .await;
                        ShellStreamItem::ProjectUpdated {
                            sequence,
                            project: Box::new(project),
                        }
                    }
                    None => ShellStreamItem::ProjectRemoved {
                        sequence,
                        project_id,
                    },
                });
            }
        }
    }
    Ok(items)
}

// ---- thread ------------------------------------------------------------------------------

struct ThreadState {
    orchestrator: Orchestrator,
    input: SubscribeThreadInput,
    queue: VecDeque<RpcResult<ThreadStreamItem>>,
    tail: Tail,
    init: bool,
    done: bool,
}

pub(crate) fn thread_stream(
    orchestrator: Orchestrator,
    input: SubscribeThreadInput,
) -> impl Stream<Item = RpcResult<ThreadStreamItem>> + Send + 'static {
    let state = ThreadState {
        tail: Tail::new(&orchestrator),
        orchestrator,
        input,
        queue: VecDeque::new(),
        init: false,
        done: false,
    };
    stream::unfold(state, |mut state| async move {
        loop {
            if let Some(item) = state.queue.pop_front() {
                if item.is_err() {
                    state.done = true;
                }
                return Some((item, state));
            }
            if state.done {
                return None;
            }
            if !state.init {
                state.init = true;
                if let Err(error) = thread_init(&mut state).await {
                    state.queue.push_back(Err(error));
                }
                continue;
            }
            let events = state.tail.next_batch().await?;
            let thread_id = &state.input.thread_id;
            for logged in events {
                if let NewEvent::Thread(event) = logged.event
                    && &event.thread_id == thread_id
                {
                    state.queue.push_back(Ok(ThreadStreamItem::Event {
                        sequence: logged.sequence,
                        event: crate::wire::event(event),
                    }));
                }
            }
        }
    })
}

fn not_found(thread_id: &ThreadId) -> RpcError {
    RpcError::Fail(json!({
        "_tag": "OrchestrationV2GetThreadProjectionError",
        "threadId": thread_id,
        "message": format!("Thread {thread_id} was not found."),
    }))
}

async fn thread_init(state: &mut ThreadState) -> Result<(), RpcError> {
    let orchestrator = state.orchestrator.clone();
    let thread_id = state.input.thread_id.clone();
    let after = state.input.after_sequence;
    let resume = match after {
        Some(after) => {
            let id = thread_id.clone();
            orchestrator
                .blocking(move |store| store.thread_resume(&id, after))
                .await
                .map_err(internal)?
        }
        None => ThreadResume::Snapshot,
    };
    match resume {
        ThreadResume::Replay(events) => {
            state.tail.last = events
                .last()
                .map(|e| e.sequence)
                .or(after)
                .unwrap_or_default();
            state.queue.extend(events.into_iter().map(|stored| {
                Ok(ThreadStreamItem::Event {
                    sequence: stored.sequence,
                    event: crate::wire::event(stored.event),
                })
            }));
        }
        ThreadResume::Snapshot => {
            let id = thread_id.clone();
            let (head, projection) = orchestrator
                .blocking(move |store| store.thread_snapshot(&id))
                .await
                .map_err(internal)?;
            let projection = projection.ok_or_else(|| not_found(&thread_id))?;
            state.tail.last = head;
            state
                .queue
                .push_back(Ok(ThreadStreamItem::Snapshot(Box::new(ThreadSnapshot {
                    snapshot_sequence: head,
                    projection: crate::wire::projection(projection),
                    history_cursor: None,
                    has_more_history: None,
                    latest_local_turn_ordinal: None,
                    turn_items_omit_local_visible: None,
                    id_table: None,
                }))));
        }
    }
    if state.input.request_completion_marker == Some(true) {
        state.queue.push_back(Ok(ThreadStreamItem::Synchronized));
    }
    Ok(())
}
