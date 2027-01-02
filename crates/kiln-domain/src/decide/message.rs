//! `message.dispatch`: a user (or agent) message becomes a run, a queued run, or a steer into
//! the running turn (`Orchestrator.dispatchMessage`, `CommandPolicy.resolveMessageDispatch`).

use kiln_protocol::ids::{CommandId, RunId};
use kiln_protocol::orchestration::{
    Actor, ConversationMessage, CreationSource, DeliveryIntent, DispatchMode, EventBody,
    InputIntent, MessageDispatch, ProviderThread, ProviderTurnStatus, Run, RunStatus,
    SettledOverride, ThreadChange, ThreadProjection,
};
use kiln_protocol::terminal_thread::MESSAGE_REFUSED;

use crate::build::{
    RunIds, new_attempt, new_message, new_root_node, new_run, placeholder_provider_thread,
    root_scope_id, user_turn_item,
};
use crate::ctx::{Ctx, Meta, minus_millis};
use crate::effect::{Effect, TitleKind};
use crate::handoff::context_boundary;
use crate::query::{
    SteerTarget, blocking_run, is_native_maintenance, is_slash_command, next_run_ordinal,
    next_turn_item_ordinal, queue_tail_selection, running_turn, steer_target, stop_reached,
};
use crate::{Caps, Rejection};

use super::{switch, transfer};

/// How a message joins the thread's work, after policy.
#[derive(Clone, Debug, PartialEq)]
enum Mode {
    /// Start a run now, or queue it when something is in the way.
    Start,
    Queue,
    Steer(RunId),
}

pub(crate) fn dispatch(ctx: &mut Ctx, message: &MessageDispatch) -> Result<(), Rejection> {
    let thread = &ctx.projection.thread;
    // A provider-native subagent is read-only: it cannot receive messages (`ORC:7362-7381`).
    if crate::is_provider_native_subagent_thread(thread) {
        return Err(Rejection::SubagentReadOnly(thread.id.clone()));
    }
    super::refuse_in_terminal(ctx.caps, MESSAGE_REFUSED)?;
    reject_unsupported(message)?;
    if thread.archived_at.is_some() {
        return Err(Rejection::ThreadArchived(thread.id.clone()));
    }
    if let Some(run_id) = &message.usage_limit_continuation_of_run_id
        && !owes_usage_limit_continuation(&ctx.projection, run_id, message)
    {
        // The user carried on, or changed the recovery, since the sweep read the thread: a
        // stale resume re-emits the thread unchanged, as T3 does.
        ctx.mutate_thread(ThreadChange::MetadataUpdated, |_| {});
        return Ok(());
    }
    let mode = resolve_mode(&ctx.projection, ctx.caps, message)?;

    claim_fork(ctx, message, &mode)?;
    prelude(ctx, message);
    match mode {
        Mode::Steer(target) => steer(ctx, message, &target),
        Mode::Start | Mode::Queue => start_or_queue(ctx, message),
    }
}

/// A message that starts a run on a fork settles what becomes of the fork's context.
fn claim_fork(ctx: &mut Ctx, message: &MessageDispatch, mode: &Mode) -> Result<(), Rejection> {
    if transfer::pending_fork(&ctx.projection).is_none() {
        return Ok(());
    }
    let fresh = message.fresh_context == Some(true);
    if fresh && message.scheduled_task_id.is_some() {
        return Err(Rejection::Invalid(
            "A fresh session can't start while a fork or merge is still being applied.".to_owned(),
        ));
    }
    if matches!(mode, Mode::Steer(_)) || blocking_run(&ctx.projection).is_some() {
        return Ok(());
    }
    let ordinal = next_run_ordinal(&ctx.projection);
    let run_id = RunIds::new(&ctx.projection, ordinal).run;
    let instance = message.model_selection.as_ref().map_or_else(
        || ctx.projection.thread.provider_instance_id.clone(),
        |selection| selection.instance_id.clone(),
    );
    transfer::claim(ctx, &run_id, &instance, fresh);
    Ok(())
}

