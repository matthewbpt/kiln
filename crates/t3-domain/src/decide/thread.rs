//! Thread lifecycle and flags: create, archive, delete, settle, pin, visit, metadata and modes.
//! Every `thread.*` mutation emits the whole updated thread (`Orchestrator.ts:5158`).

use serde_json::json;
use t3_protocol::ids::RunId;
use t3_protocol::orchestration::{
    Actor, AppThread, Command, EventBody, InteractionMode, ModelSelection, ResponseCapability,
    RunStatus, RuntimeMode, RuntimeRequestKind, RuntimeRequestStatus, SettledOverride,
    ThreadChange, ThreadLineage, ThreadProjection, ThreadVisit, TitleRegeneration,
};
use t3_protocol::time::Timestamp;

use crate::ctx::{Ctx, Meta, Origin};
use crate::effect::{Effect, TitleKind};
use crate::projection::empty_projection;
use crate::query::is_active;
use crate::{Caps, IdSource, Plan, Rejection};

pub(super) fn create(
    command: &Command,
    existing: Option<&ThreadProjection>,
    caps: &Caps,
    now: Timestamp,
    ids: &mut dyn IdSource,
) -> Result<Plan, Rejection> {
    let Command::ThreadCreate {
        created_by,
        creation_source,
        command_id,
        thread_id,
        project_id,
        title,
        title_renamed,
        model_selection,
        runtime_mode,
        interaction_mode,
        branch,
        worktree_path,
        link_origin,
        delegated_from,
        workflow_run,
        imported_native_thread,
        initial_message,
    } = command
    else {
        unreachable!("create is called for thread.create");
    };
    // Tombstones reserve their ids too; recreating one would overwrite its history.
    if existing.is_some() {
        return Err(Rejection::ThreadAlreadyExists(thread_id.clone()));
    }
    if imported_native_thread.is_some() {
        return Err(Rejection::Unsupported(
            "thread.create importedNativeThread".into(),
        ));
    }
    if initial_message.is_some() {
        return Err(Rejection::Unsupported(
            "thread.create initialMessage".into(),
        ));
    }
    let thread = AppThread {
        created_by: *created_by,
        creation_source: *creation_source,
        id: thread_id.clone(),
        project_id: project_id.clone(),
        title: title.clone(),
        provider_instance_id: model_selection.instance_id.clone(),
        model_selection: model_selection.clone(),
        runtime_mode: *runtime_mode,
        interaction_mode: *interaction_mode,
        branch: branch.clone(),
        worktree_path: worktree_path.clone(),
        linked_pull_request: None,
        pull_requests: Some(vec![]),
        branch_pull_request: None,
        issues: None,
        active_provider_thread_id: None,
        history_origin: None,
        link_origin: link_origin.clone(),
        // Only stamped work names a remote parent, so a client cannot claim one.
        delegated_from: match (link_origin, delegated_from) {
            (Some(_), Some(from)) => Some(Some(from.clone())),
            _ => None,
        },
        workflow_run: workflow_run.clone(),
        lineage: ThreadLineage {
            parent_thread_id: None,
            relationship_to_parent: None,
            root_thread_id: thread_id.clone(),
            side_chat: None,
            workflow_step: workflow_run.as_ref().map(|_| true),
        },
        forked_from: None,
        created_at: now,
        updated_at: now,
        archived_at: None,
        settled_override: Some(None),
        settled_at: Some(None),
        unsettled_at: None,
        snoozed_until: Some(None),
        snoozed_at: Some(None),
        last_snooze_wake_at: None,
        limit_recovery: None,
        guest_share: None,
        pinned_at: None,
        auto_settle_disabled_at: None,
        pin_order_key: None,
        active_order_key: None,
        tags: None,
        last_visited_at: Some(None),
        opens: None,
        title_regeneration: None,
        last_title_regeneration: None,
        title_renamed: (*title_renamed == Some(true)).then_some(true),
        rollback_request_id: None,
        rollback_failure: None,
        rollback_unrestored: None,
        deleted_at: None,
    };
    let mut ctx = Ctx::new(
        empty_projection(thread.clone(), now),
        caps,
        now,
        Origin::Command(command_id.clone()),
        ids,
    );
    let meta = Meta::thread(&thread);
    ctx.emit(meta, EventBody::ThreadCreated(Box::new(thread)));
    Ok(ctx.finish())
}

