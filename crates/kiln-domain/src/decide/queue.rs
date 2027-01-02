//! The queue: runs created `queued` start one at a time, in delivery order, once nothing is
//! active (`startNextQueuedRunOnce`, `dispatchQueuedRun*`).

use kiln_protocol::ids::{CommandId, RunId};
use kiln_protocol::orchestration::{
    Command, ConversationMessage, EventBody, InputIntent, ModelSelection, NodeStatus,
    ProviderThread, Run, RunAttemptStatus, RunStatus, ThreadProjection, TurnItem, TurnItemBody,
};

use crate::Rejection;
use crate::build::{placeholder_provider_thread, user_turn_item};
use crate::ctx::{Ctx, Meta};
use crate::effect::Effect;
use crate::handoff::{context_boundary, latest_source_run};
use crate::query::{
    PromoteRoute, blocking_run, follows_current_conversation, is_automatic_completion,
    is_automatic_delivery, next_queued_run, next_run_ordinal, next_turn_item_ordinal,
    promote_route, queued_in_delivery_order, queued_selection, run_message,
};

use super::{switch, transfer};

/// Starts the head of the queue if the thread is free. Called whenever something that could
/// have been in the way ends or is released.
pub(crate) fn start_next_queued(ctx: &mut Ctx) {
    let thread = &ctx.projection.thread;
    if thread.archived_at.is_some() || thread.deleted_at.is_some() {
        return;
    }
    if blocking_run(&ctx.projection).is_some() {
        return;
    }
    let Some(run) = next_queued_run(&ctx.projection).cloned() else {
        return;
    };
    // A limited provider would fail and consume every waiting message.
    let instance = queued_selection(&ctx.projection, &run).instance_id.clone();
    if crate::shell::usage_limit_holds_queue(&ctx.projection, &instance, Some(ctx.now)) {
        return;
    }
    start_queued_run(ctx, run);
}

/// `queue.resume` and `queued-run.start` while the provider is limited: the user continues the
/// thread first (T3: "Continue the limited thread before resuming its queue."). Nor may they end
/// the background work of a provider the next message leaves.
fn check_can_start(ctx: &Ctx, next: Option<&Run>) -> Result<(), Rejection> {
    let instance = next.map_or_else(
        || ctx.projection.thread.provider_instance_id.clone(),
        |run| queued_selection(&ctx.projection, run).instance_id.clone(),
    );
    if crate::shell::usage_limit_holds_queue(&ctx.projection, &instance, None) {
        return Err(Rejection::Invalid(
            "Continue the limited thread before resuming its queue.".into(),
        ));
    }
    if next.is_some() {
        switch::check_available(ctx, &instance)?;
        switch::check_background_work(ctx, &instance)?;
    }
    Ok(())
}

/// Holds every queued run: a failure or a stop leaves waiting work for a person to release.
pub(crate) fn hold_queue(ctx: &mut Ctx) {
    let held: Vec<Run> = ctx
        .projection
        .runs
        .iter()
        .filter(|run| run.status == RunStatus::Queued && run.queue_held != Some(true))
        .cloned()
        .collect();
    for mut run in held {
        run.queue_held = Some(true);
        ctx.update_run(run);
    }
}

fn release_queue(ctx: &mut Ctx) {
    let queued: Vec<Run> = ctx
        .projection
        .runs
        .iter()
        .filter(|run| run.status == RunStatus::Queued)
        .cloned()
        .collect();
    for mut run in queued {
        run.queue_held = Some(false);
        ctx.update_run(run);
    }
}

