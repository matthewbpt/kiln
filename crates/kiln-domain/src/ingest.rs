//! Provider input: what an adapter reports about a turn, turned into events.
//!
//! Provider events carry no command and no receipt; the caller commits them like any other
//! plan. The adapter reports facts (a turn started, an item changed, a request opened, the
//! turn ended); this module owns every status transition they cause.

use std::collections::HashSet;

use kiln_protocol::ids::{
    CheckpointScopeId, CommandId, NodeId, ProviderSessionId, ProviderTurnId, RunId,
    RuntimeRequestId, TurnItemId, approval_turn_item, run_signal_turn_item,
    turn_item_from_provider_item,
};
use kiln_protocol::orchestration::{
    Checkpoint, CheckpointItem, ContextHandoff, ConversationMessage, ErrorItem, EventBody,
    ExecutionNode, ItemStatus, KnownTurnItem, MessageDispatch, NativeRefStrength, NodeKind,
    NodeStatus, NoticeLevel, ProviderFailure, ProviderFailureClass, ProviderRef, ProviderSession,
    ProviderSessionDetached, ProviderThread, ProviderThreadStatus, ProviderTurn,
    ProviderTurnStatus, ProviderTurnTokenUsage, ResponseCapability, Run, RunAttemptStatus,
    RunInterruptResultItem, RunStatus, RuntimeRequest, RuntimeRequestStatus, StartedModes,
    SystemNoticeItem, ThreadProjection, TurnItem, TurnItemBody,
};
use kiln_protocol::time::Timestamp;

use crate::build::run_item;
use crate::ctx::{Ctx, Meta, Origin};
use crate::query::{is_active, next_turn_item_ordinal, running_turn, status_name, stop_reached};
use crate::{Caps, Effect, IdSource, Plan, Rejection};

/// What a provider adapter reports. Each variant names the run it belongs to.
#[derive(Clone, Debug, PartialEq)]
#[allow(clippy::large_enum_variant)] // short-lived input value; boxing buys nothing
pub enum ProviderInput {
    /// The user typed a prompt in the CLI of a Terminal thread. The only way such a thread gets
    /// a run; a client's `message.dispatch` is refused.
    PromptTyped(Box<MessageDispatch>),
    /// The provider accepted the run's prompt and began a turn.
    TurnStarted(TurnStarted),
    /// A turn item (assistant text, a tool call, reasoning...) was created or changed. An item
    /// the thread has not seen gets its ordinal here, so the adapter leaves it at 0.
    ItemUpdated {
        run_id: RunId,
        item: TurnItem,
        message: Option<ConversationMessage>,
    },
    /// A warning about the thread as a whole, which belongs to no run. Not repeated when it is
    /// already the last thing in the thread.
    ThreadNotice {
        id: TurnItemId,
        message: String,
    },
    /// The provider did not end the run although the user stopped it, and still works on it
    /// (T3's `thread.interrupt.unresponsive`). `message` tells the user what to do.
    StopUnanswered {
        run_id: RunId,
        notice_id: TurnItemId,
        message: String,
    },
    /// The provider asks for an approval or an answer. `body` is the matching
    /// `approval_request` or `user_input_request` turn item body.
    RuntimeRequestOpened {
        run_id: RunId,
        parent_node_id: Option<NodeId>,
        request: RuntimeRequest,
        body: TurnItemBody,
    },
    RuntimeRequestCancelled {
        request_id: RuntimeRequestId,
    },
    /// The user answered in the provider's own interface, which does not say how.
    RuntimeRequestAnswered {
        request_id: RuntimeRequestId,
    },
    /// The answer someone gave to a request was recorded, but another had come first where the
    /// request was raised, and nobody says which.
    RuntimeRequestAnswerLost {
        request_id: RuntimeRequestId,
    },
    /// The time to answer from here ran out. Only the provider's own interface still takes an
    /// answer, as `reason` tells the user.
    RuntimeRequestUnanswerable {
        request_id: RuntimeRequestId,
        reason: String,
    },
    /// The provider measured how full the run's context window is. Lands on the turn that is
    /// running (`OrchestrationV2ProviderTurn.tokenUsage`); a measurement with no turn is dropped.
    TokenUsage {
        run_id: RunId,
        usage: ProviderTurnTokenUsage,
    },
    TurnTokenUsage {
        run_id: RunId,
        usage: serde_json::Value,
    },
    /// The provider said which model the running turn is on. Never the one asked for.
    TurnModel {
        run_id: RunId,
        model: String,
    },
    /// The turn ended.
    TurnCompleted {
        run_id: RunId,
        outcome: TurnOutcome,
    },
    /// The provider refused the run's prompt: its conversation holds nothing of it. The run
    /// fails, and `handoffs` are the rows as they were before the prompt carried them.
    PromptRefused {
        run_id: RunId,
        handoffs: Vec<ContextHandoff>,
        failure: ProviderFailure,
    },
    /// The delivery state of context handoffs that go out with the run's prompt changed.
    HandoffsUpdated {
        run_id: RunId,
        handoffs: Vec<ContextHandoff>,
    },
    /// The run of a fork's first message has its context: see [`ForkDelivery`].
    ForkResolved {
        run_id: RunId,
        delivery: ForkDelivery,
    },
    /// The provider session's own state changed (its phase, a failure, or its end).
    SessionUpdated(Box<ProviderSession>),
    /// The session a `provider-session.detach` effect let go of is closed. Its row went with the
    /// decision; a late report may have brought it back.
    SessionDetached {
        provider_session_id: ProviderSessionId,
        reason: Option<String>,
    },
    /// The `checkpoint.capture` effect landed a checkpoint for a finished run.
    CheckpointCaptured {
        run_id: RunId,
        checkpoint: Checkpoint,
    },
    /// Where the provider's conversation stood when the run's turn ended: the point a later
    /// rollback resumes at, and the head the next turn resumes from. Precedes `TurnCompleted`.
    TurnCursor {
        run_id: RunId,
        native_turn_ref: ProviderRef,
    },
    /// The workspace as it was before a run, when no earlier checkpoint stands for that state:
    /// the first run's baseline, or the one after a rollback made the old one stale.
    BaselineCaptured(Checkpoint),
    /// The `provider-thread.rollback` effect rewound the provider (and the files) to the
    /// checkpoint with this turn count: every later run is rolled back.
    RollbackApplied(RollbackApplied),
    /// The rollback could not be done; the thread carries the message (`checkpoint.rollback.fail`).
    RollbackFailed {
        request_id: CommandId,
        message: String,
    },
    /// The reset of a usage limit became known after its turn ended (a later rate-limit update;
    /// T3 re-emits the limited failure item with `resetAt`). Fills the run's failure item, so the
    /// thread's `usageLimitResetAt` and recovery follow. A failure that is not an unreset usage
    /// limit is left alone.
    FailureResetKnown {
        run_id: RunId,
        reset_at: String,
    },
    /// The background work the thread's provider session still runs past its turns, in full
    /// (the active provider thread's `pendingBackgroundTasks`). Not tied to a run.
    BackgroundTasks {
        tasks: Vec<kiln_protocol::orchestration::PendingBackgroundTask>,
    },
    /// A new session opened for the run: what the last one on its provider thread still ran in
    /// the background ended with that one, which cannot say so any more.
    BackgroundTasksGone {
        run_id: RunId,
    },
    /// A subagent the provider runs itself changed. It writes to its child thread as well, so it
    /// goes through [`crate::ingest_subagent`], which also takes that thread; [`ingest`]
    /// refuses it.
    NativeSubagent(crate::SubagentInput),
}

