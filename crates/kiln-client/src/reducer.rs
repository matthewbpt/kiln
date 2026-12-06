//! Applies thread stream events to a local [`ThreadProjection`].
//!
//! Every event carries the whole entity it changed, so applying one is an upsert by id. This is
//! the minimal version of `applyOrchestrationV2ProjectionEvent`
//! (`packages/client-runtime/src/state/orchestrationV2Projection.ts`); the shared reducer in
//! `kiln_domain` replaces it. The only caller is [`apply_thread_event`], so swapping is one edit.
//!
//! Deliberately not modelled: hiding queued runs' user items (`activeVisibleTurnItems`), partial
//! (bounded) timelines and deduped bodies. This client opts into none of those.

use std::sync::Arc;

use kiln_protocol::orchestration::{
    DomainEvent, EventBody, ProjectedTurnItem, ThreadChange, ThreadProjection, TurnItem,
    TurnItemVisibility,
};

/// Applies `event` to `projection`. Events for another thread are ignored.
pub fn apply_thread_event(projection: &mut ThreadProjection, event: &DomainEvent) {
    if event.thread_id != projection.thread.id {
        return;
    }
    // Visits and tag edits are not activity, and re-orderings keep the orchestrator's time.
    let bumps_updated_at = !matches!(
        &event.body,
        EventBody::ThreadChanged(
            ThreadChange::Visited | ThreadChange::TagsUpdated | ThreadChange::MarkedUnread,
            _
        ) | EventBody::ThreadPullRequestLinkUpdated(_)
    );
    if bumps_updated_at {
        projection.updated_at = event.occurred_at;
    }
    match &event.body {
        EventBody::ThreadCreated(thread) => projection.thread = (**thread).clone(),
        EventBody::ThreadChanged(change, thread) => {
            projection.thread = (**thread).clone();
            if matches!(
                change,
                ThreadChange::ActiveReordered
                    | ThreadChange::PullRequestSynced
                    | ThreadChange::IssueSynced
            ) {
                projection.updated_at = thread.updated_at;
            }
        }
        EventBody::RunCreated(run) | EventBody::RunUpdated(run) => {
            // A lifecycle update must not take away output a separate event already wrote.
            let mut run = (**run).clone();
            if run.output.is_none()
                && let Some(known) = projection.runs.iter().find(|r| r.id == run.id)
            {
                run.output = known.output.clone();
            }
            upsert(&mut projection.runs, run, |r| &r.id);
        }
        EventBody::RunBackgroundWorkCancelled(cancelled) => {
            if let Some(run) = projection
                .runs
                .iter_mut()
                .find(|r| r.id == cancelled.run_id)
            {
                run.restart_cancelled_background_work =
                    Some(cancelled.restart_cancelled_background_work.clone());
            }
        }
        EventBody::RunOutputSubmitted(submitted) => {
            if let Some(run) = projection
                .runs
                .iter_mut()
                .find(|r| r.id == submitted.run_id)
            {
                run.output = Some(submitted.output.clone());
            }
        }
        EventBody::RunAttemptCreated(attempt) | EventBody::RunAttemptUpdated(attempt) => {
            upsert(&mut projection.attempts, attempt.clone(), |a| &a.id);
        }
        EventBody::NodeUpdated(node) => upsert(&mut projection.nodes, node.clone(), |n| &n.id),
        EventBody::SubagentUpdated(subagent) => {
            upsert(&mut projection.subagents, (**subagent).clone(), |s| &s.id);
        }
        EventBody::ProviderSessionAttached(session)
        | EventBody::ProviderSessionUpdated(session) => {
            upsert(
                &mut projection.provider_sessions,
                (**session).clone(),
                |s| &s.id,
            );
        }
        EventBody::ProviderSessionDetached(detached) => projection
            .provider_sessions
            .retain(|s| s.id != detached.provider_session_id),
        EventBody::ProviderThreadUpdated(provider_thread) => {
            if provider_thread.app_thread_id.as_ref() == Some(&projection.thread.id) {
                projection.thread.active_provider_thread_id = Some(provider_thread.id.clone());
            }
            upsert(
                &mut projection.provider_threads,
                (**provider_thread).clone(),
                |t| &t.id,
            );
        }
        EventBody::ProviderTurnUpdated(turn) => {
            let mut turn = (**turn).clone();
            if turn.token_usage.is_none()
                && let Some(known) = projection.provider_turns.iter().find(|t| t.id == turn.id)
            {
                turn.token_usage = known.token_usage.clone();
            }
            upsert(&mut projection.provider_turns, turn, |t| &t.id);
        }
        EventBody::RuntimeRequestUpdated(request) => {
            upsert(&mut projection.runtime_requests, request.clone(), |r| &r.id);
        }
        EventBody::MessageUpdated(message) => {
            upsert(
                Arc::make_mut(&mut projection.messages),
                (**message).clone(),
                |m| &m.id,
            );
        }
        EventBody::PlanUpdated(plan) => upsert(&mut projection.plans, plan.clone(), |p| &p.id),
        EventBody::TurnItemUpdated(item) => apply_turn_item(projection, item),
        EventBody::CheckpointScopeCreated(scope) => {
            upsert(&mut projection.checkpoint_scopes, scope.clone(), |s| &s.id);
        }
        EventBody::CheckpointCaptured(checkpoint) => {
            upsert(&mut projection.checkpoints, checkpoint.clone(), |c| &c.id);
        }
        EventBody::ContextHandoffUpdated(handoff) => {
            upsert(&mut projection.context_handoffs, (**handoff).clone(), |h| {
                &h.id
            });
        }
        EventBody::ContextTransferCreated(transfer)
        | EventBody::ContextTransferUpdated(transfer) => {
            upsert(
                &mut projection.context_transfers,
                (**transfer).clone(),
                |t| &t.id,
            );
        }
        EventBody::ThreadPullRequestLinkUpdated(link) => {
            projection.thread.apply_pull_request_link_update(link);
        }
        // Nothing to show: rollback requests, visit bookkeeping and event types from a newer
        // server. The caller still advances its cursor.
        EventBody::CheckpointRollbackRequested(_)
        | EventBody::ThreadVisitRecorded(_)
        | EventBody::Unknown { .. } => {}
    }
}