/// Starts `queued` on what it, or by then the thread, picked. Moving to another provider hands
/// the conversation over as an immediate message does.
fn start_queued_run(ctx: &mut Ctx, queued: Run) {
    let now = ctx.now;
    let Some(message) = run_message(&ctx.projection, &queued).cloned() else {
        return;
    };
    let Some(stored) = queued
        .provider_thread_id
        .as_ref()
        .and_then(|id| {
            ctx.projection
                .provider_threads
                .iter()
                .find(|pt| &pt.id == id)
        })
        .cloned()
    else {
        return;
    };

    let model_selection = queued_selection(&ctx.projection, &queued).clone();
    let instance = model_selection.instance_id.clone();
    // Nobody waits on a queued start to refuse it.
    if switch::check_available(ctx, &instance).is_err()
        || switch::check_background_work(ctx, &instance).is_err()
    {
        return hold_queue(ctx);
    }
    // Queued runs move past newer runs that started while they waited, to keep transcript and
    // checkpoint order.
    let started_ahead = ctx.projection.runs.iter().any(|run| {
        run.status != RunStatus::Queued
            && run.ordinal > queued.ordinal
            && has_user_item(&ctx.projection, run)
    });
    let ordinal = if started_ahead {
        next_run_ordinal(&ctx.projection)
    } else {
        queued.ordinal
    };

    let fresh = queued.fresh_context == Some(true);
    let boundary = if fresh {
        ordinal
    } else {
        context_boundary(&ctx.projection)
    };
    let provider_thread =
        provider_thread_for(ctx, &queued, &message, &stored, &model_selection, boundary);
    let mut bound_thread = ProviderThread {
        provider_session_id: provider_thread
            .provider_session_id
            .clone()
            .or_else(|| Some(ctx.caps.session_of(&instance).clone())),
        first_run_ordinal: provider_thread.first_run_ordinal.or(Some(ordinal)),
        last_run_ordinal: Some(ordinal),
        updated_at: now,
        ..provider_thread
    };
    let switching = !fresh
        && latest_source_run(&ctx.projection)
            .is_some_and(|run| run.provider_instance_id != instance);
    let handoff = if switching {
        match switch::prepare_handoff(
            ctx,
            &queued.id,
            &bound_thread,
            &model_selection,
            boundary,
            message.created_by,
            false,
        ) {
            Ok(handoff) => handoff,
            Err(_) => return hold_queue(ctx),
        }
    } else {
        None
    };
    bound_thread
        .handoff_ids
        .extend(handoff.iter().map(|handoff| handoff.id().clone()));

    let mut starting = queued.clone();
    starting.ordinal = ordinal;
    starting.status = RunStatus::Starting;
    starting.queue_position = Some(None);
    starting.queue_held = None;
    starting.provider_instance_id = instance.clone();
    starting.model_selection = model_selection.clone();
    starting.provider_thread_id = Some(bound_thread.id.clone());
    starting.context_handoff_id = handoff.as_ref().map(|handoff| handoff.id().clone());

    let command_id = ctx
        .command_id()
        .cloned()
        .unwrap_or_else(|| CommandId::new(format!("command:system:start-queued:{}", starting.id)));
    switch::follow_run(ctx, &model_selection);
    // A fork whose first run never reached its provider hands its context to the next one.
    transfer::claim(ctx, &starting.id, &instance, fresh);
    if let Some(handoff) = &handoff {
        handoff.emit(ctx, &starting);
        handoff.emit_item(ctx, &starting);
    }
    switch::detach_others(ctx, &instance, &command_id);
    let item_ordinal = next_turn_item_ordinal(&ctx.projection, &starting);
    let item = user_turn_item(
        &message,
        &ctx.projection.subagents,
        &starting,
        Some(bound_thread.id.clone()),
        InputIntent::QueuedTurn,
        item_ordinal,
        now,
    );
    let meta = Meta::run(&starting);
    if stored.id != bound_thread.id || queued.provider_instance_id != instance {
        rebind(ctx, &queued, &bound_thread, &meta);
    }
    ctx.emit(
        Meta {
            provider_instance_id: Some(instance),
            driver: Some(bound_thread.driver.clone()),
            ..Meta::default()
        },
        EventBody::ProviderThreadUpdated(Box::new(bound_thread)),
    );
    ctx.emit(meta.clone(), EventBody::TurnItemUpdated(item));
    ctx.emit(meta, EventBody::RunUpdated(Box::new(starting.clone())));

    ctx.enqueue_as(
        Some(command_id.clone()),
        super::message::provider_turn_start_id(&command_id, &starting.id),
        Effect::ProviderTurnStart {
            run_id: starting.id,
        },
    );
}

