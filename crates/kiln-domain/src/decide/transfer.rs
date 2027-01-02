//! Moving context between threads through forks and merge-back transfers.

mod merge;

pub use merge::pending_merges;
pub(super) use merge::{consume_merge, merge_back, merge_for_message};

use kiln_protocol::ids::{
    ProviderInstanceId, RunId, context_handoff, context_transfer, run_signal_turn_item,
};
use kiln_protocol::orchestration::{
    Command, ContextHandoff, ContextHandoffStatus, ContextSourcePoint, ContextTransfer,
    ContextTransferKind, ContextTransferStatus, EventBody, ForkSourcePoint, HandoffItem,
    HandoffStrategy, ItemStatus, NativeRefStrength, ProviderRef, ProviderThread,
    ProviderThreadForkedFrom, ProviderTurn, Run, RunStatus, SystemNoticeItem, ThreadForkedFrom,
    ThreadLineage, ThreadProjection, ThreadRelationship, TurnItem, TurnItemBody,
    TurnItemVisibility,
};
use kiln_protocol::time::Timestamp;
use serde_json::json;

use super::switch::{Origins, source_point};
use crate::build::run_item;
use crate::ctx::{Ctx, Meta, Origin};
use crate::handoff::{build_history, covered_ordinals, stored_history};
use crate::ingest::ForkDelivery;
use crate::query::{next_turn_item_ordinal, wire_name};
use crate::{Caps, IdSource, Plan, Rejection, empty_projection};

const NO_STRONG_REF: &str = "Source provider thread does not expose a strong native thread ref.";

/// `thread.fork`: a thread with the source's setup, and a pending transfer of its context. No
/// provider is called; the fork's first message copies the context.
pub(super) fn fork(
    command: &Command,
    source: Option<&ThreadProjection>,
    caps: &Caps,
    now: Timestamp,
    ids: &mut dyn IdSource,
) -> Result<Plan, Rejection> {
    let Command::ThreadFork {
        command_id,
        source_thread_id,
        target_thread_id,
        source_point: requested,
        title,
        side_chat,
        created_by,
        creation_source,
        created_at,
        ..
    } = command
    else {
        unreachable!("routed by type")
    };
    let source = source.ok_or_else(|| Rejection::ThreadNotFound(source_thread_id.clone()))?;
    if source.thread.deleted_at.is_some() {
        return Err(Rejection::ThreadDeleted(source_thread_id.clone()));
    }
    if *side_chat == Some(true) {
        return Err(Rejection::Unsupported("side chats".to_owned()));
    }
    let run = source_run(source, requested, "fork")?;
    if !matches!(
        run.status,
        RunStatus::Completed
            | RunStatus::Waiting
            | RunStatus::Failed
            | RunStatus::Interrupted
            | RunStatus::Cancelled
    ) {
        return Err(Rejection::Invalid(format!(
            "Fork source run {} is {}; in-progress and rolled-back runs cannot be forked.",
            run.id,
            wire_name(run.status)
        )));
    }

    let at = created_at.unwrap_or(now);
    let mut thread = source.thread.clone();
    thread.id = target_thread_id.clone();
    thread.title = title
        .clone()
        .unwrap_or_else(|| format!("{} fork", source.thread.title));
    thread.title_regeneration = Some(None);
    thread.title_renamed = Some(false);
    thread.lineage = ThreadLineage {
        parent_thread_id: Some(source_thread_id.clone()),
        relationship_to_parent: Some(ThreadRelationship::Fork),
        root_thread_id: source.thread.lineage.root_thread_id.clone(),
        side_chat: None,
        workflow_step: None,
    };
    thread.forked_from = Some(ThreadForkedFrom::Run {
        thread_id: source_thread_id.clone(),
        run_id: run.id.clone(),
    });
    thread.created_by = *created_by;
    thread.creation_source = *creation_source;
    thread.created_at = at;
    thread.updated_at = at;
    // Watching a pull request stays the source's job, and so do its delegation and its history
    // of being read, settled and pinned.
    for link in thread.pull_requests.iter_mut().flatten() {
        link.watch = None;
    }
    thread.delegated_from = None;
    thread.workflow_run = None;
    thread.rollback_request_id = None;
    thread.rollback_failure = None;
    thread.active_provider_thread_id = None;
    thread.archived_at = None;
    thread.settled_override = Some(None);
    thread.settled_at = Some(None);
    thread.unsettled_at = None;
    thread.snoozed_until = Some(None);
    thread.snoozed_at = Some(None);
    thread.last_snooze_wake_at = Some(None);
    thread.pinned_at = Some(None);
    thread.pin_order_key = Some(None);
    thread.active_order_key = Some(None);
    thread.auto_settle_disabled_at = Some(None);
    thread.guest_share = Some(None);
    thread.last_visited_at = Some(None);
    thread.opens = None;
    thread.deleted_at = None;

    let point: ContextSourcePoint = source_point(source, run);
    let strong = point
        .provider_thread_ref
        .as_ref()
        .is_some_and(|native| native.strength == NativeRefStrength::Strong);
    let usage = attempt_turn(source, run)
        .and_then(|turn| turn.token_usage.clone())
        .filter(|_| strong && matches!(run.status, RunStatus::Completed | RunStatus::Waiting));
    let transfer = ContextTransfer {
        id: context_transfer("fork", source_thread_id, target_thread_id, &ids.uuid()),
        kind: ContextTransferKind::Fork,
        source_thread_id: source_thread_id.clone(),
        target_thread_id: target_thread_id.clone(),
        source_point: point,
        base_point: None,
        source_provider_instance_id: Some(run.provider_instance_id.clone()),
        source_token_usage: usage,
        target_provider_instance_id: None,
        target_run_id: None,
        status: ContextTransferStatus::Pending,
        resolution: None,
        created_by: *created_by,
        error: (!strong).then(|| NO_STRONG_REF.to_owned()),
        created_at: at,
        updated_at: at,
        consumed_at: None,
    };

    let meta = Meta::thread(&thread);
    let mut ctx = Ctx::new(
        empty_projection(thread.clone(), at),
        caps,
        now,
        Origin::Command(command_id.clone()),
        ids,
    );
    ctx.emit(meta.clone(), EventBody::ThreadCreated(Box::new(thread)));
    ctx.emit(meta, EventBody::ContextTransferCreated(Box::new(transfer)));
    Ok(ctx.finish())
}