fn upsert<T, K: PartialEq>(items: &mut Vec<T>, item: T, key: impl Fn(&T) -> &K) {
    match items
        .iter()
        .position(|existing| key(existing) == key(&item))
    {
        Some(index) => items[index] = item,
        None => items.push(item),
    }
}

/// Updates `turn_items` and keeps the timeline (`visible_turn_items`) ordered by ordinal.
fn apply_turn_item(projection: &mut ThreadProjection, item: &TurnItem) {
    let Some(known) = item.known() else {
        // A turn item type from a newer server: nothing to render, and nothing to track.
        return;
    };
    // Streamed updates land on the newest items, so search from the end.
    let items = Arc::make_mut(&mut projection.turn_items);
    match items
        .iter()
        .rposition(|existing| existing.known().is_some_and(|k| k.id == known.id))
    {
        Some(index) => items[index] = item.clone(),
        None => items.push(item.clone()),
    }

    let rows = Arc::make_mut(&mut projection.visible_turn_items);
    let existing = rows.iter().rposition(|row| row.source_item_id == known.id);
    if let Some(index) = existing
        && let Some(previous) = rows[index].item.known()
        && rows[index].visibility == TurnItemVisibility::Local
        && previous.ordinal == known.ordinal
    {
        // Same place in the timeline: replace in place.
        rows[index].item = item.clone();
        return;
    }
    if let Some(index) = existing {
        rows.remove(index);
    }
    // Before the first later local row; inherited and synthetic rows keep their place.
    let insertion = rows
        .iter()
        .position(|row| {
            row.visibility == TurnItemVisibility::Local
                && row.item.known().is_some_and(|other| {
                    (other.ordinal, other.id.as_str()) > (known.ordinal, known.id.as_str())
                })
        })
        .unwrap_or(rows.len());
    rows.insert(
        insertion,
        ProjectedTurnItem {
            position: 0,
            visibility: TurnItemVisibility::Local,
            source_thread_id: known.thread_id.clone(),
            source_item_id: known.id.clone(),
            item: item.clone(),
        },
    );
    for (position, row) in rows.iter_mut().enumerate() {
        row.position = position as u64;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kiln_protocol::orchestration::{ThreadStreamItem, TurnItem};
    use serde_json::{Value, json};

    fn session() -> Vec<Value> {
        let text = include_str!("../../../docs/reference/fixtures/ws/mobile-session.json");
        serde_json::from_str::<Vec<Value>>(text)
            .unwrap()
            .into_iter()
            .map(|entry| entry["frame"].clone())
            .collect()
    }

    fn thread_items() -> Vec<ThreadStreamItem> {
        let frames = session();
        [&frames[14], &frames[16]]
            .into_iter()
            .flat_map(|frame| frame["values"].as_array().unwrap().clone())
            .map(|value| serde_json::from_value(value).unwrap())
            .collect()
    }

    fn base_projection() -> ThreadProjection {
        match thread_items().remove(0) {
            ThreadStreamItem::Snapshot(snapshot) => snapshot.projection,
            other => panic!("{other:?}"),
        }
    }

    fn event(body: Value) -> DomainEvent {
        let mut event = json!({
            "id": "event-x", "threadId": "thread-v2", "occurredAt": "2026-06-20T00:00:05.000Z",
        });
        event
            .as_object_mut()
            .unwrap()
            .extend(body.as_object().unwrap().clone());
        serde_json::from_value(event).unwrap()
    }

    #[test]
    fn a_runtime_request_event_from_a_real_trace_is_upserted_by_id() {
        let mut projection = base_projection();
        let ThreadStreamItem::Event { event, .. } = thread_items().pop().unwrap() else {
            panic!("fixture ends with an event");
        };
        assert!(projection.runtime_requests.is_empty());
        apply_thread_event(&mut projection, &event);
        assert_eq!(projection.runtime_requests.len(), 1);
        assert_eq!(projection.updated_at, event.occurred_at);
        // Applying the same event again replaces rather than duplicates.
        apply_thread_event(&mut projection, &event);
        assert_eq!(projection.runtime_requests.len(), 1);
    }

    #[test]
    fn events_for_other_threads_are_ignored() {
        let mut projection = base_projection();
        let before = projection.clone();
        let mut other = event(json!({"type": "unknown.future-event"}));
        other.thread_id = kiln_protocol::ids::ThreadId::new("someone-else");
        apply_thread_event(&mut projection, &other);
        assert_eq!(projection, before);
    }

    #[test]
    fn unknown_event_types_are_skipped() {
        let mut projection = base_projection();
        let before_items = projection.turn_items.clone();
        apply_thread_event(
            &mut projection,
            &event(json!({"type": "future.thing", "payload": {"a": 1}})),
        );
        assert_eq!(projection.turn_items, before_items);
    }

    fn assistant_item(id: &str, ordinal: u64, text: &str) -> Value {
        json!({
            "type": "assistant_message", "id": id, "threadId": "thread-v2", "runId": null,
            "nodeId": null, "providerThreadId": null, "providerTurnId": null,
            "nativeItemRef": null, "parentItemId": null, "ordinal": ordinal,
            "status": "running", "title": null, "startedAt": null, "completedAt": null,
            "updatedAt": "2026-06-20T00:00:05.000Z", "messageId": format!("m-{id}"), "text": text, "streaming": true,
        })
    }

    fn texts(projection: &ThreadProjection) -> Vec<String> {
        projection
            .visible_turn_items
            .iter()
            .map(|row| match row.item.known().map(|k| &k.body) {
                Some(kiln_protocol::orchestration::TurnItemBody::AssistantMessage(m)) => {
                    m.text.clone()
                }
                other => format!("{other:?}"),
            })
            .collect()
    }

    #[test]
    fn streaming_turn_items_update_in_place_and_the_timeline_stays_ordered() {
        let mut projection = base_projection();
        for (id, ordinal, text) in [("b", 2, "second"), ("a", 1, "first"), ("b", 2, "second!")] {
            apply_thread_event(
                &mut projection,
                &event(
                    json!({"type": "turn-item.updated", "payload": assistant_item(id, ordinal, text)}),
                ),
            );
        }
        assert_eq!(texts(&projection), vec!["first", "second!"]);
        assert_eq!(projection.turn_items.len(), 2);
        assert_eq!(
            projection
                .visible_turn_items
                .iter()
                .map(|r| r.position)
                .collect::<Vec<_>>(),
            vec![0, 1]
        );
        // A reordered item moves.
        apply_thread_event(
            &mut projection,
            &event(
                json!({"type": "turn-item.updated", "payload": assistant_item("a", 3, "first, later")}),
            ),
        );
        assert_eq!(texts(&projection), vec!["second!", "first, later"]);
    }

    #[test]
    fn unknown_turn_item_types_do_not_break_the_timeline() {
        let mut projection = base_projection();
        let item: TurnItem =
            serde_json::from_value(json!({"type": "future_item", "id": "z"})).unwrap();
        assert!(item.known().is_none());
        apply_thread_event(
            &mut projection,
            &event(
                json!({"type": "turn-item.updated", "payload": {"type": "future_item", "id": "z"}}),
            ),
        );
        assert!(projection.visible_turn_items.is_empty());
    }
}