/// The conversation a queued run continues: the one it was queued on, unless the message
/// follows the thread or the run has moved to another provider since.
fn provider_thread_for(
    ctx: &Ctx,
    queued: &Run,
    message: &ConversationMessage,
    stored: &ProviderThread,
    selection: &ModelSelection,
    boundary: u64,
) -> ProviderThread {
    let instance = &selection.instance_id;
    let run = &queued.id;
    let seat = |seat: String| placeholder_provider_thread(ctx, &seat, false, None, selection);
    let same_instance = &stored.provider_instance_id == instance;
    if queued.fresh_context == Some(true) {
        // The reserved seat belongs to the instance the run was queued on.
        return if same_instance && switch::is_reserved(stored) {
            stored.clone()
        } else {
            seat(format!("{run}:fresh"))
        };
    }
    if same_instance
        && !follows_current_conversation(message)
        && !switch::predates_boundary(stored, boundary)
    {
        return stored.clone();
    }
    switch::active_provider_thread(&ctx.projection)
        .filter(|active| {
            &active.provider_instance_id == instance && !switch::predates_boundary(active, boundary)
        })
        .cloned()
        .or_else(|| switch::conversation_on(&ctx.projection, instance))
        .unwrap_or_else(|| {
            seat(if same_instance {
                run.to_string()
            } else {
                format!("{run}:{instance}")
            })
        })
}

/// Points what was made for the run when it was queued at the provider it starts on.
fn rebind(ctx: &mut Ctx, queued: &Run, provider_thread: &ProviderThread, meta: &Meta) {
    let node = queued
        .root_node_id
        .as_ref()
        .and_then(|id| ctx.projection.nodes.iter().find(|node| &node.id == id))
        .cloned();
    if let Some(mut node) = node {
        node.provider_thread_id = Some(provider_thread.id.clone());
        ctx.emit(meta.clone(), EventBody::NodeUpdated(node));
    }
    let attempt = queued
        .active_attempt_id
        .as_ref()
        .and_then(|id| ctx.projection.attempts.iter().find(|a| &a.id == id))
        .cloned();
    if let Some(mut attempt) = attempt {
        attempt.provider_instance_id = provider_thread.provider_instance_id.clone();
        attempt.provider_thread_id = provider_thread.id.clone();
        ctx.emit(meta.clone(), EventBody::RunAttemptUpdated(attempt));
    }
}

fn has_user_item(projection: &ThreadProjection, run: &Run) -> bool {
    projection
        .turn_items
        .iter()
        .filter_map(TurnItem::known)
        .any(|item| {
            item.run_id.as_ref() == Some(&run.id)
                && matches!(
                    item.body,
                    TurnItemBody::UserMessage(_) | TurnItemBody::Notification(_)
                )
        })
}

fn require_active_thread(ctx: &Ctx) -> Result<(), Rejection> {
    let thread = &ctx.projection.thread;
    if thread.archived_at.is_some() || thread.deleted_at.is_some() {
        return Err(Rejection::ThreadNotActive(thread.id.clone()));
    }
    Ok(())
}

fn queued_run(ctx: &Ctx, run_id: &RunId) -> Result<Run, Rejection> {
    ctx.projection
        .runs
        .iter()
        .find(|run| &run.id == run_id && run.status == RunStatus::Queued)
        .cloned()
        .ok_or_else(|| Rejection::RunNotQueued(run_id.clone()))
}

/// A queued run that never ran ends `cancelled`, with its attempt and root node
/// (`queuedRunCancellationEvents`).
pub(super) fn cancel_queued_run(ctx: &mut Ctx, run: Run) {
    let now = ctx.now;
    let meta = Meta::run(&run);
    let attempt = run
        .active_attempt_id
        .as_ref()
        .and_then(|id| ctx.projection.attempts.iter().find(|a| &a.id == id))
        .cloned();
    let node = run
        .root_node_id
        .as_ref()
        .and_then(|id| ctx.projection.nodes.iter().find(|n| &n.id == id))
        .cloned();
    let mut cancelled = run;
    cancelled.status = RunStatus::Cancelled;
    cancelled.queue_position = Some(None);
    cancelled.completed_at = Some(now);
    ctx.emit(meta.clone(), EventBody::RunUpdated(Box::new(cancelled)));
    if let (Some(mut attempt), Some(_)) = (attempt, &node) {
        attempt.status = RunAttemptStatus::Cancelled;
        attempt.completed_at = Some(now);
        ctx.emit(meta.clone(), EventBody::RunAttemptUpdated(attempt));
    }
    if let Some(mut node) = node {
        node.status = NodeStatus::Cancelled;
        node.completed_at = Some(now);
        ctx.emit(meta, EventBody::NodeUpdated(node));
    }
}