pub(super) fn archive(ctx: &mut Ctx) -> Result<(), Rejection> {
    let id = ctx.projection.thread.id.clone();
    if ctx.projection.thread.archived_at.is_some() {
        return Err(Rejection::ThreadAlreadyArchived(id));
    }
    let now = ctx.now;
    ctx.mutate_thread(ThreadChange::Archived, |thread| {
        thread.archived_at = Some(now);
        thread.title_regeneration = Some(None);
        thread.guest_share = Some(None);
        thread.updated_at = now;
    });
    Ok(())
}

pub(super) fn unarchive(ctx: &mut Ctx) -> Result<(), Rejection> {
    if ctx.projection.thread.archived_at.is_none() {
        return Err(Rejection::ThreadNotArchived(
            ctx.projection.thread.id.clone(),
        ));
    }
    let now = ctx.now;
    ctx.mutate_thread(ThreadChange::Unarchived, |thread| {
        thread.archived_at = None;
        thread.updated_at = now;
    });
    Ok(())
}

/// Soft delete. Live work is cancelled first: queued runs end `cancelled`, and a running turn
/// gets an interrupt effect. Cleanup effects (terminals, previews, attachments, purge) belong
/// to the effect worker and are not decided here yet.
pub(super) fn delete(ctx: &mut Ctx, only_if_unused: bool) -> Result<(), Rejection> {
    if only_if_unused && (!ctx.projection.runs.is_empty() || !ctx.projection.messages.is_empty()) {
        return Ok(());
    }
    super::queue::cancel_all_queued(ctx);
    super::run::interrupt_active_turns(ctx);
    ctx.cancel_unsettled(
        vec!["provider-runtime.continue", "thread-title.generate"],
        format!("Thread {} was deleted.", ctx.projection.thread.id),
    );
    let now = ctx.now;
    ctx.mutate_thread(ThreadChange::Deleted, |thread| {
        thread.deleted_at = Some(now);
        thread.updated_at = now;
    });
    Ok(())
}

pub(super) fn require_unarchived(ctx: &Ctx) -> Result<(), Rejection> {
    if ctx.projection.thread.archived_at.is_some() {
        return Err(Rejection::ThreadArchived(ctx.projection.thread.id.clone()));
    }
    Ok(())
}

