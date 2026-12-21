//! Subagents a provider starts on its own (Claude's `Agent` tool), as T3 projects them: a
//! `subagent` row, node and transcript card on the parent, and a hidden read-only child thread
//! holding the subagent's conversation (`updateClaudeSubagentNode`, `makeSubagentChildThread`,
//! `ProviderEventIngestor` `app_thread.created`).
//!
//! Claude uses one synthetic root. Codex has a provider thread and a root per provider turn.

mod provider_thread;

use kiln_protocol::ids::{self, NodeId, ProviderTurnId, RunId, ThreadId};
use kiln_protocol::orchestration::{
    Actor, AppThread, ConversationMessage, CreationSource, EventBody, ExecutionNode, InputIntent,
    ItemStatus, KnownTurnItem, MessageRole, ModelSelection, NativeRefStrength, NodeKind,
    ProviderRef, ProviderTurn, ProviderTurnStatus, Subagent, SubagentItem, SubagentOrigin,
    ThreadChange, ThreadProjection, ThreadRelationship, TurnItem, TurnItemBody, UserMessageItem,
};
use kiln_protocol::time::Timestamp;

use crate::ctx::{Ctx, Meta, Origin};
use crate::delegation::{child_thread, is_terminal, node_status, thread_title};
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
    pub run_id: Option<RunId>,
    pub native_thread: Option<NativeSubagentThread>,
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

/// The Codex child thread and the latest turn the adapter saw on it.
#[derive(Clone, Debug, PartialEq)]
pub struct NativeSubagentThread {
    pub id: String,
    pub spawn_item_id: String,
    pub effort: Option<String>,
    pub turn: Option<ProviderTurn>,
    pub recovering: bool,
}

impl SubagentReport {
    fn native_item_id(&self) -> String {
        if self.native_thread.is_some() {
            self.task_id.clone()
        } else {
            claude_item_id(&self.task_id)
        }
    }
}

fn claude_item_id(task_id: &str) -> String {
    format!("task:{task_id}")
}

/// The subagent node for the Claude adapter's task id.
pub fn native_subagent_node(caps: &Caps, task_id: &str) -> NodeId {
    ids::node_from_provider_item(&caps.driver, &claude_item_id(task_id))
}

fn child_root_node(caps: &Caps, native_item_id: &str) -> NodeId {
    ids::node_from_provider_item(&caps.driver, &format!("{native_item_id}:thread-root"))
}

fn row_for_task<'a>(projection: &'a ThreadProjection, task_id: &str) -> Option<&'a Subagent> {
    projection.subagents.iter().find(|row| {
        row.origin == SubagentOrigin::ProviderNative
            && row
                .native_task_ref
                .as_ref()
                .and_then(|reference| reference.native_id.as_deref())
                == Some(task_id)
    })
}

/// The child thread an input writes to, so the caller can load (and lock) it: the row's, or,
/// for a subagent the parent has not seen, one derived from the launching run's provider thread.
pub fn subagent_child_thread(
    input: &SubagentInput,
    parent: &ThreadProjection,
    caps: &Caps,
) -> Option<ThreadId> {
    match input {
        SubagentInput::Updated(report) => {
            child_thread_id(caps, report, row_for_task(parent, &report.task_id), parent)
        }
        SubagentInput::Item { task_id, .. } => {
            row_for_task(parent, task_id)?.child_thread_id.clone()
        }
    }
}

/// The known row's child thread, else one derived from the launching run's provider thread.
fn child_thread_id(
    caps: &Caps,
    report: &SubagentReport,
    known: Option<&Subagent>,
    parent: &ThreadProjection,
) -> Option<ThreadId> {
    if let Some(known) = known {
        return known.child_thread_id.clone();
    }
    if let Some(native) = &report.native_thread {
        return Some(ids::subagent_thread(&caps.driver, &native.id));
    }
    let run = parent
        .runs
        .iter()
        .find(|run| Some(&run.id) == report.run_id.as_ref())?;
    let provider_thread = run.provider_thread_id.as_ref()?;
    Some(ids::subagent_thread(
        &caps.driver,
        &format!("{provider_thread}:{}", report.task_id),
    ))
}

/// The provider-native subagent threads: read-only, they take no messages
/// (`isProviderNativeSubagentThread`).
pub fn is_provider_native_subagent_thread(thread: &AppThread) -> bool {
    thread.lineage.relationship_to_parent == Some(ThreadRelationship::Subagent)
        && thread.creation_source == CreationSource::Provider
}