pub(crate) fn cancel(ctx: &mut Ctx, run_id: &RunId) -> Result<(), Rejection> {
    let run = queued_run(ctx, run_id)?;
    cancel_queued_run(ctx, run);
    Ok(())
}

pub(crate) fn cancel_all_queued(ctx: &mut Ctx) {
    let queued: Vec<Run> = queued_in_delivery_order(&ctx.projection)
        .into_iter()
        .cloned()
        .collect();
    for run in queued {
        cancel_queued_run(ctx, run);
    }
}

/// `queued-run.start`: send one queued message now, while the thread is stopped.
pub(super) fn start(ctx: &mut Ctx, run_id: &RunId) -> Result<(), Rejection> {
    require_active_thread(ctx)?;
    let selected = ctx
        .projection
        .runs
        .iter()
        .find(|run| &run.id == run_id && run.status == RunStatus::Queued)
        .cloned();
    let automatic = selected
        .as_ref()
        .is_none_or(|run| run_message(&ctx.projection, run).is_none_or(is_automatic_delivery));
    if automatic || blocking_run(&ctx.projection).is_some() {
        return Err(Rejection::Invalid(
            "A queued user message can only be sent now while the thread is stopped.".into(),
        ));
    }
    check_can_start(ctx, selected.as_ref())?;
    release_queue(ctx);
    let selected = queued_run(ctx, run_id)?;
    start_queued_run(ctx, selected);
    Ok(())
}

/// `queue.resume`: release every hold and start the head of the queue.
pub(super) fn resume(ctx: &mut Ctx) -> Result<(), Rejection> {
    require_active_thread(ctx)?;
    let any_queued = ctx
        .projection
        .runs
        .iter()
        .any(|run| run.status == RunStatus::Queued);
    let next = queued_in_delivery_order(&ctx.projection)
        .first()
        .map(|run| (*run).clone());
    check_can_start(ctx, next.as_ref())?;
    if any_queued {
        release_queue(ctx);
    } else {
        // The command still needs an event to commit and to reply with a sequence.
        let now = ctx.now;
        ctx.mutate_thread(
            kiln_protocol::orchestration::ThreadChange::MetadataUpdated,
            |thread| thread.updated_at = now,
        );
    }
    start_next_queued(ctx);
    Ok(())
}

pub(super) fn edit(ctx: &mut Ctx, command: &Command) -> Result<(), Rejection> {
    let Command::QueuedRunEdit {
        run_id,
        text,
        attachments,
        context,
        model_selection,
        ..
    } = command
    else {
        unreachable!("edit is called for queued-run.edit");
    };
    if text.trim().is_empty() {
        return Err(Rejection::Invalid(format!(
            "Queued run {run_id} cannot be edited to an empty message."
        )));
    }
    let run = queued_run(ctx, run_id)?;
    if run_message(&ctx.projection, &run).is_some_and(is_automatic_delivery) {
        return Err(Rejection::Invalid(
            "Automatic completion deliveries cannot be edited.".into(),
        ));
    }
    let now = ctx.now;
    let meta = Meta::run(&run);
    if let Some(mut message) = ctx
        .projection
        .messages
        .iter()
        .find(|message| message.id == run.user_message_id)
        .cloned()
    {
        message.text = text.clone();
        if let Some(attachments) = attachments {
            message.attachments = attachments.clone();
        }
        if let Some(context) = context {
            message.context = Some(context.clone());
        }
        message.updated_at = now;
        ctx.emit(meta.clone(), EventBody::MessageUpdated(Box::new(message)));
    }
    if let Some(selection) = model_selection {
        let mut edited = run;
        edited.provider_instance_id = selection.instance_id.clone();
        edited.model_selection = selection.clone();
        ctx.emit(meta, EventBody::RunUpdated(Box::new(edited)));
    }
    Ok(())
}

