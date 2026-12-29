//! A delegated child finishing: the result is recorded on the parent, and the parent is woken
//! (`finalizeAppOwnedSubagentTask`, `planDelegatedCompletionDelivery`).

use kiln_protocol::ids::{CommandId, MessageId, NodeId, RunId, encode_part};
use kiln_protocol::orchestration::{
    AssistantMessageItem, CohortDisposition, CompletionDelivery, CompletionDeliveryState,
    CompletionWake, ConversationMessage, DelegatedCompletionCohort, DelegatedCompletionDelivery,
    DelegatedCompletionRef, EventBody, ItemStatus, MessageDispatch, NodeStatus, Run, RunStatus,
    Subagent, SubagentOrigin, ThreadForkedFrom, ThreadProjection, TurnItem, TurnItemBody,
};
use kiln_protocol::time::Timestamp;
use serde_json::json;

use super::progress::{WorkState, result_run, task_view, work_state};
use super::{app_owned_task, is_terminal, wake_text};
use crate::ctx::{Ctx, Meta, Origin};
use crate::decide::dispatch_message;
use crate::projection::apply;
use crate::query::{executed_model, is_active};
use crate::{Caps, IdSource, Plan, Rejection};

/// What follows the child's result for the parent's wake.
pub(super) enum Wake {
    /// Nothing to send now.
    None,
    /// Add the task to the wake that is still queued.
    Rewrite(Box<ConversationMessage>),
    /// Queue a wake into the parent.
    Dispatch {
        message_id: MessageId,
        parent_run_id: RunId,
        generation: u64,
        task_ids: Vec<NodeId>,
    },
}

pub(super) struct DeliveryPlan {
    pub task: Subagent,
    pub parent_run: Option<Run>,
    pub wake: Wake,
}

fn live(run: &Run) -> bool {
    is_active(run) || run.status == RunStatus::Queued
}