/// A prompt the user typed in the thread's own CLI, as its hooks reported it. The CLI has it
/// already: a run starts for it, or it joins the turn it names, and nothing is sent.
///
/// It never queues, as the CLI does not wait: the caller lets the run before it finish first.
pub(crate) fn typed_in_cli(ctx: &mut Ctx, message: &MessageDispatch) -> Result<(), Rejection> {
    let thread = &ctx.projection.thread;
    if !ctx.caps.terminal {
        return Err(Rejection::Invalid(format!(
            "Thread {} does not run in a terminal.",
            thread.id
        )));
    }
    if thread.archived_at.is_some() {
        return Err(Rejection::ThreadArchived(thread.id.clone()));
    }
    prelude(ctx, message);
    if let DispatchMode::SteerActive { target_run_id } = &message.dispatch_mode {
        steer(ctx, message, target_run_id)?;
    } else if let Some(run) = blocking_run(&ctx.projection) {
        return Err(Rejection::Invalid(format!("Run {} is not over.", run.id)));
    } else {
        start_or_queue(ctx, message)?;
    }
    ctx.retain_effects(|effect| {
        !matches!(
            effect,
            Effect::ProviderTurnStart { .. } | Effect::ProviderTurnSteer { .. }
        )
    });
    Ok(())
}

fn reject_unsupported(message: &MessageDispatch) -> Result<(), Rejection> {
    let unsupported = [
        (message.guest_message_id.is_some(), "guest messages"),
        (message.source_plan_ref.is_some(), "sourcePlanRef"),
        (
            message.restart_continuation_of_run_id.is_some(),
            "restart continuations",
        ),
        (
            message.manual_continuation_of_run_id.is_some(),
            "manual continuations",
        ),
        (
            message.steer_follow_up_of_run_id.is_some(),
            "steer follow-ups",
        ),
        (
            message.steer_follow_up_after_run_ordinal.is_some(),
            "steer follow-ups",
        ),
        (
            message.usage_limit_recovery_request_id.is_some()
                && message.usage_limit_continuation_of_run_id.is_none(),
            "usage-limit recovery",
        ),
        (
            matches!(message.dispatch_mode, DispatchMode::RestartActive { .. }),
            "restart_active",
        ),
        (
            message.delivery_intent == Some(DeliveryIntent::Restart),
            "restart delivery",
        ),
    ];
    match unsupported.iter().find(|(present, _)| *present) {
        Some((_, what)) => Err(Rejection::Unsupported(format!("message.dispatch {what}"))),
        None => Ok(()),
    }
}

/// Whether the thread still owes the automatic resume `message` (T3's checks before
/// `usageLimitContinuationOfRunId`): `run_id` is the latest run and a usage limit failed it, and
/// the armed recovery the sweep acted on still asks to resume. When is the sweep's to say.
fn owes_usage_limit_continuation(
    projection: &ThreadProjection,
    run_id: &RunId,
    message: &MessageDispatch,
) -> bool {
    let Some((run, failure)) = crate::shell::usage_limited_run(projection) else {
        return false;
    };
    let thread = &projection.thread;
    let Some(recovery) = thread.limit_recovery.clone().flatten() else {
        return false;
    };
    &run.id == run_id
        && recovery.auto_resume
        && recovery.request_id == message.usage_limit_recovery_request_id
        && recovery.run_id == run.id
        && failure.reset_at.clone().flatten().as_deref() == Some(recovery.reset_at.as_str())
        && thread.settled_override.flatten() != Some(SettledOverride::Settled)
        && thread.provider_instance_id == run.provider_instance_id
        && !projection.runtime_requests.iter().any(|request| {
            request.status == kiln_protocol::orchestration::RuntimeRequestStatus::Pending
        })
}