pub(super) fn settle(
    ctx: &mut Ctx,
    expected_latest_run_id: Option<&RunId>,
    settled_at: Option<Timestamp>,
) -> Result<(), Rejection> {
    require_unarchived(ctx)?;
    let projection = &ctx.projection;
    let id = projection.thread.id.clone();
    if let Some(expected) = expected_latest_run_id {
        let latest = projection.runs.iter().max_by_key(|run| run.ordinal);
        if latest.map(|run| &run.id) != Some(expected) {
            return Err(Rejection::Invalid(
                "The thread received another run before settlement.".into(),
            ));
        }
    }
    let blocking_request = projection.runtime_requests.iter().any(|request| {
        request.status == RuntimeRequestStatus::Pending
            && (request.kind != RuntimeRequestKind::UserInput
                || !matches!(request.response_capability, ResponseCapability::Message))
    });
    let running = projection.runs.iter().any(is_active);
    let queued_user_message = projection
        .runs
        .iter()
        .filter(|run| run.status == RunStatus::Queued)
        .any(|run| {
            projection
                .messages
                .iter()
                .find(|message| message.id == run.user_message_id)
                .is_none_or(|message| {
                    message.created_by == Actor::User
                        && message.scheduled_task_id.is_none()
                        && message.notification.is_none()
                        && message.delegated_completion.is_none()
                })
        });
    let blocker = if blocking_request {
        Some("is waiting on an approval or question. Answer it before settling.")
    } else if running {
        Some("is still running. Stop it before settling.")
    } else if queued_user_message {
        Some("has a queued message. Send it or remove it from the queue before settling.")
    } else {
        None
    };
    if let Some(blocker) = blocker {
        return Err(Rejection::ThreadBusy(id, blocker));
    }
    let now = ctx.now;
    ctx.mutate_thread(ThreadChange::Settled, |thread| {
        let was_pinned = thread.pinned_at.flatten().is_some();
        let already_settled = thread.settled_override == Some(Some(SettledOverride::Settled))
            && thread.settled_at.flatten().is_some()
            && !was_pinned;
        let had_snooze =
            thread.snoozed_until.flatten().is_some() || thread.snoozed_at.flatten().is_some();
        thread.settled_override = Some(Some(SettledOverride::Settled));
        thread.settled_at = if already_settled {
            thread.settled_at
        } else {
            Some(Some(settled_at.unwrap_or(now)))
        };
        thread.unsettled_at = Some(None);
        thread.pinned_at = Some(None);
        thread.pin_order_key = Some(None);
        thread.active_order_key = Some(None);
        thread.snoozed_until = Some(None);
        thread.snoozed_at = Some(None);
        if !(already_settled && !had_snooze) {
            thread.updated_at = now;
        }
    });
    Ok(())
}

/// How long after a run ends a queued message may still start it (T3's
/// `QUEUED_TURN_START_GRACE_MS`): settling inside this window would cancel the wake.
const QUEUED_TURN_START_GRACE_MS: i64 = 2 * 60 * 1_000;

/// `thread.auto-settle`: the settlement sweep's own settle. It is the user's call that wins, so
/// anything that touched the thread since the sweep looked (`snapshot_at`), or any explicit
/// settled override, refuses it.
pub(super) fn auto_settle(
    ctx: &mut Ctx,
    snapshot_at: Timestamp,
    settled_at: Option<Timestamp>,
) -> Result<(), Rejection> {
    let thread = &ctx.projection.thread;
    if thread.settled_override.flatten().is_some()
        || thread.updated_at.as_datetime() > snapshot_at.as_datetime()
    {
        return Err(Rejection::Invalid(format!(
            "Thread {} changed before automatic settlement.",
            thread.id
        )));
    }
    let latest_end = ctx
        .projection
        .runs
        .iter()
        .filter_map(|run| run.completed_at)
        .max_by_key(|at| at.as_datetime());
    let queued = ctx
        .projection
        .runs
        .iter()
        .any(|run| run.status == RunStatus::Queued);
    if queued
        && latest_end.is_some_and(|end| {
            (ctx.now.as_datetime() - end.as_datetime())
                .num_milliseconds()
                .abs()
                < QUEUED_TURN_START_GRACE_MS
        })
    {
        return Err(Rejection::Invalid(format!(
            "Thread {} has a queued run that may still start.",
            thread.id
        )));
    }
    settle(ctx, None, settled_at)
}

/// `thread.auto-settle.set`: opts one thread out of (or back into) automatic settlement.
pub(super) fn auto_settle_set(ctx: &mut Ctx, enabled: bool) {
    let now = ctx.now;
    ctx.mutate_thread(ThreadChange::AutoSettleSet, |thread| {
        let unchanged = enabled == thread.auto_settle_disabled_at.flatten().is_none();
        thread.auto_settle_disabled_at = Some(if enabled {
            None
        } else {
            thread.auto_settle_disabled_at.flatten().or(Some(now))
        });
        if !unchanged {
            thread.updated_at = now;
        }
    });
}