/// Decides what the parent hears of a task that now has a result, or that now wakes always
/// (`planDelegatedCompletionDelivery`).
pub(super) fn plan_delivery(
    parent: &ThreadProjection,
    parent_run: Option<&Run>,
    task: &Subagent,
    updated: Subagent,
    caps: &Caps,
    ids: &mut dyn IdSource,
) -> DeliveryPlan {
    use CompletionDeliveryState::{Acknowledged, Claimed, Delivered, Disposed, Pending};
    let unchanged = |task: Subagent| DeliveryPlan {
        task,
        parent_run: None,
        wake: Wake::None,
    };
    let state = |task: &Subagent| {
        task.completion_delivery
            .as_ref()
            .map(|delivery| delivery.state)
    };
    if matches!(state(&updated), Some(Acknowledged | Delivered | Disposed)) {
        return unchanged(updated);
    }
    // Nothing can be sent to a Terminal thread: its agent collects the result itself.
    if caps.terminal {
        return unchanged(with_delivery(updated, Disposed));
    }
    let Some(parent_run) = parent_run else {
        return unchanged(with_delivery(updated, Disposed));
    };
    let cohort = parent_run.delegated_completion.as_ref();
    if parent.thread.archived_at.is_some()
        || parent.thread.deleted_at.is_some()
        || cohort.is_some_and(|cohort| cohort.disposition != CohortDisposition::Open)
    {
        return unchanged(with_delivery(updated, Disposed));
    }
    // `settled_only` relies on the blocking wait of the spawning turn; once that turn is over
    // the result needs a wake.
    if task.completion_wake.unwrap_or(CompletionWake::SettledOnly) == CompletionWake::SettledOnly
        && live(parent_run)
    {
        return unchanged(updated);
    }
    let subagents: Vec<Subagent> = parent
        .subagents
        .iter()
        .map(|known| {
            if known.id == updated.id {
                updated.clone()
            } else {
                known.clone()
            }
        })
        .collect();
    let with_cohort = |cohort: DelegatedCompletionCohort| Run {
        delegated_completion: Some(cohort),
        ..parent_run.clone()
    };

    if let (Some(cohort), Some(delivery)) = (cohort, cohort.and_then(|c| c.delivery.as_ref())) {
        let delivery_run = parent
            .runs
            .iter()
            .find(|run| run.user_message_id == delivery.message_id);
        let mut task_ids = delivery.task_ids.clone();
        if !task_ids.contains(&task.id) {
            task_ids.push(task.id.clone());
        }
        let next = DelegatedCompletionCohort {
            delivery: Some(DelegatedCompletionDelivery {
                task_ids: task_ids.clone(),
                ..delivery.clone()
            }),
            ..cohort.clone()
        };
        return match delivery_run {
            // The wake has not started: the new result joins it.
            Some(run) if run.status == RunStatus::Queued => {
                let message = parent
                    .messages
                    .iter()
                    .find(|message| message.id == delivery.message_id)
                    .map(|message| {
                        Box::new(ConversationMessage {
                            text: wake_text(&task_ids, &subagents),
                            delegated_completion: Some(DelegatedCompletionRef {
                                parent_run_id: parent_run.id.clone(),
                                generation: delivery.generation,
                                task_ids: task_ids.clone(),
                            }),
                            ..message.clone()
                        })
                    });
                DeliveryPlan {
                    task: with_delivery(updated, Claimed),
                    parent_run: Some(with_cohort(next)),
                    wake: message.map_or(Wake::None, Wake::Rewrite),
                }
            }
            // The wake already started; this result waits for the next one.
            Some(_) => unchanged(with_delivery(updated, Pending)),
            None => DeliveryPlan {
                task: with_delivery(updated, Claimed),
                parent_run: Some(with_cohort(next)),
                wake: Wake::Dispatch {
                    message_id: delivery.message_id.clone(),
                    parent_run_id: parent_run.id.clone(),
                    generation: delivery.generation,
                    task_ids,
                },
            },
        };
    }

    let generation = cohort.map_or(1, |cohort| cohort.next_generation);
    let message_id = MessageId::new(format!(
        "message:thread:{}:ordinal:{}:{}",
        encode_part(parent.thread.id.as_str()),
        parent.messages.len() + 1,
        ids.uuid()
    ));
    let next = DelegatedCompletionCohort {
        disposition: CohortDisposition::Open,
        reopened_after_stop: cohort.and_then(|cohort| cohort.reopened_after_stop),
        next_generation: generation + 1,
        delivery: Some(DelegatedCompletionDelivery {
            generation,
            message_id: message_id.clone(),
            task_ids: vec![task.id.clone()],
        }),
    };
    DeliveryPlan {
        task: with_delivery(updated, Claimed),
        parent_run: Some(with_cohort(next)),
        wake: Wake::Dispatch {
            message_id,
            parent_run_id: parent_run.id.clone(),
            generation,
            task_ids: vec![task.id.clone()],
        },
    }
}

fn with_delivery(task: Subagent, state: CompletionDeliveryState) -> Subagent {
    Subagent {
        completion_delivery: Some(CompletionDelivery {
            state,
            observed_by_run_id: None,
        }),
        ..task
    }
}