/// `resolveMessageDispatch` plus the downgrades `dispatchMessage` applies before acting.
fn resolve_mode(
    projection: &ThreadProjection,
    caps: &Caps,
    message: &MessageDispatch,
) -> Result<Mode, Rejection> {
    let mut mode = match (&message.delivery_intent, &message.dispatch_mode) {
        (Some(intent), _) => resolve_delivery_intent(projection, caps, *intent),
        (None, DispatchMode::StartImmediately | DispatchMode::DeferStart { .. }) => Mode::Start,
        (None, DispatchMode::QueueAfterActive) => Mode::Queue,
        (None, DispatchMode::SteerActive { target_run_id }) => Mode::Steer(target_run_id.clone()),
        // Rejected by `reject_unsupported`.
        (None, DispatchMode::RestartActive { .. }) => Mode::Queue,
    };
    if let Mode::Steer(target_id) = &mode {
        let target = projection.runs.iter().find(|run| &run.id == target_id);
        let target_message = target.and_then(|run| {
            projection
                .messages
                .iter()
                .find(|message| message.id == run.user_message_id)
        });
        mode = if target_message.is_some_and(is_native_maintenance)
            || is_slash_command(&message.text, &message.attachments)
            // A provider that can neither steer nor restart takes the message after the turn.
            || (!caps.turns.supports_active_steering && caps.turns.waits_for_turn())
            // A result is asked of one whole turn, and a fresh session starts a new one.
            || message.fresh_context == Some(true)
            || message.output_schema.is_some()
            // Another provider cannot join this one's turn.
            || message.model_selection.as_ref().is_some_and(|selection| {
                target.is_some_and(|run| run.provider_instance_id != selection.instance_id)
            })
            // Stop leaves the run reading as running until its provider stops; a plain send in
            // that window queues behind it instead of steering text the agent never reads.
            || (message.delivery_intent == Some(DeliveryIntent::Auto)
                && target.is_some_and(|run| stop_reached(projection, run)))
        {
            Mode::Queue
        // The client may still show a running turn while its completion is being projected.
        } else if target.is_some_and(|run| {
            run.status == RunStatus::Completed
                || (matches!(run.status, RunStatus::Running | RunStatus::Waiting)
                    && projection.provider_turns.iter().any(|turn| {
                        turn.run_attempt_id.is_some()
                            && turn.run_attempt_id == run.active_attempt_id
                            && turn.status == ProviderTurnStatus::Completed
                    }))
        }) {
            Mode::Start
        } else {
            mode
        };
    }
    Ok(mode)
}

fn resolve_delivery_intent(
    projection: &ThreadProjection,
    caps: &Caps,
    intent: DeliveryIntent,
) -> Mode {
    let Some(active) = blocking_run(projection) else {
        return Mode::Start;
    };
    match intent {
        DeliveryIntent::Steer => Mode::Steer(active.id.clone()),
        // `restart` is rejected up front.
        DeliveryIntent::Restart => Mode::Queue,
        DeliveryIntent::Auto => {
            // A run can be active before its provider turn starts or after it finishes. Queue
            // automatic input in those gaps so steering cannot reject the message.
            if matches!(active.status, RunStatus::Preparing | RunStatus::Starting)
                || running_turn(projection, active).is_none()
            {
                Mode::Queue
            } else if caps.turns.supports_active_steering {
                Mode::Steer(active.id.clone())
            } else {
                Mode::Queue
            }
        }
    }
}