/// The run a source point names (`runForSourcePoint`). The latest stable one is the newest
/// completed run whose checkpoint has landed.
fn source_run<'a>(
    source: &'a ThreadProjection,
    point: &ForkSourcePoint,
    action: &str,
) -> Result<&'a Run, Rejection> {
    let by_id = |id| source.runs.iter().find(|run| Some(&run.id) == id);
    let (run, kind) = match point {
        ForkSourcePoint::LatestStable => (
            source
                .runs
                .iter()
                .filter(|run| run.status == RunStatus::Completed && run.checkpoint_id.is_some())
                .max_by_key(|run| run.ordinal),
            "latest_stable",
        ),
        ForkSourcePoint::Run { run_id } => (by_id(Some(run_id)), "run"),
        ForkSourcePoint::Checkpoint { checkpoint_id } => (
            by_id(
                source
                    .checkpoints
                    .iter()
                    .find(|checkpoint| &checkpoint.id == checkpoint_id)
                    .and_then(|checkpoint| checkpoint.run_id.as_ref()),
            ),
            "checkpoint",
        ),
    };
    run.ok_or_else(|| {
        Rejection::Invalid(format!(
            "No stable source run was found for {action} source {kind}."
        ))
    })
}

/// The provider turn of the attempt that stands for `run`.
fn attempt_turn<'a>(projection: &'a ThreadProjection, run: &Run) -> Option<&'a ProviderTurn> {
    projection
        .provider_turns
        .iter()
        .rfind(|turn| turn.run_attempt_id.is_some() && turn.run_attempt_id == run.active_attempt_id)
}

/// Where `provider_thread`, the thread's native fork of another conversation, stood when it was
/// made: what rewinding to before the thread's own first turn goes back to
/// (`forkHeadMessageId`). `None` if the thread's context did not come natively.
pub fn fork_head(
    projection: &ThreadProjection,
    provider_thread: &ProviderThread,
) -> Option<ProviderRef> {
    provider_thread.forked_from.as_ref()?;
    let transfer = projection.context_transfers.iter().find(|transfer| {
        transfer.kind == ContextTransferKind::Fork
            && transfer.target_thread_id == projection.thread.id
            && transfer
                .resolution
                .as_ref()
                .is_some_and(|resolution| resolution["strategy"] == "native_fork")
    })?;
    transfer.source_point.provider_turn_ref.clone()
}

/// The fork transfer this thread still waits for.
pub fn pending_fork(projection: &ThreadProjection) -> Option<&ContextTransfer> {
    projection.context_transfers.iter().find(|transfer| {
        transfer.kind == ContextTransferKind::Fork
            && transfer.target_thread_id == projection.thread.id
            && transfer.status == ContextTransferStatus::Pending
    })
}

/// How a provider can carry a fork over in its own session, without the history being sent.
#[derive(Debug, Clone, PartialEq)]
pub struct NativeFork {
    /// The source conversation's native id.
    pub source_native_id: String,
    /// The last native turn (Claude: message) of the source that the fork keeps.
    pub through: String,
    /// What the fork's provider thread records about where it came from.
    pub forked_from: ProviderThreadForkedFrom,
}