/// Emits a delivery plan's events on the parent, queueing the wake when there is one.
pub(super) fn emit_delivery(ctx: &mut Ctx, plan: DeliveryPlan) -> Result<(), Rejection> {
    let task = plan.task;
    ctx.emit(
        super::task_meta(&task),
        EventBody::SubagentUpdated(Box::new(task)),
    );
    if let Some(run) = plan.parent_run {
        ctx.update_run(run);
    }
    match plan.wake {
        Wake::None => {}
        Wake::Rewrite(message) => {
            let meta = Meta {
                run_id: message.run_id.clone(),
                node_id: message.node_id.clone(),
                ..Meta::default()
            };
            ctx.emit(meta, EventBody::MessageUpdated(message));
        }
        Wake::Dispatch {
            message_id,
            parent_run_id,
            generation,
            task_ids,
        } => {
            let text = wake_text(&task_ids, &ctx.projection.subagents);
            let message: MessageDispatch = serde_json::from_value(json!({
                "createdBy": "agent",
                "creationSource": "server",
                "commandId": CommandId::new(format!(
                    "command:system:delegated-completion-delivery:{message_id}"
                )),
                "threadId": ctx.projection.thread.id,
                "messageId": message_id,
                "text": text,
                "attachments": [],
                "dispatchMode": {"type": "queue_after_active"},
                "delegatedCompletion": DelegatedCompletionRef {
                    parent_run_id,
                    generation,
                    task_ids,
                },
            }))
            .map_err(|error| Rejection::Invalid(error.to_string()))?;
            dispatch_message(ctx, &message)?;
        }
    }
    Ok(())
}

pub(crate) fn node_status(status: ItemStatus) -> NodeStatus {
    match status {
        ItemStatus::Completed => NodeStatus::Completed,
        ItemStatus::Failed => NodeStatus::Failed,
        ItemStatus::Cancelled => NodeStatus::Cancelled,
        ItemStatus::Interrupted => NodeStatus::Interrupted,
        ItemStatus::Idle => NodeStatus::Idle,
        ItemStatus::Pending => NodeStatus::Pending,
        ItemStatus::Running => NodeStatus::Running,
        ItemStatus::Waiting => NodeStatus::Waiting,
    }
}

/// The last assistant text of a run: its answer, without the commentary before it or anything
/// the provider sent apart from the turn's answer.
pub fn final_answer(thread: &ThreadProjection, run_id: &RunId) -> Option<String> {
    last_assistant_text(thread, run_id, |message| {
        message.delivery.as_deref() != Some("async")
    })
}

/// The run's last non-empty assistant text among the messages `keep` accepts.
fn last_assistant_text(
    thread: &ThreadProjection,
    run_id: &RunId,
    keep: impl Fn(&AssistantMessageItem) -> bool,
) -> Option<String> {
    thread
        .turn_items
        .iter()
        .filter_map(TurnItem::known)
        .filter(|item| item.run_id.as_ref() == Some(run_id))
        .filter_map(|item| match &item.body {
            TurnItemBody::AssistantMessage(message)
                if keep(message) && !message.text.trim().is_empty() =>
            {
                Some((item.ordinal, &message.text))
            }
            _ => None,
        })
        .max_by_key(|(ordinal, _)| *ordinal)
        .map(|(_, text)| text.clone())
}

/// `result`, led by a note when the provider reported running another model than the one asked
/// for (`withExecutedModelNote`).
pub fn with_executed_model_note(result: String, requested: &str, executed: Option<&str>) -> String {
    match executed {
        Some(executed) if executed != requested => format!(
            "Requested model {requested}; the provider reported running {executed}.\n\n{result}"
        ),
        _ => result,
    }
}

/// The child's report: the last assistant text of the run, or why there is none
/// (`resultOfRun`).
fn result_text(child: &ThreadProjection, run: &Run) -> String {
    let in_run =
        |item: &&kiln_protocol::orchestration::KnownTurnItem| item.run_id.as_ref() == Some(&run.id);
    // T3's `resultOfRun` takes the last assistant text whatever its delivery.
    let report = last_assistant_text(child, &run.id, |_| true);
    let failure = (run.status == RunStatus::Failed)
        .then(|| {
            child
                .turn_items
                .iter()
                .filter_map(TurnItem::known)
                .filter(in_run)
                .filter_map(|item| match &item.body {
                    TurnItemBody::Error(error) => {
                        Some((item.ordinal, error.failure.message.clone()))
                    }
                    _ => None,
                })
                .max_by_key(|(ordinal, _)| *ordinal)
        })
        .flatten();
    match (failure, report) {
        (Some((_, message)), Some(report)) => {
            format!("{message}\n\nLast assistant message before the run failed:\n\n{report}")
        }
        (Some((_, message)), None) => message,
        (None, Some(report)) => report,
        (None, None) if run.status == RunStatus::Completed => {
            "Child task completed without an assistant result.".to_owned()
        }
        (None, None) => format!(
            "Child task ended with status {}.",
            crate::query::status_name(run.status)
        ),
    }
}