/// What a message does to the thread before it becomes work: it reads as seen, ends a
/// settlement or a snooze, and may seed the title.
fn prelude(ctx: &mut Ctx, message: &MessageDispatch) {
    let now = ctx.now;
    let maintenance = message.attachments.is_empty()
        && ["/compact", "/logout"].contains(&message.text.trim().to_lowercase().as_str());

    // Null keeps imported history read. The first fresh dispatch establishes a read watermark
    // so its completion can be unread on every client; offset so a completion in the same
    // millisecond still is.
    if ctx.projection.thread.last_visited_at.flatten().is_none() && !maintenance {
        ctx.mutate_thread(ThreadChange::MetadataUpdated, |thread| {
            thread.last_visited_at = Some(Some(minus_millis(now, 1)));
        });
    }

    if let Some(settled) = ctx.projection.thread.settled_override.flatten() {
        ctx.mutate_thread(ThreadChange::Unsettled, |thread| {
            thread.settled_override = Some(None);
            thread.settled_at = Some(None);
            // A thread the user kept active keeps when it was last unsettled.
            thread.unsettled_at = match settled {
                SettledOverride::Active => Some(thread.unsettled_at.flatten()),
                SettledOverride::Settled => Some(Some(now)),
            };
            thread.updated_at = now;
        });
    }

    // Only a message someone actually sent ends a snooze; automatic wakes do not.
    let automatic_wake = message.notification.is_some()
        || message.delegated_completion.is_some()
        || message.scheduled_task_id.is_some();
    if ctx.projection.thread.snoozed_until.flatten().is_some() && !automatic_wake {
        ctx.mutate_thread(ThreadChange::Unsnoozed, |thread| {
            thread.snoozed_until = Some(None);
            thread.snoozed_at = Some(None);
            thread.updated_at = now;
        });
    }

    if !maintenance && seeds_untitled_thread(&ctx.projection, message) {
        let seed = message
            .title_seed
            .clone()
            .expect("checked by seeds_untitled_thread");
        let command_id = message.command_id.clone();
        ctx.mutate_thread(ThreadChange::MetadataUpdated, |thread| {
            thread.title = seed;
            thread.title_regeneration =
                Some(Some(kiln_protocol::orchestration::TitleRegeneration {
                    request_id: command_id.clone(),
                    started_at: now,
                }));
            thread.updated_at = now;
        });
        ctx.enqueue_as(
            Some(message.command_id.clone()),
            format!("effect:{}:thread-title.generate", message.command_id),
            Effect::ThreadTitleGenerate {
                kind: TitleKind::Initial {
                    message_id: message.message_id.clone(),
                },
            },
        );
    }
}

/// A new thread's first message names it, unless the thread was named on purpose first
/// (`hasTitleSetBeforeFirstMessage`).
fn seeds_untitled_thread(projection: &ThreadProjection, message: &MessageDispatch) -> bool {
    let Some(seed) = &message.title_seed else {
        return false;
    };
    if !projection.messages.is_empty() {
        return false;
    }
    let thread = &projection.thread;
    if thread.title_renamed == Some(true) {
        return false;
    }
    let title = thread.title.trim();
    let named_on_purpose = thread.forked_from.is_none()
        && thread.lineage.side_chat != Some(true)
        && !title.is_empty()
        && title != "New thread"
        && title != seed.trim();
    !named_on_purpose
}

