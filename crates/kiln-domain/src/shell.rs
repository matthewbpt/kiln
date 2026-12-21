//! `ThreadShell`: the sidebar row, re-derived from the whole projection each time a thread's
//! events land (`threadShellFromProjection`, `ProjectionStore.ts:1885`).
//!
//! The shell `status` is the **stored** status of the latest run. A completed run whose
//! checkpoint capture is still pending reads `completed` here; only command decisions treat it
//! as `waiting` (see `query::blocking_run`).

use std::collections::{HashMap, HashSet};

use kiln_protocol::orchestration::{
    ErrorItem, ExecutionNode, ItemStatus, MessageRole, NodeKind, NodeStatus, PendingBackgroundTask,
    PendingBackgroundTaskKind, PendingRuntimeRequestSummary, ProviderFailure, ProviderFailureClass,
    ResponseCapability, Run, RunStatus, RuntimeRequest, RuntimeRequestKind, RuntimeRequestStatus,
    ShellThreadStatus, SubagentOrigin, ThreadProjection, ThreadShell, TurnItem, TurnItemBody,
    TurnItemVisibility,
};

use crate::query::{latest_executed_run, stop_reached};

/// A native child has a provider root node in place of a run.
pub fn runless_shell_status(roots: impl IntoIterator<Item = ExecutionNode>) -> ShellThreadStatus {
    let latest = roots
        .into_iter()
        .filter(|node| node.kind == NodeKind::RootTurn && node.run_id.is_none())
        .max_by_key(|node| node.started_at);
    match latest.map(|node| node.status) {
        Some(NodeStatus::Pending | NodeStatus::Running) => ShellThreadStatus::Running,
        Some(NodeStatus::Waiting) => ShellThreadStatus::Waiting,
        Some(NodeStatus::Completed) => ShellThreadStatus::Completed,
        Some(NodeStatus::Interrupted) => ShellThreadStatus::Interrupted,
        Some(NodeStatus::Failed) => ShellThreadStatus::Failed,
        Some(NodeStatus::Cancelled) => ShellThreadStatus::Cancelled,
        Some(NodeStatus::RolledBack) => ShellThreadStatus::RolledBack,
        Some(NodeStatus::Idle) | None => ShellThreadStatus::Idle,
    }
}

/// T3's shell tally includes unfinished app-owned and native work after the parent run ends.
pub fn running_subagent_count<'a>(
    runs: &[Run],
    background: impl IntoIterator<Item = &'a PendingBackgroundTask>,
    items: &'a [TurnItem],
) -> Option<u64> {
    let mut tasks = HashMap::new();
    for task in background {
        if task.kind == PendingBackgroundTaskKind::Subagent && !task.task_id.is_empty() {
            let child = tasks.entry(task.task_id.as_str()).or_insert(None);
            *child = child.or(task.child_thread_id.as_ref());
        }
    }
    if latest_unheld_run(runs).is_some_and(|run| run.status == RunStatus::RolledBack) {
        return (!tasks.is_empty()).then_some(0);
    }

    let rolled_back: HashSet<_> = runs
        .iter()
        .filter(|run| run.status == RunStatus::RolledBack)
        .map(|run| &run.id)
        .collect();
    for item in items.iter().filter_map(TurnItem::known) {
        if let TurnItemBody::Subagent(task) = &item.body
            && matches!(
                item.status,
                ItemStatus::Pending | ItemStatus::Running | ItemStatus::Waiting
            )
            && !item
                .run_id
                .as_ref()
                .is_some_and(|id| rolled_back.contains(id))
        {
            let id = if task.origin == SubagentOrigin::AppOwned
                && !task.subagent_id.as_str().is_empty()
            {
                task.subagent_id.as_str()
            } else {
                item.native_item_ref
                    .as_ref()
                    .and_then(|reference| reference.native_id.as_deref())
                    .filter(|id| !id.is_empty())
                    .unwrap_or(item.id.as_str())
            };
            let child = tasks.entry(id).or_insert(None);
            *child = child.or(task.child_thread_id.as_ref());
        }
    }

    let mut children = HashSet::new();
    let count = tasks
        .into_values()
        .filter(|child| child.is_none_or(|id| children.insert(id)))
        .count() as u64;
    (count > 0).then_some(count)
}