fn terminal_status(status: RunStatus) -> Option<ItemStatus> {
    match status {
        RunStatus::Completed => Some(ItemStatus::Completed),
        RunStatus::Failed => Some(ItemStatus::Failed),
        RunStatus::Cancelled => Some(ItemStatus::Cancelled),
        RunStatus::Interrupted => Some(ItemStatus::Interrupted),
        _ => None,
    }
}

/// The tasks a child thread works for on the parent: the one that created it, then the
/// follow-ups sent to it since, oldest first.
fn tasks_of_child<'a>(parent: &'a ThreadProjection, child: &ThreadProjection) -> Vec<&'a Subagent> {
    let lineage = &child.thread.lineage;
    if lineage.parent_thread_id.as_ref() != Some(&parent.thread.id) {
        return vec![];
    }
    let Some(ThreadForkedFrom::Node { node_id }) = &child.thread.forked_from else {
        return vec![];
    };
    let of_child = |task: &&Subagent| {
        task.origin == SubagentOrigin::AppOwned
            && task.child_thread_id.as_ref() == Some(&child.thread.id)
    };
    let Some(original) = app_owned_task(&parent.subagents, node_id).filter(of_child) else {
        return vec![];
    };
    std::iter::once(original)
        .chain(
            parent
                .subagents
                .iter()
                .filter(of_child)
                .filter(|task| &task.id != node_id),
        )
        .collect()
}

/// Call after committing events on a delegated child thread. Once a task's work on the child is
/// over this records its result on the parent task and, unless the parent is cancelling or
/// already reading it, queues a wake message carrying the result into the parent. A child works
/// for the task that created it and then for each follow-up sent to it
/// ([`super::subagent_follow_up`]); each settles from its own runs.
///
/// Returns an empty plan while the child still works or waits on its own tasks, when the child
/// is not a delegated task of `parent`, and when the results were already recorded, so the
/// server can call it after every commit on a child. The plan holds events for the parent
/// thread only.
pub fn child_settled(
    parent: &ThreadProjection,
    child: &ThreadProjection,
    caps: &Caps,
    now: Timestamp,
    ids: &mut dyn IdSource,
) -> Result<Plan, Rejection> {
    let mut current = parent.clone();
    let mut settled = Plan::default();
    for task_id in tasks_of_child(parent, child)
        .into_iter()
        .map(|task| task.id.clone())
        .collect::<Vec<_>>()
    {
        let Some(task) = app_owned_task(&current.subagents, &task_id) else {
            continue;
        };
        let plan = task_settled(&current, task, child, caps, now, ids)?;
        for event in &plan.events {
            apply(&mut current, event);
        }
        settled.events.extend(plan.events);
        settled.effects.extend(plan.effects);
    }
    Ok(settled)
}

