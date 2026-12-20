//! Subagents a provider starts on its own (Claude's `Agent` tool), as T3 projects them: a
//! `subagent` row, node and transcript card on the parent, and a hidden read-only child thread
//! holding the subagent's conversation (`updateClaudeSubagentNode`, `makeSubagentChildThread`,
//! `ProviderEventIngestor` `app_thread.created`).
//!
//! The child thread has no runs, attempts, provider threads or provider turns: one runless
//! `root_turn` node, and items with no run under it.

use kiln_protocol::ids::{self, NodeId, ProviderTurnId, RunId, ThreadId};
use kiln_protocol::orchestration::{
    Actor, AppThread, ConversationMessage, CreationSource, EventBody, ExecutionNode, ItemStatus,
    KnownTurnItem, MessageRole, ModelSelection, NativeRefStrength, NodeKind, NodeStatus,
    ProviderRef, Subagent, SubagentItem, SubagentOrigin, ThreadChange, ThreadForkedFrom,
    ThreadLineage, ThreadProjection, ThreadRelationship, TurnItem, TurnItemBody,
};
use kiln_protocol::time::Timestamp;

use crate::build::run_item;
use crate::ctx::{Ctx, Meta, Origin};
use crate::delegation::thread_title;
use crate::projection::empty_projection;
use crate::query::next_turn_item_ordinal;
use crate::{Caps, IdSource, Plan, Rejection};

