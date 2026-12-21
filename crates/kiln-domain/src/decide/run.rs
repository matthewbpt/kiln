//! Stopping work and answering the provider: `run.interrupt`, `thread.stop` and
//! `runtime-request.respond`.

use std::sync::Arc;

use kiln_protocol::ids::{MessageId, RunId, run_signal_turn_item};
use kiln_protocol::orchestration::{
    Actor, ApprovalDecision, Command, ConversationMessage, CreationSource, EventBody, InputIntent,
    ItemStatus, MessageRole, NodeStatus, ProviderTurnStatus, ResponseCapability, RunAttemptStatus,
    RunInterruptRequestItem, RunInterruptResultItem, RunStatus, RuntimeRequestKind,
    RuntimeRequestStatus, ThreadChange, TurnItem, TurnItemBody,
};

use crate::Rejection;
use crate::build::{run_item, user_turn_item};
use crate::ctx::{Ctx, Meta};
use crate::effect::Effect;
use crate::query::{is_active, next_turn_item_ordinal};
use crate::rejection::request_status_name;

/// What the transcript says when a user stops a run.
const USER_STOP_REASON: &str = "Stopped by user";

pub(super) fn interrupt(
    ctx: &mut Ctx,
    run_id: &RunId,
    reason: Option<&str>,
    hold_queue: bool,
) -> Result<(), Rejection> {
    // A stop that holds the queue also cancels a scheduled usage-limit resume.
    if hold_queue {
        super::thread::disarm_limit_recovery(ctx);
    }
    let projection = &ctx.projection;
    let run = projection
        .runs
        .iter()
        .find(|run| &run.id == run_id)
        .cloned()
        .ok_or_else(|| Rejection::RunNotInterruptible(run_id.clone()))?;
    let root_node = run
        .root_node_id
        .as_ref()
        .and_then(|id| projection.nodes.iter().find(|node| &node.id == id))
        .cloned();
    let provider_thread = run
        .provider_thread_id
        .as_ref()
        .and_then(|id| projection.provider_threads.iter().find(|pt| &pt.id == id))
        .cloned();
    let (Some(root_node), Some(provider_thread)) = (root_node, provider_thread) else {
        return Err(Rejection::RunNotInterruptible(run.id));
    };
    let provider_turn = projection
        .provider_turns
        .iter()
        .rev()
        .find(|turn| {
            turn.run_attempt_id.is_some()
                && turn.run_attempt_id == run.active_attempt_id
                && (run.status == RunStatus::Running || turn.status == ProviderTurnStatus::Running)
        })
        .cloned();

    let now = ctx.now;
    let meta = Meta::run(&run);
    let request_id = run_signal_turn_item(&run.id, "interrupt-request");
    let request_ordinal = next_turn_item_ordinal(projection, &run);
    let mut request_item = run_item(
        &run,
        request_id.clone(),
        request_ordinal,
        ItemStatus::Completed,
        now,
        TurnItemBody::RunInterruptRequest(RunInterruptRequestItem {
            message: reason.unwrap_or(USER_STOP_REASON).to_owned(),
            unresponsive_at: None,
        }),
    );
    request_item.title = Some("Interrupt requested".to_owned());
    request_item.provider_turn_id = provider_turn.as_ref().map(|turn| turn.id.clone());
    let request_item: TurnItem = request_item.into();

    match provider_turn {
        None if matches!(
            run.status,
            RunStatus::Preparing | RunStatus::Starting | RunStatus::Running
        ) =>
        {
            // The provider never saw this run, so there is nobody to confirm the stop.
            let attempt = run
                .active_attempt_id
                .as_ref()
                .and_then(|id| projection.attempts.iter().find(|a| &a.id == id))
                .cloned()
                .ok_or_else(|| Rejection::RunNotInterruptible(run.id.clone()))?;
            let mut result_item = run_item(
                &run,
                run_signal_turn_item(&run.id, "interrupt-result"),
                request_ordinal + 1,
                ItemStatus::Interrupted,
                now,
                TurnItemBody::RunInterruptResult(RunInterruptResultItem {
                    message: "Run interrupted before provider start".into(),
                }),
            );
            result_item.parent_item_id = Some(request_id);
            result_item.title = Some("Interrupted".to_owned());
            let result_item: TurnItem = result_item.into();
            ctx.emit(meta.clone(), EventBody::TurnItemUpdated(request_item));
            ctx.emit(meta.clone(), EventBody::TurnItemUpdated(result_item));
            let mut attempt = attempt;
            attempt.status = RunAttemptStatus::Interrupted;
            attempt.completed_at = Some(now);
            ctx.emit(meta.clone(), EventBody::RunAttemptUpdated(attempt));
            let mut node = root_node;
            node.status = NodeStatus::Interrupted;
            node.completed_at = Some(now);
            ctx.emit(meta.clone(), EventBody::NodeUpdated(node));
            let mut ended = run.clone();
            ended.status = RunStatus::Interrupted;
            ended.completed_at = Some(now);
            ctx.emit(meta, EventBody::RunUpdated(Box::new(ended)));
            ctx.cancel_unsettled(
                vec!["provider-turn.start", "provider-turn.restart"],
                format!(
                    "Run {} was interrupted before its provider turn started.",
                    run.id
                ),
            );
            if hold_queue {
                super::queue::hold_queue(ctx);
            }
            super::queue::start_next_queued(ctx);
            Ok(())
        }
        None => Err(Rejection::RunNotInterruptible(run.id)),
        Some(turn) => {
            if !ctx.caps.turns.supports_interrupt {
                return Err(Rejection::Unsupported(format!(
                    "interrupting provider {}",
                    ctx.caps.driver
                )));
            }
            let session_id = provider_thread.provider_session_id.clone().ok_or_else(|| {
                Rejection::Invalid(format!(
                    "Provider thread {} has no active provider session.",
                    provider_thread.id
                ))
            })?;
            ctx.emit(meta, EventBody::TurnItemUpdated(request_item));
            if hold_queue {
                super::queue::hold_queue(ctx);
            }
            let command_id = ctx.command_id().cloned();
            if let Some(command_id) = command_id {
                ctx.enqueue(
                    format!("effect:{command_id}:provider-turn.interrupt:{}", turn.id),
                    Effect::ProviderTurnInterrupt {
                        provider_session_id: session_id,
                        provider_thread_id: provider_thread.id,
                        provider_turn_id: turn.id,
                    },
                );
            }
            Ok(())
        }
    }
}

