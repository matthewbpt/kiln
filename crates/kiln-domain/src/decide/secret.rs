//! `secret_request.record`: the card `request_secret` shows in the asking run
//! (`dispatchSecretRequestRecord`, `Orchestrator.ts`).

use kiln_protocol::orchestration::{
    Command, EventBody, ItemStatus, SecretRequestItem, SecretRequestStatus, TurnItem, TurnItemBody,
};

use crate::Rejection;
use crate::build::run_item;
use crate::ctx::{Ctx, Meta};
use crate::query::next_turn_item_ordinal;

pub(super) fn record(ctx: &mut Ctx, command: &Command) -> Result<(), Rejection> {
    let Command::SecretRequestRecord {
        run_id,
        node_id,
        turn_item_id,
        label,
        reason,
        url,
        placeholder,
        delivery,
        fields,
        secret_status,
        ..
    } = command
    else {
        unreachable!("dispatched by type");
    };
    let run = ctx
        .projection
        .runs
        .iter()
        .find(|r| &r.id == run_id)
        .cloned()
        .ok_or_else(|| Rejection::RunNotFound(run_id.clone()))?;
    let existing = ctx
        .projection
        .turn_items
        .iter()
        .filter_map(TurnItem::known)
        .find(|item| &item.id == turn_item_id)
        .cloned();
    let existing_status = match &existing {
        None => None,
        Some(item) => match &item.body {
            TurnItemBody::SecretRequest(card) if item.run_id.as_ref() == Some(run_id) => {
                Some(card.secret_status)
            }
            TurnItemBody::SecretRequest(_) => {
                return Err(Rejection::Invalid(format!(
                    "Secret request {turn_item_id} belongs to another run."
                )));
            }
            _ => {
                return Err(Rejection::Invalid(format!(
                    "Turn item {turn_item_id} is not a secret request."
                )));
            }
        },
    };
    // Only a new card needs its run's current root; one asked before a restart must still close.
    if existing.is_none() && run.root_node_id.as_ref() != Some(node_id) {
        return Err(Rejection::Invalid(format!(
            "Node {node_id} is not the root of run {run_id}."
        )));
    }
    // An answered card stays answered, and pending again changes nothing.
    if existing_status.is_some_and(|status| {
        status != SecretRequestStatus::Pending || *secret_status == SecretRequestStatus::Pending
    }) {
        return Ok(());
    }
    let pending = *secret_status == SecretRequestStatus::Pending;
    let status = match secret_status {
        SecretRequestStatus::Pending => ItemStatus::Waiting,
        SecretRequestStatus::Saved => ItemStatus::Completed,
        _ => ItemStatus::Cancelled,
    };
    let ordinal = existing.as_ref().map_or_else(
        || next_turn_item_ordinal(&ctx.projection, &run),
        |e| e.ordinal,
    );
    let mut item = run_item(
        &run,
        turn_item_id.clone(),
        ordinal,
        status,
        ctx.now,
        TurnItemBody::SecretRequest(SecretRequestItem {
            label: label.clone(),
            reason: reason.clone(),
            url: url.clone(),
            placeholder: placeholder.clone(),
            delivery: delivery.clone(),
            fields: fields.clone(),
            secret_status: *secret_status,
        }),
    );
    item.title = Some(label.clone());
    if let Some(existing) = &existing {
        item.node_id = existing.node_id.clone();
        item.started_at = existing.started_at;
        item.provider_thread_id = existing.provider_thread_id.clone();
        item.provider_turn_id = existing.provider_turn_id.clone();
    } else {
        item.provider_thread_id = run.provider_thread_id.clone();
        item.provider_turn_id = ctx
            .projection
            .provider_turns
            .iter()
            .rev()
            .find(|turn| Some(&turn.node_id) == run.root_node_id.as_ref())
            .map(|turn| turn.id.clone());
    }
    if pending {
        item.completed_at = None;
    }
    ctx.emit(Meta::run(&run), EventBody::TurnItemUpdated(item.into()));
    Ok(())
}
