//! Changing a thread's model or provider: the commands that pick one, and what a run that starts
//! on another provider needs (`ProviderSwitchService`, `Orchestrator.dispatchMessage`): the
//! conversation it continues, the history it is handed, and the end of the session it leaves.

use kiln_protocol::ids::{
    CommandId, ContextHandoffId, ProviderInstanceId, ProviderThreadId, RunId, context_handoff,
    context_transfer, run_signal_turn_item,
};
use kiln_protocol::orchestration::{
    Actor, ContextHandoff, ContextHandoffStatus, ContextSourcePoint, ContextTransfer,
    ContextTransferKind, ContextTransferStatus, EventBody, HandoffItem, HandoffStrategy,
    ItemStatus, ModelSelection, ProviderSession, ProviderSessionDetached, ProviderSessionStatus,
    ProviderThread, ProviderThreadStatus, Run, RunStatus, ThreadChange, ThreadProjection,
    TurnItemBody,
};
use kiln_protocol::terminal_thread::MODEL_REFUSED;
use serde_json::json;

use crate::Rejection;
use crate::build::run_item;
use crate::ctx::{Ctx, Meta};
use crate::effect::Effect;
use crate::handoff::{
    build_history, context_boundary, covered_ordinals, covered_runs, imported_items, items_of,
    last_delivered_run, stored_history,
};
use crate::query::{is_active, is_provider_wake, run_message};

const DETACH_REASON: &str = "Provider or model selection changed.";
/// Why a pick is refused while the session it would end still works.
const BUSY_SELECTION: &str = "The current session is still running background agents or commands, and this change would end them. Wait for them to finish, or press Stop, then try again.";
/// The same for a message, which can be sent again.
const BUSY_MESSAGE: &str = "The previous provider is still running background agents or commands, and switching would end them. Wait for them to finish, or press Stop, then send the message again.";

/// `thread.model-selection.set`.
pub(super) fn set_model_selection(
    ctx: &mut Ctx,
    selection: &ModelSelection,
) -> Result<(), Rejection> {
    check_selection(ctx, selection)?;
    change_selection(ctx, selection);
    detach_others(ctx, &selection.instance_id, &command_id(ctx));
    Ok(())
}

/// `provider.switch`: says so even when the thread is on that provider already.
pub(super) fn switch_provider(ctx: &mut Ctx, selection: &ModelSelection) -> Result<(), Rejection> {
    check_selection(ctx, selection)?;
    apply_selection(ctx, ThreadChange::ProviderSwitched, selection);
    detach_others(ctx, &selection.instance_id, &command_id(ctx));
    Ok(())
}

fn command_id(ctx: &Ctx) -> CommandId {
    ctx.command_id().expect("a command").clone()
}

/// A provider can only be left between turns, with nothing of it still running. A Terminal
/// thread's CLI picks its own model.
fn check_selection(ctx: &Ctx, selection: &ModelSelection) -> Result<(), Rejection> {
    super::refuse_in_terminal(ctx.caps, MODEL_REFUSED)?;
    let thread = &ctx.projection.thread;
    if selection.instance_id == thread.provider_instance_id {
        return Ok(());
    }
    if ctx.projection.runs.iter().any(is_active) {
        return Err(Rejection::ProviderSelectionBusy(thread.id.clone()));
    }
    if ctx.caps.session_busy {
        return Err(Rejection::Invalid(BUSY_SELECTION.into()));
    }
    Ok(())
}

fn apply_selection(ctx: &mut Ctx, change: ThreadChange, selection: &ModelSelection) {
    let now = ctx.now;
    ctx.mutate_thread(change, |thread| {
        thread.provider_instance_id = selection.instance_id.clone();
        thread.model_selection = selection.clone();
        thread.updated_at = now;
    });
}

fn change_selection(ctx: &mut Ctx, selection: &ModelSelection) {
    let change = if selection.instance_id == ctx.projection.thread.provider_instance_id {
        ThreadChange::ModelSelectionUpdated
    } else {
        ThreadChange::ProviderSwitched
    };
    apply_selection(ctx, change, selection);
}

/// Moves the thread to what a starting run picked, when that is a change.
pub(super) fn follow_run(ctx: &mut Ctx, selection: &ModelSelection) {
    if !same_selection(&ctx.projection.thread.model_selection, selection) {
        change_selection(ctx, selection);
    }
}

