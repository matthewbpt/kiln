//! Read-only questions about a projection that commands, provider inputs and the shell share.

use kiln_protocol::ids::{ProviderSessionId, ProviderThreadId, ProviderTurnId, RunId};
use kiln_protocol::orchestration::{
    ChatAttachment, ConversationMessage, CreationSource, ModelSelection, ProviderTurn,
    ProviderTurnStatus, Run, RunStatus, ThreadProjection, TurnItemBody,
};

use crate::Rejection;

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
pub fn blocking_run(projection: &ThreadProjection) -> Option<&Run> {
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

/// The message the run was started for.
pub fn run_message<'a>(
    projection: &'a ThreadProjection,
    run: &Run,
) -> Option<&'a ConversationMessage> {
    projection
        .messages
        .iter()
        .find(|message| message.id == run.user_message_id)
}

/// A delivery the server queued by itself, which the user may not edit, move or steer. Wider
/// than [`is_automatic_completion`], as upstream keeps the two apart.
pub(crate) fn is_automatic_delivery(message: &ConversationMessage) -> bool {
    message.delegated_completion.is_some() || message.notification.is_some()
}

/// A delegated task's result waking its parent (`isAutomaticCompletionRun`).
pub(crate) fn is_automatic_completion(projection: &ThreadProjection, run: &Run) -> bool {
    run_message(projection, run).is_some_and(|message| message.delegated_completion.is_some())
}

/// Queued runs in the order they will start (`queuedRunsInDeliveryOrder`). Completions and
/// messages each keep their queue order and interleave by request time, a completion first on a
/// tie, so neither kind holds the other back.
pub fn queued_in_delivery_order(projection: &ThreadProjection) -> Vec<&Run> {
    let mut queued: Vec<&Run> = projection
        .runs
        .iter()
        .filter(|run| run.status == RunStatus::Queued)
        .collect();
    queued.sort_by_key(|run| (queue_position(run), run.ordinal));
    let (completions, messages): (Vec<&Run>, Vec<&Run>) = queued
        .into_iter()
        .partition(|run| is_automatic_completion(projection, run));
    let mut completions = completions.into_iter().peekable();
    let mut messages = messages.into_iter().peekable();
    std::iter::from_fn(|| match (completions.peek(), messages.peek()) {
        (Some(completion), Some(message))
            if completion.requested_at.as_datetime() <= message.requested_at.as_datetime() =>
        {
            completions.next()
        }
        (_, Some(_)) => messages.next(),
        _ => completions.next(),
    })
    .collect()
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

/// The model the provider reported running for `run`: that of the latest provider turn of its
/// active attempt (`runExecutedModel`). `None` when it said none; never the one asked for.
pub fn executed_model<'a>(projection: &'a ThreadProjection, run: &Run) -> Option<&'a str> {
    let attempt = run.active_attempt_id.as_ref()?;
    projection
        .provider_turns
        .iter()
        .filter(|turn| turn.run_attempt_id.as_ref() == Some(attempt))
        .max_by_key(|turn| turn.ordinal)?
        .model
        .as_deref()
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
    wire_name(status)
}

/// The wire spelling of a unit enum value.
pub(crate) fn wire_name(value: impl serde::Serialize) -> String {
    serde_json::to_value(value)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_default()
}

/// A message that continues whatever conversation the thread is in when it starts: one that named
/// no model, a delegated task's result, a watch's wake (`followsCurrentConversation`).
pub(crate) fn follows_current_conversation(message: &ConversationMessage) -> bool {
    message.follows_thread_selection == Some(true)
        || message.delegated_completion.is_some()
        || (!is_provider_wake(message)
            && message
                .notification
                .as_ref()
                .is_some_and(|notification| notification.source["kind"] == "monitor"))
}

/// A turn the provider began by itself. It lives in the session that reported it.
pub fn is_provider_wake(message: &ConversationMessage) -> bool {
    message.creation_source == CreationSource::Provider && message.notification.is_some()
}

/// What a queued run starts on (`queuedRunModelSelection`).
pub(crate) fn queued_selection<'a>(
    projection: &'a ThreadProjection,
    run: &'a Run,
) -> &'a ModelSelection {
    if run_message(projection, run).is_some_and(follows_current_conversation) {
        &projection.thread.model_selection
    } else {
        &run.model_selection
    }
}

/// The selection the thread will be on once every queued run has started
/// (`queueTailModelSelection`).
pub(crate) fn queue_tail_selection(projection: &ThreadProjection) -> &ModelSelection {
    queued_in_delivery_order(projection)
        .into_iter()
        .rev()
        .find(|run| !run_message(projection, run).is_some_and(follows_current_conversation))
        .map_or(&projection.thread.model_selection, |run| {
            &run.model_selection
        })
}

/// A run and the provider turn a steer would go into.
pub(crate) struct SteerTarget {
    pub run: Run,
    pub provider_session_id: ProviderSessionId,
    pub provider_thread_id: ProviderThreadId,
    pub provider_turn_id: ProviderTurnId,
}