/// Gives `run` the queue position, if that is a change.
fn move_to(ctx: &mut Ctx, mut run: Run, position: u64) {
    if run.queue_position != Some(Some(position)) {
        run.queue_position = Some(Some(position));
        ctx.update_run(run);
    }
}

/// `queued-run.reorder`: move a queued message ahead of `before`, or to the end. Automatic
/// completions keep the front positions.
pub(super) fn reorder(
    ctx: &mut Ctx,
    run_id: &RunId,
    before: Option<&RunId>,
) -> Result<(), Rejection> {
    let projection = &ctx.projection;
    let queued = queued_in_delivery_order(projection);
    let moving = *queued
        .iter()
        .find(|run| &run.id == run_id)
        .ok_or_else(|| Rejection::RunNotQueued(run_id.clone()))?;
    if run_message(projection, moving).is_some_and(is_automatic_delivery) {
        return Err(Rejection::Invalid(
            "Automatic completion deliveries cannot be reordered.".into(),
        ));
    }
    let (mut order, mut rest): (Vec<&Run>, Vec<&Run>) = queued
        .iter()
        .copied()
        .partition(|run| is_automatic_completion(projection, run));
    if before.is_some_and(|before| order.iter().any(|run| &run.id == before)) {
        return Err(Rejection::Invalid(
            "Queued messages cannot be reordered ahead of automatic completion delivery.".into(),
        ));
    }
    rest.retain(|run| &run.id != run_id);
    let index = match before {
        None => rest.len(),
        Some(before) => rest
            .iter()
            .position(|run| &run.id == before)
            .ok_or_else(|| Rejection::Invalid(format!("Queue target {before} is not queued.")))?,
    };
    rest.insert(index, moving);
    order.append(&mut rest);
    let order: Vec<Run> = order.into_iter().cloned().collect();
    for (run, position) in order.into_iter().zip(1..) {
        move_to(ctx, run, position);
    }
    Ok(())
}

/// Puts `run_id` first among the messages; automatic completions keep their positions.
fn move_first(ctx: &mut Ctx, run_id: &RunId) -> Result<(), Rejection> {
    let others: Vec<Run> = queued_in_delivery_order(&ctx.projection)
        .into_iter()
        .filter(|run| &run.id != run_id && !is_automatic_completion(&ctx.projection, run))
        .cloned()
        .collect();
    let mut first = queued_run(ctx, run_id)?;
    first.queue_position = Some(Some(1));
    ctx.update_run(first);
    for (run, position) in others.into_iter().zip(2..) {
        move_to(ctx, run, position);
    }
    Ok(())
}

/// `queued-message.promote-to-steer`: the waiting message joins the running turn. One that
/// cannot be steered (a command, or any message during a compaction) moves to the front.
pub(super) fn promote_to_steer(
    ctx: &mut Ctx,
    queued_run_id: &RunId,
    target_run_id: &RunId,
) -> Result<(), Rejection> {
    let target = match promote_route(&ctx.projection, queued_run_id, target_run_id)? {
        PromoteRoute::MoveFirst { interrupt } => {
            // The moves come first: a target the provider never saw ends at once, and that
            // starts the head of the queue.
            move_first(ctx, queued_run_id)?;
            if let Some(run_id) = interrupt {
                // A refused interrupt keeps the move. It refuses before emitting anything.
                let _ = super::run::interrupt(
                    ctx,
                    &run_id,
                    Some("Skipped compaction to send a queued message"),
                    false,
                );
            }
            return Ok(());
        }
        PromoteRoute::Steer(target) => *target,
    };
    let queued = queued_run(ctx, queued_run_id)?;
    let mut message = run_message(&ctx.projection, &queued)
        .cloned()
        .expect("checked by promote_route");
    cancel_queued_run(ctx, queued);
    message.follows_thread_selection = None;
    message.created_at = ctx.now;
    message.updated_at = ctx.now;
    let command_id = ctx.command_id().expect("a command").clone();
    let effect_key = format!("effect:{command_id}:provider-turn.steer:{}", message.id);
    super::message::steer_into_run(
        ctx,
        target,
        message,
        InputIntent::PromotedQueuedToSteer,
        effect_key,
    )
}
