//! A Codex child's provider conversation and runless roots.

use kiln_protocol::ids::{self, NodeId, ProviderTurnId};
use kiln_protocol::orchestration::{
    EventBody, ExecutionNode, ItemStatus, NodeKind, ProviderThread, ProviderThreadForkedFrom,
    ProviderThreadStatus, ProviderTurnStatus, Subagent,
};

use super::{NativeSubagentThread, native_ref};
use crate::ctx::{Ctx, Meta};
use crate::delegation::{is_terminal, node_status};

pub(super) fn project(
    ctx: &mut Ctx,
    native: &NativeSubagentThread,
    first_root: &NodeId,
    row: &Subagent,
    parent_thread: Option<ids::ProviderThreadId>,
    parent_turn: Option<ProviderTurnId>,
) {
    let now = ctx.now;
    let driver = &ctx.caps.driver;
    let thread = &ctx.projection.thread;
    let provider_id = ids::provider_thread(driver, None, &native.id);
    let existing_thread = ctx
        .projection
        .provider_threads
        .iter()
        .find(|thread| thread.id == provider_id)
        .cloned();
    let mut turn = native.turn.clone();
    if turn.is_none() && is_terminal(row.status) {
        turn = ctx
            .projection
            .provider_turns
            .iter()
            .max_by_key(|turn| turn.ordinal)
            .filter(|turn| turn.status == ProviderTurnStatus::Running)
            .cloned();
        if let Some(turn) = turn.as_mut() {
            turn.status = if row.status == ItemStatus::Interrupted {
                ProviderTurnStatus::Interrupted
            } else {
                ProviderTurnStatus::Cancelled
            };
        }
    }
    let root_id = turn.as_ref().map_or_else(
        || first_root.clone(),
        |turn| {
            if turn.ordinal <= 1 {
                first_root.clone()
            } else {
                turn.node_id.clone()
            }
        },
    );
    let previous_turn = turn.as_ref().and_then(|turn| {
        ctx.projection
            .provider_turns
            .iter()
            .find(|t| t.id == turn.id)
    });
    let previous_root = ctx.projection.nodes.iter().find(|node| node.id == root_id);
    let active = turn
        .as_ref()
        .is_some_and(|turn| turn.status == ProviderTurnStatus::Running);
    let root_status = match turn.as_ref().map(|turn| turn.status) {
        Some(ProviderTurnStatus::Completed) => ItemStatus::Completed,
        Some(ProviderTurnStatus::Failed) => ItemStatus::Failed,
        Some(ProviderTurnStatus::Interrupted) => ItemStatus::Interrupted,
        Some(ProviderTurnStatus::Cancelled) => ItemStatus::Cancelled,
        Some(ProviderTurnStatus::Pending | ProviderTurnStatus::Running) => ItemStatus::Running,
        None => row.status,
    };
    let status = if active {
        ProviderThreadStatus::Active
    } else {
        ProviderThreadStatus::Idle
    };
    let new_thread = ProviderThread {
        id: provider_id.clone(),
        driver: driver.clone(),
        provider_instance_id: thread.provider_instance_id.clone(),
        provider_session_id: None,
        app_thread_id: Some(thread.id.clone()),
        owner_node_id: None,
        native_thread_ref: Some(native_ref(ctx.caps, native.id.as_str())),
        native_conversation_head_ref: None,
        status,
        first_run_ordinal: None,
        last_run_ordinal: None,
        handoff_ids: vec![],
        forked_from: parent_thread.map(|provider_thread_id| ProviderThreadForkedFrom {
            provider_thread_id,
            provider_turn_id: parent_turn,
            checkpoint_id: None,
        }),
        pending_background_tasks: None,
        context_usage: None,
        native_metadata: None,
        goal: None,
        created_at: now,
        updated_at: now,
    };
    let meta = Meta::thread(thread)
        .node(root_id.clone())
        .driver(driver.clone());
    let turn_id = turn.as_ref().map(|turn| turn.id.clone());
    let node = ExecutionNode {
        id: root_id.clone(),
        thread_id: thread.id.clone(),
        run_id: None,
        parent_node_id: None,
        root_node_id: root_id.clone(),
        kind: NodeKind::RootTurn,
        status: node_status(root_status),
        counts_for_run: false,
        provider_thread_id: Some(provider_id),
        provider_turn_id: turn_id,
        native_item_ref: if root_id == *first_root {
            row.native_task_ref.clone()
        } else {
            turn.as_ref().and_then(|turn| turn.native_turn_ref.clone())
        },
        runtime_request_id: None,
        checkpoint_scope_id: None,
        started_at: previous_root.and_then(|node| node.started_at).or(Some(now)),
        completed_at: is_terminal(root_status).then(|| {
            previous_root
                .and_then(|node| node.completed_at)
                .unwrap_or(now)
        }),
    };
    let node_changed = previous_root != Some(&node);
    let turn = turn
        .map(|mut turn| {
            turn.node_id = root_id;
            turn.started_at = previous_turn.and_then(|turn| turn.started_at).or(Some(now));
            turn.completed_at = (!active).then(|| {
                previous_turn
                    .and_then(|turn| turn.completed_at)
                    .unwrap_or(now)
            });
            turn
        })
        .filter(|turn| previous_turn != Some(turn));
    if node_changed {
        ctx.emit(meta.clone(), EventBody::NodeUpdated(node));
    }
    match existing_thread {
        None => ctx.emit(
            meta.clone(),
            EventBody::ProviderThreadUpdated(Box::new(new_thread)),
        ),
        Some(mut thread) if thread.status != status => {
            thread.status = status;
            thread.updated_at = now;
            ctx.emit(
                meta.clone(),
                EventBody::ProviderThreadUpdated(Box::new(thread)),
            );
        }
        Some(_) => {}
    }
    if let Some(turn) = turn {
        ctx.emit(meta, EventBody::ProviderTurnUpdated(Box::new(turn)));
    }
}