pub(super) fn unsettle(
    ctx: &mut Ctx,
    restore_unsettled_at: Option<&Option<String>>,
) -> Result<(), Rejection> {
    require_unarchived(ctx)?;
    let restored = match restore_unsettled_at {
        None => None,
        Some(None) => Some(None),
        Some(Some(text)) => {
            Some(Some(text.parse::<Timestamp>().map_err(|_| {
                Rejection::Invalid(format!("{text} is not a valid timestamp."))
            })?))
        }
    };
    let now = ctx.now;
    ctx.mutate_thread(ThreadChange::Unsettled, |thread| {
        let already_active = thread.settled_override == Some(Some(SettledOverride::Active));
        thread.settled_override = Some(Some(SettledOverride::Active));
        thread.settled_at = Some(None);
        thread.unsettled_at = if already_active {
            Some(thread.unsettled_at.flatten())
        } else {
            restored.unwrap_or(Some(now)).into()
        };
        if !already_active {
            thread.updated_at = now;
        }
    });
    Ok(())
}

pub(super) fn pin(ctx: &mut Ctx, order_key: Option<&str>) -> Result<(), Rejection> {
    require_unarchived(ctx)?;
    let now = ctx.now;
    ctx.mutate_thread(ThreadChange::Pinned, |thread| {
        let already_pinned = thread.pinned_at.flatten().is_some();
        let was_settled = thread.settled_override == Some(Some(SettledOverride::Settled));
        let was_snoozed = thread.snoozed_until.flatten().is_some();
        if !already_pinned {
            thread.pinned_at = Some(Some(now));
            if let Some(key) = order_key {
                thread.pin_order_key = Some(Some(key.to_owned()));
            }
        }
        if was_settled {
            thread.settled_override = Some(Some(SettledOverride::Active));
            thread.settled_at = Some(None);
            thread.unsettled_at = Some(Some(now));
        }
        if was_snoozed {
            thread.last_snooze_wake_at = Some(Some(now));
        }
        thread.snoozed_until = Some(None);
        thread.snoozed_at = Some(None);
        if !(already_pinned && !(was_settled || was_snoozed)) {
            thread.updated_at = now;
        }
    });
    Ok(())
}

pub(super) fn unpin(ctx: &mut Ctx) -> Result<(), Rejection> {
    require_unarchived(ctx)?;
    let now = ctx.now;
    ctx.mutate_thread(ThreadChange::Unpinned, |thread| {
        let already_unpinned = thread.pinned_at.flatten().is_none();
        thread.pinned_at = Some(None);
        thread.pin_order_key = Some(None);
        if !already_unpinned {
            thread.updated_at = now;
        }
    });
    Ok(())
}

/// A visit changes read state only, so its event carries just `{lastVisitedAt, opens}`. One
/// that does not move the read mark forward and opens nothing produces no events. An open from
/// search carries its query, which the thread remembers as a pick (`recordThreadOpen`).
pub(super) fn visit(
    ctx: &mut Ctx,
    visited_at: &str,
    opened: bool,
    search_query: Option<&str>,
) -> Result<(), Rejection> {
    let thread = &ctx.projection.thread;
    let visited_at: Timestamp = visited_at.parse().map_err(|_| {
        Rejection::Invalid(format!(
            "Thread {} visit time {visited_at} is not a valid timestamp.",
            thread.id
        ))
    })?;
    let last = thread.last_visited_at.flatten();
    let moves_forward = last.is_none_or(|last| visited_at > last);
    // Opens are timed by the server clock so devices with skewed clocks agree.
    let opens = opened.then(|| {
        let previous = thread
            .opens
            .clone()
            .flatten()
            .and_then(|opens| serde_json::from_value::<t3_search::ThreadOpens>(opens).ok());
        let now = ctx.now.as_datetime().timestamp_millis() as f64;
        let recorded = t3_search::record_thread_open(previous.as_ref(), now, search_query);
        serde_json::to_value(recorded).expect("open stats serialize")
    });
    if !moves_forward && opens.is_none() {
        return Ok(());
    }
    let visit = ThreadVisit {
        last_visited_at: Some(Some(if moves_forward {
            visited_at
        } else {
            last.expect("not moving forward means a visit exists")
        })),
        opens: opens.map(Some),
    };
    let meta = Meta::thread(&ctx.projection.thread);
    ctx.emit(meta, EventBody::ThreadVisitRecorded(visit));
    Ok(())
}