/// `modelSelectionsEqual`: the order of the options does not matter.
fn same_selection(a: &ModelSelection, b: &ModelSelection) -> bool {
    let options = |selection: &ModelSelection| {
        let mut options: Vec<(String, String)> = selection
            .options
            .iter()
            .filter_map(|options| options.as_array())
            .flatten()
            .map(|option| (option["id"].to_string(), option["value"].to_string()))
            .collect();
        options.sort();
        options
    };
    a.instance_id == b.instance_id && a.model == b.model && options(a) == options(b)
}

/// A queued message's provider may have been removed or turned off while it waited.
pub(super) fn check_available(ctx: &Ctx, instance: &ProviderInstanceId) -> Result<(), Rejection> {
    if instance == &ctx.projection.thread.provider_instance_id
        || ctx.caps.instances.contains_key(instance)
    {
        return Ok(());
    }
    Err(Rejection::Invalid(format!(
        "Provider instance {instance} is not available."
    )))
}

/// Refuses a run on `instance` that would end background work of the session it leaves.
pub(super) fn check_background_work(
    ctx: &Ctx,
    instance: &ProviderInstanceId,
) -> Result<(), Rejection> {
    if ctx.caps.session_busy && leaves_active_provider(ctx, instance) {
        return Err(Rejection::Invalid(BUSY_MESSAGE.into()));
    }
    Ok(())
}

/// The thread's conversation is on another provider. Its pick may already have moved ahead.
pub(super) fn leaves_active_provider(ctx: &Ctx, instance: &ProviderInstanceId) -> bool {
    active_provider_thread(&ctx.projection)
        .is_some_and(|active| &active.provider_instance_id != instance)
}

/// The thread's provider thread, once a real conversation owns it.
pub(super) fn active_provider_thread(projection: &ThreadProjection) -> Option<&ProviderThread> {
    let id = projection.thread.active_provider_thread_id.as_ref()?;
    projection
        .provider_threads
        .iter()
        .find(|thread| &thread.id == id)
}

/// Whether the conversation was left behind by a fresh start. One no run has used yet was never
/// this conversation's.
pub(super) fn predates_boundary(thread: &ProviderThread, boundary: u64) -> bool {
    boundary > 0
        && thread
            .first_run_ordinal
            .is_none_or(|ordinal| ordinal < boundary)
}

/// The conversation this thread already has on `instance`, newest first
/// (`rootProviderThreadsForProvider`).
pub(super) fn conversation_on(
    projection: &ThreadProjection,
    instance: &ProviderInstanceId,
) -> Option<ProviderThread> {
    let boundary = context_boundary(projection);
    projection
        .provider_threads
        .iter()
        .filter(|thread| {
            &thread.provider_instance_id == instance
                && thread.app_thread_id.as_ref() == Some(&projection.thread.id)
                && thread.owner_node_id.is_none()
                && !predates_boundary(thread, boundary)
                && !is_reserved(thread)
        })
        .max_by_key(|thread| (thread.last_run_ordinal.unwrap_or(0), thread.updated_at))
        .cloned()
}

/// A seat another queued run holds for its own fresh conversation.
pub(super) fn is_reserved(thread: &ProviderThread) -> bool {
    thread.status == ProviderThreadStatus::NotLoaded
        && thread.first_run_ordinal.is_none()
        && thread.native_thread_ref.is_none()
}

/// History prepared for a run that starts on another provider.
pub(super) struct Handoff {
    transfer: ContextTransfer,
    row: ContextHandoff,
    item: HandoffItem,
}

impl Handoff {
    pub fn id(&self) -> &ContextHandoffId {
        &self.row.id
    }

    /// Announces the transfer and its history.
    pub fn emit(&self, ctx: &mut Ctx, run: &Run) {
        let meta = Meta {
            run_id: Some(run.id.clone()),
            provider_instance_id: Some(run.provider_instance_id.clone()),
            ..Meta::default()
        };
        ctx.emit(
            meta.clone(),
            EventBody::ContextTransferCreated(Box::new(self.transfer.clone())),
        );
        ctx.emit(
            meta,
            EventBody::ContextHandoffUpdated(Box::new(self.row.clone())),
        );
    }