/// What a provider reported about one of its own subagents.
#[derive(Clone, Debug, PartialEq)]
#[allow(clippy::large_enum_variant)] // short-lived input value, as `ProviderInput`
pub enum SubagentInput {
    /// The subagent changed: a full snapshot.
    Updated(SubagentReport),
    /// An item of the subagent's own conversation, as for any provider item (ids derived from
    /// native ids, ordinal 0). The core moves it, and its message, into the child thread.
    Item {
        task_id: String,
        item: TurnItem,
        message: Option<ConversationMessage>,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub struct SubagentReport {
    /// The run whose turn launched it (for a nested one, its owner's).
    pub run_id: RunId,
    pub provider_turn_id: Option<ProviderTurnId>,
    /// The provider's task id.
    pub task_id: String,
    /// The subagent that launched this one, by task id.
    pub owner_task_id: Option<String>,
    pub title: Option<String>,
    pub prompt: String,
    pub model: Option<String>,
    pub status: ItemStatus,
    pub progress: Option<String>,
    pub result: Option<String>,
    /// The subagents the session had seen when this one started: names an untitled one.
    pub ordinal: usize,
}

/// The subagent's row id (also its node's): `task:<taskId>` as a provider item.
pub fn native_subagent_node(caps: &Caps, task_id: &str) -> NodeId {
    ids::node_from_provider_item(&caps.driver, &format!("task:{task_id}"))
}

fn child_root_node(caps: &Caps, task_id: &str) -> NodeId {
    ids::node_from_provider_item(&caps.driver, &format!("task:{task_id}:thread-root"))
}

/// The child thread an input writes to, so the caller can load (and lock) it: the row's, or,
/// for a subagent the parent has not seen, one derived from the launching run's provider thread.
pub fn subagent_child_thread(
    input: &SubagentInput,
    parent: &ThreadProjection,
    caps: &Caps,
) -> Option<ThreadId> {
    let task_id = match input {
        SubagentInput::Updated(report) => &report.task_id,
        SubagentInput::Item { task_id, .. } => task_id,
    };
    let node = native_subagent_node(caps, task_id);
    if let Some(known) = parent.subagents.iter().find(|s| s.id == node) {
        return known.child_thread_id.clone();
    }
    let SubagentInput::Updated(report) = input else {
        return None;
    };
    let run = parent.runs.iter().find(|run| run.id == report.run_id)?;
    let provider_thread = run.provider_thread_id.as_ref()?;
    Some(ids::subagent_thread(
        &caps.driver,
        &format!("{provider_thread}:{task_id}"),
    ))
}

/// The provider-native subagent threads: read-only, they take no messages
/// (`isProviderNativeSubagentThread`).
pub fn is_provider_native_subagent_thread(thread: &AppThread) -> bool {
    thread.lineage.relationship_to_parent == Some(ThreadRelationship::Subagent)
        && thread.creation_source == CreationSource::Provider
}

/// Turns a subagent report into events on the parent and its child thread. `child` is the
/// child thread's projection, `None` until it exists.
pub fn ingest_subagent(
    input: &SubagentInput,
    parent: &ThreadProjection,
    child: Option<&ThreadProjection>,
    caps: &Caps,
    now: Timestamp,
    ids: &mut dyn IdSource,
) -> Result<Plan, Rejection> {
    match input {
        SubagentInput::Updated(report) => updated(report, parent, child, caps, now, ids),
        SubagentInput::Item {
            task_id,
            item,
            message,
        } => {
            let node = native_subagent_node(caps, task_id);
            let child = child
                .filter(|_| parent.subagents.iter().any(|s| s.id == node))
                .ok_or_else(|| {
                    Rejection::Invalid(format!("Subagent {task_id} has no child thread."))
                })?;
            let mut ctx = Ctx::new(child.clone(), caps, now, Origin::Provider, ids);
            child_item(&mut ctx, task_id, item, message.as_ref())?;
            Ok(ctx.finish())
        }
    }
}

fn is_open(status: ItemStatus) -> bool {
    matches!(
        status,
        ItemStatus::Idle | ItemStatus::Pending | ItemStatus::Running | ItemStatus::Waiting
    )
}

fn node_status(status: ItemStatus) -> NodeStatus {
    match status {
        ItemStatus::Idle => NodeStatus::Idle,
        ItemStatus::Pending => NodeStatus::Pending,
        ItemStatus::Running => NodeStatus::Running,
        ItemStatus::Waiting => NodeStatus::Waiting,
        ItemStatus::Completed => NodeStatus::Completed,
        ItemStatus::Failed => NodeStatus::Failed,
        ItemStatus::Cancelled => NodeStatus::Cancelled,
        ItemStatus::Interrupted => NodeStatus::Interrupted,
    }
}

fn task_ref(caps: &Caps, task_id: &str) -> ProviderRef {
    ProviderRef {
        driver: caps.driver.clone(),
        native_id: Some(task_id.to_owned()),
        strength: NativeRefStrength::Strong,
        fingerprint: None,
        ordinal: None,
    }
}

fn updated(
    report: &SubagentReport,
    parent: &ThreadProjection,
    child: Option<&ThreadProjection>,
    caps: &Caps,
    now: Timestamp,
    ids: &mut dyn IdSource,
) -> Result<Plan, Rejection> {
    let node_id = native_subagent_node(caps, &report.task_id);
    let known = parent.subagents.iter().find(|s| s.id == node_id).cloned();
    let run_id = known
        .as_ref()
        .and_then(|row| row.run_id.clone())
        .unwrap_or_else(|| report.run_id.clone());
    let run = parent
        .runs
        .iter()
        .find(|run| run.id == run_id)
        .cloned()
        .ok_or_else(|| Rejection::RunNotFound(run_id.clone()))?;
    let root_node_id = run
        .root_node_id
        .clone()
        .ok_or_else(|| Rejection::Invalid(format!("Run {} has no root node.", run.id)))?;
    let child_thread_id =
        subagent_child_thread(&SubagentInput::Updated(report.clone()), parent, caps)
            .ok_or_else(|| Rejection::Invalid(format!("Run {} has no provider thread.", run.id)))?;
    let child_root = child_root_node(caps, &report.task_id);
    let model_selection = ModelSelection {
        instance_id: parent.thread.provider_instance_id.clone(),
        model: report
            .model
            .clone()
            .unwrap_or_else(|| parent.thread.model_selection.model.clone()),
        options: None,
    };
    let owner_node = report
        .owner_task_id
        .as_deref()
        .map(|owner| native_subagent_node(caps, owner));
    let running = report.status == ItemStatus::Running;
    let started_at = known.as_ref().and_then(|row| row.started_at).unwrap_or(now);
    let completed_at = (!running).then(|| {
        known
            .as_ref()
            .and_then(|row| row.completed_at)
            .unwrap_or(now)
    });
    let row = Subagent {
        id: node_id.clone(),
        thread_id: parent.thread.id.clone(),
        run_id: Some(run.id.clone()),
        parent_node_id: owner_node.clone().unwrap_or_else(|| root_node_id.clone()),
        origin: SubagentOrigin::ProviderNative,
        created_by: Actor::Agent,
        driver: caps.driver.clone(),
        provider_instance_id: parent.thread.provider_instance_id.clone(),
        provider_thread_id: None,
        child_thread_id: Some(child_thread_id.clone()),
        remote_child: None,
        native_task_ref: Some(task_ref(caps, &report.task_id)),
        prompt: report.prompt.clone(),
        title: report.title.clone(),
        model: report.model.clone(),
        model_selection: Some(model_selection.clone()),
        executed_model: None,
        completion_wake: None,
        completion_delivery: None,
        cancelled_run_id: None,
        status: report.status,
        progress: report.progress.clone(),
        workflow: None,
        result: report.result.clone(),
        started_at: Some(started_at),
        completed_at,
        updated_at: now,
        prompt_omitted: None,
        result_omitted: None,
    };
    let lifecycle_changed = known.as_ref().is_none_or(|k| k.status != report.status);
    let provider_turn_id = parent
        .turn_items
        .iter()
        .filter_map(TurnItem::known)
        .find(|item| item.id == subagent_turn_item(caps, &report.task_id))
        .and_then(|item| item.provider_turn_id.clone())
        .or_else(|| report.provider_turn_id.clone());
    let mut events = Vec::new();

    // 1. The child thread: created once; its title and model follow the subagent's. A report
    // with neither title nor prompt keeps the title the thread has.
    let untitled = [report.title.as_deref().unwrap_or_default(), &report.prompt]
        .iter()
        .all(|text| text.trim().is_empty());
    let title = match child {
        Some(existing) if untitled => existing.thread.title.clone(),
        _ => thread_title(
            &parent.thread.title,
            report.title.as_deref(),
            &report.prompt,
            report.ordinal,
        ),
    };
    let child_projection = match child {
        Some(existing) => {
            let mut ctx = Ctx::new(existing.clone(), caps, now, Origin::Provider, ids);
            if existing.thread.title != title || existing.thread.model_selection != model_selection
            {
                ctx.mutate_thread(ThreadChange::MetadataUpdated, |thread| {
                    thread.title = title.clone();
                    thread.model_selection = model_selection.clone();
                    thread.updated_at = now;
                });
            }
            events.extend(ctx.take_events());
            ctx.projection.clone()
        }
        None => {
            let thread = child_thread(
                &parent.thread,
                &child_thread_id,
                &node_id,
                title,
                model_selection.clone(),
                now,
            );
            let mut ctx = Ctx::new(
                empty_projection(thread.clone(), now),
                caps,
                now,
                Origin::Provider,
                ids,
            );
            ctx.emit(
                Meta::thread(&thread).driver(caps.driver.clone()),
                EventBody::ThreadCreated(Box::new(thread)),
            );
            events.extend(ctx.take_events());
            ctx.projection.clone()
        }
    };

    // 2-3. The parent's subagent node (when its lifecycle moved) and row.
    let mut parent_ctx = Ctx::new(parent.clone(), caps, now, Origin::Provider, ids);
    let meta = Meta::run(&run)
        .node(node_id.clone())
        .driver(caps.driver.clone());
    if lifecycle_changed {
        parent_ctx.emit(
            meta.clone(),
            EventBody::NodeUpdated(ExecutionNode {
                id: node_id.clone(),
                thread_id: parent.thread.id.clone(),
                run_id: Some(run.id.clone()),
                parent_node_id: Some(row.parent_node_id.clone()),
                root_node_id: root_node_id.clone(),
                kind: NodeKind::Subagent,
                status: node_status(report.status),
                counts_for_run: false,
                provider_thread_id: run.provider_thread_id.clone(),
                provider_turn_id: provider_turn_id.clone(),
                native_item_ref: Some(task_ref(caps, &report.task_id)),
                runtime_request_id: None,
                checkpoint_scope_id: None,
                started_at: Some(started_at),
                completed_at,
            }),
        );
    }
    parent_ctx.emit(
        meta.clone(),
        EventBody::SubagentUpdated(Box::new(row.clone())),
    );
    let parent_events = parent_ctx.take_events();
    let parent_projection = parent_ctx.projection.clone();
    drop(parent_ctx);

    // 3-4. The child's root node, the open work a finished subagent leaves, and its prompt.
    let mut child_ctx = Ctx::new(child_projection.clone(), caps, now, Origin::Provider, ids);
    let child_meta = Meta::thread(&child_projection.thread)
        .node(child_root.clone())
        .driver(caps.driver.clone());
    if lifecycle_changed {
        child_ctx.emit(
            child_meta.clone(),
            EventBody::NodeUpdated(ExecutionNode {
                id: child_root.clone(),
                thread_id: child_thread_id.clone(),
                run_id: None,
                parent_node_id: None,
                root_node_id: child_root.clone(),
                kind: NodeKind::RootTurn,
                status: node_status(report.status),
                counts_for_run: false,
                provider_thread_id: None,
                provider_turn_id: None,
                native_item_ref: Some(task_ref(caps, &report.task_id)),
                runtime_request_id: None,
                checkpoint_scope_id: None,
                started_at: Some(started_at),
                completed_at,
            }),
        );
    }
    if !running {
        settle_open_work(&mut child_ctx, report.status);
    }
    if known.is_none() {
        prompt(&mut child_ctx, caps, report, &parent.thread.id, &child_root);
    }
    let child_events = child_ctx.take_events();
    drop(child_ctx);

    // 5. The parent's transcript card.
    let mut parent_ctx = Ctx::new(parent_projection, caps, now, Origin::Provider, ids);
    let item_id = subagent_turn_item(caps, &report.task_id);
    let existing = parent_ctx
        .projection
        .turn_items
        .iter()
        .filter_map(TurnItem::known)
        .find(|item| item.id == item_id)
        .cloned();
    let ordinal = existing.as_ref().map_or_else(
        || next_turn_item_ordinal(&parent_ctx.projection, &run),
        |i| i.ordinal,
    );
    let mut item = run_item(
        &run,
        item_id,
        ordinal,
        report.status,
        now,
        TurnItemBody::Subagent(SubagentItem {
            subagent_id: node_id.clone(),
            origin: SubagentOrigin::ProviderNative,
            driver: caps.driver.clone(),
            provider_instance_id: row.provider_instance_id.clone(),
            child_thread_id: Some(child_thread_id),
            remote_child: None,
            prompt: report.prompt.clone(),
            progress: report.progress.clone(),
            result: report.result.clone(),
            prompt_omitted: None,
            result_omitted: None,
        }),
    );
    item.node_id = Some(node_id);
    item.provider_turn_id = provider_turn_id;
    item.native_item_ref = Some(task_ref(caps, &report.task_id));
    item.title = report.title.clone();
    item.started_at = Some(started_at);
    item.completed_at = completed_at;
    parent_ctx.emit(meta, EventBody::TurnItemUpdated(item.into()));

    events.extend(parent_events);
    events.extend(child_events);
    events.extend(parent_ctx.take_events());
    Ok(Plan {
        events,
        effects: vec![],
        cancel_unsettled: None,
    })
}

fn subagent_turn_item(caps: &Caps, task_id: &str) -> kiln_protocol::ids::TurnItemId {
    ids::turn_item_from_provider_item(&caps.driver, &format!("task:{task_id}:subagent"))
}

/// The subagent's prompt opens its child thread (`makeSubagentConversationArtifacts`).
fn prompt(
    ctx: &mut Ctx,
    caps: &Caps,
    report: &SubagentReport,
    parent_id: &ThreadId,
    root: &NodeId,
) {
    let native = format!("task:{}:prompt", report.task_id);
    let message_id = ids::message_from_provider_item(&caps.driver, &native);
    let now = ctx.now;
    let thread_id = ctx.projection.thread.id.clone();
    let message = ConversationMessage {
        notification: None,
        created_by: Actor::Agent,
        creation_source: CreationSource::Provider,
        scheduled_task_id: None,
        follows_thread_selection: None,
        sender_thread_id: Some(parent_id.clone()),
        linked_sender: None,
        idle_compaction: None,
        workflow_script: Some(false),
        id: message_id.clone(),
        thread_id: thread_id.clone(),
        run_id: None,
        node_id: Some(root.clone()),
        role: MessageRole::User,
        text: report.prompt.clone(),
        context: None,
        attachments: vec![],
        streaming: false,
        created_at: now,
        updated_at: now,
        delegated_completion: None,
    };
    let body: TurnItemBody = serde_json::from_value(serde_json::json!({
        "type": "user_message",
        "createdBy": "agent",
        "creationSource": "provider",
        "messageId": message_id,
        "senderThreadId": parent_id,
        "workflowScript": false,
        "inputIntent": "turn_start",
        "text": report.prompt,
        "attachments": [],
    }))
    .expect("a user message body");
    let item = KnownTurnItem {
        deferred_work: None,
        tool_non_execution_kind: None,
        tool_surface: None,
        tool_icon: None,
        tool_source: None,
        id: ids::turn_item_from_provider_item(&caps.driver, &native),
        thread_id,
        run_id: None,
        node_id: Some(root.clone()),
        provider_thread_id: None,
        provider_turn_id: None,
        native_item_ref: Some(ProviderRef {
            driver: caps.driver.clone(),
            native_id: Some(native),
            strength: NativeRefStrength::Strong,
            fingerprint: None,
            ordinal: None,
        }),
        parent_item_id: None,
        ordinal: next_child_ordinal(&ctx.projection),
        status: ItemStatus::Completed,
        title: None,
        started_at: Some(now),
        completed_at: Some(now),
        updated_at: now,
        body,
    };
    let meta = Meta::thread(&ctx.projection.thread)
        .node(root.clone())
        .driver(caps.driver.clone());
    ctx.emit(meta.clone(), EventBody::MessageUpdated(Box::new(message)));
    ctx.emit(meta, EventBody::TurnItemUpdated(item.into()));
}

/// The child's items are numbered from 100 (`CA:8920`, `9081`).
fn next_child_ordinal(projection: &ThreadProjection) -> u64 {
    projection
        .turn_items
        .iter()
        .filter_map(TurnItem::known)
        .map(|item| item.ordinal + 1)
        .max()
        .unwrap_or(100)
        .max(100)
}

/// Tool calls are the items that are not the conversation itself.
fn is_tool_call(body: &TurnItemBody) -> bool {
    !matches!(
        body,
        TurnItemBody::UserMessage(_)
            | TurnItemBody::AssistantMessage(_)
            | TurnItemBody::Reasoning(_)
    )
}

/// An item of the subagent's conversation, moved into the child thread with no run; a tool call
/// gets its own `tool_call` node under the child's root.
fn child_item(
    ctx: &mut Ctx,
    task_id: &str,
    item: &TurnItem,
    message: Option<&ConversationMessage>,
) -> Result<(), Rejection> {
    let TurnItem::Known(known) = item else {
        return Err(Rejection::Invalid(
            "Unknown turn item types cannot be written.".into(),
        ));
    };
    let caps = ctx.caps;
    let root = child_root_node(caps, task_id);
    let thread_id = ctx.projection.thread.id.clone();
    let mut known = (**known).clone();
    let existing = ctx
        .projection
        .turn_items
        .iter()
        .filter_map(TurnItem::known)
        .find(|existing| existing.id == known.id)
        .cloned();
    known.ordinal = existing
        .as_ref()
        .map_or_else(|| next_child_ordinal(&ctx.projection), |e| e.ordinal);
    if let Some(existing) = &existing {
        known.started_at = existing.started_at;
    }
    known.thread_id = thread_id.clone();
    known.run_id = None;
    known.provider_thread_id = None;
    known.provider_turn_id = None;
    known.parent_item_id = None;
    let tool_node = is_tool_call(&known.body)
        .then(|| known.native_item_ref.as_ref()?.native_id.clone())
        .flatten()
        .map(|native| ids::node_from_provider_item(&caps.driver, &native));
    known.node_id = Some(tool_node.clone().unwrap_or_else(|| root.clone()));
    let meta = Meta::thread(&ctx.projection.thread)
        .node(known.node_id.clone().expect("set above"))
        .driver(caps.driver.clone());
    if let Some(node_id) = tool_node {
        let known_node = ctx
            .projection
            .nodes
            .iter()
            .find(|n| n.id == node_id)
            .cloned();
        let status = node_status(known.status);
        if known_node.as_ref().is_none_or(|n| n.status != status) {
            ctx.emit(
                meta.clone(),
                EventBody::NodeUpdated(ExecutionNode {
                    id: node_id,
                    thread_id: thread_id.clone(),
                    run_id: None,
                    parent_node_id: Some(root.clone()),
                    root_node_id: root.clone(),
                    kind: NodeKind::ToolCall,
                    status,
                    counts_for_run: false,
                    provider_thread_id: None,
                    provider_turn_id: None,
                    native_item_ref: known.native_item_ref.clone(),
                    runtime_request_id: None,
                    checkpoint_scope_id: None,
                    started_at: known.started_at,
                    completed_at: known.completed_at,
                }),
            );
        }
    }
    if let Some(message) = message {
        let mut message = message.clone();
        message.thread_id = thread_id;
        message.run_id = None;
        message.node_id = Some(root);
        ctx.emit(meta.clone(), EventBody::MessageUpdated(Box::new(message)));
    }
    ctx.emit(meta, EventBody::TurnItemUpdated(known.into()));
    Ok(())
}

/// A subagent that ended leaves nothing running in its thread (`endToolCalls`).
fn settle_open_work(ctx: &mut Ctx, status: ItemStatus) {
    let call_status = match status {
        ItemStatus::Cancelled | ItemStatus::Interrupted => ItemStatus::Interrupted,
        _ => ItemStatus::Failed,
    };
    let now = ctx.now;
    let open: Vec<KnownTurnItem> = ctx
        .projection
        .turn_items
        .iter()
        .filter_map(TurnItem::known)
        .filter(|item| is_open(item.status))
        .cloned()
        .collect();
    for mut item in open {
        item.status = call_status;
        item.completed_at = Some(now);
        item.updated_at = now;
        if let Some(node) = item
            .node_id
            .as_ref()
            .and_then(|id| ctx.projection.nodes.iter().find(|n| &n.id == id))
            .filter(|node| node.kind == NodeKind::ToolCall)
            .cloned()
        {
            let meta = Meta::thread(&ctx.projection.thread).node(node.id.clone());
            ctx.emit(
                meta,
                EventBody::NodeUpdated(ExecutionNode {
                    status: node_status(call_status),
                    completed_at: Some(now),
                    ..node
                }),
            );
        }
        let meta = Meta::thread(&ctx.projection.thread);
        let meta = match &item.node_id {
            Some(node) => meta.node(node.clone()),
            None => meta,
        };
        ctx.emit(meta, EventBody::TurnItemUpdated(item.into()));
    }
}

/// `makeSubagentChildThread`: a copy of the parent that starts life as a provider's subagent.
fn child_thread(
    parent: &AppThread,
    id: &ThreadId,
    node_id: &NodeId,
    title: String,
    model_selection: ModelSelection,
    now: Timestamp,
) -> AppThread {
    AppThread {
        id: id.clone(),
        title,
        title_regeneration: Some(None),
        title_renamed: Some(false),
        created_by: Actor::Agent,
        creation_source: CreationSource::Provider,
        provider_instance_id: model_selection.instance_id.clone(),
        model_selection,
        linked_pull_request: Some(None),
        pull_requests: Some(vec![]),
        branch_pull_request: None,
        history_origin: None,
        active_provider_thread_id: None,
        delegated_from: None,
        lineage: ThreadLineage {
            parent_thread_id: Some(parent.id.clone()),
            relationship_to_parent: Some(ThreadRelationship::Subagent),
            root_thread_id: parent.lineage.root_thread_id.clone(),
            side_chat: None,
            workflow_step: None,
        },
        forked_from: Some(ThreadForkedFrom::Node {
            node_id: node_id.clone(),
        }),
        created_at: now,
        updated_at: now,
        archived_at: None,
        settled_override: Some(None),
        settled_at: Some(None),
        unsettled_at: None,
        snoozed_until: Some(None),
        snoozed_at: Some(None),
        last_snooze_wake_at: None,
        pinned_at: None,
        pin_order_key: None,
        active_order_key: None,
        auto_settle_disabled_at: None,
        guest_share: None,
        last_visited_at: Some(None),
        opens: None,
        deleted_at: None,
        ..parent.clone()
    }
}

/// The subagents a server restart left running, ended `cancelled` (`ProviderRuntimeRecoveryService`).
pub fn orphaned_subagents(parent: &ThreadProjection) -> Vec<SubagentReport> {
    parent
        .subagents
        .iter()
        .filter(|row| row.origin == SubagentOrigin::ProviderNative && is_open(row.status))
        .filter_map(|row| {
            Some(SubagentReport {
                run_id: row.run_id.clone()?,
                provider_turn_id: None,
                task_id: row.native_task_ref.as_ref()?.native_id.clone()?,
                owner_task_id: parent
                    .subagents
                    .iter()
                    .find(|owner| owner.id == row.parent_node_id)
                    .and_then(|owner| owner.native_task_ref.as_ref()?.native_id.clone()),
                title: row.title.clone(),
                prompt: row.prompt.clone(),
                model: row.model.clone(),
                status: ItemStatus::Cancelled,
                progress: row.progress.clone(),
                result: row.result.clone(),
                ordinal: 0,
            })
        })
        .collect()
}