fn start_or_queue(ctx: &mut Ctx, message: &MessageDispatch) -> Result<(), Rejection> {
    let queue_behind = blocking_run(&ctx.projection).cloned();
    let now = ctx.now;
    let sent_by_user_from_client = message.created_by == Actor::User
        && matches!(
            message.creation_source,
            CreationSource::Web | CreationSource::Mobile
        )
        && message.scheduled_task_id.is_none();

    // Client messages resume held queues; server continuations and scheduled tasks do not.
    let held: Vec<Run> = if sent_by_user_from_client {
        ctx.projection
            .runs
            .iter()
            .filter(|run| run.status == RunStatus::Queued && run.queue_held == Some(true))
            .cloned()
            .collect()
    } else {
        vec![]
    };
    for mut run in held.iter().cloned() {
        run.queue_held = Some(false);
        ctx.update_run(run);
    }

    let thread_selection = ctx.projection.thread.model_selection.clone();
    let ordinal = next_run_ordinal(&ctx.projection);
    let ids = RunIds::new(&ctx.projection, ordinal);
    let fresh = message.fresh_context == Some(true);

    let Some(behind) = queue_behind else {
        // Nothing in the way: the run starts now.
        // The provider already began this turn and will not receive a prompt.
        let pending_merge = if message.creation_source == CreationSource::Provider
            && message.notification.is_some()
        {
            None
        } else {
            transfer::merge_for_message(&ctx.projection, fresh)?
        };
        let model = message.model_selection.clone().unwrap_or(thread_selection);
        switch::check_background_work(ctx, &model.instance_id)?;
        switch::follow_run(ctx, &model);
        let switching = switch::leaves_active_provider(ctx, &model.instance_id);
        let reusable = if fresh {
            None
        } else if switching {
            switch::conversation_on(&ctx.projection, &model.instance_id)
        } else {
            switch::active_provider_thread(&ctx.projection).cloned()
        };
        let mut provider_thread = match reusable {
            Some(existing) => ProviderThread {
                provider_session_id: existing
                    .provider_session_id
                    .clone()
                    .or_else(|| Some(ctx.caps.session_of(&model.instance_id).clone())),
                first_run_ordinal: existing.first_run_ordinal.or(Some(ordinal)),
                last_run_ordinal: Some(ordinal),
                updated_at: now,
                ..existing
            },
            None => placeholder_provider_thread(ctx, ids.run.as_str(), true, Some(ordinal), &model),
        };
        // A thread with no conversation of its own yet will branch the one it was forked from.
        if !fresh && provider_thread.native_thread_ref.is_none() && ctx.caps.fork_from.is_some() {
            provider_thread.forked_from = ctx.caps.fork_from.clone();
        }
        let handoff = if switching && !fresh {
            let boundary = context_boundary(&ctx.projection);
            switch::prepare_handoff(
                ctx,
                &ids.run,
                &provider_thread,
                &model,
                boundary,
                message.created_by,
                pending_merge.is_some(),
            )?
        } else {
            None
        };
        provider_thread
            .handoff_ids
            .extend(handoff.iter().map(|handoff| handoff.id().clone()));
        // A deferred run waits for its workspace: `prepared-run.release` starts it.
        let deferred = match &message.dispatch_mode {
            DispatchMode::DeferStart { workspace_strategy } => Some(workspace_strategy.clone()),
            _ => None,
        };
        let mut run = new_run(
            &ctx.projection,
            &ids,
            ordinal,
            if deferred.is_some() {
                RunStatus::Preparing
            } else {
                RunStatus::Starting
            },
            model,
            provider_thread.id.clone(),
            message,
            now,
        );
        run.workspace_preparation = deferred.clone().flatten();
        let (run_meta, instance) = (Meta::run(&run), run.provider_instance_id.clone());
        let attempt = new_attempt(&run, &ids);
        let scope_id = (deferred.is_none()).then(|| root_scope_id(&ctx.projection));
        let node = new_root_node(&run, &ids, scope_id.clone());
        let chat = new_message(&ctx.projection, &run, message, false, now);
        let first_item_ordinal = next_turn_item_ordinal(&ctx.projection, &run);
        let item_ordinal =
            first_item_ordinal + u64::from(pending_merge.is_some() && handoff.is_none());
        let item = user_turn_item(
            &chat,
            &ctx.projection.subagents,
            &run,
            Some(provider_thread.id.clone()),
            InputIntent::TurnStart,
            item_ordinal,
            now,
        );

        let provider_thread_id = provider_thread.id.clone();
        ctx.emit(
            Meta {
                provider_instance_id: Some(instance.clone()),
                driver: Some(provider_thread.driver.clone()),
                ..Meta::default()
            },
            EventBody::ProviderThreadUpdated(Box::new(provider_thread)),
        );
        if let Some(handoff) = &handoff {
            handoff.emit(ctx, &run);
        }
        let merge = pending_merge
            .map(|transfer| transfer::consume_merge(ctx, &run, &provider_thread_id, transfer))
            .transpose()?;
        run.context_handoff_id = handoff
            .as_ref()
            .map(|handoff| handoff.id().clone())
            .or_else(|| merge.as_ref().map(|handoff| handoff.id().clone()));
        ctx.emit(
            run_meta.clone(),
            EventBody::RunCreated(Box::new(run.clone())),
        );
        ctx.emit(run_meta.clone(), EventBody::RunAttemptCreated(attempt));
        ctx.emit(run_meta.clone(), EventBody::NodeUpdated(node));
        if deferred.is_none() {
            ensure_root_scope(ctx, &run, &run_meta);
        }
        if let Some(handoff) = &handoff {
            handoff.emit_item(ctx, &run);
        } else if let Some(merge) = &merge {
            merge.emit_item(ctx, &run, first_item_ordinal);
        }
        ctx.emit(run_meta.clone(), EventBody::MessageUpdated(Box::new(chat)));
        ctx.emit(run_meta.clone(), EventBody::TurnItemUpdated(item));
        switch::detach_others(ctx, &instance, &message.command_id);
        if deferred.is_some() {
            let preparing = preparation_item(&run, item_ordinal + 1, now, ctx);
            ctx.emit(run_meta, EventBody::TurnItemUpdated(preparing.into()));
            return Ok(());
        }
        let command_id = message.command_id.clone();
        ctx.enqueue(
            provider_turn_start_id(&command_id, &run.id),
            Effect::ProviderTurnStart { run_id: run.id },
        );
        return Ok(());
    };

    // Something is in the way: queue behind it.
    if transfer::pending_merges(&ctx.projection).next().is_some() {
        return Err(Rejection::Invalid(format!(
            "Thread {} has a pending merge-back transfer; queued merge-back consumption is not implemented yet.",
            ctx.projection.thread.id
        )));
    }
    if !ctx.caps.turns.supports_queued_messages {
        return Err(Rejection::Unsupported(format!(
            "queued messages for provider {}",
            ctx.caps.driver
        )));
    }
    let queue_is_held = ctx
        .projection
        .runs
        .iter()
        .any(|run| run.status == RunStatus::Queued && run.queue_held == Some(true));
    let model = message.model_selection.clone().unwrap_or_else(|| {
        if message.creation_source == CreationSource::Provider {
            // A turn the running provider began is that provider's to finish.
            thread_selection
        } else {
            queue_tail_selection(&ctx.projection).clone()
        }
    });
    // A message that names no model runs on the thread's pick when it starts.
    let follows_thread_selection = message.model_selection.is_none()
        && (message.scheduled_task_id.is_some() || message.created_by == Actor::User);

    let (provider_thread_id, new_thread) = if fresh {
        let placeholder = placeholder_provider_thread(ctx, ids.run.as_str(), false, None, &model);
        (placeholder.id.clone(), Some(placeholder))
    } else {
        let existing = switch::active_provider_thread(&ctx.projection)
            .map(|thread| thread.id.clone())
            .or_else(|| behind.provider_thread_id.clone())
            .filter(|id| {
                ctx.projection
                    .provider_threads
                    .iter()
                    .any(|pt| &pt.id == id)
            })
            .ok_or_else(|| {
                Rejection::Invalid(format!(
                    "Active run {} has no provider thread for queued dispatch.",
                    behind.id
                ))
            })?;
        (existing, None)
    };
    let mut run = new_run(
        &ctx.projection,
        &ids,
        ordinal,
        RunStatus::Queued,
        model,
        provider_thread_id,
        message,
        now,
    );
    run.queue_position = Some(Some(
        ctx.projection
            .runs
            .iter()
            .filter(|candidate| candidate.status == RunStatus::Queued)
            .map(crate::query::queue_position)
            .max()
            .unwrap_or(0)
            + 1,
    ));
    // Behind a held queue the new message is held too, unless this send just released it.
    if held.is_empty() && queue_is_held {
        run.queue_held = Some(true);
    }
    let run_meta = Meta::run(&run);
    let attempt = new_attempt(&run, &ids);
    let node = new_root_node(&run, &ids, Some(root_scope_id(&ctx.projection)));
    let chat = new_message(
        &ctx.projection,
        &run,
        message,
        follows_thread_selection,
        now,
    );

    if let Some(placeholder) = new_thread {
        ctx.emit(
            Meta {
                provider_instance_id: Some(run.provider_instance_id.clone()),
                driver: Some(placeholder.driver.clone()),
                ..Meta::default()
            },
            EventBody::ProviderThreadUpdated(Box::new(placeholder)),
        );
    }
    ctx.emit(
        run_meta.clone(),
        EventBody::RunCreated(Box::new(run.clone())),
    );
    ctx.emit(run_meta.clone(), EventBody::RunAttemptCreated(attempt));
    ctx.emit(run_meta.clone(), EventBody::NodeUpdated(node));
    ensure_root_scope(ctx, &run, &run_meta);
    ctx.emit(run_meta, EventBody::MessageUpdated(Box::new(chat)));
    Ok(())
}