/// How a fork's first run gets the context it was forked with.
#[derive(Clone, Debug, PartialEq)]
pub enum ForkDelivery {
    /// The provider branched the source's native conversation.
    Native {
        forked_from: kiln_protocol::orchestration::ProviderThreadForkedFrom,
    },
    /// The history goes ahead of the prompt. `source_runs` are the source thread's.
    Portable { source_runs: Vec<Run> },
    /// Branching failed for good (`reason`), so it is [`ForkDelivery::Portable`] after all.
    NativeFailed {
        source_runs: Vec<Run>,
        reason: String,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub struct RollbackApplied {
    /// The rollback command this answers; a rollback that is no longer the thread's current
    /// one (a newer request replaced it) changes nothing.
    pub request_id: CommandId,
    pub scope_id: CheckpointScopeId,
    /// The checkpoint's `appRunOrdinal` (0: before the first run).
    pub target_ordinal: u64,
    /// The provider thread as its adapter left it after rewinding (a new native head, or a fresh
    /// native thread when the rewind reached the thread start).
    pub provider_thread: ProviderThread,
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
        ProviderInput::PromptTyped(message) => crate::decide::typed_in_cli(&mut ctx, message)?,
        ProviderInput::TurnStarted(started) => turn_started(&mut ctx, started)?,
        ProviderInput::ItemUpdated {
            run_id,
            item,
            message,
        } => item_updated(&mut ctx, run_id, item, message.as_ref())?,
        ProviderInput::ThreadNotice { id, message } => thread_notice(&mut ctx, id, message),
        ProviderInput::StopUnanswered {
            run_id,
            notice_id,
            message,
        } => stop_unanswered(&mut ctx, run_id, notice_id, message)?,
        ProviderInput::RuntimeRequestOpened {
            run_id,
            parent_node_id,
            request,
            body,
        } => request_opened(&mut ctx, run_id, parent_node_id.as_ref(), request, body)?,
        ProviderInput::RuntimeRequestCancelled { request_id } => {
            request_closed(&mut ctx, request_id, false)
        }
        ProviderInput::RuntimeRequestAnswered { request_id } => {
            request_closed(&mut ctx, request_id, true)
        }
        ProviderInput::RuntimeRequestAnswerLost { request_id } => {
            request_answer_lost(&mut ctx, request_id)
        }
        ProviderInput::RuntimeRequestUnanswerable { request_id, reason } => {
            request_unanswerable(&mut ctx, request_id, reason)
        }
        ProviderInput::TokenUsage { run_id, usage } => token_usage(&mut ctx, run_id, usage)?,
        ProviderInput::TurnTokenUsage { run_id, usage } => {
            let run = find_run(&ctx, run_id)?;
            if let Some(mut turn) = running_turn(&ctx.projection, &run).cloned() {
                turn.turn_token_usage = Some(usage.clone());
                let meta = provider_meta(&ctx, &run);
                ctx.emit(meta, EventBody::ProviderTurnUpdated(Box::new(turn)));
            }
        }
        ProviderInput::TurnModel { run_id, model } => turn_model(&mut ctx, run_id, model)?,
        ProviderInput::TurnCompleted { run_id, outcome } => {
            turn_completed(&mut ctx, run_id, outcome)?
        }
        ProviderInput::PromptRefused {
            run_id,
            handoffs,
            failure,
        } => {
            let run = find_run(&ctx, run_id)?;
            // The provider's end may have been reported first: the run is over, but its prompt
            // was still never taken.
            let turn = ctx.projection.provider_turns.iter().rfind(|turn| {
                turn.run_attempt_id.is_some() && turn.run_attempt_id == run.active_attempt_id
            });
            if let Some(mut turn) = turn.cloned() {
                turn.prompt_dropped = Some(true);
                let meta = provider_meta(&ctx, &run);
                ctx.emit(meta, EventBody::ProviderTurnUpdated(Box::new(turn)));
            }
            handoffs_updated(&mut ctx, &run, handoffs);
            if is_active(&run) {
                turn_completed(&mut ctx, run_id, &TurnOutcome::Failed(failure.clone()))?
            }
        }
        ProviderInput::HandoffsUpdated { run_id, handoffs } => {
            let run = find_run(&ctx, run_id)?;
            handoffs_updated(&mut ctx, &run, handoffs)
        }
        ProviderInput::ForkResolved { run_id, delivery } => {
            let run = find_run(&ctx, run_id)?;
            crate::decide::deliver_fork(&mut ctx, &run, delivery)
        }
        ProviderInput::SessionDetached {
            provider_session_id,
            reason,
        } => session_detached(&mut ctx, provider_session_id, reason.clone()),
        ProviderInput::CheckpointCaptured { run_id, checkpoint } => {
            checkpoint_captured(&mut ctx, run_id, checkpoint)?
        }
        ProviderInput::SessionUpdated(session) => session_updated(&mut ctx, session),
        ProviderInput::TurnCursor {
            run_id,
            native_turn_ref,
        } => turn_cursor(&mut ctx, run_id, native_turn_ref)?,
        ProviderInput::BaselineCaptured(checkpoint) => baseline_captured(&mut ctx, checkpoint),
        ProviderInput::RollbackApplied(applied) => rollback_applied(&mut ctx, applied)?,
        ProviderInput::RollbackFailed {
            request_id,
            message,
        } => rollback_failed(&mut ctx, request_id, message)?,
        ProviderInput::BackgroundTasks { tasks } => background_tasks(&mut ctx, tasks),
        ProviderInput::BackgroundTasksGone { run_id } => {
            // Not always the active one yet: the thread may come back from another provider.
            let id = find_run(&ctx, run_id)?.provider_thread_id;
            let mut threads = ctx.projection.provider_threads.iter();
            if let Some(provider_thread) = threads.find(|p| Some(&p.id) == id.as_ref()).cloned()
                && provider_thread.pending_background_tasks.is_some()
            {
                set_background_tasks(&mut ctx, provider_thread, &[]);
            }
        }
        ProviderInput::FailureResetKnown { run_id, reset_at } => {
            failure_reset_known(&mut ctx, run_id, reset_at)?
        }
        ProviderInput::NativeSubagent(_) => {
            return Err(Rejection::Invalid(
                "A native subagent report also writes its child thread: use ingest_subagent."
                    .into(),
            ));
        }
    }
    Ok(ctx.finish())
}

/// A session the thread has not seen attaches; one it has is updated.
fn session_updated(ctx: &mut Ctx, session: &ProviderSession) {
    let known = ctx
        .projection
        .provider_sessions
        .iter()
        .any(|s| s.id == session.id);
    let meta = Meta {
        provider_instance_id: Some(session.provider_instance_id.clone()),
        driver: Some(session.driver.clone()),
        ..Meta::default()
    };
    let body = if known {
        EventBody::ProviderSessionUpdated(Box::new(session.clone()))
    } else {
        EventBody::ProviderSessionAttached(Box::new(session.clone()))
    };
    ctx.emit(meta, body);
}

fn session_detached(ctx: &mut Ctx, id: &ProviderSessionId, reason: Option<String>) {
    let Some(session) = ctx
        .projection
        .provider_sessions
        .iter()
        .find(|s| &s.id == id)
    else {
        return;
    };
    let meta = Meta {
        provider_instance_id: Some(session.provider_instance_id.clone()),
        driver: Some(session.driver.clone()),
        ..Meta::default()
    };
    let detached = ProviderSessionDetached {
        provider_session_id: id.clone(),
        detached_at: ctx.now,
        reason,
    };
    ctx.emit(meta, EventBody::ProviderSessionDetached(detached));
}

fn handoffs_updated(ctx: &mut Ctx, run: &Run, handoffs: &[ContextHandoff]) {
    for handoff in handoffs {
        let handoff = ContextHandoff {
            updated_at: ctx.now,
            ..handoff.clone()
        };
        let meta = provider_meta(ctx, run);
        ctx.emit(meta, EventBody::ContextHandoffUpdated(Box::new(handoff)));
    }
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
            model: None,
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

fn stop_unanswered(
    ctx: &mut Ctx,
    run_id: &RunId,
    notice_id: &TurnItemId,
    message: &str,
) -> Result<(), Rejection> {
    let run = find_run(ctx, run_id)?;
    let request_id = run_signal_turn_item(run_id, "interrupt-request");
    let request = ctx
        .projection
        .turn_items
        .iter()
        .filter_map(TurnItem::known)
        .find(|item| item.id == request_id)
        .cloned();
    // One that ended late needs no telling.
    if let Some(mut item) = request.filter(|_| is_active(&run))
        && let TurnItemBody::RunInterruptRequest(request) = &mut item.body
    {
        request.unresponsive_at = Some(ctx.now);
        item.updated_at = ctx.now;
        ctx.emit(
            provider_meta(ctx, &run),
            EventBody::TurnItemUpdated(item.into()),
        );
        thread_notice(ctx, notice_id, message);
    }
    Ok(())
}

fn thread_notice(ctx: &mut Ctx, id: &TurnItemId, message: &str) {
    let last = ctx
        .projection
        .turn_items
        .iter()
        .filter_map(TurnItem::known)
        .max_by_key(|item| item.ordinal);
    if let Some(TurnItemBody::SystemNotice(last)) = last.map(|item| &item.body)
        && last.message == message
    {
        return;
    }
    let ordinal = last.map_or(0, |item| item.ordinal) + 1;
    let now = ctx.now;
    let item = KnownTurnItem {
        deferred_work: None,
        tool_non_execution_kind: None,
        tool_surface: None,
        tool_icon: None,
        tool_source: None,
        id: id.clone(),
        thread_id: ctx.projection.thread.id.clone(),
        run_id: None,
        node_id: None,
        provider_thread_id: None,
        provider_turn_id: None,
        native_item_ref: None,
        parent_item_id: None,
        ordinal,
        status: ItemStatus::Completed,
        title: None,
        started_at: Some(now),
        completed_at: Some(now),
        updated_at: now,
        body: TurnItemBody::SystemNotice(SystemNoticeItem {
            message: message.to_owned(),
            level: Some(NoticeLevel::Warning),
            mcp_sign_in: None,
        }),
    };
    let meta = Meta::thread(&ctx.projection.thread).driver(ctx.caps.driver.clone());
    ctx.emit(meta, EventBody::TurnItemUpdated(item.into()));
}

fn request_opened(
    ctx: &mut Ctx,
    run_id: &RunId,
    parent_node_id: Option<&NodeId>,
    request: &RuntimeRequest,
    body: &TurnItemBody,
) -> Result<(), Rejection> {
    let run = find_run(ctx, run_id)?;
    if !is_active(&run)
        && !crate::native_subagent::native_subagent_parent(&ctx.projection, parent_node_id)
    {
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
        parent_node_id: Some(parent_node_id.cloned().unwrap_or_else(|| root.clone())),
        root_node_id: root,
        kind,
        status: NodeStatus::Waiting,
        // A question asked by message leaves the run free to finish.
        counts_for_run: !matches!(request.response_capability, ResponseCapability::Message),
        provider_thread_id: run.provider_thread_id.clone(),
        provider_turn_id: request.provider_turn_id.clone(),
        native_item_ref: request.native_request_ref.clone(),
        runtime_request_id: Some(request.id.clone()),
        checkpoint_scope_id: None,
        started_at: Some(now),
        completed_at: None,
    };
    let mut item = run_item(
        &run,
        approval_turn_item(&request.id),
        next_turn_item_ordinal(&ctx.projection, &run),
        ItemStatus::Waiting,
        now,
        body.clone(),
    );
    item.node_id = Some(request.node_id.clone());
    item.provider_turn_id = request.provider_turn_id.clone();
    item.native_item_ref = request.native_request_ref.clone();
    ctx.emit(
        meta.clone(),
        EventBody::RuntimeRequestUpdated(request.clone()),
    );
    ctx.emit(meta.clone(), EventBody::NodeUpdated(node));
    ctx.emit(meta, EventBody::TurnItemUpdated(item.into()));
    Ok(())
}

fn pending_request(ctx: &Ctx, id: &RuntimeRequestId) -> Option<RuntimeRequest> {
    let mut requests = ctx.projection.runtime_requests.iter();
    requests
        .find(|request| &request.id == id && request.status == RuntimeRequestStatus::Pending)
        .cloned()
}

/// The request goes on waiting, but not for an answer from here.
fn request_unanswerable(ctx: &mut Ctx, request_id: &RuntimeRequestId, reason: &str) {
    let Some(mut request) = pending_request(ctx, request_id) else {
        return;
    };
    let run_id = (ctx.projection.nodes.iter())
        .find(|node| node.id == request.node_id)
        .and_then(|node| node.run_id.clone());
    let meta = Meta {
        run_id,
        ..Meta::thread(&ctx.projection.thread)
            .node(request.node_id.clone())
            .driver(ctx.caps.driver.clone())
    };
    request.response_capability = ResponseCapability::NotResumable {
        reason: reason.to_owned(),
    };
    ctx.emit(meta.clone(), EventBody::RuntimeRequestUpdated(request));
    // The reason is in the approval as well: T3's clients say why with a text of their own.
    let item_id = approval_turn_item(request_id);
    let item = (ctx.projection.turn_items.iter())
        .filter_map(TurnItem::known)
        .find(|item| item.id == item_id)
        .cloned();
    if let Some(mut item) = item
        && let TurnItemBody::ApprovalRequest(asked) = &mut item.body
    {
        asked.reason = Some(reason.to_owned());
        item.updated_at = ctx.now;
        ctx.emit(meta, EventBody::TurnItemUpdated(item.into()));
    }
}

/// The answer recorded for a resolved request is not the one that counted.
fn request_answer_lost(ctx: &mut Ctx, request_id: &RuntimeRequestId) {
    let mut requests = ctx.projection.runtime_requests.iter();
    let lost = |request: &&RuntimeRequest| {
        &request.id == request_id
            && request.status == RuntimeRequestStatus::Resolved
            && (request.decision.is_some() || request.answers.is_some())
    };
    let Some(mut request) = requests.find(lost).cloned() else {
        return;
    };
    let node = (ctx.projection.nodes.iter())
        .find(|node| node.id == request.node_id)
        .cloned();
    let item_id = approval_turn_item(request_id);
    let item = (ctx.projection.turn_items.iter())
        .filter_map(TurnItem::known)
        .find(|item| item.id == item_id)
        .cloned();
    let meta = Meta {
        run_id: node.as_ref().and_then(|node| node.run_id.clone()),
        ..Meta::thread(&ctx.projection.thread)
            .node(request.node_id.clone())
            .driver(ctx.caps.driver.clone())
    };
    request.decision = None;
    request.feedback = None;
    request.answers = None;
    ctx.emit(meta.clone(), EventBody::RuntimeRequestUpdated(request));
    // A refusal recorded them as cancelled.
    if let Some(mut node) = node {
        node.status = NodeStatus::Completed;
        ctx.emit(meta.clone(), EventBody::NodeUpdated(node));
    }
    if let Some(mut item) = item {
        item.status = ItemStatus::Completed;
        if let TurnItemBody::UserInputRequest(asked) = &mut item.body {
            asked.question_answer = None;
        }
        item.updated_at = ctx.now;
        ctx.emit(meta, EventBody::TurnItemUpdated(item.into()));
    }
}

/// Closes a request that is still pending: `answered`, or withdrawn.
fn request_closed(ctx: &mut Ctx, request_id: &RuntimeRequestId, answered: bool) {
    let Some(mut request) = pending_request(ctx, request_id) else {
        return;
    };
    let node = ctx
        .projection
        .nodes
        .iter()
        .find(|node| node.id == request.node_id)
        .cloned();
    let item_id = approval_turn_item(request_id);
    let item = ctx
        .projection
        .turn_items
        .iter()
        .filter_map(TurnItem::known)
        .find(|item| item.id == item_id)
        .cloned();
    let now = ctx.now;
    let meta = Meta {
        run_id: node.as_ref().and_then(|node| node.run_id.clone()),
        ..Meta::thread(&ctx.projection.thread)
            .node(request.node_id.clone())
            .driver(ctx.caps.driver.clone())
    };
    let (request_status, node_status, item_status) = if answered {
        (
            RuntimeRequestStatus::Resolved,
            NodeStatus::Completed,
            ItemStatus::Completed,
        )
    } else {
        (
            RuntimeRequestStatus::Cancelled,
            NodeStatus::Cancelled,
            ItemStatus::Cancelled,
        )
    };
    request.status = request_status;
    request.resolved_at = Some(now);
    ctx.emit(meta.clone(), EventBody::RuntimeRequestUpdated(request));
    if let Some(mut node) = node {
        node.status = node_status;
        node.completed_at = Some(now);
        ctx.emit(meta.clone(), EventBody::NodeUpdated(node));
    }
    if let Some(mut item) = item {
        item.status = item_status;
        item.completed_at = Some(now);
        item.updated_at = now;
        ctx.emit(meta, EventBody::TurnItemUpdated(item.into()));
    }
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
    let provider_turn_id = running_turn(&ctx.projection, &run).map(|turn| turn.id.clone());
    if let Some(mut turn) = running_turn(&ctx.projection, &run).cloned() {
        turn.status = end.turn;
        turn.completed_at = Some(now);
        ctx.emit(meta.clone(), EventBody::ProviderTurnUpdated(Box::new(turn)));
    }

    // A question asked by message is answered whenever the user likes, however the turn ends.
    let asked_by_message: HashSet<NodeId> = ctx
        .projection
        .runtime_requests
        .iter()
        .filter(|request| request.status == RuntimeRequestStatus::Pending)
        .filter(|request| matches!(request.response_capability, ResponseCapability::Message))
        .map(|request| request.node_id.clone())
        .collect();
    let keep_child_requests = matches!(outcome, TurnOutcome::Completed);
    let stays_open = |projection: &ThreadProjection, node: &ExecutionNode| {
        asked_by_message.contains(&node.id)
            || keep_child_requests && crate::is_native_subagent_request(projection, node)
    };
    // A native child can keep working on its own turn after the root completes.
    let open_requests: Vec<RuntimeRequest> = ctx
        .projection
        .runtime_requests
        .iter()
        .filter(|request| request.status == RuntimeRequestStatus::Pending)
        .filter(|request| {
            ctx.projection.nodes.iter().any(|node| {
                node.id == request.node_id
                    && node.run_id.as_ref() == Some(&run.id)
                    && !stays_open(&ctx.projection, node)
            })
        })
        .cloned()
        .collect();
    for mut request in open_requests {
        request.status = RuntimeRequestStatus::Cancelled;
        request.resolved_at = Some(now);
        ctx.emit(meta.clone(), EventBody::RuntimeRequestUpdated(request));
    }
    // Work still open under the root ends with it, except subagents: a native one settles by its
    // own rules, and a delegated task runs in its own thread until `child_settled` records it.
    let open_nodes: Vec<ExecutionNode> = ctx
        .projection
        .nodes
        .iter()
        .filter(|node| node.run_id.as_ref() == Some(&run.id) && node.id != root_id)
        .filter(|node| !stays_open(&ctx.projection, node))
        .filter(|node| !ctx.projection.subagents.iter().any(|row| row.id == node.id))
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
        .filter(|item| {
            !ctx.projection.nodes.iter().any(|node| {
                Some(&node.id) == item.node_id.as_ref() && stays_open(&ctx.projection, node)
            })
        })
        .filter(|item| !matches!(item.body, TurnItemBody::Subagent(_)))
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

    match outcome {
        TurnOutcome::Failed(failure) => {
            let mut item = run_item(
                &run,
                run_signal_turn_item(&run.id, "failure"),
                next_turn_item_ordinal(&ctx.projection, &run),
                ItemStatus::Failed,
                now,
                TurnItemBody::Error(ErrorItem {
                    failure: failure.clone(),
                    retry: None,
                }),
            );
            // `makeProviderFailureTurnItem`: the turn's single failure row, titled by class, on
            // the turn that failed.
            item.provider_turn_id = provider_turn_id;
            item.title = Some(
                if failure.class == ProviderFailureClass::UsageLimit {
                    "Usage limit reached"
                } else {
                    "Provider error"
                }
                .to_owned(),
            );
            ctx.emit(meta.clone(), EventBody::TurnItemUpdated(item.into()));
        }
        TurnOutcome::Interrupted if stop_reached(&ctx.projection, &run) => {
            let request_id = run_signal_turn_item(&run.id, "interrupt-request");
            let mut item = run_item(
                &run,
                run_signal_turn_item(&run.id, "interrupt-result"),
                next_turn_item_ordinal(&ctx.projection, &run),
                ItemStatus::Interrupted,
                now,
                TurnItemBody::RunInterruptResult(RunInterruptResultItem {
                    message: "Run interrupted".to_owned(),
                }),
            );
            item.parent_item_id = Some(request_id);
            item.title = Some("Interrupted".to_owned());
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
    // Both an original capture and a redelivered exhaustion can reach the thread lock.
    if run.checkpoint_id.is_some() {
        return Ok(());
    }
    let now = ctx.now;
    let meta = provider_meta(ctx, &run);
    let mut item = run_item(
        &run,
        turn_item_from_provider_item(&ctx.caps.driver, &format!("checkpoint:{}", checkpoint.id)),
        next_turn_item_ordinal(&ctx.projection, &run),
        ItemStatus::Completed,
        now,
        TurnItemBody::Checkpoint(CheckpointItem {
            checkpoint_id: checkpoint.id.clone(),
            scope_id: checkpoint.scope_id.clone(),
            files: checkpoint.files.clone(),
            files_total: checkpoint.files_total.clone(),
            files_omitted: None,
        }),
    );
    item.started_at = Some(checkpoint.captured_at);
    item.completed_at = Some(checkpoint.captured_at);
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

/// The rewind landed: later runs are rolled back, the checkpoints they made go stale, and the
/// provider thread points at the kept history (`CheckpointRollbackService.execute`).
fn rollback_applied(ctx: &mut Ctx, applied: &RollbackApplied) -> Result<(), Rejection> {
    if ctx.projection.thread.rollback_request_id.as_ref() != Some(&applied.request_id) {
        return Err(Rejection::Invalid(format!(
            "Rollback {} is no longer the thread's current rollback.",
            applied.request_id
        )));
    }
    let now = ctx.now;
    let target = applied.target_ordinal;
    let mut provider_thread = applied.provider_thread.clone();
    provider_thread.last_run_ordinal = (target > 0).then_some(target);
    provider_thread.updated_at = now;
    let driver = provider_thread.driver.clone();
    let instance_id = provider_thread.provider_instance_id.clone();
    let meta = Meta {
        driver: Some(driver),
        provider_instance_id: Some(instance_id.clone()),
        ..Meta::default()
    };

    ctx.emit(
        meta,
        EventBody::ProviderThreadUpdated(Box::new(provider_thread)),
    );

    let stale: Vec<Checkpoint> = ctx
        .projection
        .checkpoints
        .iter()
        .filter(|c| {
            c.scope_id == applied.scope_id
                && c.status == kiln_protocol::orchestration::CheckpointStatus::Ready
                && c.app_run_ordinal.is_some_and(|ordinal| ordinal > target)
        })
        .cloned()
        .collect();
    for mut checkpoint in stale {
        let meta = Meta {
            run_id: checkpoint.run_id.clone(),
            node_id: Some(checkpoint.node_id.clone()),
            provider_instance_id: Some(instance_id.clone()),
            ..Meta::default()
        };
        checkpoint.status = kiln_protocol::orchestration::CheckpointStatus::Stale;
        ctx.emit(meta, EventBody::CheckpointCaptured(checkpoint));
    }

    let rolled: Vec<Run> = ctx
        .projection
        .runs
        .iter()
        .filter(|run| run.ordinal > target)
        .filter(|run| {
            matches!(
                run.status,
                RunStatus::Completed
                    | RunStatus::Interrupted
                    | RunStatus::Failed
                    | RunStatus::Cancelled
            )
        })
        .cloned()
        .collect();
    for mut run in rolled {
        let root = run
            .root_node_id
            .as_ref()
            .and_then(|id| ctx.projection.nodes.iter().find(|n| &n.id == id))
            .cloned();
        run.status = RunStatus::RolledBack;
        run.completed_at = Some(now);
        ctx.update_run(run.clone());
        if let Some(mut node) = root {
            node.status = NodeStatus::RolledBack;
            node.completed_at = Some(now);
            ctx.emit(Meta::run(&run), EventBody::NodeUpdated(node));
        }
    }
    Ok(())
}

fn rollback_failed(ctx: &mut Ctx, request_id: &CommandId, message: &str) -> Result<(), Rejection> {
    if ctx.projection.thread.rollback_request_id.as_ref() != Some(request_id) {
        return Err(Rejection::Invalid(format!(
            "Rollback {request_id} is no longer the thread's current rollback."
        )));
    }
    let failure = serde_json::json!({"requestId": request_id, "message": message});
    ctx.mutate_thread(
        kiln_protocol::orchestration::ThreadChange::MetadataUpdated,
        |thread| thread.rollback_failure = Some(Some(failure)),
    );
    Ok(())
}

fn failure_reset_known(ctx: &mut Ctx, run_id: &RunId, reset_at: &str) -> Result<(), Rejection> {
    let run = find_run(ctx, run_id)?;
    let failure_id = run_signal_turn_item(&run.id, "failure");
    let Some(mut item) = ctx
        .projection
        .turn_items
        .iter()
        .filter_map(|item| item.known())
        .find(|item| item.id == failure_id)
        .cloned()
    else {
        return Ok(());
    };
    let TurnItemBody::Error(error) = &mut item.body else {
        return Ok(());
    };
    if error.failure.class != ProviderFailureClass::UsageLimit
        || error.failure.reset_at.clone().flatten().is_some()
    {
        return Ok(());
    }
    error.failure.reset_at = Some(Some(reset_at.to_owned()));
    item.updated_at = ctx.now;
    let meta = provider_meta(ctx, &run);
    ctx.emit(meta, EventBody::TurnItemUpdated(item.into()));
    Ok(())
}

fn token_usage(
    ctx: &mut Ctx,
    run_id: &RunId,
    usage: &ProviderTurnTokenUsage,
) -> Result<(), Rejection> {
    let run = find_run(ctx, run_id)?;
    let meta = provider_meta(ctx, &run);
    if let Some(mut turn) = running_turn(&ctx.projection, &run).cloned() {
        turn.token_usage = Some(usage.clone());
        ctx.emit(meta, EventBody::ProviderTurnUpdated(Box::new(turn)));
    }
    Ok(())
}

fn turn_model(ctx: &mut Ctx, run_id: &RunId, model: &str) -> Result<(), Rejection> {
    let run = find_run(ctx, run_id)?;
    let meta = provider_meta(ctx, &run);
    if let Some(mut turn) = running_turn(&ctx.projection, &run).cloned()
        && turn.model.as_deref() != Some(model)
    {
        turn.model = Some(model.to_owned());
        ctx.emit(meta, EventBody::ProviderTurnUpdated(Box::new(turn)));
    }
    Ok(())
}

fn turn_cursor(ctx: &mut Ctx, run_id: &RunId, cursor: &ProviderRef) -> Result<(), Rejection> {
    let run = find_run(ctx, run_id)?;
    let now = ctx.now;
    let meta = provider_meta(ctx, &run);
    if let Some(mut turn) = running_turn(&ctx.projection, &run).cloned() {
        turn.native_turn_ref = Some(cursor.clone());
        ctx.emit(meta.clone(), EventBody::ProviderTurnUpdated(Box::new(turn)));
    }
    if let Some(mut provider_thread) = run
        .provider_thread_id
        .as_ref()
        .and_then(|id| ctx.projection.provider_threads.iter().find(|p| &p.id == id))
        .cloned()
    {
        provider_thread.native_conversation_head_ref = Some(ProviderRef {
            strength: NativeRefStrength::Weak,
            ..cursor.clone()
        });
        provider_thread.updated_at = now;
        ctx.emit(
            meta,
            EventBody::ProviderThreadUpdated(Box::new(provider_thread)),
        );
    }
    Ok(())
}

fn background_tasks(ctx: &mut Ctx, tasks: &[kiln_protocol::orchestration::PendingBackgroundTask]) {
    let thread = &ctx.projection.thread;
    let provider_thread = ctx
        .projection
        .provider_threads
        .iter()
        .find(|p| Some(&p.id) == thread.active_provider_thread_id.as_ref())
        .or_else(|| ctx.projection.provider_threads.last())
        .cloned();
    if let Some(provider_thread) = provider_thread {
        set_background_tasks(ctx, provider_thread, tasks);
    }
}

fn set_background_tasks(
    ctx: &mut Ctx,
    mut provider_thread: ProviderThread,
    tasks: &[kiln_protocol::orchestration::PendingBackgroundTask],
) {
    if provider_thread.pending_background_tasks.as_deref() == Some(tasks) {
        return;
    }
    provider_thread.pending_background_tasks = Some(tasks.to_vec());
    provider_thread.updated_at = ctx.now;
    let meta = Meta {
        run_id: None,
        node_id: None,
        driver: Some(provider_thread.driver.clone()),
        provider_instance_id: Some(provider_thread.provider_instance_id.clone()),
    };
    ctx.emit(
        meta,
        EventBody::ProviderThreadUpdated(Box::new(provider_thread)),
    );
}

fn baseline_captured(ctx: &mut Ctx, checkpoint: &Checkpoint) {
    let meta = Meta {
        run_id: None,
        node_id: Some(checkpoint.node_id.clone()),
        driver: Some(ctx.caps.driver.clone()),
        provider_instance_id: None,
    };
    ctx.emit(meta, EventBody::CheckpointCaptured(checkpoint.clone()));
}
