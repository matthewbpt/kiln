//! Provider input: what an adapter reports about a turn, turned into events.
//!
//! Provider events carry no command and no receipt; the caller commits them like any other
//! plan. The adapter reports facts (a turn started, an item changed, a request opened, the
//! turn ended); this module owns every status transition they cause.

use t3_protocol::ids::{
    ProviderTurnId, RunId, approval_turn_item, run_signal_turn_item, turn_item_from_provider_item,
};
use t3_protocol::orchestration::{
    Checkpoint, CheckpointItem, ConversationMessage, ErrorItem, EventBody, ExecutionNode,
    ItemStatus, KnownTurnItem, NodeKind, NodeStatus, ProviderFailure, ProviderFailureClass,
    ProviderRef, ProviderSession, ProviderThreadStatus, ProviderTurn, ProviderTurnStatus, Run,
    RunAttemptStatus, RunInterruptResultItem, RunStatus, RuntimeRequest, RuntimeRequestStatus,
    StartedModes, ThreadProjection, TurnItem, TurnItemBody,
};
use t3_protocol::time::Timestamp;

use crate::ctx::{Ctx, Meta, Origin};
use crate::decide::status_name;
use crate::query::{is_active, next_turn_item_ordinal, running_turn, stop_reached};
use crate::{Caps, Effect, IdSource, Plan, Rejection};