/// `thread.snooze`: hides the thread until `until`. Queued user work blocks it.
pub(super) fn snooze(ctx: &mut Ctx, until: &str) -> Result<(), Rejection> {
    require_unarchived(ctx)?;
    let until: Timestamp = until
        .parse()
        .map_err(|_| Rejection::Invalid(format!("{until} is not a valid timestamp.")))?;
    let now = ctx.now;
    if until.as_datetime() <= now.as_datetime() {
        return Err(Rejection::Invalid(
            "snoozedUntil must be in the future.".into(),
        ));
    }
    if ctx
        .projection
        .runs
        .iter()
        .any(|run| run.status == RunStatus::Queued)
    {
        return Err(Rejection::ThreadBusy(
            ctx.projection.thread.id.clone(),
            "has a queued run and cannot be snoozed.",
        ));
    }
    ctx.mutate_thread(ThreadChange::Snoozed, |thread| {
        thread.snoozed_until = Some(Some(until));
        thread.snoozed_at = Some(Some(now));
        thread.updated_at = now;
    });
    Ok(())
}

/// `thread.unsnooze`: wakes the thread now.
pub(super) fn unsnooze(ctx: &mut Ctx) -> Result<(), Rejection> {
    require_unarchived(ctx)?;
    let now = ctx.now;
    ctx.mutate_thread(ThreadChange::Unsnoozed, |thread| {
        let was_awake = thread.snoozed_until.flatten().is_none();
        thread.snoozed_until = Some(None);
        thread.snoozed_at = Some(None);
        if !was_awake {
            thread.last_snooze_wake_at = Some(Some(now));
            thread.updated_at = now;
        }
    });
    Ok(())
}

/// `thread.mark-unread`: rewinds the visit to just before the latest run finished.
pub(super) fn mark_unread(ctx: &mut Ctx) -> Result<(), Rejection> {
    let latest = ctx
        .projection
        .runs
        .iter()
        .filter_map(|run| run.completed_at)
        .max_by_key(|at| at.as_datetime());
    let Some(latest) = latest else {
        return Err(Rejection::Invalid(format!(
            "Thread {} has no completed run to mark unread.",
            ctx.projection.thread.id
        )));
    };
    let visited = crate::ctx::minus_millis(latest, 1);
    let now = ctx.now;
    ctx.mutate_thread(ThreadChange::MarkedUnread, |thread| {
        let expired = thread
            .snoozed_until
            .flatten()
            .is_some_and(|until| until.as_datetime() <= now.as_datetime());
        thread.last_visited_at = Some(Some(visited));
        if expired {
            thread.last_snooze_wake_at = Some(thread.snoozed_until.flatten());
            thread.snoozed_until = Some(None);
            thread.snoozed_at = Some(None);
        }
    });
    Ok(())
}

/// Moves the thread to `project_id`, which must be rooted at the folder the thread already
/// works in (the server checks that), so its cwd does not change.
pub(super) fn adopt_folder(
    ctx: &mut Ctx,
    project_id: &t3_protocol::ids::ProjectId,
) -> Result<(), Rejection> {
    let id = ctx.projection.thread.id.clone();
    let working = ctx.projection.runs.iter().any(is_active)
        || ctx
            .projection
            .runtime_requests
            .iter()
            .any(|request| request.status == RuntimeRequestStatus::Pending);
    if working {
        return Err(Rejection::ThreadBusy(
            id,
            "still has work in progress. Finish or stop it first.",
        ));
    }
    let now = ctx.now;
    ctx.mutate_thread(ThreadChange::MetadataUpdated, |thread| {
        thread.project_id = project_id.clone();
        thread.worktree_path = None;
        thread.updated_at = now;
    });
    Ok(())
}