/// The shown-while-waiting row of a run that is preparing its workspace.
pub(crate) const WORKSPACE_PREPARATION_INPUT: &str = "Preparing workspace";

fn preparation_item_id(ctx: &Ctx, run_id: &RunId) -> kiln_protocol::ids::TurnItemId {
    kiln_protocol::ids::turn_item_from_provider_item(
        &ctx.caps.driver,
        &format!("workspace-preparation:{run_id}"),
    )
}

fn preparation_item(
    run: &Run,
    ordinal: u64,
    now: kiln_protocol::time::Timestamp,
    ctx: &Ctx,
) -> kiln_protocol::orchestration::KnownTurnItem {
    use kiln_protocol::orchestration::{CommandExecutionItem, ItemStatus, TurnItemBody};
    let mut item = crate::build::run_item(
        run,
        preparation_item_id(ctx, &run.id),
        ordinal,
        ItemStatus::Running,
        now,
        TurnItemBody::CommandExecution(CommandExecutionItem {
            input: WORKSPACE_PREPARATION_INPUT.to_owned(),
            output: None,
            output_omitted: None,
            output_indicates_failure: None,
            exit_code: None,
            monitor: None,
            completion_wake: None,
        }),
    );
    item.title = Some(WORKSPACE_PREPARATION_INPUT.to_owned());
    item
}

