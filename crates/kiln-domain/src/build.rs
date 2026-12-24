//! Constructors for the entities a run is made of. They exist so the immediate, queued and
//! queued-start paths write identical shapes.

use kiln_protocol::ids as derive;
use kiln_protocol::ids::{
    CheckpointScopeId, NodeId, ProviderThreadId, RunAttemptId, RunId, TurnItemId, checkpoint_scope,
};
use kiln_protocol::orchestration::{
    ConversationMessage, ExecutionNode, InputIntent, ItemStatus, KnownTurnItem, MessageDispatch,
    MessageRole, ModelSelection, NodeKind, NodeStatus, ProviderThread, ProviderThreadStatus, Run,
    RunAttempt, RunAttemptReason, RunAttemptStatus, RunStatus, Subagent, ThreadProjection,
    TurnItem, TurnItemBody, UserMessageItem,
};
use kiln_protocol::time::Timestamp;

use crate::ctx::Ctx;

/// The identity every run of the thread gets from its ordinal.
pub(crate) struct RunIds {
    pub run: RunId,
    pub attempt: RunAttemptId,
    pub root_node: NodeId,
}

impl RunIds {
    pub fn new(projection: &ThreadProjection, ordinal: u64) -> Self {
        let run = derive::run(&projection.thread.id, ordinal);
        Self {
            attempt: derive::run_attempt(&run, 1),
            root_node: derive::root_node(&run),
            run,
        }
    }
}

