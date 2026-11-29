//! `delegated_task.request`: the parent run hands a task to a new child thread
//! (`dispatchDelegatedTaskRequest`).

use serde_json::json;
use t3_protocol::ids::{self, NodeId};
use t3_protocol::orchestration::{
    AppThread, Command, EventBody, ExecutionNode, ItemStatus, MessageDispatch, NodeKind,
    NodeStatus, Subagent, SubagentItem, SubagentOrigin, ThreadForkedFrom, ThreadLineage,
    ThreadProjection, ThreadRelationship, TurnItemBody,
};
use t3_protocol::time::Timestamp;

use crate::build::run_item;
use crate::ctx::{Ctx, Meta, Origin};
use crate::decide::dispatch_message;
use crate::projection::empty_projection;
use crate::query::{is_active, next_turn_item_ordinal, stop_reached};
use crate::{Caps, IdSource, Plan, Rejection};

/// The one place this module reads the command's payload.
pub(crate) fn request(
    command: &Command,
    parent: Option<&ThreadProjection>,
    caps: &Caps,
    now: Timestamp,
    ids: &mut dyn IdSource,
) -> Result<Plan, Rejection> {
    let Command::DelegatedTaskRequest {
        created_by,
        creation_source,
        command_id,
        parent_thread_id,
        parent_run_id,
        parent_node_id,
        task,
        title,
        model_selection,
        runtime_mode,
        interaction_mode,
        workspace_strategy,
        completion_wake,
        created_at,
    } = command
    else {
        unreachable!("request is called for delegated_task.request");
    };
    let parent = parent.ok_or_else(|| Rejection::ThreadNotFound(parent_thread_id.clone()))?;
    if parent.thread.deleted_at.is_some() {
        return Err(Rejection::ThreadDeleted(parent_thread_id.clone()));
    }
    let run = parent
        .runs
        .iter()
        .find(|run| &run.id == parent_run_id)
        .filter(|run| is_active(run))
        .ok_or_else(|| Rejection::Invalid(format!("Parent run {parent_run_id} is not active.")))?;
    if stop_reached(parent, run) {
        return Err(Rejection::Invalid(format!(
            "Parent run {parent_run_id} is stopping."
        )));
    }
    let node = parent
        .nodes
        .iter()
        .find(|node| &node.id == parent_node_id)
        .filter(|node| node.run_id.as_ref() == Some(&run.id) && run.root_node_id.is_some())
        .ok_or_else(|| {
            Rejection::Invalid(format!(
                "Parent node {parent_node_id} is not part of active run {}.",
                run.id
            ))
        })?;
    let _ = node;

    let now = created_at.unwrap_or(now);
    let task_node_id = ids::delegated_task_node(command_id);
    let child_thread_id = ids::delegated_task_thread(command_id);
    let run = run.clone();

    // 1. The child thread exists first, so the events read in the order the TS server writes.
    let child_title = thread_title(
        &parent.thread.title,
        title.as_deref(),
        task,
        parent.subagents.len() + 1,
    );
    let mut child_thread = child_thread(
        &parent.thread,
        &child_thread_id,
        &task_node_id,
        child_title.clone(),
        now,
    );
    child_thread.created_by = *created_by;
    child_thread.creation_source = *creation_source;
    child_thread.provider_instance_id = model_selection.instance_id.clone();
    child_thread.model_selection = model_selection.clone();
    child_thread.runtime_mode = *runtime_mode;
    child_thread.interaction_mode = *interaction_mode;
    if workspace_strategy.is_some() {
        child_thread.branch = None;
        child_thread.worktree_path = None;
    }
    let mut child_ctx = Ctx::new(
        empty_projection(child_thread.clone(), now),
        caps,
        now,
        Origin::Command(command_id.clone()),
        ids,
    );
    child_ctx.emit(
        Meta::thread(&child_thread).driver(caps.driver.clone()),
        EventBody::ThreadCreated(Box::new(child_thread)),
    );
    let mut events = child_ctx.take_events();
    let child_projection = child_ctx.projection.clone();
    drop(child_ctx);

    // 2. The parent records the task: its node, the subagent row and the transcript item.
    let task_row = Subagent {
        id: task_node_id.clone(),
        thread_id: parent_thread_id.clone(),
        run_id: Some(run.id.clone()),
        parent_node_id: parent_node_id.clone(),
        origin: SubagentOrigin::AppOwned,
        created_by: *created_by,
        driver: caps.driver.clone(),
        provider_instance_id: model_selection.instance_id.clone(),
        provider_thread_id: None,
        child_thread_id: Some(child_thread_id.clone()),
        remote_child: None,
        native_task_ref: None,
        prompt: task.clone(),
        title: title.clone(),
        model: Some(model_selection.model.clone()),
        model_selection: Some(model_selection.clone()),
        executed_model: None,
        completion_wake: *completion_wake,
        completion_delivery: None,
        cancelled_run_id: None,
        status: ItemStatus::Running,
        progress: None,
        workflow: None,
        result: None,
        started_at: Some(now),
        completed_at: None,
        updated_at: now,
        prompt_omitted: None,
        result_omitted: None,
    };
    let task_node = ExecutionNode {
        id: task_node_id.clone(),
        thread_id: parent_thread_id.clone(),
        run_id: Some(run.id.clone()),
        parent_node_id: Some(parent_node_id.clone()),
        root_node_id: run.root_node_id.clone().expect("checked above"),
        kind: NodeKind::Subagent,
        status: NodeStatus::Running,
        counts_for_run: false,
        provider_thread_id: None,
        provider_turn_id: None,
        native_item_ref: None,
        runtime_request_id: None,
        checkpoint_scope_id: None,
        started_at: Some(now),
        completed_at: None,
    };
    let mut parent_ctx = Ctx::new(
        parent.clone(),
        caps,
        now,
        Origin::Command(command_id.clone()),
        ids,
    );
    let meta = Meta::run(&run)
        .node(task_node_id.clone())
        .driver(caps.driver.clone());
    let meta = Meta {
        provider_instance_id: Some(model_selection.instance_id.clone()),
        ..meta
    };
    let provider_turn = parent
        .attempts
        .iter()
        .find(|attempt| Some(&attempt.id) == run.active_attempt_id.as_ref())
        .and_then(|_| {
            parent.provider_turns.iter().find(|turn| {
                turn.run_attempt_id.is_some() && turn.run_attempt_id == run.active_attempt_id
            })
        })
        .map(|turn| turn.id.clone());
    let ordinal = next_turn_item_ordinal(&parent_ctx.projection, &run);
    let mut item = run_item(
        &run,
        ids::delegated_task_turn_item(command_id),
        ordinal,
        ItemStatus::Running,
        now,
        TurnItemBody::Subagent(SubagentItem {
            subagent_id: task_node_id.clone(),
            origin: SubagentOrigin::AppOwned,
            driver: caps.driver.clone(),
            provider_instance_id: model_selection.instance_id.clone(),
            child_thread_id: Some(child_thread_id.clone()),
            remote_child: None,
            prompt: task.clone(),
            progress: None,
            result: None,
            prompt_omitted: None,
            result_omitted: None,
        }),
    );
    item.node_id = Some(task_node_id.clone());
    item.provider_turn_id = provider_turn;
    item.title = Some(title.clone().unwrap_or(child_title));
    parent_ctx.emit(meta.clone(), EventBody::NodeUpdated(task_node));
    parent_ctx.emit(meta.clone(), EventBody::SubagentUpdated(Box::new(task_row)));
    parent_ctx.emit(meta, EventBody::TurnItemUpdated(item.into()));
    events.extend(parent_ctx.take_events());
    let mut effects = parent_ctx.finish().effects;

    // 3. The task is the child's first message; it starts at once.
    let message = delegated_message(command, &child_thread_id)?;
    let mut child_ctx = Ctx::new(
        child_projection,
        caps,
        now,
        Origin::Command(command_id.clone()),
        ids,
    );
    dispatch_message(&mut child_ctx, &message)?;
    let child_plan = child_ctx.finish();
    events.extend(child_plan.events);
    effects.extend(child_plan.effects);
    Ok(Plan {
        events,
        effects,
        cancel_unsettled: None,
    })
}