pub(super) fn metadata_update(ctx: &mut Ctx, command: &Command) -> Result<(), Rejection> {
    let Command::ThreadMetadataUpdate {
        command_id,
        title,
        regenerate_title,
        branch,
        worktree_path,
        expected_worktree_path,
        expected_branch,
        continuation,
        expected_empty,
        limit_recovery,
        linked_pull_request,
        ..
    } = command
    else {
        unreachable!("metadata_update is called for thread.metadata.update");
    };
    if continuation.is_some() {
        return Err(Rejection::Unsupported(
            "thread.metadata.update continuation".into(),
        ));
    }
    if limit_recovery.is_some() || linked_pull_request.is_some() {
        return Err(Rejection::Unsupported(
            "thread.metadata.update limitRecovery and linkedPullRequest".into(),
        ));
    }
    let thread = &ctx.projection.thread;
    let id = thread.id.clone();
    if expected_worktree_path
        .as_ref()
        .is_some_and(|expected| expected != &thread.worktree_path)
    {
        return Err(Rejection::WorktreeChanged(id));
    }
    if expected_branch
        .as_ref()
        .is_some_and(|expected| expected != &thread.branch)
    {
        return Err(Rejection::BranchChanged(id));
    }
    if *expected_empty == Some(true)
        && (!ctx.projection.messages.is_empty() || !ctx.projection.runs.is_empty())
    {
        return Err(Rejection::ThreadNotEmpty(id));
    }
    let now = ctx.now;
    ctx.mutate_thread(ThreadChange::MetadataUpdated, |thread| {
        if let Some(title) = title {
            thread.title = title.clone();
            thread.title_renamed = Some(true);
        }
        if let Some(branch) = branch {
            thread.branch = branch.clone();
        }
        if let Some(worktree_path) = worktree_path {
            thread.worktree_path = worktree_path.clone();
        }
        match regenerate_title {
            Some(true) => {
                thread.title_regeneration = Some(Some(TitleRegeneration {
                    request_id: command_id.clone(),
                    started_at: now,
                }))
            }
            Some(false) => thread.title_regeneration = Some(None),
            None if title.is_some() => thread.title_regeneration = Some(None),
            None => {}
        }
        thread.updated_at = now;
    });
    if *regenerate_title == Some(true) {
        ctx.enqueue(
            format!("effect:{command_id}:thread-title.generate"),
            Effect::ThreadTitleGenerate {
                kind: TitleKind::Regenerate,
            },
        );
    }
    Ok(())
}

pub(super) fn set_runtime_mode(ctx: &mut Ctx, mode: RuntimeMode) -> Result<(), Rejection> {
    let now = ctx.now;
    ctx.mutate_thread(ThreadChange::RuntimeModeUpdated, |thread| {
        thread.runtime_mode = mode;
        thread.updated_at = now;
    });
    Ok(())
}

pub(super) fn set_interaction_mode(ctx: &mut Ctx, mode: InteractionMode) -> Result<(), Rejection> {
    let now = ctx.now;
    ctx.mutate_thread(ThreadChange::InteractionModeUpdated, |thread| {
        thread.interaction_mode = mode;
        thread.updated_at = now;
    });
    Ok(())
}

pub(super) fn set_model_selection(
    ctx: &mut Ctx,
    selection: &ModelSelection,
) -> Result<(), Rejection> {
    // Moving to another provider instance is a provider switch with a context handoff.
    if selection.instance_id != ctx.projection.thread.provider_instance_id {
        return Err(Rejection::Unsupported("provider switching".into()));
    }
    let now = ctx.now;
    ctx.mutate_thread(ThreadChange::ModelSelectionUpdated, |thread| {
        thread.model_selection = selection.clone();
        thread.updated_at = now;
    });
    Ok(())
}
