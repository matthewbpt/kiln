//! Record a fork's merge-back on its parent, then apply it to the parent's next run.

use std::collections::HashSet;
use std::fmt::Write as _;

use kiln_protocol::ids::{
    ContextHandoffId, ContextTransferId, ProviderThreadId, ThreadId, context_handoff,
    context_transfer, run_signal_turn_item,
};
use kiln_protocol::orchestration::{
    Command, ContextHandoff, ContextHandoffStatus, ContextTransfer, ContextTransferKind,
    ContextTransferStatus, CoveredRunOrdinals, EventBody, HandoffItem, HandoffStrategy, ItemStatus,
    ProviderThread, Run, RunStatus, ThreadProjection, ThreadRelationship, TurnItem, TurnItemBody,
};
use kiln_protocol::time::Timestamp;
use serde_json::json;

use super::{source_point, source_run};
use crate::build::run_item;
use crate::ctx::{Ctx, Meta, Origin};
use crate::handoff::{
    build_fork_delta_history, context_boundary_through, covered_ordinals, items_of,
};
use crate::projection::is_visible;
use crate::query::{is_active, wire_name};
use crate::{Caps, IdSource, Plan, Rejection};

/// Pending context coming into this thread. Outbound merges are also in its projection.
pub fn pending_merges(projection: &ThreadProjection) -> impl Iterator<Item = &ContextTransfer> {
    projection.context_transfers.iter().filter(|transfer| {
        transfer.kind == ContextTransferKind::MergeBack
            && transfer.target_thread_id == projection.thread.id
            && transfer.status == ContextTransferStatus::Pending
    })
}

pub(in crate::decide) fn merge_back(
    command: &Command,
    target: Option<&ThreadProjection>,
    caps: &Caps,
    now: Timestamp,
    ids: &mut dyn IdSource,
) -> Result<Plan, Rejection> {
    let Command::ThreadMergeBack {
        command_id,
        source_thread_id,
        target_thread_id,
        source_point: requested,
        created_by,
        created_at,
        ..
    } = command
    else {
        unreachable!("routed by type")
    };
    let source = caps
        .transfer_source
        .as_deref()
        .ok_or_else(|| Rejection::ThreadNotFound(source_thread_id.clone()))?;
    let target = target.ok_or_else(|| Rejection::ThreadNotFound(target_thread_id.clone()))?;
    let lineage = &source.thread.lineage;
    if lineage.relationship_to_parent != Some(ThreadRelationship::Fork)
        || lineage.parent_thread_id.as_ref() != Some(target_thread_id)
    {
        return Err(Rejection::Invalid(format!(
            "Thread {source_thread_id} is not a fork of {target_thread_id}."
        )));
    }
    if source.thread.deleted_at.is_some() {
        return Err(Rejection::Invalid(format!(
            "Thread {source_thread_id} was deleted."
        )));
    }
    if target.thread.deleted_at.is_some() || target.thread.archived_at.is_some() {
        return Err(Rejection::Invalid(format!(
            "Thread {target_thread_id} is archived or deleted."
        )));
    }
    if target
        .runs
        .iter()
        .any(|run| is_active(run) || run.status == RunStatus::Queued)
    {
        return Err(Rejection::Invalid(
            "Finish or stop the target thread's active work and clear its queue before merging back."
                .to_owned(),
        ));
    }
    if pending_merges(target).any(|transfer| &transfer.source_thread_id != source_thread_id) {
        return Err(Rejection::Invalid(format!(
            "Thread {target_thread_id} already has pending context from another side chat or fork. Send a message there first."
        )));
    }
    let run = source_run(source, requested, "merge-back")?;
    if !matches!(run.status, RunStatus::Completed | RunStatus::Waiting) {
        return Err(Rejection::Invalid(format!(
            "Merge-back source run {} is {}; only provider-finished runs are supported.",
            run.id,
            wire_name(run.status)
        )));
    }
    let fork = source
        .context_transfers
        .iter()
        .rfind(|transfer| {
            transfer.kind == ContextTransferKind::Fork
                && &transfer.source_thread_id == target_thread_id
                && &transfer.target_thread_id == source_thread_id
        })
        .ok_or_else(|| {
            Rejection::Invalid(format!(
                "No fork transfer exists between {target_thread_id} and {source_thread_id}."
            ))
        })?;

    let at = created_at.unwrap_or(now);
    let transfer = ContextTransfer {
        id: context_transfer(
            "merge_back",
            source_thread_id,
            target_thread_id,
            &ids.uuid(),
        ),
        kind: ContextTransferKind::MergeBack,
        source_thread_id: source_thread_id.clone(),
        target_thread_id: target_thread_id.clone(),
        source_point: source_point(source, run),
        base_point: Some(fork.source_point.clone()),
        source_provider_instance_id: Some(run.provider_instance_id.clone()),
        source_token_usage: None,
        target_provider_instance_id: Some(target.thread.model_selection.instance_id.clone()),
        target_run_id: None,
        status: ContextTransferStatus::Pending,
        resolution: None,
        created_by: *created_by,
        error: provider_thread_of(source, run)
            .is_none()
            .then(|| "Source merge-back run has no provider thread.".to_owned()),
        created_at: at,
        updated_at: at,
        consumed_at: None,
    };
    let meta = Meta {
        provider_instance_id: Some(run.provider_instance_id.clone()),
        ..Meta::default()
    };
    let mut ctx = Ctx::new(
        target.clone(),
        caps,
        at,
        Origin::Command(command_id.clone()),
        ids,
    );
    for pending in pending_merges(target) {
        ctx.emit(
            meta.clone(),
            supersede_merge(pending.clone(), &transfer.id, at),
        );
    }
    ctx.emit(meta, EventBody::ContextTransferCreated(Box::new(transfer)));
    Ok(ctx.finish())
}

