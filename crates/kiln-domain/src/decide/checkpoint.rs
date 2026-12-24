//! `checkpoint.rollback`: the decision half of "revert to an earlier turn"
//! (`Orchestrator.dispatchCheckpointRollback`). It only validates and records the request; the
//! `provider-thread.rollback` effect rewinds the provider and the files, then reports back with
//! [`crate::ProviderInput::RollbackApplied`] or `RollbackFailed`.

use kiln_protocol::ids::{CheckpointId, CheckpointScopeId};
use kiln_protocol::orchestration::{
    CheckpointRollbackRequest, CheckpointScopeKind, CheckpointStatus, EventBody, RunStatus,
    ThreadChange,
};
use kiln_protocol::terminal_thread::REWIND_REFUSED;

use crate::Rejection;
use crate::ctx::{Ctx, Meta};
use crate::effect::Effect;
use crate::query::is_active;

/// The thread moved to another provider and has not run there yet.
pub const PROVIDER_CHANGED_MESSAGE: &str = "This thread's provider changed. Send a message on the new provider, or switch back, before reverting checkpoints.";
/// The turn to rewind to ran in another provider's conversation.
pub const OTHER_CONVERSATION_MESSAGE: &str =
    "That turn ran on a different provider conversation, so the thread cannot be reverted to it.";

pub(super) fn rollback(
    ctx: &mut Ctx,
    scope_id: &CheckpointScopeId,
    checkpoint_id: &CheckpointId,
    restore_files: Option<bool>,
) -> Result<(), Rejection> {
    super::refuse_in_terminal(ctx.caps, REWIND_REFUSED)?;
    let invalid = |message: String| Err(Rejection::Invalid(message));
    let thread = ctx.projection.thread.clone();
    let Some(provider_thread) = thread
        .active_provider_thread_id
        .as_ref()
        .and_then(|id| ctx.projection.provider_threads.iter().find(|p| &p.id == id))
        .cloned()
    else {
        return invalid("No active provider thread exists for rollback.".into());
    };
    // The conversation to rewind must be the one the next message would continue.
    if provider_thread.provider_instance_id != thread.model_selection.instance_id {
        return invalid(PROVIDER_CHANGED_MESSAGE.into());
    }
    if provider_thread.provider_session_id.is_none() {
        return invalid(format!(
            "Provider thread {} has no provider session.",
            provider_thread.id
        ));
    }
    if !ctx.caps.can_rollback_thread {
        return invalid(format!(
            "{} conversation rollback is unavailable.",
            thread.model_selection.instance_id
        ));
    }
    let Some(target) = ctx
        .projection
        .checkpoints
        .iter()
        .find(|c| &c.id == checkpoint_id)
        .cloned()
    else {
        return invalid(format!("Checkpoint {checkpoint_id} was not found."));
    };
    // A missing or failed snapshot still pins a conversation position; only restoring files
    // needs a ready one.
    let ready = target.status == CheckpointStatus::Ready;
    let conversation_only = restore_files == Some(false)
        && matches!(
            target.status,
            CheckpointStatus::Error | CheckpointStatus::Missing
        );
    if !ready && !conversation_only {
        return invalid(format!(
            "Checkpoint {checkpoint_id} is {} and cannot be restored.",
            status_word(target.status)
        ));
    }
    let Some(scope) = ctx
        .projection
        .checkpoint_scopes
        .iter()
        .find(|s| s.id == target.scope_id)
        .cloned()
    else {
        return invalid(format!(
            "Checkpoint scope {} was not found.",
            target.scope_id
        ));
    };
    if &scope.id != scope_id {
        return invalid(format!(
            "Checkpoint {checkpoint_id} belongs to scope {}, not {scope_id}.",
            scope.id
        ));
    }
    // A repository's checkpoints follow the thread's; they are not a place to rewind to.
    if scope.repository_path.is_some() || scope.kind != CheckpointScopeKind::RootRun {
        return invalid(format!(
            "Checkpoint {checkpoint_id} belongs to a tracked repository; roll back to the thread's own checkpoint instead."
        ));
    }
    // File restore rewrites a whole checkout: only a worktree this thread owns may take it.
    if restore_files != Some(false)
        && (thread.worktree_path.is_none() || !ctx.caps.checkpoint_restore_isolated)
    {
        return invalid(SHARED_WORKSPACE_RESTORE_MESSAGE.into());
    }
    // The provider cannot rewind under a running turn.
    if ctx.projection.runs.iter().any(is_active) {
        return invalid("Interrupt the current turn before reverting checkpoints.".into());
    }
    let target_ordinal = target.app_run_ordinal.unwrap_or(0);
    if target_ordinal > 0 {
        let run = ctx
            .projection
            .runs
            .iter()
            .find(|run| run.ordinal == target_ordinal);
        if run.is_none_or(|run| run.status == RunStatus::RolledBack) {
            return invalid(format!(
                "Cannot roll back to checkpoint {}: its provider turn is unavailable.",
                target.id
            ));
        }
        // Another provider's conversation holds that turn; this one cannot rewind to it.
        if run.is_some_and(|run| run.provider_thread_id.as_ref() != Some(&provider_thread.id)) {
            return invalid(OTHER_CONVERSATION_MESSAGE.into());
        }
    }

    let command_id = ctx.command_id().cloned();
    ctx.mutate_thread(ThreadChange::MetadataUpdated, |thread| {
        thread.rollback_request_id = command_id.clone();
        thread.rollback_failure = Some(None);
        thread.rollback_unrestored = Some(None);
    });
    let now = ctx.now;
    ctx.emit(
        Meta {
            provider_instance_id: Some(thread.model_selection.instance_id.clone()),
            ..Meta::default()
        },
        EventBody::CheckpointRollbackRequested(CheckpointRollbackRequest {
            scope_id: scope.id.clone(),
            checkpoint_id: target.id.clone(),
            requested_at: now,
        }),
    );
    let id = format!(
        "effect:{}:provider-thread.rollback:{}:{}",
        command_id.as_ref().map(|c| c.as_str()).unwrap_or("system"),
        provider_thread.id,
        target.id
    );
    ctx.enqueue(
        id,
        Effect::ProviderThreadRollback {
            restore_files,
            provider_thread_id: provider_thread.id,
            checkpoint_id: target.id,
            scope_id: scope.id,
        },
    );
    Ok(())
}

/// T3's wording when a file restore would reach a checkout the thread does not own.
pub const SHARED_WORKSPACE_RESTORE_MESSAGE: &str = "File restore requires an isolated worktree. This workspace may contain changes from another thread or a side chat. Rewind the conversation without restoring files instead, or delete side chats you no longer need.";

fn status_word(status: CheckpointStatus) -> &'static str {
    match status {
        CheckpointStatus::Ready => "ready",
        CheckpointStatus::Missing => "missing",
        CheckpointStatus::Error => "error",
        CheckpointStatus::Stale => "stale",
    }
}