/// `thread.stop`: interrupt what runs and hold the queue, so nothing starts behind the stop.
/// It succeeds even when there is nothing to stop.
pub(super) fn stop(ctx: &mut Ctx, reason: Option<&str>) -> Result<(), Rejection> {
    let target = ctx
        .projection
        .runs
        .iter()
        .filter(|run| {
            matches!(
                run.status,
                RunStatus::Preparing | RunStatus::Starting | RunStatus::Running
            )
        })
        .max_by_key(|run| run.ordinal)
        .map(|run| run.id.clone());
    match target {
        Some(run_id) => interrupt(ctx, &run_id, reason, true),
        None => {
            super::thread::disarm_limit_recovery(ctx);
            super::queue::hold_queue(ctx);
            Ok(())
        }
    }
}

/// A deleted thread's running turns have nobody left to hear them.
pub(super) fn interrupt_active_turns(ctx: &mut Ctx) {
    let Some(command_id) = ctx.command_id().cloned() else {
        return;
    };
    let turns: Vec<_> = ctx
        .projection
        .runs
        .iter()
        .filter(|run| is_active(run))
        .filter_map(|run| {
            let turn = crate::query::running_turn(&ctx.projection, run)?;
            let thread = ctx
                .projection
                .provider_threads
                .iter()
                .find(|pt| Some(&pt.id) == run.provider_thread_id.as_ref())?;
            Some((
                thread.provider_session_id.clone()?,
                thread.id.clone(),
                turn.id.clone(),
            ))
        })
        .collect();
    for (session, thread, turn) in turns {
        ctx.enqueue(
            format!("effect:{command_id}:provider-turn.interrupt:{turn}"),
            Effect::ProviderTurnInterrupt {
                provider_session_id: session,
                provider_thread_id: thread,
                provider_turn_id: turn,
            },
        );
    }
}