    /// The transcript row that marks where the conversation changed hands, just before the
    /// run's message.
    pub fn emit_item(&self, ctx: &mut Ctx, run: &Run) {
        let mut item = run_item(
            run,
            run_signal_turn_item(&run.id, &format!("context-handoff:{}", self.row.id)),
            run.ordinal * 1_000_000,
            ItemStatus::Completed,
            ctx.now,
            TurnItemBody::Handoff(self.item.clone()),
        );
        item.title = Some("Provider handoff".to_owned());
        ctx.emit(Meta::run(run), EventBody::TurnItemUpdated(item.into()));
    }
}

/// What the run `run_id` on `selection` must be told of the conversation so far; `None` when its
/// provider has seen it all. `target` is the conversation it continues, `boundary` where the
/// thread's context starts.
pub(super) fn prepare_handoff(
    ctx: &mut Ctx,
    run_id: &RunId,
    target: &ProviderThread,
    selection: &ModelSelection,
    boundary: u64,
    created_by: Actor,
    requires_full_context: bool,
) -> Result<Option<Handoff>, Rejection> {
    let now = ctx.now;
    let thread_id = ctx.projection.thread.id.clone();
    // Without a native conversation the provider remembers nothing.
    let full = requires_full_context || target.native_thread_ref.is_none();
    if covered_runs(&ctx.projection, Some(target), boundary, full).is_empty() {
        return Ok(None);
    }
    let uuids = (ctx.ids_mut().uuid(), ctx.ids_mut().uuid());
    let projection = &ctx.projection;
    let runs = covered_runs(projection, Some(target), boundary, full);
    let latest = runs[runs.len() - 1];
    let supported = ctx.caps.handoff_of(&selection.instance_id);
    if !(if full {
        supported.full
    } else {
        supported.delta
    }) {
        return Err(Rejection::Unsupported(format!(
            "handing this conversation to provider instance {}",
            selection.instance_id
        )));
    }
    let strategy = if full {
        HandoffStrategy::FullThreadSummary
    } else {
        HandoffStrategy::DeltaSinceTargetLastSeen
    };

    let Origins {
        from_threads,
        from_instances,
        from_selections,
    } = Origins::of(&runs);
    let transfer_id = context_transfer("provider_handoff", &thread_id, &thread_id, &uuids.0);
    let handoff_id = context_handoff(
        &thread_id,
        Some(&latest.provider_instance_id),
        &selection.instance_id,
        &uuids.1,
    );
    // An imported conversation comes before every run, for a provider that remembers nothing.
    let mut items = if full && boundary == 0 {
        imported_items(projection)
    } else {
        vec![]
    };
    items.extend(items_of(projection, &runs));
    let (history, summary) = stored_history(&build_history(&items, &runs, &thread_id));
    let base = (!full)
        .then(|| last_delivered_run(projection, &target.id))
        .flatten();
    let transfer = ContextTransfer {
        id: transfer_id.clone(),
        kind: ContextTransferKind::ProviderHandoff,
        source_thread_id: thread_id.clone(),
        target_thread_id: thread_id.clone(),
        source_point: source_point(projection, latest),
        base_point: base.map(|run| source_point(projection, run)),
        source_provider_instance_id: Some(latest.provider_instance_id.clone()),
        source_token_usage: None,
        target_provider_instance_id: Some(selection.instance_id.clone()),
        target_run_id: Some(run_id.clone()),
        status: ContextTransferStatus::Consumed,
        resolution: Some(json!({
            "strategy": if full { "portable_context" } else { "delta_context" },
            "contextHandoffId": handoff_id,
        })),
        created_by,
        error: None,
        created_at: now,
        updated_at: now,
        consumed_at: Some(now),
    };
    let row = ContextHandoff {
        id: handoff_id.clone(),
        transfer_id: Some(Some(transfer_id)),
        thread_id,
        target_run_id: run_id.clone(),
        from_provider_thread_ids: from_threads.clone(),
        to_provider_thread_id: target.id.clone(),
        covered_run_ordinals: covered_ordinals(&runs),
        strategy,
        status: ContextHandoffStatus::Ready,
        summary_message_id: None,
        summary_text: summary.clone(),
        history: serde_json::to_value(history).ok(),
        delivery: None,
        detail_in_turn_item: None,
        created_by_provider_instance_id: None,
        created_at: now,
        updated_at: now,
    };
    let item = HandoffItem {
        context_handoff_id: handoff_id,
        from_provider_thread_ids: from_threads,
        to_provider_thread_id: target.id.clone(),
        from_provider_instance_ids: from_instances,
        to_provider_instance_id: selection.instance_id.clone(),
        from_model_selections: Some(from_selections),
        to_model: Some(selection.model.clone()),
        strategy,
        summary: Some(summary),
    };
    Ok(Some(Handoff {
        transfer,
        row,
        item,
    }))
}

