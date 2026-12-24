//! What leaves the server without its private parts (`WireProjection.ts`).
//!
//! A context handoff keeps the conversation it carries, and what of it a provider was sent, for
//! the server alone: whoever may read the thread has the rows themselves. Every place that sends
//! a whole thread, one of its events or one of its items goes through here; `t3_thread_read` picks
//! the fields it shows itself.

use std::sync::Arc;

use kiln_protocol::orchestration::{
    ContextHandoff, DomainEvent, EventBody, ThreadProjection, TurnItem, TurnItemBody,
};

fn strip_handoff(handoff: &mut ContextHandoff) {
    handoff.history = None;
    handoff.delivery = None;
    handoff.summary_text = String::new();
}

fn is_private(item: &TurnItem) -> bool {
    item.known().is_some_and(
        |known| matches!(&known.body, TurnItemBody::Handoff(body) if body.summary.is_some()),
    )
}

pub(crate) fn turn_item(mut item: TurnItem) -> TurnItem {
    if is_private(&item)
        && let TurnItem::Known(known) = &mut item
        && let TurnItemBody::Handoff(body) = &mut Arc::make_mut(known).body
    {
        body.summary = None;
    }
    item
}

pub(crate) fn event(mut event: DomainEvent) -> DomainEvent {
    match &mut event.body {
        EventBody::ContextHandoffUpdated(handoff) => strip_handoff(handoff),
        EventBody::TurnItemUpdated(item) if is_private(item) => *item = turn_item(item.clone()),
        _ => {}
    }
    event
}

pub(crate) fn projection(mut projection: ThreadProjection) -> ThreadProjection {
    projection
        .context_handoffs
        .iter_mut()
        .for_each(strip_handoff);
    if projection.turn_items.iter().any(is_private) {
        for item in Arc::make_mut(&mut projection.turn_items) {
            *item = turn_item(item.clone());
        }
    }
    if projection
        .visible_turn_items
        .iter()
        .any(|row| is_private(&row.item))
    {
        for row in Arc::make_mut(&mut projection.visible_turn_items) {
            row.item = turn_item(row.item.clone());
        }
    }
    projection
}