/// A run waiting on its workspace, with the row that shows it.
fn preparing_run(
    ctx: &Ctx,
    run_id: &RunId,
) -> Result<(Run, kiln_protocol::orchestration::KnownTurnItem), Rejection> {
    let not_preparing = || {
        Rejection::Invalid(format!(
            "Run {run_id} is not awaiting workspace preparation."
        ))
    };
    let run = ctx
        .projection
        .runs
        .iter()
        .find(|run| &run.id == run_id && run.status == RunStatus::Preparing)
        .cloned()
        .ok_or_else(not_preparing)?;
    let id = preparation_item_id(ctx, run_id);
    let item = ctx
        .projection
        .turn_items
        .iter()
        .filter_map(kiln_protocol::orchestration::TurnItem::known)
        .find(|item| item.id == id)
        .cloned()
        .ok_or_else(not_preparing)?;
    Ok((run, item))
}

/// `prepared-run.progress`: says which step the preparation is on.
pub(crate) fn prepared_progress(
    ctx: &mut Ctx,
    run_id: &RunId,
    phase: kiln_protocol::orchestration::PreparationPhase,
) -> Result<(), Rejection> {
    let (run, mut item) = preparing_run(ctx, run_id)?;
    item.title = Some(
        match phase {
            kiln_protocol::orchestration::PreparationPhase::Worktree => "Preparing worktree",
            kiln_protocol::orchestration::PreparationPhase::Setup => "Starting setup script",
        }
        .to_owned(),
    );
    item.updated_at = ctx.now;
    ctx.emit(Meta::run(&run), EventBody::TurnItemUpdated(item.into()));
    Ok(())
}

/// `prepared-run.release`: the workspace is ready, so the run starts.
pub(crate) fn prepared_release(ctx: &mut Ctx, run_id: &RunId) -> Result<(), Rejection> {
    use kiln_protocol::orchestration::ItemStatus;
    let (run, mut item) = preparing_run(ctx, run_id)?;
    let meta = Meta::run(&run);
    let now = ctx.now;
    ensure_root_scope(ctx, &run, &meta);
    let scope_id = root_scope_id(&ctx.projection);
    if let Some(mut node) = ctx
        .projection
        .nodes
        .iter()
        .find(|node| Some(&node.id) == run.root_node_id.as_ref())
        .cloned()
    {
        node.checkpoint_scope_id = Some(scope_id);
        ctx.emit(meta.clone(), EventBody::NodeUpdated(node));
    }
    item.status = ItemStatus::Completed;
    item.title = Some("Workspace ready".to_owned());
    if let kiln_protocol::orchestration::TurnItemBody::CommandExecution(body) = &mut item.body {
        body.output = Some("Workspace preparation completed.".to_owned());
        body.exit_code = Some(0);
    }
    item.completed_at = Some(now);
    item.updated_at = now;
    ctx.emit(meta.clone(), EventBody::TurnItemUpdated(item.into()));
    let mut started = run.clone();
    started.status = RunStatus::Starting;
    ctx.emit(meta, EventBody::RunUpdated(Box::new(started)));
    let command_id = ctx.command_id().cloned();
    if let Some(command_id) = command_id {
        ctx.enqueue(
            provider_turn_start_id(&command_id, run_id),
            Effect::ProviderTurnStart {
                run_id: run_id.clone(),
            },
        );
    }
    Ok(())
}