pub(crate) fn root_scope_id(projection: &ThreadProjection) -> CheckpointScopeId {
    checkpoint_scope(&projection.thread.id, "root")
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn new_run(
    projection: &ThreadProjection,
    ids: &RunIds,
    ordinal: u64,
    status: RunStatus,
    model_selection: ModelSelection,
    provider_thread_id: ProviderThreadId,
    message: &MessageDispatch,
    now: Timestamp,
) -> Run {
    Run {
        id: ids.run.clone(),
        thread_id: projection.thread.id.clone(),
        ordinal,
        provider_instance_id: model_selection.instance_id.clone(),
        model_selection,
        provider_thread_id: Some(provider_thread_id),
        user_message_id: message.message_id.clone(),
        root_node_id: Some(ids.root_node.clone()),
        active_attempt_id: Some(ids.attempt.clone()),
        status,
        queue_position: Some(None),
        queue_held: None,
        explicit_queue: (message.explicit_queue == Some(true)).then_some(true),
        steer_when_ready_run_id: None,
        requested_at: now,
        started_at: None,
        completed_at: None,
        checkpoint_id: None,
        context_handoff_id: None,
        restart_continuation_of_run_id: None,
        manual_continuation_of_run_id: None,
        usage_limit_continuation_of_run_id: None,
        delegated_task_id: continued_task(projection, message),
        work_started_at: None,
        restart_cancelled_background_work: None,
        source_plan_ref: None,
        delegated_completion: None,
        workspace_preparation: None,
        fresh_context: (message.fresh_context == Some(true)).then_some(true),
        output_schema: message.output_schema.clone(),
        output: None,
    }
}

/// A run the thread queues for itself continues the task of the run that sent it, and a restart
/// continuation the task of the run it continues (`continuedTaskId`).
fn continued_task(projection: &ThreadProjection, message: &MessageDispatch) -> Option<NodeId> {
    let thread_id = &projection.thread.id;
    projection
        .runs
        .iter()
        .find(|run| match &message.restart_continuation_of_run_id {
            Some(id) => &run.id == id,
            None => {
                message.sender_thread_id.as_ref() == Some(thread_id) && crate::query::is_active(run)
            }
        })
        .and_then(|run| run.delegated_task_id.clone())
}

pub(crate) fn new_attempt(run: &Run, ids: &RunIds) -> RunAttempt {
    RunAttempt {
        id: ids.attempt.clone(),
        native_thread_id: None,
        run_id: run.id.clone(),
        attempt_ordinal: 1,
        root_node_id: ids.root_node.clone(),
        provider_instance_id: run.provider_instance_id.clone(),
        provider_thread_id: run
            .provider_thread_id
            .clone()
            .expect("a new run has a provider thread"),
        provider_turn_id: None,
        reason: RunAttemptReason::Initial,
        status: RunAttemptStatus::Pending,
        started_at: None,
        completed_at: None,
        started_modes: None,
    }
}

pub(crate) fn new_root_node(
    run: &Run,
    ids: &RunIds,
    checkpoint_scope_id: Option<CheckpointScopeId>,
) -> ExecutionNode {
    ExecutionNode {
        id: ids.root_node.clone(),
        thread_id: run.thread_id.clone(),
        run_id: Some(run.id.clone()),
        parent_node_id: None,
        root_node_id: ids.root_node.clone(),
        kind: NodeKind::RootTurn,
        status: NodeStatus::Pending,
        counts_for_run: true,
        provider_thread_id: run.provider_thread_id.clone(),
        provider_turn_id: None,
        native_item_ref: None,
        runtime_request_id: None,
        checkpoint_scope_id,
        started_at: None,
        completed_at: None,
    }
}

pub(crate) fn new_message(
    projection: &ThreadProjection,
    run: &Run,
    message: &MessageDispatch,
    follows_thread_selection: bool,
    now: Timestamp,
) -> ConversationMessage {
    ConversationMessage {
        notification: message.notification.clone(),
        created_by: message.created_by,
        creation_source: message.creation_source,
        scheduled_task_id: message.scheduled_task_id.clone(),
        follows_thread_selection: follows_thread_selection.then_some(true),
        sender_thread_id: message.sender_thread_id.clone(),
        linked_sender: message.linked_sender.clone(),
        idle_compaction: message.idle_compaction,
        workflow_script: None,
        id: message.message_id.clone(),
        thread_id: projection.thread.id.clone(),
        run_id: Some(run.id.clone()),
        node_id: run.root_node_id.clone(),
        role: MessageRole::User,
        text: message.text.clone(),
        context: message.context.clone(),
        attachments: message.attachments.clone(),
        streaming: false,
        created_at: now,
        updated_at: now,
        delegated_completion: message.delegated_completion.clone(),
    }
}

/// A turn item of `run` on its root node, in the run's provider thread. Callers adjust the
/// fields that differ (node, parent, title, native ref) on the returned item.
pub(crate) fn run_item(
    run: &Run,
    id: TurnItemId,
    ordinal: u64,
    status: ItemStatus,
    now: Timestamp,
    body: TurnItemBody,
) -> KnownTurnItem {
    let finished = !matches!(
        status,
        ItemStatus::Idle | ItemStatus::Pending | ItemStatus::Running | ItemStatus::Waiting
    );
    KnownTurnItem {
        deferred_work: None,
        tool_non_execution_kind: None,
        tool_surface: None,
        tool_icon: None,
        tool_source: None,
        id,
        thread_id: run.thread_id.clone(),
        run_id: Some(run.id.clone()),
        node_id: run.root_node_id.clone(),
        provider_thread_id: run.provider_thread_id.clone(),
        provider_turn_id: None,
        native_item_ref: None,
        parent_item_id: None,
        ordinal,
        status,
        title: None,
        started_at: Some(now),
        completed_at: finished.then_some(now),
        updated_at: now,
        body,
    }
}

/// The transcript row of a user message in `run`. `tasks` are the thread's delegated tasks, which
/// name a delegated-completion wake's notification.
pub(crate) fn user_turn_item(
    message: &ConversationMessage,
    tasks: &[Subagent],
    run: &Run,
    provider_thread_id: Option<ProviderThreadId>,
    intent: InputIntent,
    ordinal: u64,
    now: Timestamp,
) -> TurnItem {
    let mut item = run_item(
        run,
        derive::user_turn_item(&message.id),
        ordinal,
        ItemStatus::Completed,
        now,
        TurnItemBody::UserMessage(UserMessageItem {
            created_by: message.created_by,
            creation_source: message.creation_source,
            message_id: message.id.clone(),
            scheduled_task_id: message.scheduled_task_id.clone(),
            sender_thread_id: message.sender_thread_id.clone(),
            linked_sender: message.linked_sender.clone(),
            idle_compaction: message.idle_compaction,
            workflow_script: None,
            fresh_context: run.fresh_context,
            input_intent: intent,
            text: message.text.clone(),
            text_omitted: None,
            context: message.context.clone(),
            attachments: message.attachments.clone(),
            model_switch: None,
        }),
    );
    item.provider_thread_id = provider_thread_id;
    // A delegated-completion wake or a message that carries a notification (a provider-started
    // turn) shows as a notification; the provider still gets the text (`notificationTurnItem`).
    if let Some(completion) = &message.delegated_completion {
        item.body = TurnItemBody::Notification(crate::delegation::completion_notification(
            completion, tasks,
        ));
    } else if let Some(notification) = &message.notification {
        item.body = TurnItemBody::Notification(notification.clone());
    }
    item.into()
}

/// A provider thread nobody owns yet: it reserves the seat `pending:<seat>` (the run's id, for the
/// run that asked for it) for a conversation on the picked instance.
pub(crate) fn placeholder_provider_thread(
    ctx: &Ctx,
    seat: &str,
    session: bool,
    ordinal: Option<u64>,
    model_selection: &ModelSelection,
) -> ProviderThread {
    let instance = &model_selection.instance_id;
    let driver = ctx.caps.driver_of(instance);
    ProviderThread {
        id: derive::provider_thread(driver, None, &format!("pending:{seat}")),
        driver: driver.clone(),
        provider_instance_id: instance.clone(),
        provider_session_id: session.then(|| ctx.caps.session_of(instance).clone()),
        app_thread_id: Some(ctx.projection.thread.id.clone()),
        owner_node_id: None,
        native_thread_ref: None,
        native_conversation_head_ref: None,
        status: ProviderThreadStatus::NotLoaded,
        first_run_ordinal: ordinal,
        last_run_ordinal: ordinal,
        handoff_ids: vec![],
        forked_from: None,
        pending_background_tasks: None,
        context_usage: None,
        native_metadata: None,
        goal: None,
        created_at: ctx.now,
        updated_at: ctx.now,
    }
}