pub fn thread_shell(projection: &ThreadProjection) -> ThreadShell {
    let thread = &projection.thread;
    let provider_session = projection
        .provider_sessions
        .iter()
        .filter(|session| session.provider_instance_id == thread.provider_instance_id)
        .max_by_key(|session| session.updated_at);
    let session_error = provider_session.and_then(|session| session.last_error.as_deref());

    let runs = &projection.runs;
    let latest_run = usage_limit_run_presented_as_latest(projection, session_error)
        .or_else(|| latest_unheld_run(runs));
    let active_run = runs
        .iter()
        .filter(|run| is_interruptible(run))
        .max_by_key(|run| run.ordinal);
    let activity_run = runs
        .iter()
        .filter(|run| is_interruptible(run) || run.status == RunStatus::Waiting)
        .max_by_key(|run| run.ordinal);

    let user_messages = || {
        projection.messages.iter().filter(|message| {
            message.role == MessageRole::User && message.idle_compaction.is_none()
        })
    };
    let latest_user_message_at = user_messages().map(|message| message.updated_at).max();
    let latest_user_authored_message_at = user_messages()
        .filter(|message| message.created_by == kiln_protocol::orchestration::Actor::User)
        .map(|message| message.updated_at)
        .max();

    let failure = latest_root_provider_failure(projection, latest_run);
    let (last_error, last_error_class, last_error_code, usage_limit_reset_at) =
        error_summary(failure, session_error);
    let provider_threads = projection.provider_threads.iter().filter(|pt| {
        thread
            .active_provider_thread_id
            .as_ref()
            .is_none_or(|id| &pt.id == id)
    });
    let running_subagent_count = running_subagent_count(
        runs,
        provider_threads.flat_map(|pt| pt.pending_background_tasks.iter().flatten()),
        &projection.turn_items,
    );

    ThreadShell {
        created_by: thread.created_by,
        creation_source: thread.creation_source,
        id: thread.id.clone(),
        project_id: thread.project_id.clone(),
        title: thread.title.clone(),
        provider_instance_id: thread.provider_instance_id.clone(),
        model_selection: thread.model_selection.clone(),
        runtime_mode: thread.runtime_mode,
        interaction_mode: thread.interaction_mode,
        branch: thread.branch.clone(),
        worktree_path: thread.worktree_path.clone(),
        linked_pull_request: thread.linked_pull_request.clone(),
        pull_requests: Some(thread.pull_requests.clone().unwrap_or_default()),
        branch_pull_request: thread.branch_pull_request.clone(),
        issues: thread.issues.clone(),
        lineage: thread.lineage.clone(),
        forked_from: thread.forked_from.clone(),
        active_provider_thread_id: thread.active_provider_thread_id.clone(),
        history_origin: thread.history_origin,
        link_origin: thread.link_origin.clone(),
        delegated_from: thread.delegated_from.clone(),
        workflow_run: thread.workflow_run.clone(),
        latest_run_id: latest_run.map(|run| run.id.clone()),
        latest_run_requested_at: Some(latest_run.map(|run| run.requested_at)),
        latest_run_started_at: Some(latest_run.and_then(|run| run.started_at)),
        latest_run_completed_at: Some(latest_run.and_then(|run| run.completed_at)),
        latest_run_stop_requested: Some(
            latest_run.is_some_and(|run| stop_reached(projection, run)),
        ),
        latest_run_background_wake: Some(false),
        active_run_id: active_run.map(|run| run.id.clone()),
        activity_run_started_at: Some(
            activity_run.and_then(|run| run.work_started_at.or(run.started_at)),
        ),
        activity_run_status: Some(activity_run.map(|run| run.status)),
        blocked_on_thread_wait: Some(false),
        status: latest_run.map_or_else(
            || {
                if crate::is_provider_native_subagent_thread(thread)
                    && thread.active_provider_thread_id.is_some()
                {
                    runless_shell_status(projection.nodes.iter().cloned())
                } else {
                    ShellThreadStatus::Idle
                }
            },
            |run| shell_status(run.status),
        ),
        last_error: Some(last_error),
        last_error_class: Some(last_error_class),
        last_error_code: Some(last_error_code),
        usage_limit_reset_at: Some(usage_limit_reset_at),
        pending_runtime_request: pending_request_summary(&projection.runtime_requests),
        pending_guest_message_count: None,
        latest_visible_message: None,
        latest_user_message_at,
        latest_user_authored_message_at: Some(latest_user_authored_message_at),
        has_actionable_proposed_plan: projection.plans.iter().any(|plan| {
            matches!(
                plan.body,
                kiln_protocol::orchestration::PlanBody::ProposedPlan { .. }
            ) && plan.status == kiln_protocol::orchestration::PlanStatus::Active
        }),
        pending_background_tasks: Some(crate::pull_request_watch::with_watch_tasks(
            projection
                .provider_threads
                .iter()
                .find(|pt| Some(&pt.id) == thread.active_provider_thread_id.as_ref())
                .and_then(|pt| pt.pending_background_tasks.clone())
                .unwrap_or_default(),
            thread.pull_requests.as_deref().unwrap_or_default(),
            active_run.is_some(),
        )),
        running_subagent_count,
        provider_instance_history: Some(provider_instance_history(projection)),
        goal: Some(
            projection
                .provider_threads
                .iter()
                .find(|pt| Some(&pt.id) == thread.active_provider_thread_id.as_ref())
                .and_then(|pt| pt.goal.clone().flatten()),
        ),
        item_count: projection
            .visible_turn_items
            .iter()
            .filter(|row| row.visibility == TurnItemVisibility::Local)
            .count() as u64,
        visible_item_count: projection.visible_turn_items.len() as u64,
        created_at: thread.created_at,
        updated_at: thread.updated_at,
        archived_at: thread.archived_at,
        settled_override: thread.settled_override.flatten(),
        settled_at: thread.settled_at.flatten(),
        unsettled_at: Some(thread.unsettled_at.flatten()),
        snoozed_until: Some(thread.snoozed_until.flatten()),
        snoozed_at: Some(thread.snoozed_at.flatten()),
        limit_recovery: Some(thread.limit_recovery.clone().flatten()),
        pinned_at: Some(thread.pinned_at.flatten()),
        auto_settle_disabled_at: Some(thread.auto_settle_disabled_at.flatten()),
        pin_order_key: Some(thread.pin_order_key.clone().flatten()),
        active_order_key: thread.active_order_key.clone(),
        tags: thread.tags.clone().filter(|tags| !tags.is_empty()),
        last_visited_at: Some(thread.last_visited_at.flatten()),
        opens: Some(thread.opens.clone().flatten()),
        title_regeneration: Some(thread.title_regeneration.clone().flatten()),
        last_title_regeneration: Some(thread.last_title_regeneration.clone().flatten()),
        deleted_at: thread.deleted_at,
    }
}