/// The native fork open to a run on `instance`, if the fork's `transfer` allows one
/// (`Orchestrator.ts`). Whether the provider's adapter can fork at all is the caller's to check.
pub fn native_fork(
    source: &ThreadProjection,
    transfer: &ContextTransfer,
    instance: &ProviderInstanceId,
) -> Option<NativeFork> {
    let point = &transfer.source_point;
    let run = source
        .runs
        .iter()
        .find(|run| Some(&run.id) == point.run_id.as_ref())?;
    if !matches!(run.status, RunStatus::Completed | RunStatus::Waiting)
        || &run.provider_instance_id != instance
    {
        return None;
    }
    let thread = point
        .provider_thread_ref
        .as_ref()
        .filter(|native| native.strength == NativeRefStrength::Strong)?;
    let through = point.provider_turn_ref.as_ref()?.native_id.clone()?;
    Some(NativeFork {
        source_native_id: thread.native_id.clone()?,
        through,
        forked_from: ProviderThreadForkedFrom {
            provider_thread_id: run.provider_thread_id.clone()?,
            provider_turn_id: attempt_turn(source, run).map(|turn| turn.id.clone()),
            checkpoint_id: None,
        },
    })
}

/// A run is starting on a thread that still waits for its fork's context: the transfer names it,
/// or with `fresh` is dropped for a session that starts with none.
pub(super) fn claim(ctx: &mut Ctx, run_id: &RunId, instance: &ProviderInstanceId, fresh: bool) {
    let Some(mut transfer) = pending_fork(&ctx.projection).cloned() else {
        return;
    };
    if fresh {
        transfer.status = ContextTransferStatus::Superseded;
        transfer.error = Some("Superseded by a fresh session.".to_owned());
    } else {
        transfer.target_run_id = Some(run_id.clone());
        transfer.target_provider_instance_id = Some(instance.clone());
    }
    transfer.updated_at = ctx.now;
    let meta = Meta {
        run_id: Some(run_id.clone()),
        provider_instance_id: Some(instance.clone()),
        ..Meta::default()
    };
    ctx.emit(meta, EventBody::ContextTransferUpdated(Box::new(transfer)));
}

/// The fork's context has reached its provider: natively, as the history ahead of the prompt, or
/// as that history after a native fork that could not be made.
pub(crate) fn deliver(ctx: &mut Ctx, run: &Run, delivery: &ForkDelivery) {
    let Some(mut transfer) = pending_fork(&ctx.projection).cloned() else {
        return;
    };
    transfer.target_run_id = Some(run.id.clone());
    transfer.target_provider_instance_id = Some(run.provider_instance_id.clone());
    transfer.error = None;
    transfer.updated_at = ctx.now;
    let provider_thread = ctx
        .projection
        .provider_threads
        .iter()
        .find(|thread| Some(&thread.id) == run.provider_thread_id.as_ref())
        .cloned();
    match delivery {
        ForkDelivery::Native { forked_from } => {
            // A run that was queued was bound without knowing it would fork.
            let provider_thread = provider_thread.map(|mut thread| {
                if thread.forked_from.as_ref() != Some(forked_from) {
                    thread.forked_from = Some(forked_from.clone());
                    ctx.emit(
                        Meta::run(run),
                        EventBody::ProviderThreadUpdated(Box::new(thread.clone())),
                    );
                }
                thread
            });
            transfer.status = ContextTransferStatus::Consumed;
            transfer.consumed_at = Some(ctx.now);
            transfer.resolution = Some(json!({
                "strategy": "native_fork",
                "providerThreadRef": provider_thread.and_then(|thread| thread.native_thread_ref),
            }));
            emit_transfer(ctx, run, transfer);
        }
        ForkDelivery::Portable { source_runs } => {
            transfer.status = ContextTransferStatus::Consumed;
            transfer.consumed_at = Some(ctx.now);
            hand_over(ctx, run, provider_thread, source_runs, transfer);
        }
        ForkDelivery::NativeFailed {
            source_runs,
            reason,
        } => {
            transfer.status = ContextTransferStatus::ResolvedPortable;
            let provider_thread = provider_thread.map(|mut thread| {
                thread.forked_from = None;
                thread
            });
            hand_over(ctx, run, provider_thread, source_runs, transfer);
            let mut notice = run_item(
                run,
                run_signal_turn_item(&run.id, "native-fork-failed"),
                next_turn_item_ordinal(&ctx.projection, run),
                ItemStatus::Completed,
                ctx.now,
                TurnItemBody::SystemNotice(SystemNoticeItem {
                    message: format!(
                        "Could not fork the source conversation natively ({reason}). Started a fresh session with its history."
                    ),
                    level: None,
                    mcp_sign_in: None,
                }),
            );
            notice.title = Some("Native fork failed".to_owned());
            ctx.emit(Meta::run(run), EventBody::TurnItemUpdated(notice.into()));
        }
    }
}