fn delegated_message(
    command: &Command,
    child_thread_id: &t3_protocol::ids::ThreadId,
) -> Result<MessageDispatch, Rejection> {
    let Command::DelegatedTaskRequest {
        created_by,
        creation_source,
        command_id,
        parent_thread_id,
        task,
        model_selection,
        workspace_strategy,
        ..
    } = command
    else {
        unreachable!("called for delegated_task.request");
    };
    let dispatch_mode = match workspace_strategy {
        None => json!({"type": "start_immediately"}),
        Some(strategy) => json!({"type": "defer_start", "workspaceStrategy": strategy}),
    };
    serde_json::from_value(json!({
        "createdBy": created_by,
        "creationSource": creation_source,
        "senderThreadId": parent_thread_id,
        "commandId": command_id,
        "threadId": child_thread_id,
        "messageId": ids::delegated_task_message(command_id),
        "text": task,
        "attachments": [],
        "modelSelection": model_selection,
        "dispatchMode": dispatch_mode,
    }))
    .map_err(|error| Rejection::Invalid(error.to_string()))
}

/// The child thread inherits the parent's settings and starts life as a fresh subagent
/// (`makeSubagentChildThread`).
fn child_thread(
    parent: &AppThread,
    id: &t3_protocol::ids::ThreadId,
    task_node_id: &NodeId,
    title: String,
    now: Timestamp,
) -> AppThread {
    AppThread {
        id: id.clone(),
        title,
        title_regeneration: Some(None),
        title_renamed: None,
        linked_pull_request: Some(None),
        pull_requests: Some(vec![]),
        branch_pull_request: None,
        history_origin: None,
        active_provider_thread_id: None,
        // The remote parent delegated the parent thread, not its subagents.
        delegated_from: None,
        lineage: ThreadLineage {
            parent_thread_id: Some(parent.id.clone()),
            relationship_to_parent: Some(ThreadRelationship::Subagent),
            root_thread_id: parent.lineage.root_thread_id.clone(),
            side_chat: None,
            workflow_step: None,
        },
        forked_from: Some(ThreadForkedFrom::Node {
            node_id: task_node_id.clone(),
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

/// `subagentThreadTitle`: the given title or the prompt, at most 72 characters.
fn thread_title(parent_title: &str, title: Option<&str>, prompt: &str, ordinal: usize) -> String {
    let detail = [title, Some(prompt)]
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|text| !text.is_empty());
    let Some(detail) = detail else {
        return format!("{parent_title} subagent {ordinal}");
    };
    // The TS slices UTF-16 code units; characters are the closest stable unit here.
    if detail.encode_utf16().count() <= 72 {
        return detail.to_owned();
    }
    let mut units = 0;
    let mut end = 0;
    for (index, ch) in detail.char_indices() {
        if units + ch.len_utf16() > 69 {
            break;
        }
        units += ch.len_utf16();
        end = index + ch.len_utf8();
    }
    format!("{}...", &detail[..end])
}