fn is_interruptible(run: &Run) -> bool {
    matches!(
        run.status,
        RunStatus::Preparing | RunStatus::Starting | RunStatus::Running
    )
}

fn shell_status(status: RunStatus) -> ShellThreadStatus {
    match status {
        RunStatus::Preparing => ShellThreadStatus::Preparing,
        RunStatus::Queued => ShellThreadStatus::Queued,
        RunStatus::Starting => ShellThreadStatus::Starting,
        RunStatus::Running => ShellThreadStatus::Running,
        RunStatus::Waiting => ShellThreadStatus::Waiting,
        RunStatus::Completed => ShellThreadStatus::Completed,
        RunStatus::Interrupted => ShellThreadStatus::Interrupted,
        RunStatus::Failed => ShellThreadStatus::Failed,
        RunStatus::Cancelled => ShellThreadStatus::Cancelled,
        RunStatus::RolledBack => ShellThreadStatus::RolledBack,
    }
}

/// The sidebar's pick: approvals before questions, newest first within each.
fn pending_request_summary(requests: &[RuntimeRequest]) -> Option<PendingRuntimeRequestSummary> {
    let request = requests
        .iter()
        .filter(|request| request.status == RuntimeRequestStatus::Pending)
        .min_by_key(|request| {
            (
                request.kind == RuntimeRequestKind::UserInput,
                std::cmp::Reverse(request.created_at),
            )
        })?;
    Some(PendingRuntimeRequestSummary {
        id: request.id.clone(),
        kind: request.kind,
        created_at: request.created_at,
        blocking: Some(!matches!(
            request.response_capability,
            ResponseCapability::Message
        )),
        user_only: None,
    })
}

/// `latestUnheldRun`: the highest-ordinal run that is not held in the queue and did not get
/// cancelled before an earlier run outlived it.
fn latest_unheld_run(runs: &[Run]) -> Option<&Run> {
    runs.iter()
        .filter(|run| !(run.status == RunStatus::Queued && run.queue_held == Some(true)))
        .filter(|run| !outlived_before_start(run, runs))
        .max_by_key(|run| run.ordinal)
}

fn outlived_before_start(run: &Run, runs: &[Run]) -> bool {
    let (RunStatus::Cancelled, None, Some(cancelled_at)) =
        (run.status, run.started_at, run.completed_at)
    else {
        return false;
    };
    runs.iter().any(|earlier| {
        earlier.ordinal < run.ordinal
            && earlier.status != RunStatus::Queued
            && earlier
                .completed_at
                .is_none_or(|completed| completed >= cancelled_at)
    })
}

/// `usageLimitBlockedRun` with its `latestRootProviderFailure`: the thread's latest run when a
/// usage limit failed it, and that failure.
pub(crate) fn usage_limited_run(projection: &ThreadProjection) -> Option<(&Run, &ProviderFailure)> {
    let run =
        latest_executed_run(&projection.runs).filter(|run| run.status == RunStatus::Failed)?;
    let failure = latest_root_provider_failure(projection, Some(run))?;
    (failure.class == ProviderFailureClass::UsageLimit).then_some((run, failure))
}