pub(crate) fn provider_turn_start_id(command_id: &CommandId, run_id: &RunId) -> String {
    format!("effect:{command_id}:provider-turn.start:{run_id}")
}

/// Every run of a thread shares one root checkpoint scope; the first run creates it.
fn ensure_root_scope(ctx: &mut Ctx, run: &Run, meta: &Meta) {
    let id = root_scope_id(&ctx.projection);
    if ctx
        .projection
        .checkpoint_scopes
        .iter()
        .any(|scope| scope.id == id)
    {
        return;
    }
    let cwd = ctx
        .projection
        .thread
        .worktree_path
        .clone()
        .unwrap_or_else(|| ctx.caps.workspace_root.clone());
    let scope = kiln_protocol::orchestration::CheckpointScope {
        id,
        thread_id: run.thread_id.clone(),
        run_id: Some(run.id.clone()),
        node_id: run.root_node_id.clone().expect("a new run has a root node"),
        parent_scope_id: None,
        provider_thread_id: run.provider_thread_id.clone(),
        kind: kiln_protocol::orchestration::CheckpointScopeKind::RootRun,
        ordinal_within_parent: 0,
        advances_app_run_count: true,
        cwd,
        label: None,
        repository_path: None,
        created_at: ctx.now,
    };
    ctx.emit(meta.clone(), EventBody::CheckpointScopeCreated(scope));
}

/// A `message.dispatch` that steers: the message is new.
fn steer(ctx: &mut Ctx, message: &MessageDispatch, target_id: &RunId) -> Result<(), Rejection> {
    let target = steer_target(&ctx.projection, target_id)?;
    let chat = new_message(&ctx.projection, &target.run, message, false, ctx.now);
    let effect_key = format!(
        "effect:{}:provider-turn.steer:{}",
        message.command_id, message.message_id
    );
    steer_into_run(ctx, target, chat, InputIntent::Steer, effect_key)
}

/// Injects `message` into the target's running provider turn (`dispatchSteerIntoRun`).
pub(super) fn steer_into_run(
    ctx: &mut Ctx,
    target: SteerTarget,
    mut message: ConversationMessage,
    intent: InputIntent,
    effect_key: String,
) -> Result<(), Rejection> {
    if !ctx.caps.turns.supports_active_steering {
        return Err(Rejection::Unsupported(format!(
            "steering for provider {}",
            ctx.caps.driver
        )));
    }
    let now = ctx.now;
    let run = target.run;
    message.run_id = Some(run.id.clone());
    message.node_id = run.root_node_id.clone();
    let meta = Meta::run(&run);
    let ordinal = next_turn_item_ordinal(&ctx.projection, &run);
    let item = user_turn_item(
        &message,
        &ctx.projection.subagents,
        &run,
        run.provider_thread_id.clone(),
        intent,
        ordinal,
        now,
    );
    let message_id = message.id.clone();
    ctx.emit(meta.clone(), EventBody::MessageUpdated(Box::new(message)));
    ctx.emit(meta, EventBody::TurnItemUpdated(item));
    ctx.enqueue(
        effect_key,
        Effect::ProviderTurnSteer {
            provider_session_id: target.provider_session_id,
            provider_thread_id: target.provider_thread_id,
            provider_turn_id: target.provider_turn_id,
            message_id,
            model_selection: None,
        },
    );
    Ok(())
}