/// What a provider adapter reports. Each variant names the run it belongs to.
#[derive(Clone, Debug, PartialEq)]
pub enum ProviderInput {
    /// The provider accepted the run's prompt and began a turn.
    TurnStarted(TurnStarted),
    /// A turn item (assistant text, a tool call, reasoning...) was created or changed. An item
    /// the thread has not seen gets its ordinal here, so the adapter leaves it at 0.
    ItemUpdated {
        run_id: RunId,
        item: TurnItem,
        message: Option<ConversationMessage>,
    },
    /// The provider asks for an approval or an answer. `body` is the matching
    /// `approval_request` or `user_input_request` turn item body.
    RuntimeRequestOpened {
        run_id: RunId,
        request: RuntimeRequest,
        body: TurnItemBody,
    },
    /// The turn ended.
    TurnCompleted { run_id: RunId, outcome: TurnOutcome },
    /// The `checkpoint.capture` effect landed a checkpoint for a finished run.
    CheckpointCaptured {
        run_id: RunId,
        checkpoint: Checkpoint,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub struct TurnStarted {
    pub run_id: RunId,
    pub provider_turn_id: ProviderTurnId,
    pub native_turn_ref: Option<ProviderRef>,
    /// Known once the provider names its conversation; the placeholder thread keeps it.
    pub native_thread_ref: Option<ProviderRef>,
    /// The session record, when this start created or changed it.
    pub provider_session: Option<ProviderSession>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum TurnOutcome {
    Completed,
    /// The provider confirmed a stop.
    Interrupted,
    Cancelled,
    Failed(ProviderFailure),
}

/// Turns one provider report into the events and effects it causes.
pub fn ingest(
    input: &ProviderInput,
    thread: &ThreadProjection,
    caps: &Caps,
    now: Timestamp,
    ids: &mut dyn IdSource,
) -> Result<Plan, Rejection> {
    let mut ctx = Ctx::new(thread.clone(), caps, now, Origin::Provider, ids);
    match input {
        ProviderInput::TurnStarted(started) => turn_started(&mut ctx, started)?,
        ProviderInput::ItemUpdated {
            run_id,
            item,
            message,
        } => item_updated(&mut ctx, run_id, item, message.as_ref())?,
        ProviderInput::RuntimeRequestOpened {
            run_id,
            request,
            body,
        } => request_opened(&mut ctx, run_id, request, body)?,
        ProviderInput::TurnCompleted { run_id, outcome } => {
            turn_completed(&mut ctx, run_id, outcome)?
        }
        ProviderInput::CheckpointCaptured { run_id, checkpoint } => {
            checkpoint_captured(&mut ctx, run_id, checkpoint)?
        }
    }
    Ok(ctx.finish())
}

fn find_run(ctx: &Ctx, run_id: &RunId) -> Result<Run, Rejection> {
    ctx.projection
        .runs
        .iter()
        .find(|run| &run.id == run_id)
        .cloned()
        .ok_or_else(|| Rejection::RunNotFound(run_id.clone()))
}

fn provider_meta(ctx: &Ctx, run: &Run) -> Meta {
    Meta::run(run).driver(ctx.caps.driver.clone())
}

fn turn_started(ctx: &mut Ctx, started: &TurnStarted) -> Result<(), Rejection> {
    let run = find_run(ctx, &started.run_id)?;
    if run.status != RunStatus::Starting {
        return Err(Rejection::Invalid(format!(
            "Run {} is {} and cannot start a turn.",
            run.id,
            status_name(run.status)
        )));
    }
    let now = ctx.now;
    let meta = provider_meta(ctx, &run);
    let projection = &ctx.projection;
    let mut provider_thread = run
        .provider_thread_id
        .as_ref()
        .and_then(|id| projection.provider_threads.iter().find(|pt| &pt.id == id))
        .cloned()
        .ok_or_else(|| Rejection::Invalid(format!("Run {} has no provider thread.", run.id)))?;
    let attempt = run
        .active_attempt_id
        .as_ref()
        .and_then(|id| projection.attempts.iter().find(|a| &a.id == id))
        .cloned();
    let node = run
        .root_node_id
        .as_ref()
        .and_then(|id| projection.nodes.iter().find(|n| &n.id == id))
        .cloned();
    let ordinal = projection
        .provider_turns
        .iter()
        .filter(|turn| turn.provider_thread_id == provider_thread.id)
        .map(|turn| turn.ordinal)
        .max()
        .unwrap_or(0)
        + 1;
    let modes = StartedModes {
        runtime_mode: projection.thread.runtime_mode,
        interaction_mode: projection.thread.interaction_mode,
    };
    let known_session = started.provider_session.as_ref().is_some_and(|session| {
        projection
            .provider_sessions
            .iter()
            .any(|s| s.id == session.id)
    });

    if let Some(session) = &started.provider_session {
        provider_thread.provider_session_id = Some(session.id.clone());
        let body = if known_session {
            EventBody::ProviderSessionUpdated(Box::new(session.clone()))
        } else {
            EventBody::ProviderSessionAttached(Box::new(session.clone()))
        };
        ctx.emit(meta.clone(), body);
    }
    provider_thread.status = ProviderThreadStatus::Active;
    provider_thread.native_thread_ref = started
        .native_thread_ref
        .clone()
        .or(provider_thread.native_thread_ref);
    provider_thread.updated_at = now;
    let provider_thread_id = provider_thread.id.clone();
    ctx.emit(
        meta.clone(),
        EventBody::ProviderThreadUpdated(Box::new(provider_thread)),
    );

    if let Some(mut attempt) = attempt {
        attempt.status = RunAttemptStatus::Running;
        attempt.started_at = Some(now);
        attempt.provider_turn_id = Some(started.provider_turn_id.clone());
        attempt.started_modes = Some(modes);
        ctx.emit(meta.clone(), EventBody::RunAttemptUpdated(attempt));
    }
    if let Some(mut node) = node {
        node.status = NodeStatus::Running;
        node.started_at = Some(now);
        node.provider_turn_id = Some(started.provider_turn_id.clone());
        ctx.emit(meta.clone(), EventBody::NodeUpdated(node));
    }
    let mut running = run.clone();
    running.status = RunStatus::Running;
    running.started_at = Some(now);
    ctx.emit(meta.clone(), EventBody::RunUpdated(Box::new(running)));
    ctx.emit(
        meta,
        EventBody::ProviderTurnUpdated(Box::new(ProviderTurn {
            id: started.provider_turn_id.clone(),
            provider_thread_id,
            node_id: run
                .root_node_id
                .clone()
                .expect("a started run has a root node"),
            run_attempt_id: run.active_attempt_id.clone(),
            native_turn_ref: started.native_turn_ref.clone(),
            native_thread_ref: None,
            ordinal,
            status: ProviderTurnStatus::Running,
            started_at: Some(now),
            completed_at: None,
            token_usage: None,
            turn_token_usage: None,
            model: Some(run.model_selection.model.clone()),
            prompt_dropped: None,
        })),
    );
    Ok(())
}

fn item_updated(
    ctx: &mut Ctx,
    run_id: &RunId,
    item: &TurnItem,
    message: Option<&ConversationMessage>,
) -> Result<(), Rejection> {
    let run = find_run(ctx, run_id)?;
    let TurnItem::Known(known) = item else {
        return Err(Rejection::Invalid(
            "Unknown turn item types cannot be written.".into(),
        ));
    };
    let mut known = (**known).clone();
    let existing = ctx
        .projection
        .turn_items
        .iter()
        .filter_map(TurnItem::known)
        .find(|existing| existing.id == known.id);
    // An item the thread has not seen gets its ordinal from the run's counter.
    known.ordinal = match existing {
        Some(existing) => existing.ordinal,
        None if known.ordinal == 0 => next_turn_item_ordinal(&ctx.projection, &run),
        None => known.ordinal,
    };
    if known.provider_thread_id.is_none() {
        known.provider_thread_id = run.provider_thread_id.clone();
    }
    let meta = provider_meta(ctx, &run);
    if let Some(message) = message {
        ctx.emit(
            meta.clone(),
            EventBody::MessageUpdated(Box::new(message.clone())),
        );
    }
    ctx.emit(meta, EventBody::TurnItemUpdated(known.into()));
    Ok(())
}

fn request_opened(
    ctx: &mut Ctx,
    run_id: &RunId,
    request: &RuntimeRequest,
    body: &TurnItemBody,
) -> Result<(), Rejection> {
    let run = find_run(ctx, run_id)?;
    if !is_active(&run) {
        return Err(Rejection::Invalid(format!(
            "Run {} is {} and cannot open a request.",
            run.id,
            status_name(run.status)
        )));
    }
    if request.status != RuntimeRequestStatus::Pending {
        return Err(Rejection::Invalid(format!(
            "Runtime request {} must open pending.",
            request.id
        )));
    }
    let kind = match body {
        TurnItemBody::ApprovalRequest(_) => NodeKind::ApprovalRequest,
        TurnItemBody::UserInputRequest(_) => NodeKind::UserInputRequest,
        _ => {
            return Err(Rejection::Invalid(
                "A runtime request opens with an approval or question item.".into(),
            ));
        }
    };
    let now = ctx.now;
    let meta = provider_meta(ctx, &run).node(request.node_id.clone());
    let root = run
        .root_node_id
        .clone()
        .expect("an active run has a root node");
    let node = ExecutionNode {
        id: request.node_id.clone(),
        thread_id: run.thread_id.clone(),
        run_id: Some(run.id.clone()),
        parent_node_id: Some(root.clone()),
        root_node_id: root,
        kind,
        status: NodeStatus::Waiting,
        counts_for_run: true,
        provider_thread_id: run.provider_thread_id.clone(),
        provider_turn_id: request.provider_turn_id.clone(),
        native_item_ref: request.native_request_ref.clone(),
        runtime_request_id: Some(request.id.clone()),
        checkpoint_scope_id: None,
        started_at: Some(now),
        completed_at: None,
    };
    let item = KnownTurnItem {
        deferred_work: None,
        tool_non_execution_kind: None,
        tool_surface: None,
        tool_icon: None,
        tool_source: None,
        id: approval_turn_item(&request.id),
        thread_id: run.thread_id.clone(),
        run_id: Some(run.id.clone()),
        node_id: Some(request.node_id.clone()),
        provider_thread_id: run.provider_thread_id.clone(),
        provider_turn_id: request.provider_turn_id.clone(),
        native_item_ref: request.native_request_ref.clone(),
        parent_item_id: None,
        ordinal: next_turn_item_ordinal(&ctx.projection, &run),
        status: ItemStatus::Waiting,
        title: None,
        started_at: Some(now),
        completed_at: None,
        updated_at: now,
        body: body.clone(),
    };
    ctx.emit(
        meta.clone(),
        EventBody::RuntimeRequestUpdated(request.clone()),
    );
    ctx.emit(meta.clone(), EventBody::NodeUpdated(node));
    ctx.emit(meta, EventBody::TurnItemUpdated(item.into()));
    Ok(())
}

struct Ending {
    run: RunStatus,
    attempt: RunAttemptStatus,
    node: NodeStatus,
    turn: ProviderTurnStatus,
    item: ItemStatus,
}

fn ending(outcome: &TurnOutcome) -> Ending {
    match outcome {
        TurnOutcome::Completed => Ending {
            run: RunStatus::Completed,
            attempt: RunAttemptStatus::Completed,
            node: NodeStatus::Completed,
            turn: ProviderTurnStatus::Completed,
            item: ItemStatus::Completed,
        },
        TurnOutcome::Interrupted => Ending {
            run: RunStatus::Interrupted,
            attempt: RunAttemptStatus::Interrupted,
            node: NodeStatus::Interrupted,
            turn: ProviderTurnStatus::Interrupted,
            item: ItemStatus::Interrupted,
        },
        TurnOutcome::Cancelled => Ending {
            run: RunStatus::Cancelled,
            attempt: RunAttemptStatus::Cancelled,
            node: NodeStatus::Cancelled,
            turn: ProviderTurnStatus::Cancelled,
            item: ItemStatus::Cancelled,
        },
        TurnOutcome::Failed(_) => Ending {
            run: RunStatus::Failed,
            attempt: RunAttemptStatus::Failed,
            node: NodeStatus::Failed,
            turn: ProviderTurnStatus::Failed,
            item: ItemStatus::Failed,
        },
    }
}

fn is_open(status: ItemStatus) -> bool {
    matches!(
        status,
        ItemStatus::Idle | ItemStatus::Pending | ItemStatus::Running | ItemStatus::Waiting
    )
}

fn turn_completed(ctx: &mut Ctx, run_id: &RunId, outcome: &TurnOutcome) -> Result<(), Rejection> {
    let run = find_run(ctx, run_id)?;
    if !is_active(&run) {
        return Err(Rejection::Invalid(format!(
            "Run {} is {} and has no turn to end.",
            run.id,
            status_name(run.status)
        )));
    }
    let end = ending(outcome);
    let now = ctx.now;
    let meta = provider_meta(ctx, &run);
    let root_id = run
        .root_node_id
        .clone()
        .expect("an active run has a root node");

    // The provider turn, if one began.
    if let Some(mut turn) = running_turn(&ctx.projection, &run).cloned() {
        turn.status = end.turn;
        turn.completed_at = Some(now);
        ctx.emit(meta.clone(), EventBody::ProviderTurnUpdated(Box::new(turn)));
    }

    // Requests still waiting on a person die with the turn that asked.
    let open_requests: Vec<RuntimeRequest> = ctx
        .projection
        .runtime_requests
        .iter()
        .filter(|request| request.status == RuntimeRequestStatus::Pending)
        .filter(|request| {
            ctx.projection
                .nodes
                .iter()
                .any(|node| node.id == request.node_id && node.run_id.as_ref() == Some(&run.id))
        })
        .cloned()
        .collect();
    for mut request in open_requests {
        request.status = RuntimeRequestStatus::Cancelled;
        request.resolved_at = Some(now);
        ctx.emit(meta.clone(), EventBody::RuntimeRequestUpdated(request));
    }
    // Work still open under the root ends with it.
    let open_nodes: Vec<ExecutionNode> = ctx
        .projection
        .nodes
        .iter()
        .filter(|node| node.run_id.as_ref() == Some(&run.id) && node.id != root_id)
        .filter(|node| {
            matches!(
                node.status,
                NodeStatus::Idle | NodeStatus::Pending | NodeStatus::Running | NodeStatus::Waiting
            )
        })
        .cloned()
        .collect();
    for mut node in open_nodes {
        node.status = end.node;
        node.completed_at = Some(now);
        ctx.emit(meta.clone(), EventBody::NodeUpdated(node));
    }
    let open_items: Vec<KnownTurnItem> = ctx
        .projection
        .turn_items
        .iter()
        .filter_map(TurnItem::known)
        .filter(|item| item.run_id.as_ref() == Some(&run.id) && is_open(item.status))
        .cloned()
        .collect();
    for mut item in open_items {
        item.status = end.item;
        item.completed_at = Some(now);
        item.updated_at = now;
        match &mut item.body {
            TurnItemBody::AssistantMessage(body) => body.streaming = false,
            TurnItemBody::Reasoning(body) => body.streaming = false,
            _ => {}
        }
        ctx.emit(meta.clone(), EventBody::TurnItemUpdated(item.into()));
    }

    let provider_thread_id = run.provider_thread_id.clone();
    match outcome {
        TurnOutcome::Failed(failure) => {
            let item = KnownTurnItem {
                deferred_work: None,
                tool_non_execution_kind: None,
                tool_surface: None,
                tool_icon: None,
                tool_source: None,
                id: run_signal_turn_item(&run.id, "failure"),
                thread_id: run.thread_id.clone(),
                run_id: Some(run.id.clone()),
                node_id: Some(root_id.clone()),
                provider_thread_id: provider_thread_id.clone(),
                provider_turn_id: None,
                native_item_ref: None,
                parent_item_id: None,
                ordinal: next_turn_item_ordinal(&ctx.projection, &run),
                status: ItemStatus::Failed,
                title: None,
                started_at: Some(now),
                completed_at: Some(now),
                updated_at: now,
                body: TurnItemBody::Error(ErrorItem {
                    failure: failure.clone(),
                    retry: None,
                }),
            };
            ctx.emit(meta.clone(), EventBody::TurnItemUpdated(item.into()));
        }
        TurnOutcome::Interrupted if stop_reached(&ctx.projection, &run) => {
            let request_id = run_signal_turn_item(&run.id, "interrupt-request");
            let item = KnownTurnItem {
                deferred_work: None,
                tool_non_execution_kind: None,
                tool_surface: None,
                tool_icon: None,
                tool_source: None,
                id: run_signal_turn_item(&run.id, "interrupt-result"),
                thread_id: run.thread_id.clone(),
                run_id: Some(run.id.clone()),
                node_id: Some(root_id.clone()),
                provider_thread_id: provider_thread_id.clone(),
                provider_turn_id: None,
                native_item_ref: None,
                parent_item_id: Some(request_id),
                ordinal: next_turn_item_ordinal(&ctx.projection, &run),
                status: ItemStatus::Interrupted,
                title: Some("Interrupted".to_owned()),
                started_at: Some(now),
                completed_at: Some(now),
                updated_at: now,
                body: TurnItemBody::RunInterruptResult(RunInterruptResultItem {
                    message: "Run interrupted".to_owned(),
                }),
            };
            ctx.emit(meta.clone(), EventBody::TurnItemUpdated(item.into()));
        }
        _ => {}
    }

    if let Some(mut attempt) = run
        .active_attempt_id
        .as_ref()
        .and_then(|id| ctx.projection.attempts.iter().find(|a| &a.id == id))
        .cloned()
    {
        attempt.status = end.attempt;
        attempt.completed_at = Some(now);
        ctx.emit(meta.clone(), EventBody::RunAttemptUpdated(attempt));
    }
    let root = ctx
        .projection
        .nodes
        .iter()
        .find(|n| n.id == root_id)
        .cloned();
    let scope_id = root
        .as_ref()
        .and_then(|node| node.checkpoint_scope_id.clone());
    if let Some(mut root) = root {
        root.status = end.node;
        root.completed_at = Some(now);
        ctx.emit(meta.clone(), EventBody::NodeUpdated(root));
    }
    let mut ended = run.clone();
    ended.status = end.run;
    ended.completed_at = Some(now);
    ctx.emit(meta, EventBody::RunUpdated(Box::new(ended)));

    // A finished turn leaves a checkpoint to capture; its landing starts the next queued run.
    if let (Some(scope_id), true) = (
        scope_id,
        matches!(
            end.run,
            RunStatus::Completed | RunStatus::Interrupted | RunStatus::Cancelled
        ),
    ) {
        ctx.enqueue_as(
            None,
            format!("effect:checkpoint.capture:{}", run.id),
            Effect::CheckpointCapture {
                run_id: run.id.clone(),
                scope_id,
            },
        );
    }
    // A failure holds waiting work for a person, whatever the provider's class of error.
    if matches!(outcome, TurnOutcome::Failed(failure) if failure.class != ProviderFailureClass::ValidationError)
    {
        crate::decide::hold_queue(ctx);
    }
    crate::decide::start_next_queued(ctx);
    Ok(())
}

fn checkpoint_captured(
    ctx: &mut Ctx,
    run_id: &RunId,
    checkpoint: &Checkpoint,
) -> Result<(), Rejection> {
    let run = find_run(ctx, run_id)?;
    let now = ctx.now;
    let meta = provider_meta(ctx, &run);
    let item = KnownTurnItem {
        deferred_work: None,
        tool_non_execution_kind: None,
        tool_surface: None,
        tool_icon: None,
        tool_source: None,
        id: turn_item_from_provider_item(
            &ctx.caps.driver,
            &format!("checkpoint:{}", checkpoint.id),
        ),
        thread_id: run.thread_id.clone(),
        run_id: Some(run.id.clone()),
        node_id: run.root_node_id.clone(),
        provider_thread_id: run.provider_thread_id.clone(),
        provider_turn_id: None,
        native_item_ref: None,
        parent_item_id: None,
        ordinal: next_turn_item_ordinal(&ctx.projection, &run),
        status: ItemStatus::Completed,
        title: None,
        started_at: Some(checkpoint.captured_at),
        completed_at: Some(checkpoint.captured_at),
        updated_at: now,
        body: TurnItemBody::Checkpoint(CheckpointItem {
            checkpoint_id: checkpoint.id.clone(),
            scope_id: checkpoint.scope_id.clone(),
            files: checkpoint.files.clone(),
            files_total: checkpoint.files_total.clone(),
            files_omitted: None,
        }),
    };
    ctx.emit(
        meta.clone(),
        EventBody::CheckpointCaptured(checkpoint.clone()),
    );
    ctx.emit(meta.clone(), EventBody::TurnItemUpdated(item.into()));
    let mut stamped = run;
    stamped.checkpoint_id = Some(checkpoint.id.clone());
    ctx.emit(meta, EventBody::RunUpdated(Box::new(stamped)));
    crate::decide::start_next_queued(ctx);
    Ok(())
}