/// Where the runs a handoff covers ran, each once (a model's later options replace earlier ones).
#[derive(Default)]
pub(crate) struct Origins {
    pub from_threads: Vec<ProviderThreadId>,
    pub from_instances: Vec<ProviderInstanceId>,
    pub from_selections: Vec<ModelSelection>,
}

impl Origins {
    pub fn of(runs: &[&Run]) -> Self {
        let mut origins = Self::default();
        for run in runs {
            if let Some(id) = &run.provider_thread_id
                && !origins.from_threads.contains(id)
            {
                origins.from_threads.push(id.clone());
            }
            if !origins.from_instances.contains(&run.provider_instance_id) {
                origins
                    .from_instances
                    .push(run.provider_instance_id.clone());
            }
            let selection = &run.model_selection;
            match origins.from_selections.iter_mut().find(|known| {
                known.instance_id == selection.instance_id && known.model == selection.model
            }) {
                Some(known) => *known = selection.clone(),
                None => origins.from_selections.push(selection.clone()),
            }
        }
        origins
    }
}

/// `contextSourcePointForRun`.
pub(super) fn source_point(projection: &ThreadProjection, run: &Run) -> ContextSourcePoint {
    ContextSourcePoint {
        thread_id: projection.thread.id.clone(),
        run_id: Some(run.id.clone()),
        checkpoint_id: run.checkpoint_id.clone(),
        turn_item_id: None,
        provider_thread_ref: run
            .provider_thread_id
            .as_ref()
            .and_then(|id| projection.provider_threads.iter().find(|pt| &pt.id == id))
            .and_then(|thread| thread.native_thread_ref.clone()),
        provider_turn_ref: projection
            .provider_turns
            .iter()
            .rfind(|turn| {
                turn.run_attempt_id.is_some() && turn.run_attempt_id == run.active_attempt_id
            })
            .and_then(|turn| turn.native_turn_ref.clone()),
    }
}

/// Lets go of every live session on another instance, and of the turns waiting in it. `cause`
/// names the effects that close them.
pub(super) fn detach_others(ctx: &mut Ctx, instance: &ProviderInstanceId, cause: &CommandId) {
    let left: Vec<ProviderSession> = ctx
        .projection
        .provider_sessions
        .iter()
        .filter(|session| {
            &session.provider_instance_id != instance
                && !matches!(
                    session.status,
                    ProviderSessionStatus::Stopped | ProviderSessionStatus::Error
                )
        })
        .cloned()
        .collect();
    for session in &left {
        let detached = ProviderSessionDetached {
            provider_session_id: session.id.clone(),
            detached_at: ctx.now,
            reason: Some(DETACH_REASON.to_owned()),
        };
        ctx.emit(
            Meta {
                driver: Some(session.driver.clone()),
                provider_instance_id: Some(session.provider_instance_id.clone()),
                ..Meta::default()
            },
            EventBody::ProviderSessionDetached(detached),
        );
        ctx.enqueue_as(
            Some(cause.clone()),
            format!("effect:{cause}:provider-session.detach:{}", session.id),
            Effect::ProviderSessionDetach {
                provider_session_id: session.id.clone(),
                detail: Some(DETACH_REASON.to_owned()),
            },
        );
        let waiting: Vec<Run> = ctx
            .projection
            .runs
            .iter()
            .filter(|run| {
                run.status == RunStatus::Queued
                    && run.provider_instance_id == session.provider_instance_id
                    && run_message(&ctx.projection, run).is_some_and(is_provider_wake)
            })
            .cloned()
            .collect();
        for run in waiting {
            super::queue::cancel_queued_run(ctx, run);
        }
    }
}