/// A request on the owning thread can keep waiting after its root run finishes.
pub fn is_native_subagent_request(projection: &ThreadProjection, node: &ExecutionNode) -> bool {
    matches!(
        node.kind,
        NodeKind::ApprovalRequest | NodeKind::UserInputRequest
    ) && native_subagent_parent(projection, node.parent_node_id.as_ref())
}

pub(crate) fn native_subagent_parent(
    projection: &ThreadProjection,
    parent_node: Option<&NodeId>,
) -> bool {
    parent_node.is_some_and(|parent| {
        projection
            .subagents
            .iter()
            .any(|row| row.origin == SubagentOrigin::ProviderNative && &row.id == parent)
    })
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
            let child = child
                .filter(|child| {
                    row_for_task(parent, task_id).and_then(|row| row.child_thread_id.as_ref())
                        == Some(&child.thread.id)
                })
                .ok_or_else(|| {
                    Rejection::Invalid(format!("Subagent {task_id} has no child thread."))
                })?;
            let mut ctx = Ctx::new(child.clone(), caps, now, Origin::Provider, ids);
            child_item(&mut ctx, task_id, item, message.as_ref())?;
            Ok(ctx.finish())
        }
    }
}

/// A strong reference to the provider's native id.
fn native_ref(caps: &Caps, native_id: impl Into<String>) -> ProviderRef {
    ProviderRef {
        driver: caps.driver.clone(),
        native_id: Some(native_id.into()),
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
    let native_item_id = report.native_item_id();
    let node_id = ids::node_from_provider_item(&caps.driver, &native_item_id);
    let known = row_for_task(parent, &report.task_id);
    let native = report.native_thread.as_ref();
    if native.is_some_and(|native| native.recovering)
        && known.is_some_and(|row| is_terminal(row.status))
        && child.is_none_or(|child| {
            !child
                .provider_turns
                .iter()
                .any(|turn| turn.status == ProviderTurnStatus::Running)
        })
    {
        return Ok(Plan {
            events: vec![],
            effects: vec![],
            cancel_unsettled: None,
        });
    }
    let run_id = if native.is_some() {
        report.run_id.clone().or_else(|| known?.run_id.clone())
    } else {
        known
            .as_ref()
            .and_then(|row| row.run_id.clone())
            .or_else(|| report.run_id.clone())
    };
    let run = run_id
        .as_ref()
        .map(|id| {
            parent
                .runs
                .iter()
                .find(|run| &run.id == id)
                .ok_or_else(|| Rejection::RunNotFound(id.clone()))
        })
        .transpose()?;
    let provider_turn_id = report.provider_turn_id.clone().or_else(|| {
        let row = known?;
        let node = parent
            .nodes
            .iter()
            .find(|node| node.id == row.parent_node_id)?;
        node.provider_turn_id.clone()
    });
    let parent_turn = parent
        .provider_turns
        .iter()
        .find(|turn| Some(&turn.id) == provider_turn_id.as_ref());
    let root_node_id = run
        .and_then(|run| run.root_node_id.clone())
        .or_else(|| parent_turn.map(|turn| turn.node_id.clone()))
        .or_else(|| known.map(|row| row.parent_node_id.clone()))
        .ok_or_else(|| Rejection::Invalid("The subagent's parent turn has no root node.".into()))?;
    let parent_provider_thread_id = run
        .and_then(|run| run.provider_thread_id.clone())
        .or_else(|| parent_turn.map(|turn| turn.provider_thread_id.clone()))
        .or_else(|| parent.thread.active_provider_thread_id.clone());
    let child_thread_id = child_thread_id(caps, report, known, parent).ok_or_else(|| {
        Rejection::Invalid("The subagent's parent has no provider thread.".into())
    })?;
    let child_provider_thread_id =
        native.map(|native| ids::provider_thread(&caps.driver, None, &native.id));
    // Only this parent's own provider-run subagent is ever written through here.
    if let Some(existing) = child
        && (!is_provider_native_subagent_thread(&existing.thread)
            || existing.thread.lineage.parent_thread_id.as_ref() != Some(&parent.thread.id))
    {
        return Err(Rejection::Invalid(format!(
            "Thread {child_thread_id} is not a subagent of {}.",
            parent.thread.id
        )));
    }
    let child_root = child_root_node(caps, &native_item_id);
    let model_selection = ModelSelection {
        instance_id: parent.thread.provider_instance_id.clone(),
        model: report
            .model
            .clone()
            .unwrap_or_else(|| parent.thread.model_selection.model.clone()),
        options: native
            .and_then(|native| native.effort.as_ref())
            .map(|effort| serde_json::json!([{"id": "reasoningEffort", "value": effort}]))
            .or_else(|| {
                native
                    .filter(|native| native.recovering)
                    .and(child)?
                    .thread
                    .model_selection
                    .options
                    .clone()
            }),
    };
    let owner_node = report
        .owner_task_id
        .as_deref()
        .map(|owner| native_subagent_node(caps, owner));
    let running = !is_terminal(report.status);
    let reopened = native.is_some() && running && known.is_some_and(|row| is_terminal(row.status));
    let started_at = known
        .as_ref()
        .filter(|_| !reopened)
        .and_then(|row| row.started_at)
        .unwrap_or(now);
    let completed_at = (!running).then(|| {
        known
            .as_ref()
            .and_then(|row| row.completed_at)
            .unwrap_or(now)
    });
    let row = Subagent {
        id: node_id.clone(),
        thread_id: parent.thread.id.clone(),
        run_id: run_id.clone(),
        parent_node_id: owner_node.clone().unwrap_or_else(|| root_node_id.clone()),
        origin: SubagentOrigin::ProviderNative,
        created_by: Actor::Agent,
        driver: caps.driver.clone(),
        provider_instance_id: parent.thread.provider_instance_id.clone(),
        provider_thread_id: child_provider_thread_id.clone(),
        child_thread_id: Some(child_thread_id.clone()),
        remote_child: None,
        native_task_ref: Some(native_ref(caps, report.task_id.as_str())),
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
    let lifecycle_changed = known.is_none_or(|k| {
        k.status != report.status
            || k.parent_node_id != row.parent_node_id
            || k.run_id != row.run_id
    });
    let card_native_id = if native.is_some() {
        native_item_id
    } else {
        format!("{native_item_id}:subagent")
    };
    let item_id = ids::turn_item_from_provider_item(&caps.driver, &card_native_id);
    let existing_item = parent
        .turn_items
        .iter()
        .filter_map(TurnItem::known)
        .find(|item| item.id == item_id);
    let provider_turn_id = if native.is_none() {
        existing_item
            .and_then(|item| item.provider_turn_id.clone())
            .or(provider_turn_id)
    } else {
        provider_turn_id
    };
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
            ctx.projection
        }
        None => {
            let thread = AppThread {
                title_renamed: Some(false),
                active_provider_thread_id: child_provider_thread_id.clone(),
                created_by: Actor::Agent,
                creation_source: CreationSource::Provider,
                provider_instance_id: model_selection.instance_id.clone(),
                model_selection: model_selection.clone(),
                ..child_thread(&parent.thread, &child_thread_id, &node_id, title, now)
            };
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
            ctx.projection
        }
    };

    // 2-3. The parent's subagent node (when its lifecycle moved) and row.
    let mut parent_ctx = Ctx::new(parent.clone(), caps, now, Origin::Provider, ids);
    let meta = Meta {
        run_id: run_id.clone(),
        ..Meta::thread(&parent.thread)
            .node(node_id.clone())
            .driver(caps.driver.clone())
    };
    let item_ref = native_ref(
        caps,
        native.map_or(report.task_id.as_str(), |native| &native.spawn_item_id),
    );
    if lifecycle_changed {
        parent_ctx.emit(
            meta.clone(),
            EventBody::NodeUpdated(ExecutionNode {
                id: node_id.clone(),
                thread_id: parent.thread.id.clone(),
                run_id: run_id.clone(),
                parent_node_id: Some(row.parent_node_id.clone()),
                root_node_id: root_node_id.clone(),
                kind: NodeKind::Subagent,
                status: node_status(report.status),
                counts_for_run: false,
                provider_thread_id: child_provider_thread_id
                    .clone()
                    .or_else(|| parent_provider_thread_id.clone()),
                provider_turn_id: provider_turn_id.clone(),
                native_item_ref: Some(item_ref.clone()),
                runtime_request_id: None,
                checkpoint_scope_id: None,
                started_at: Some(started_at),
                completed_at,
            }),
        );
    }
    if native.is_none() {
        parent_ctx.emit(
            meta.clone(),
            EventBody::SubagentUpdated(Box::new(row.clone())),
        );
    }
    events.extend(parent_ctx.take_events());
    let parent_projection = parent_ctx.projection;

    // 3-4. The child's root node, the open work a finished subagent leaves, and its prompt.
    let child_meta = Meta::thread(&child_projection.thread)
        .node(child_root.clone())
        .driver(caps.driver.clone());
    let mut child_ctx = Ctx::new(child_projection, caps, now, Origin::Provider, ids);
    if let Some(native) = native {
        provider_thread::project(
            &mut child_ctx,
            native,
            &child_root,
            &row,
            parent_provider_thread_id.as_ref().map(|id| {
                let session = parent
                    .provider_threads
                    .iter()
                    .find(|thread| &thread.id == id)
                    .and_then(|thread| thread.provider_session_id.clone());
                provider_thread::Launch {
                    forked_from: kiln_protocol::orchestration::ProviderThreadForkedFrom {
                        provider_thread_id: id.clone(),
                        provider_turn_id: provider_turn_id.clone(),
                        checkpoint_id: None,
                    },
                    session_id: session,
                }
            }),
        );
    } else if lifecycle_changed {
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
                native_item_ref: Some(native_ref(caps, report.task_id.as_str())),
                runtime_request_id: None,
                checkpoint_scope_id: None,
                started_at: Some(started_at),
                completed_at,
            }),
        );
    }
    if !running
        && native.is_none_or(|native| {
            native
                .turn
                .as_ref()
                .is_none_or(|turn| turn.status != ProviderTurnStatus::Running)
        })
    {
        settle_open_work(&mut child_ctx, report.status);
    }
    if known.is_none() && (native.is_none() || !report.prompt.is_empty()) {
        prompt(&mut child_ctx, caps, report, &parent.thread.id, &child_root);
    }
    let child_provider = child_provider_thread_id
        .as_ref()
        .and_then(|id| {
            child_ctx
                .projection
                .provider_threads
                .iter()
                .find(|thread| &thread.id == id)
        })
        .cloned();
    let child_events = child_ctx.take_events();

    // 5. The parent's transcript card.
    let mut parent_ctx = Ctx::new(parent_projection, caps, now, Origin::Provider, ids);
    if let Some(provider) = child_provider
        && !parent_ctx.projection.provider_threads.contains(&provider)
    {
        parent_ctx.emit(
            meta.clone(),
            EventBody::ProviderThreadUpdated(Box::new(provider)),
        );
    }
    if native.is_some() {
        parent_ctx.emit(
            meta.clone(),
            EventBody::SubagentUpdated(Box::new(row.clone())),
        );
    }
    let ordinal = existing_item.map_or_else(
        || {
            run.map_or_else(
                || {
                    parent_turn.map_or(100, |turn| {
                        next_provider_turn_ordinal(&parent_ctx.projection, turn)
                    })
                },
                |run| next_turn_item_ordinal(&parent_ctx.projection, run),
            )
        },
        |item| item.ordinal,
    );
    let item = KnownTurnItem {
        deferred_work: None,
        tool_non_execution_kind: None,
        tool_surface: None,
        tool_icon: None,
        tool_source: None,
        id: item_id,
        thread_id: parent.thread.id.clone(),
        run_id,
        node_id: Some(node_id.clone()),
        provider_thread_id: child_provider_thread_id.or(parent_provider_thread_id),
        provider_turn_id,
        native_item_ref: if native.is_some() {
            row.native_task_ref.clone()
        } else {
            Some(item_ref)
        },
        parent_item_id: None,
        ordinal,
        status: report.status,
        title: report.title.clone(),
        started_at: Some(started_at),
        completed_at,
        updated_at: now,
        body: TurnItemBody::Subagent(SubagentItem {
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
    };
    parent_ctx.emit(meta, EventBody::TurnItemUpdated(item.into()));

    events.extend(child_events);
    events.extend(parent_ctx.take_events());
    Ok(Plan {
        events,
        effects: vec![],
        cancel_unsettled: None,
    })
}

fn next_provider_turn_ordinal(projection: &ThreadProjection, turn: &ProviderTurn) -> u64 {
    projection
        .turn_items
        .iter()
        .filter_map(TurnItem::known)
        .filter(|item| item.provider_turn_id.as_ref() == Some(&turn.id))
        .map(|item| item.ordinal + 1)
        .max()
        .unwrap_or(turn.ordinal * 100 + 1)
}

/// The subagent's prompt opens its child thread (`makeSubagentConversationArtifacts`).
fn prompt(
    ctx: &mut Ctx,
    caps: &Caps,
    report: &SubagentReport,
    parent_id: &ThreadId,
    root: &NodeId,
) {
    let native = format!("{}:prompt", report.native_item_id());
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
    let body = TurnItemBody::UserMessage(UserMessageItem {
        created_by: Actor::Agent,
        creation_source: CreationSource::Provider,
        message_id: message_id.clone(),
        scheduled_task_id: None,
        sender_thread_id: Some(parent_id.clone()),
        linked_sender: None,
        idle_compaction: None,
        workflow_script: Some(false),
        fresh_context: None,
        input_intent: InputIntent::TurnStart,
        text: report.prompt.clone(),
        text_omitted: None,
        context: None,
        attachments: vec![],
        model_switch: None,
    });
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
        provider_thread_id: ctx.projection.thread.active_provider_thread_id.clone(),
        provider_turn_id: None,
        native_item_ref: Some(native_ref(caps, native)),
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
    let provider_turn = known.provider_turn_id.as_ref().and_then(|id| {
        ctx.projection
            .provider_turns
            .iter()
            .find(|turn| &turn.id == id)
    });
    let new_ordinal = provider_turn.map_or_else(
        || next_child_ordinal(&ctx.projection),
        |turn| next_provider_turn_ordinal(&ctx.projection, turn),
    );
    let root = provider_turn.map_or_else(
        || child_root_node(caps, &claude_item_id(task_id)),
        |turn| turn.node_id.clone(),
    );
    let provider_thread_id = provider_turn.map(|turn| turn.provider_thread_id.clone());
    let provider_turn_id = provider_turn.map(|turn| turn.id.clone());
    let thread_id = ctx.projection.thread.id.clone();
    let mut known = (**known).clone();
    let existing = ctx
        .projection
        .turn_items
        .iter()
        .filter_map(TurnItem::known)
        .find(|existing| existing.id == known.id)
        .cloned();
    known.ordinal = existing.as_ref().map_or(new_ordinal, |item| item.ordinal);
    if let Some(existing) = &existing {
        known.started_at = existing.started_at;
    }
    known.thread_id = thread_id.clone();
    known.run_id = None;
    known.provider_thread_id = provider_thread_id.clone();
    known.provider_turn_id = provider_turn_id.clone();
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
                    provider_thread_id,
                    provider_turn_id,
                    native_item_ref: known.native_item_ref.clone(),
                    runtime_request_id: None,
                    checkpoint_scope_id: None,
                    started_at: known.started_at,
                    completed_at: known.completed_at,
                }),
            );
        }
    }
    if let TurnItemBody::UserMessage(body) = &mut known.body {
        body.sender_thread_id = ctx.projection.thread.lineage.parent_thread_id.clone();
    }
    if let Some(message) = message {
        let mut message = message.clone();
        message.thread_id = thread_id;
        message.run_id = None;
        message.node_id = Some(root);
        if message.role == MessageRole::User {
            message.sender_thread_id = ctx.projection.thread.lineage.parent_thread_id.clone();
        }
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
        .filter(|item| !is_terminal(item.status) && !matches!(item.body, TurnItemBody::Subagent(_)))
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
        let meta = Meta {
            node_id: item.node_id.clone(),
            ..Meta::thread(&ctx.projection.thread)
        };
        ctx.emit(meta, EventBody::TurnItemUpdated(item.into()));
    }
}