/// One task of the child, settled from the child's runs it owns.
fn task_settled(
    parent: &ThreadProjection,
    task: &Subagent,
    child: &ThreadProjection,
    caps: &Caps,
    now: Timestamp,
    ids: &mut dyn IdSource,
) -> Result<Plan, Rejection> {
    if is_terminal(task.status) && task.result.is_some() {
        return Ok(Plan::default());
    }
    let view = task_view(child, &task.id);
    let child = view.as_ref();
    if work_state(child) != WorkState::ResultAvailable {
        return Ok(Plan::default());
    }
    let Some(run) = result_run(child) else {
        return Ok(Plan::default());
    };
    let Some(mut status) = terminal_status(run.status) else {
        return Ok(Plan::default());
    };
    // A task whose delivery was disposed is being stopped: its completed run ended interrupted.
    let stopped = task
        .completion_delivery
        .as_ref()
        .is_some_and(|delivery| delivery.state == CompletionDeliveryState::Disposed);
    if stopped && status == ItemStatus::Completed {
        status = ItemStatus::Interrupted;
    }
    let executed_model = executed_model(child, run);
    let text = with_executed_model_note(
        result_text(child, run),
        &run.model_selection.model,
        executed_model,
    );
    let command_id = CommandId::new(format!(
        "command:system:delegated-task-completion:{}:{}",
        encode_part(task.id.as_str()),
        encode_part(run.id.as_str())
    ));
    record_result(
        parent,
        task,
        Finished {
            status,
            text,
            provider_thread_id: run.provider_thread_id.clone(),
            executed_model: executed_model.map(str::to_owned),
        },
        command_id,
        caps,
        now,
        ids,
    )
}

/// What a task ended as.
pub(super) struct Finished {
    pub status: ItemStatus,
    pub text: String,
    pub provider_thread_id: Option<kiln_protocol::ids::ProviderThreadId>,
    pub executed_model: Option<String>,
}

/// Records `finished` as the task's result on the parent: its row, node and transcript item,
/// and the wake (`finalizeAppOwnedSubagentTask`). Shared by children here and remote tasks.
pub(super) fn record_result(
    parent: &ThreadProjection,
    task: &Subagent,
    finished: Finished,
    command_id: CommandId,
    caps: &Caps,
    now: Timestamp,
    ids: &mut dyn IdSource,
) -> Result<Plan, Rejection> {
    let Finished {
        status,
        text,
        provider_thread_id,
        executed_model,
    } = finished;
    let updated = Subagent {
        provider_thread_id: provider_thread_id.clone(),
        status,
        result: Some(text.clone()),
        executed_model: executed_model.or_else(|| task.executed_model.clone()),
        completed_at: Some(now),
        updated_at: now,
        ..task.clone()
    };
    let parent_run = task
        .run_id
        .as_ref()
        .and_then(|id| parent.runs.iter().find(|run| &run.id == id));
    let delivery = plan_delivery(parent, parent_run, task, updated, caps, ids);
    let mut ctx = Ctx::new(
        parent.clone(),
        caps,
        now,
        Origin::Command(command_id.clone()),
        ids,
    );
    // The task's node and transcript item share its id.
    if let Some(node) = parent.nodes.iter().find(|node| node.id == task.id) {
        let mut node = node.clone();
        node.status = node_status(status);
        node.provider_thread_id = provider_thread_id;
        node.completed_at = Some(now);
        let meta = Meta {
            run_id: node.run_id.clone(),
            node_id: Some(node.id.clone()),
            driver: Some(task.driver.clone()),
            provider_instance_id: None,
        };
        ctx.emit(meta, EventBody::NodeUpdated(node));
    }
    let item = parent.turn_items.iter().filter_map(TurnItem::known).find(|item| {
        matches!(&item.body, TurnItemBody::Subagent(subagent) if subagent.subagent_id == task.id)
    });
    if let Some(item) = item {
        let mut item = item.clone();
        item.status = status;
        item.completed_at = Some(now);
        item.updated_at = now;
        if let TurnItemBody::Subagent(subagent) = &mut item.body {
            subagent.result = Some(text);
        }
        let meta = Meta {
            run_id: item.run_id.clone(),
            node_id: item.node_id.clone(),
            driver: Some(task.driver.clone()),
            provider_instance_id: None,
        };
        ctx.emit(meta, EventBody::TurnItemUpdated(item.into()));
    }
    emit_delivery(&mut ctx, delivery)?;
    Ok(ctx.finish())
}