/// T3 decodes each answer as `string | string[] | {answers: string[]}` and stores the last as the
/// bare array (`Orchestrator.ts:733-742`); anything else fails the command.
fn normalise_answers(
    answers: &serde_json::Map<String, serde_json::Value>,
) -> Result<serde_json::Map<String, serde_json::Value>, Rejection> {
    use serde_json::Value;
    fn strings(value: &Value) -> bool {
        value
            .as_array()
            .is_some_and(|items| items.iter().all(Value::is_string))
    }
    answers
        .iter()
        .map(|(id, value)| {
            let value = match value {
                Value::String(_) => value.clone(),
                Value::Array(_) if strings(value) => value.clone(),
                Value::Object(wrapped)
                    if wrapped.len() == 1 && wrapped.get("answers").is_some_and(strings) =>
                {
                    wrapped["answers"].clone()
                }
                _ => return Err(Rejection::InvalidAnswers),
            };
            Ok((id.clone(), value))
        })
        .collect()
}

/// `runtime-request.respond`: resolve a pending approval or question and tell the provider.
pub(super) fn respond(ctx: &mut Ctx, command: &Command) -> Result<(), Rejection> {
    let Command::RuntimeRequestRespond {
        command_id,
        request_id,
        decision,
        feedback,
        answers,
        attachments_by_question_id,
        ..
    } = command
    else {
        unreachable!("respond is called for runtime-request.respond");
    };
    let projection = &ctx.projection;
    let request = projection
        .runtime_requests
        .iter()
        .find(|request| &request.id == request_id)
        .cloned()
        .ok_or_else(|| Rejection::RequestNotFound(request_id.clone()))?;
    if request.status != RuntimeRequestStatus::Pending {
        return Err(Rejection::RequestNotPending {
            id: request.id,
            status: request_status_name(request.status),
        });
    }
    let answers = match answers {
        Some(answers) if request.kind == RuntimeRequestKind::UserInput => {
            Some(normalise_answers(answers)?)
        }
        other => other.clone(),
    };
    let answers = &answers;
    let session_id = match &request.response_capability {
        ResponseCapability::NotResumable { reason } => {
            return Err(Rejection::RequestNotResumable(reason.clone()));
        }
        // The answer would travel as a new message; that path is not built yet.
        ResponseCapability::Message => {
            return Err(Rejection::Unsupported(
                "answering a request by message".into(),
            ));
        }
        ResponseCapability::Live {
            provider_session_id,
            supports_feedback,
        } => {
            if feedback.as_ref().is_some_and(|feedback| {
                supports_feedback != &Some(true)
                    || request.kind == RuntimeRequestKind::UserInput
                    || *decision != Some(ApprovalDecision::Decline)
                    || feedback.trim().is_empty()
            }) {
                return Err(Rejection::InvalidFeedback);
            }
            provider_session_id.clone()
        }
    };

    let now = ctx.now;
    let node = projection
        .nodes
        .iter()
        .find(|node| node.id == request.node_id)
        .cloned();
    let item = projection
        .turn_items
        .iter()
        .filter_map(TurnItem::known)
        .find(|item| match &item.body {
            TurnItemBody::ApprovalRequest(body) => &body.request_id == request_id,
            TurnItemBody::UserInputRequest(body) => &body.request_id == request_id,
            _ => false,
        })
        .cloned();
    let resolved_status = if matches!(
        decision,
        Some(ApprovalDecision::Decline | ApprovalDecision::Cancel)
    ) {
        (NodeStatus::Cancelled, ItemStatus::Cancelled)
    } else {
        (NodeStatus::Completed, ItemStatus::Completed)
    };
    let run_meta = node
        .as_ref()
        .and_then(|node| node.run_id.clone())
        .map(|run_id| Meta {
            run_id: Some(run_id),
            node_id: Some(request.node_id.clone()),
            driver: Some(ctx.caps.driver.clone()),
            ..Meta::default()
        })
        .unwrap_or_else(|| Meta::default().node(request.node_id.clone()));

    // A decline with feedback is also a reply in the transcript, for every client.
    if let (Some(text), Some(run)) = (
        feedback,
        node.as_ref()
            .and_then(|node| node.run_id.as_ref())
            .and_then(|id| ctx.projection.runs.iter().find(|run| &run.id == id))
            .cloned(),
    ) {
        let message = ConversationMessage {
            notification: None,
            created_by: Actor::User,
            creation_source: CreationSource::Server,
            scheduled_task_id: None,
            follows_thread_selection: None,
            sender_thread_id: None,
            linked_sender: None,
            idle_compaction: None,
            workflow_script: None,
            id: MessageId::new(format!("approval-feedback:{request_id}")),
            thread_id: run.thread_id.clone(),
            run_id: Some(run.id.clone()),
            node_id: Some(request.node_id.clone()),
            role: MessageRole::User,
            text: text.clone(),
            context: None,
            attachments: vec![],
            streaming: false,
            created_at: now,
            updated_at: now,
            delegated_completion: None,
        };
        let mut item = user_turn_item(
            &message,
            &[],
            &run,
            run.provider_thread_id.clone(),
            InputIntent::Steer,
            next_turn_item_ordinal(&ctx.projection, &run),
            now,
        );
        if let TurnItem::Known(known) = &mut item {
            let known = Arc::make_mut(known);
            known.node_id = Some(request.node_id.clone());
            known.provider_turn_id = request.provider_turn_id.clone();
        }
        ctx.emit(
            run_meta.clone(),
            EventBody::MessageUpdated(Box::new(message)),
        );
        ctx.emit(run_meta.clone(), EventBody::TurnItemUpdated(item));
    }
    let mut resolved = request.clone();
    resolved.status = RuntimeRequestStatus::Resolved;
    resolved.resolved_at = Some(now);
    resolved.decision = *decision;
    resolved.feedback = feedback.clone();
    resolved.answers = answers.clone();
    ctx.emit(run_meta.clone(), EventBody::RuntimeRequestUpdated(resolved));
    if let Some(mut node) = node {
        node.status = resolved_status.0;
        node.completed_at = Some(now);
        ctx.emit(run_meta.clone(), EventBody::NodeUpdated(node));
    }
    if let Some(mut item) = item {
        if let (TurnItemBody::UserInputRequest(body), Some(answers)) = (&mut item.body, answers) {
            let texts: serde_json::Map<String, serde_json::Value> = body
                .questions
                .iter()
                .map(|q| (q.id.clone(), serde_json::Value::String(q.question.clone())))
                .collect();
            body.question_answer = Some(serde_json::json!({
                "requestId": request_id,
                "answers": answers,
                "attachmentsByQuestionId": attachments_by_question_id.clone().unwrap_or_default(),
                "questionTextById": texts,
            }));
        }
        item.status = resolved_status.1;
        item.completed_at = Some(now);
        item.updated_at = now;
        ctx.emit(run_meta, EventBody::TurnItemUpdated(item.into()));
    }
    ctx.enqueue(
        format!("effect:{command_id}:runtime-request.respond:{request_id}"),
        Effect::RuntimeRequestRespond {
            provider_session_id: session_id,
            request_id: request_id.clone(),
            decision: *decision,
            feedback: feedback.clone(),
            answers: answers.clone(),
        },
    );
    // Answering a question ends a snooze: the agent is awake again.
    if request.kind == RuntimeRequestKind::UserInput
        && resolved_status.0 == NodeStatus::Completed
        && ctx.projection.thread.snoozed_until.flatten().is_some()
    {
        ctx.mutate_thread(ThreadChange::Unsnoozed, |thread| {
            thread.snoozed_until = Some(None);
            thread.snoozed_at = Some(None);
            thread.updated_at = now;
        });
    }
    Ok(())
}