fn provider_thread_of<'a>(source: &'a ThreadProjection, run: &Run) -> Option<&'a ProviderThread> {
    let id = run.provider_thread_id.as_ref()?;
    source
        .provider_threads
        .iter()
        .find(|thread| &thread.id == id)
}

fn supersede_merge(
    mut transfer: ContextTransfer,
    by: &ContextTransferId,
    at: Timestamp,
) -> EventBody {
    transfer.status = ContextTransferStatus::Superseded;
    transfer.error = Some(format!("Superseded by merge-back transfer {by}."));
    transfer.updated_at = at;
    EventBody::ContextTransferUpdated(Box::new(transfer))
}

/// The pending merge to apply to an immediate dispatch.
pub(in crate::decide) fn merge_for_message(
    projection: &ThreadProjection,
    fresh: bool,
) -> Result<Option<ContextTransfer>, Rejection> {
    let Some(transfer) = pending_merges(projection).max_by_key(|transfer| transfer.updated_at)
    else {
        return Ok(None);
    };
    if pending_merges(projection).any(|other| other.source_thread_id != transfer.source_thread_id) {
        return Err(Rejection::Invalid(format!(
            "Thread {} has pending merge-back transfers from multiple forks.",
            projection.thread.id
        )));
    }
    if fresh {
        return Err(Rejection::Invalid(
            "Send a message without /clear to apply the merged context first.".to_owned(),
        ));
    }
    Ok(Some(transfer.clone()))
}

pub(in crate::decide) struct MergeHandoff {
    item: HandoffItem,
}

impl MergeHandoff {
    pub fn id(&self) -> &ContextHandoffId {
        &self.item.context_handoff_id
    }

    pub fn emit_item(&self, ctx: &mut Ctx, run: &Run, ordinal: u64) {
        let mut item = run_item(
            run,
            run_signal_turn_item(&run.id, &format!("context-handoff:{}", self.id())),
            ordinal,
            ItemStatus::Completed,
            ctx.now,
            TurnItemBody::Handoff(self.item.clone()),
        );
        item.title = Some("Merge-back context".to_owned());
        ctx.emit(Meta::run(run), EventBody::TurnItemUpdated(item.into()));
    }
}