/// The subagents a server restart left running, ended `cancelled` (`ProviderRuntimeRecoveryService`).
pub fn orphaned_subagents(parent: &ThreadProjection) -> Vec<SubagentReport> {
    parent
        .subagents
        .iter()
        .filter(|row| {
            row.origin == SubagentOrigin::ProviderNative
                && (!is_terminal(row.status)
                    || row.driver.as_str() == "codex" && row.provider_thread_id.is_some())
        })
        .filter_map(|row| {
            Some(SubagentReport {
                run_id: row.run_id.clone(),
                native_thread: if row.driver.as_str() == "codex" && row.provider_thread_id.is_some()
                {
                    let native = row.native_task_ref.as_ref()?.native_id.as_deref()?;
                    let (spawn_item_id, id) = native.rsplit_once(':')?;
                    Some(NativeSubagentThread {
                        id: id.into(),
                        spawn_item_id: spawn_item_id.into(),
                        effort: None,
                        turn: None,
                        recovering: true,
                    })
                } else {
                    None
                },
                provider_turn_id: parent
                    .nodes
                    .iter()
                    .find(|node| node.id == row.id)
                    .and_then(|node| node.provider_turn_id.clone()),
                task_id: row.native_task_ref.as_ref()?.native_id.clone()?,
                owner_task_id: parent
                    .subagents
                    .iter()
                    .find(|owner| owner.id == row.parent_node_id)
                    .and_then(|owner| owner.native_task_ref.as_ref()?.native_id.clone()),
                title: row.title.clone(),
                prompt: row.prompt.clone(),
                model: row.model.clone(),
                status: if is_terminal(row.status) {
                    row.status
                } else {
                    ItemStatus::Cancelled
                },
                progress: row.progress.clone(),
                result: row.result.clone(),
                ordinal: 0,
            })
        })
        .collect()
}