fn emit_transfer(ctx: &mut Ctx, run: &Run, transfer: ContextTransfer) {
    ctx.emit(
        Meta::run(run),
        EventBody::ContextTransferUpdated(Box::new(transfer)),
    );
}

/// The history behind the fork's inherited rows as a handoff to the run's provider, which from
/// here on carries the transfer's state (`Orchestrator.ts:9797`).
fn hand_over(
    ctx: &mut Ctx,
    run: &Run,
    provider_thread: Option<ProviderThread>,
    source_runs: &[Run],
    mut transfer: ContextTransfer,
) {
    let Some(mut target) = provider_thread else {
        return;
    };
    let thread_id = ctx.projection.thread.id.clone();
    let source = transfer.source_thread_id.clone();
    let items: Vec<&TurnItem> = ctx
        .projection
        .visible_turn_items
        .iter()
        .filter(|row| row.visibility == TurnItemVisibility::Inherited)
        .map(|row| &row.item)
        .collect();
    // What the source's user cleared before the fork point stays cleared.
    let point = source_runs
        .iter()
        .find(|run| Some(&run.id) == transfer.source_point.run_id.as_ref())
        .map_or(u64::MAX, |run| run.ordinal);
    let boundary = source_runs
        .iter()
        .filter(|run| run.fresh_context == Some(true) && run.ordinal <= point)
        .filter(|run| run.started_at.is_some())
        .map(|run| run.ordinal)
        .max()
        .unwrap_or(0);
    let items: Vec<&TurnItem> = items
        .into_iter()
        .filter(|item| {
            boundary == 0
                || item.known().is_some_and(|known| {
                    source_runs.iter().any(|run| {
                        Some(&run.id) == known.run_id.as_ref() && run.ordinal >= boundary
                    })
                })
        })
        .collect();
    let mut runs: Vec<&Run> = source_runs
        .iter()
        .filter(|source_run| {
            items.iter().any(|item| {
                item.known()
                    .is_some_and(|known| known.run_id.as_ref() == Some(&source_run.id))
            })
        })
        .collect();
    runs.sort_by_key(|run| run.ordinal);
    let (history, summary) = stored_history(&build_history(&items, &runs, &source));
    let covered = covered_ordinals(&runs);
    let Origins {
        from_threads,
        from_instances,
        from_selections,
    } = Origins::of(&runs);
    let handoff_id = context_handoff(
        &thread_id,
        transfer.source_provider_instance_id.as_ref(),
        &run.provider_instance_id,
        &ctx.ids_mut().uuid(),
    );
    let strategy = HandoffStrategy::FullThreadSummary;
    let row = ContextHandoff {
        id: handoff_id.clone(),
        transfer_id: Some(Some(transfer.id.clone())),
        thread_id: source,
        target_run_id: run.id.clone(),
        from_provider_thread_ids: from_threads.clone(),
        to_provider_thread_id: target.id.clone(),
        covered_run_ordinals: covered,
        strategy,
        status: ContextHandoffStatus::Ready,
        summary_message_id: None,
        summary_text: summary.clone(),
        history: serde_json::to_value(history).ok(),
        delivery: None,
        detail_in_turn_item: None,
        created_by_provider_instance_id: None,
        created_at: ctx.now,
        updated_at: ctx.now,
    };
    let mut item = run_item(
        run,
        run_signal_turn_item(&run.id, &format!("context-handoff:{handoff_id}")),
        run.ordinal * 1_000_000,
        ItemStatus::Completed,
        ctx.now,
        TurnItemBody::Handoff(HandoffItem {
            context_handoff_id: handoff_id.clone(),
            from_provider_thread_ids: from_threads,
            to_provider_thread_id: target.id.clone(),
            from_provider_instance_ids: from_instances,
            to_provider_instance_id: run.provider_instance_id.clone(),
            from_model_selections: Some(from_selections),
            to_model: Some(run.model_selection.model.clone()),
            strategy,
            summary: Some(summary),
        }),
    );
    item.title = Some("Fork context".to_owned());
    target.handoff_ids.push(handoff_id.clone());
    target.updated_at = ctx.now;
    transfer.resolution = Some(json!({
        "strategy": "portable_context",
        "contextHandoffId": handoff_id,
    }));

    ctx.emit(
        Meta::run(run),
        EventBody::ContextHandoffUpdated(Box::new(row)),
    );
    ctx.emit(Meta::run(run), EventBody::TurnItemUpdated(item.into()));
    ctx.emit(
        Meta::run(run),
        EventBody::ProviderThreadUpdated(Box::new(target)),
    );
    emit_transfer(ctx, run, transfer);
}