fn latest_root_provider_failure<'a>(
    projection: &'a ThreadProjection,
    run: Option<&Run>,
) -> Option<&'a ProviderFailure> {
    let run = run.filter(|run| run.status == RunStatus::Failed)?;
    projection
        .turn_items
        .iter()
        .filter_map(|item| item.known())
        .filter(|item| {
            item.status == kiln_protocol::orchestration::ItemStatus::Failed
                && item.run_id.as_ref() == Some(&run.id)
                && item.node_id == run.root_node_id
        })
        .filter_map(|item| match &item.body {
            TurnItemBody::Error(ErrorItem { failure, .. }) => Some((item, failure)),
            _ => None,
        })
        .max_by(|(a, _), (b, _)| {
            (a.updated_at, a.ordinal, a.id.as_str()).cmp(&(b.updated_at, b.ordinal, b.id.as_str()))
        })
        .map(|(_, failure)| failure)
}

/// `usageLimitHoldsQueue`: the latest run on this provider instance failed on its usage limit, so
/// a queued run there would fail too and consume the message. It holds while that run is still
/// the thread's latest; with `now` (automatic starts) also while its reported reset is in the
/// future, even after a run on another provider. An unknown reset is then lifted.
pub(crate) fn usage_limit_holds_queue(
    projection: &ThreadProjection,
    provider_instance_id: &kiln_protocol::ids::ProviderInstanceId,
    now: Option<kiln_protocol::time::Timestamp>,
) -> bool {
    let session_error = projection
        .provider_sessions
        .iter()
        .filter(|session| &session.provider_instance_id == provider_instance_id)
        .max_by_key(|session| session.updated_at)
        .and_then(|session| session.last_error.as_deref());
    let runs: Vec<Run> = projection
        .runs
        .iter()
        .filter(|run| &run.provider_instance_id == provider_instance_id)
        .cloned()
        .collect();
    let Some(limited) = latest_executed_run(&runs).filter(|run| run.status == RunStatus::Failed)
    else {
        return false;
    };
    let failure = latest_root_provider_failure(projection, Some(limited));
    let (_, class, _, _) = error_summary(failure, session_error);
    if class != Some(ProviderFailureClass::UsageLimit) {
        return false;
    }
    if latest_executed_run(&projection.runs).is_some_and(|run| run.id == limited.id) {
        return true;
    }
    let Some(now) = now else {
        return false;
    };
    failure
        .and_then(|failure| failure.reset_at.clone().flatten())
        .and_then(|reset| reset.parse::<kiln_protocol::time::Timestamp>().ok())
        .is_some_and(|reset| reset > now)
}

/// `usageLimitRunPresentedAsLatest`: a usage-limited run stays the thread's face while the
/// runs after it never started.
fn usage_limit_run_presented_as_latest<'a>(
    projection: &'a ThreadProjection,
    session_error: Option<&str>,
) -> Option<&'a Run> {
    let blocked =
        latest_executed_run(&projection.runs).filter(|run| run.status == RunStatus::Failed)?;
    let failure = latest_root_provider_failure(projection, Some(blocked));
    let (_, class, _, _) = error_summary(failure, session_error);
    if class != Some(ProviderFailureClass::UsageLimit) {
        return None;
    }
    projection
        .runs
        .iter()
        .any(|run| run.ordinal > blocked.ordinal)
        .then_some(blocked)
}

type ErrorSummary = (
    Option<String>,
    Option<ProviderFailureClass>,
    Option<String>,
    Option<String>,
);

/// `threadErrorSummary`: (`lastError`, class, code, `usageLimitResetAt`).
fn error_summary(failure: Option<&ProviderFailure>, session_error: Option<&str>) -> ErrorSummary {
    let current =
        failure.filter(|failure| session_error.is_none_or(|error| error == failure.message));
    (
        session_error
            .map(str::to_owned)
            .or_else(|| failure.map(|failure| failure.message.clone())),
        current.map(|failure| failure.class),
        current.and_then(|failure| failure.code.clone()),
        current
            .filter(|failure| failure.class == ProviderFailureClass::UsageLimit)
            .and_then(|failure| failure.reset_at.clone().flatten()),
    )
}

fn provider_instance_history(
    projection: &ThreadProjection,
) -> Vec<kiln_protocol::ids::ProviderInstanceId> {
    let mut threads: Vec<_> = projection
        .provider_threads
        .iter()
        .filter(|pt| {
            pt.app_thread_id.as_ref() == Some(&projection.thread.id) && pt.owner_node_id.is_none()
        })
        .collect();
    threads.sort_by(|a, b| (a.created_at, a.id.as_str()).cmp(&(b.created_at, b.id.as_str())));
    let mut history = Vec::new();
    for thread in threads {
        if !history.contains(&thread.provider_instance_id) {
            history.push(thread.provider_instance_id.clone());
        }
    }
    history
}