/// Read the fork's own rows at dispatch, through the run named when it merged.
pub(in crate::decide) fn consume_merge(
    ctx: &mut Ctx,
    run: &Run,
    target: &ProviderThreadId,
    mut transfer: ContextTransfer,
) -> Result<MergeHandoff, Rejection> {
    let source_and_run = ctx.caps.transfer_source.as_deref().and_then(|source| {
        let source_run = source
            .runs
            .iter()
            .find(|r| Some(&r.id) == transfer.source_point.run_id.as_ref())?;
        Some((source, source_run))
    });
    let missing = |what| {
        Rejection::Invalid(format!(
            "Pending merge-back transfer {} has no resolvable source {what}.",
            transfer.id
        ))
    };
    let (source, source_run) = source_and_run.ok_or_else(|| missing("run"))?;
    let origin =
        provider_thread_of(source, source_run).ok_or_else(|| missing("provider thread"))?;
    if !ctx.caps.handoff_of(&run.provider_instance_id).delta {
        return Err(Rejection::Unsupported(format!(
            "handing fork context to provider instance {}",
            run.provider_instance_id
        )));
    }
    let boundary = context_boundary_through(source, source_run.ordinal);
    let runs: Vec<_> = source
        .runs
        .iter()
        .filter(|r| (boundary..=source_run.ordinal).contains(&r.ordinal))
        .collect();
    let mut items = items_of(source, &runs);
    items.retain(|item| item.known().is_some_and(|known| is_visible(source, known)));
    let item_runs: HashSet<_> = items
        .iter()
        .filter_map(|item| item.known()?.run_id.as_ref())
        .collect();
    let covered_runs: Vec<_> = runs
        .into_iter()
        .filter(|r| item_runs.contains(&r.id))
        .collect();
    let covered = covered_ordinals(&covered_runs);
    let thread_id = run.thread_id.clone();
    let summary = fork_delta_summary(&source.thread.id, &thread_id, &covered, &items);
    let history = build_fork_delta_history(&items, &covered, &source.thread.id);
    let source_instance = source_run.provider_instance_id.clone();
    let source_model = source_run.model_selection.clone();
    let from_provider_thread_ids = vec![origin.id.clone()];
    let handoff_id = context_handoff(
        &thread_id,
        Some(&source_instance),
        &run.provider_instance_id,
        &ctx.ids_mut().uuid(),
    );
    let row = ContextHandoff {
        id: handoff_id.clone(),
        transfer_id: Some(Some(transfer.id.clone())),
        thread_id,
        target_run_id: run.id.clone(),
        from_provider_thread_ids: from_provider_thread_ids.clone(),
        to_provider_thread_id: target.clone(),
        covered_run_ordinals: covered,
        strategy: HandoffStrategy::ForkDeltaSummary,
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
    let item = HandoffItem {
        context_handoff_id: handoff_id.clone(),
        from_provider_thread_ids,
        to_provider_thread_id: target.clone(),
        from_provider_instance_ids: vec![source_instance],
        to_provider_instance_id: run.provider_instance_id.clone(),
        from_model_selections: Some(vec![source_model]),
        to_model: Some(run.model_selection.model.clone()),
        strategy: row.strategy,
        summary: Some(summary),
    };
    let meta = Meta {
        run_id: Some(run.id.clone()),
        provider_instance_id: Some(run.provider_instance_id.clone()),
        ..Meta::default()
    };
    ctx.emit(
        meta.clone(),
        EventBody::ContextHandoffUpdated(Box::new(row)),
    );
    let extras: Vec<_> = pending_merges(&ctx.projection)
        .filter(|pending| pending.id != transfer.id)
        .cloned()
        .collect();
    for extra in extras {
        ctx.emit(meta.clone(), supersede_merge(extra, &transfer.id, ctx.now));
    }
    transfer.target_run_id = Some(run.id.clone());
    transfer.target_provider_instance_id = Some(run.provider_instance_id.clone());
    transfer.status = ContextTransferStatus::Consumed;
    transfer.resolution = Some(json!({
        "strategy": "fork_delta_context",
        "contextHandoffId": handoff_id,
    }));
    transfer.error = None;
    transfer.updated_at = ctx.now;
    transfer.consumed_at = Some(ctx.now);
    ctx.emit(meta, EventBody::ContextTransferUpdated(Box::new(transfer)));
    Ok(MergeHandoff { item })
}

fn fork_delta_summary(
    source: &ThreadId,
    target: &ThreadId,
    covered: &CoveredRunOrdinals,
    items: &[&TurnItem],
) -> String {
    let mut summary = format!(
        "Merge-back context from forked conversation.\nSource thread: {source}\nTarget thread: {target}\nCovered fork runs: {}-{}\n\nFork delta:",
        covered.from, covered.to
    );
    let start = summary.len();
    for item in items.iter().filter_map(|item| item.known()) {
        let (label, text) = match &item.body {
            TurnItemBody::UserMessage(body) => ("User", compact(&body.text)),
            TurnItemBody::AssistantMessage(body) => ("Assistant", compact(&body.text)),
            TurnItemBody::CommandExecution(body) => ("Command", compact(&body.input)),
            TurnItemBody::FileChange(body) => {
                let paths = body
                    .changes
                    .as_ref()
                    .filter(|changes| !changes.is_empty())
                    .map(|changes| {
                        changes
                            .iter()
                            .map(|change| change.path.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    });
                (
                    "File change",
                    compact(paths.as_deref().unwrap_or(&body.file_name)),
                )
            }
            TurnItemBody::Checkpoint(body) => ("Checkpoint", format!("{} files", body.files.len())),
            TurnItemBody::Handoff(body) => (
                "Handoff",
                compact(
                    &body
                        .summary
                        .clone()
                        .unwrap_or_else(|| wire_name(body.strategy)),
                ),
            ),
            _ => continue,
        };
        let _ = write!(summary, "\n- {label}: {text}");
    }
    if summary.len() == start {
        summary.push_str("\n- No user-visible delta items.");
    }
    summary
}

fn compact(text: &str) -> String {
    let mut text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.encode_utf16().count() > 240 {
        let mut units = 0;
        let end = text
            .char_indices()
            .find_map(|(index, ch)| {
                units += ch.len_utf16();
                (units > 237).then_some(index)
            })
            .unwrap_or(text.len());
        text.truncate(end);
        text.push_str("...");
    }
    text
}
