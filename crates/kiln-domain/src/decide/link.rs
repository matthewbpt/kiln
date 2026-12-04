//! `link_request.record`: the card `t3_environment_link` shows in the asking run
//! (`dispatchLinkRequestRecord`, `Orchestrator.ts`). The pairing code never passes through here:
//! the card carries only what was asked and how it ended.

use kiln_protocol::orchestration::{
    Command, EventBody, ItemStatus, LinkRequestItem, LinkRequestStatus, MessageDispatch, TurnItem,
    TurnItemBody,
};
use serde_json::json;

use crate::Rejection;
use crate::build::run_item;
use crate::ctx::{Ctx, Meta};
use crate::decide::dispatch_message;
use crate::query::{is_active, next_turn_item_ordinal};

pub(super) fn record(ctx: &mut Ctx, command: &Command) -> Result<(), Rejection> {
    let Command::LinkRequestRecord {
        command_id,
        run_id,
        node_id,
        turn_item_id,
        url,
        reason,
        environment_id,
        label,
        hint,
        requested_access,
        link_status,
        linked_environment_id,
        linked_label,
        linked_access,
        failure,
        answering_turn_item_ids,
        wake,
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
            TurnItemBody::LinkRequest(card) if item.run_id.as_ref() == Some(run_id) => {
                Some(card.link_status)
            }
            TurnItemBody::LinkRequest(_) => {
                return Err(Rejection::Invalid(format!(
                    "Link request {turn_item_id} belongs to another run."
                )));
            }
            _ => {
                return Err(Rejection::Invalid(format!(
                    "Turn item {turn_item_id} is not a link request."
                )));
            }
        },
    };
    // Only a new card needs its run's current root and a live run. An answer may land long after
    // the run ended, and the link it reports is already made.
    if existing.is_none() {
        if run.root_node_id.as_ref() != Some(node_id) {
            return Err(Rejection::Invalid(format!(
                "Node {node_id} is not the root of run {run_id}."
            )));
        }
        if !is_active(&run) {
            return Err(Rejection::Invalid(format!("Run {run_id} is not active.")));
        }
    }
    // A request is answered once, and a retry finds its card as it was asked.
    if existing_status.is_some_and(|status| {
        status != LinkRequestStatus::Pending || *link_status == LinkRequestStatus::Pending
    }) {
        return Ok(());
    }
    let pending = *link_status == LinkRequestStatus::Pending;
    let status = match link_status {
        LinkRequestStatus::Pending => ItemStatus::Waiting,
        LinkRequestStatus::Linked => ItemStatus::Completed,
        LinkRequestStatus::Failed => ItemStatus::Failed,
        LinkRequestStatus::Declined | LinkRequestStatus::Cancelled => ItemStatus::Cancelled,
    };
    let ordinal = existing.as_ref().map_or_else(
        || next_turn_item_ordinal(&ctx.projection, &run),
        |e| e.ordinal,
    );
    let card = LinkRequestItem {
        url: url.clone(),
        reason: reason.clone(),
        environment_id: environment_id.clone(),
        label: label.clone(),
        hint: hint.clone(),
        requested_access: requested_access.clone(),
        link_status: *link_status,
        linked_environment_id: linked_environment_id.clone(),
        linked_label: linked_label.clone(),
        linked_access: linked_access.clone(),
        failure: failure.clone(),
    };
    let mut item = run_item(
        &run,
        turn_item_id.clone(),
        ordinal,
        status,
        ctx.now,
        TurnItemBody::LinkRequest(card.clone()),
    );
    item.title = Some(
        label
            .clone()
            .or_else(|| url.clone())
            .unwrap_or_else(|| "Link an environment".into()),
    );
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

    // The link answers the older cards that asked for the same machine and access. They end
    // without waking anyone: the agent hears this link. A card still being answered stays open
    // for its own answer to end.
    if *link_status == LinkRequestStatus::Linked {
        let answering = answering_turn_item_ids.as_deref().unwrap_or_default();
        let older: Vec<_> = ctx
            .projection
            .turn_items
            .iter()
            .filter_map(TurnItem::known)
            .filter(|other| {
                other.ordinal < ordinal
                    && !answering.contains(&other.id)
                    && matches!(&other.body, TurnItemBody::LinkRequest(asked)
                        if asked.link_status == LinkRequestStatus::Pending
                            && asked_for_linked_machine(asked, &card))
            })
            .cloned()
            .collect();
        for other in older {
            cancel(ctx, other);
        }
    }

    // The agent asked without waiting, so the answer reaches it as a notification: it starts a
    // turn, or follows the one running. Never into a closed thread.
    let thread = &ctx.projection.thread;
    let Some(wake) = wake else { return Ok(()) };
    if thread.archived_at.is_some() || thread.deleted_at.is_some() {
        return Ok(());
    }
    let message: MessageDispatch = serde_json::from_value(json!({
        "type": "message.dispatch",
        "commandId": command_id,
        "threadId": thread.id,
        "messageId": wake.message_id,
        "text": wake.text,
        "notification": wake.notification,
        "attachments": [],
        "dispatchMode": {"type": "queue_after_active"},
        "createdBy": "agent",
        "creationSource": "server",
    }))
    .map_err(|error| Rejection::Invalid(error.to_string()))?;
    dispatch_message(ctx, &message)
}

/// `askedForLinkedMachine`: whether an older card asked for the machine this answer linked.
fn asked_for_linked_machine(card: &LinkRequestItem, linked: &LinkRequestItem) -> bool {
    if card.requested_access != linked.requested_access {
        return false;
    }
    if let Some(id) = &card.environment_id {
        return Some(id) == linked.linked_environment_id.as_ref();
    }
    if let Some(url) = &card.url {
        return linked.url.as_ref() == Some(url);
    }
    let normalize =
        |text: Option<&String>| text.map(|t| t.trim().to_lowercase()).unwrap_or_default();
    let hint = normalize(card.hint.as_ref());
    !hint.is_empty()
        && hint == normalize(linked.hint.as_ref())
        && hint == normalize(linked.linked_label.as_ref())
}

/// `closePendingLinkRequests`: ends the link cards still waiting for the user. Their agent
/// stopped waiting long ago, so nobody is woken.
pub(super) fn close_pending(ctx: &mut Ctx) {
    let pending: Vec<_> = ctx
        .projection
        .turn_items
        .iter()
        .filter_map(TurnItem::known)
        .filter(|item| {
            matches!(&item.body, TurnItemBody::LinkRequest(card)
                if card.link_status == LinkRequestStatus::Pending)
        })
        .cloned()
        .collect();
    for item in pending {
        cancel(ctx, item);
    }
}

fn cancel(ctx: &mut Ctx, mut item: kiln_protocol::orchestration::KnownTurnItem) {
    if let TurnItemBody::LinkRequest(card) = &mut item.body {
        card.link_status = LinkRequestStatus::Cancelled;
    }
    item.status = ItemStatus::Cancelled;
    item.completed_at = Some(ctx.now);
    item.updated_at = ctx.now;
    let meta = Meta {
        run_id: item.run_id.clone(),
        node_id: item.node_id.clone(),
        ..Meta::default()
    };
    ctx.emit(meta, EventBody::TurnItemUpdated(item.into()));
}
