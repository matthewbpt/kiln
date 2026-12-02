//! Read-only questions about a projection that commands, provider inputs and the shell share.

use kiln_protocol::orchestration::{
    ChatAttachment, ConversationMessage, ProviderTurn, ProviderTurnStatus, Run, RunStatus,
    ThreadProjection, TurnItemBody,
};

/// A run that still owns the thread's provider turn (`isActiveRun`).
pub(crate) fn is_active(run: &Run) -> bool {
    matches!(
        run.status,
        RunStatus::Preparing | RunStatus::Starting | RunStatus::Running | RunStatus::Waiting
    )
}

pub(crate) fn latest_started_run(projection: &ThreadProjection) -> Option<&Run> {
    projection
        .runs
        .iter()
        .filter(|run| run.status != RunStatus::Queued)
        .max_by_key(|run| run.ordinal)
}

/// Held queues can execute out of ordinal order; unfinished runs count as latest
/// (`runRanAfter`).
fn ran_after(run: &Run, other: &Run) -> bool {
    let end = |run: &Run| {
        run.completed_at
            .map(|at| at.as_datetime().timestamp_millis())
    };
    // `None` is "still running", later than any end.
    let key = |run: &Run| (end(run).unwrap_or(i64::MAX), run.ordinal);
    key(run) > key(other)
}

/// The latest run that ran (`latestExecutedRun`): not queued, not cancelled before it started.
pub(crate) fn latest_executed_run(runs: &[Run]) -> Option<&Run> {
    runs.iter()
        .filter(|run| {
            run.status != RunStatus::Queued
                && !(run.status == RunStatus::Cancelled && run.started_at.is_none())
        })
        .fold(None, |latest: Option<&Run>, run| match latest {
            Some(latest) if !ran_after(run, latest) => Some(latest),
            _ => Some(run),
        })
}

/// The thread's latest run is `completed` but its turn-end checkpoint capture is still to
/// come. The pure core cannot see the outbox, so it infers the capture from the root node's
/// checkpoint scope: capture always lands a checkpoint (an `error` one on failure) and stamps
/// `run.checkpointId`.
pub(crate) fn awaits_checkpoint_capture(projection: &ThreadProjection, run: &Run) -> bool {
    run.status == RunStatus::Completed
        && run.checkpoint_id.is_none()
        && run
            .root_node_id
            .as_ref()
            .and_then(|id| projection.nodes.iter().find(|node| &node.id == id))
            .is_some_and(|node| node.checkpoint_scope_id.is_some())
}

/// The run commands must line up behind: the latest active run, or the latest run while its
/// capture is pending. Upstream decides as if such a run were still `waiting`
/// (`holdRunAwaitingCapture`).
pub(crate) fn blocking_run(projection: &ThreadProjection) -> Option<&Run> {
    projection
        .runs
        .iter()
        .filter(|run| is_active(run))
        .max_by_key(|run| run.ordinal)
        .or_else(|| {
            latest_started_run(projection).filter(|run| awaits_checkpoint_capture(projection, run))
        })
}

pub(crate) fn queue_position(run: &Run) -> u64 {
    run.queue_position.flatten().unwrap_or(run.ordinal)
}

/// Queued runs in the order they will start (`queuedRunsInDeliveryOrder`, without the
/// delegated-completion interleaving, which is deferred).
pub(crate) fn queued_in_delivery_order(projection: &ThreadProjection) -> Vec<&Run> {
    let mut queued: Vec<&Run> = projection
        .runs
        .iter()
        .filter(|run| run.status == RunStatus::Queued)
        .collect();
    queued.sort_by_key(|run| (queue_position(run), run.ordinal));
    queued
}

pub(crate) fn next_queued_run(projection: &ThreadProjection) -> Option<&Run> {
    queued_in_delivery_order(projection)
        .into_iter()
        .find(|run| run.queue_held != Some(true))
}

pub(crate) fn next_run_ordinal(projection: &ThreadProjection) -> u64 {
    projection
        .runs
        .iter()
        .map(|run| run.ordinal)
        .max()
        .unwrap_or(0)
        + 1
}

/// Turn item ordinals are `runOrdinal * 1_000_000 + n`, one counter per run.
pub(crate) fn next_turn_item_ordinal(projection: &ThreadProjection, run: &Run) -> u64 {
    projection
        .turn_items
        .iter()
        .filter_map(|item| item.known())
        .filter(|item| item.run_id.as_ref() == Some(&run.id))
        .map(|item| item.ordinal + 1)
        .max()
        .unwrap_or(run.ordinal * 1_000_000 + 1)
}

/// A Stop request reached this run (`stopReachedRun`).
pub(crate) fn stop_reached(projection: &ThreadProjection, run: &Run) -> bool {
    projection
        .turn_items
        .iter()
        .filter_map(|i| i.known())
        .any(|item| {
            item.run_id.as_ref() == Some(&run.id)
                && matches!(item.body, TurnItemBody::RunInterruptRequest(_))
        })
}

/// The provider turn of the run's active attempt that is running now.
pub(crate) fn running_turn<'a>(
    projection: &'a ThreadProjection,
    run: &Run,
) -> Option<&'a ProviderTurn> {
    projection.provider_turns.iter().find(|turn| {
        turn.run_attempt_id.is_some()
            && turn.run_attempt_id == run.active_attempt_id
            && turn.status == ProviderTurnStatus::Running
    })
}

/// A message that only invokes a slash command such as `/context all`, not a path like
/// `/src/a.ts` (`isSlashCommand`).
pub(crate) fn is_slash_command(text: &str, attachments: &[ChatAttachment]) -> bool {
    if !attachments.is_empty() {
        return false;
    }
    let text = text.trim();
    let Some(rest) = text.strip_prefix('/') else {
        return false;
    };
    let name_len = rest
        .find(|c: char| !(c.is_alphanumeric() || c == '_' || c == ':' || c == '-'))
        .unwrap_or(rest.len());
    name_len > 0
        && rest[name_len..]
            .chars()
            .next()
            .is_none_or(char::is_whitespace)
}

/// `/compact` and `/logout` run natively and take no steering (`isNativeMaintenanceCommand`).
pub(crate) fn is_native_maintenance(message: &ConversationMessage) -> bool {
    message.attachments.is_empty()
        && ["/compact", "/logout"].contains(&message.text.trim().to_lowercase().as_str())
}

/// The wire spelling of a run status, for messages.
pub(crate) fn status_name(status: RunStatus) -> String {
    serde_json::to_value(status)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_default()
}