/// What stands in the way of steering `run_id`, short of the provider's own capabilities
/// (`dispatchSteerIntoRun`).
pub(crate) fn steer_target(
    projection: &ThreadProjection,
    run_id: &RunId,
) -> Result<SteerTarget, Rejection> {
    let run = projection
        .runs
        .iter()
        .find(|run| &run.id == run_id)
        .ok_or_else(|| Rejection::Invalid(format!("Target run {run_id} was not found.")))?;
    if let Some(message) = run_message(projection, run).filter(|m| is_native_maintenance(m)) {
        let wait = if message.text.trim().eq_ignore_ascii_case("/compact") {
            "context compaction"
        } else {
            "sign-out"
        };
        return Err(Rejection::Invalid(format!(
            "Wait for {wait} to finish before steering the thread."
        )));
    }
    if run.root_node_id.is_none() {
        return Err(Rejection::Invalid(format!(
            "Target run {} has no root node.",
            run.id
        )));
    }
    if run.status != RunStatus::Running {
        return Err(Rejection::CannotSteer {
            run: run.id.clone(),
            status: status_name(run.status),
        });
    }
    if stop_reached(projection, run) {
        return Err(Rejection::Invalid(format!(
            "Target run {} is stopping and cannot be steered.",
            run.id
        )));
    }
    let provider_thread = run
        .provider_thread_id
        .as_ref()
        .and_then(|id| projection.provider_threads.iter().find(|pt| &pt.id == id));
    let Some((provider_thread_id, provider_session_id)) =
        provider_thread.and_then(|pt| Some((pt.id.clone(), pt.provider_session_id.clone()?)))
    else {
        return Err(Rejection::Invalid(format!(
            "Provider thread {} has no active provider session for steering.",
            run.provider_thread_id.as_ref().map_or("", |id| id.as_str())
        )));
    };
    let turn = running_turn(projection, run).ok_or_else(|| {
        Rejection::Invalid(format!(
            "No running provider turn found for active run {}.",
            run.id
        ))
    })?;
    Ok(SteerTarget {
        run: run.clone(),
        provider_session_id,
        provider_thread_id,
        provider_turn_id: turn.id.clone(),
    })
}

/// What `queued-message.promote-to-steer` does when it is not refused.
pub(crate) enum PromoteRoute {
    /// The message can't join a turn, so it runs next; `interrupt` names a compaction to skip.
    MoveFirst {
        interrupt: Option<RunId>,
    },
    Steer(Box<SteerTarget>),
}

/// Every check of a promote that reads only the projection, in upstream's order.
pub(crate) fn promote_route(
    projection: &ThreadProjection,
    queued_run_id: &RunId,
    target_run_id: &RunId,
) -> Result<PromoteRoute, Rejection> {
    let thread = &projection.thread;
    if thread.archived_at.is_some() || thread.deleted_at.is_some() {
        return Err(Rejection::ThreadNotActive(thread.id.clone()));
    }
    let queued = projection
        .runs
        .iter()
        .find(|run| &run.id == queued_run_id && run.status == RunStatus::Queued)
        .ok_or_else(|| Rejection::Invalid(format!("Queued run {queued_run_id} is not queued.")))?;
    let has_node = queued
        .root_node_id
        .as_ref()
        .is_some_and(|id| projection.nodes.iter().any(|node| &node.id == id));
    let has_attempt = queued
        .active_attempt_id
        .as_ref()
        .is_some_and(|id| projection.attempts.iter().any(|a| &a.id == id));
    let Some(message) = run_message(projection, queued).filter(|_| has_node && has_attempt) else {
        return Err(Rejection::Invalid(format!(
            "Queued run {} is missing message or execution state.",
            queued.id
        )));
    };
    if is_automatic_delivery(message) {
        return Err(Rejection::Invalid(
            "Automatic completion deliveries cannot be promoted to Steer.".into(),
        ));
    }
    let target = projection.runs.iter().find(|run| &run.id == target_run_id);
    let unstopped = target.filter(|run| !stop_reached(projection, run));
    let compacting = target
        .and_then(|run| run_message(projection, run))
        .is_some_and(|m| {
            m.attachments.is_empty() && m.text.trim().eq_ignore_ascii_case("/compact")
        });
    if compacting {
        let interrupt = unstopped
            .filter(|run| {
                matches!(
                    run.status,
                    RunStatus::Preparing | RunStatus::Starting | RunStatus::Running
                )
            })
            .map(|run| run.id.clone());
        return Ok(PromoteRoute::MoveFirst { interrupt });
    }
    if queued.fresh_context == Some(true) {
        return Err(Rejection::Invalid(
            "A message that starts a fresh session can't steer the current turn.".into(),
        ));
    }
    if queued.output_schema.is_some() {
        return Err(Rejection::Invalid(
            "A message that asks for a result can't steer the current turn.".into(),
        ));
    }
    if is_slash_command(&message.text, &message.attachments) {
        return Ok(PromoteRoute::MoveFirst { interrupt: None });
    }
    let not_ready = unstopped.is_some_and(|run| match run.status {
        RunStatus::Preparing | RunStatus::Starting => true,
        RunStatus::Running => running_turn(projection, run).is_none(),
        _ => false,
    });
    if not_ready {
        return Err(Rejection::Invalid(
            "The current turn is not running yet. Try again once it is.".into(),
        ));
    }
    let target = steer_target(projection, target_run_id)?;
    if queued_selection(projection, queued).instance_id != target.run.provider_instance_id {
        return Err(Rejection::Invalid(
            "A message for another provider can't join this turn. It runs when the turn ends."
                .into(),
        ));
    }
    Ok(PromoteRoute::Steer(Box::new(target)))
}

/// Whether promoting this queued run would steer it into the target, given a provider that
/// can steer. The server asks before it checks the target turn's modes.
pub fn promote_steers(
    projection: &ThreadProjection,
    queued_run_id: &RunId,
    target_run_id: &RunId,
) -> bool {
    matches!(
        promote_route(projection, queued_run_id, target_run_id),
        Ok(PromoteRoute::Steer(_))
    )
}
