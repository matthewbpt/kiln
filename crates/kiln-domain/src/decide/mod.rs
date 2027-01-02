//! `decide`: a public command, the thread's projection and the provider's capabilities in; the
//! events and effects out, or a [`Rejection`].
//!
//! Commands are split by what they act on: `thread` (lifecycle and flags), `message`
//! (dispatch, run creation, steering), `run` (interrupt, stop, runtime requests) and `queue`.

mod checkpoint;
mod issue;
mod link;
mod message;
mod pull_request;
mod queue;
mod run;
mod secret;
mod switch;
mod thread;
mod transfer;

use kiln_protocol::orchestration::{Command, PullRequestKey, ThreadIssueKey, ThreadProjection};
use kiln_protocol::time::Timestamp;

use crate::ctx::{Ctx, Origin};
use crate::{Caps, IdSource, Plan, Rejection};

pub use checkpoint::{
    OTHER_CONVERSATION_MESSAGE, PROVIDER_CHANGED_MESSAGE, SHARED_WORKSPACE_RESTORE_MESSAGE,
};
pub(crate) use message::{dispatch as dispatch_message, typed_in_cli};
pub(crate) use queue::cancel as cancel_queued_run_by_id;
pub(crate) use queue::{hold_queue, start_next_queued};
pub(crate) use transfer::deliver as deliver_fork;
pub use transfer::{NativeFork, fork_head, native_fork, pending_fork, pending_merges};

/// Decides one command against the thread it names.
///
/// `thread` is `None` only for a thread that does not exist yet; `thread.create` requires it
/// and every other command rejects it. The projection is not changed: apply the plan's events
/// with [`crate::apply`] when committing them.
pub fn decide(
    command: &Command,
    thread: Option<&ThreadProjection>,
    caps: &Caps,
    now: Timestamp,
    ids: &mut dyn IdSource,
) -> Result<Plan, Rejection> {
    if let Command::ThreadCreate { .. } = command {
        return thread::create(command, thread, caps, now, ids);
    }
    // The projection is the source's: the thread a fork makes does not exist yet.
    if let Command::ThreadFork { .. } = command {
        return transfer::fork(command, thread, caps, now, ids);
    }
    if let Command::ThreadMergeBack { .. } = command {
        return transfer::merge_back(command, thread, caps, now, ids);
    }
    if let Command::DelegatedTaskRequest { .. } = command {
        return crate::delegation::request(command, thread, caps, now, ids);
    }
    let (command_id, thread_id) =
        target(command).ok_or_else(|| Rejection::Unsupported(command.command_type().to_owned()))?;
    let projection = thread.ok_or_else(|| Rejection::ThreadNotFound(thread_id.clone()))?;
    if projection.thread.deleted_at.is_some() {
        // Stopping a deleted thread is a no-op, not an error.
        if matches!(
            command,
            Command::ThreadStop { .. } | Command::ThreadTitleRegenerationComplete { .. }
        ) {
            return Ok(Plan::default());
        }
        return Err(Rejection::ThreadDeleted(thread_id.clone()));
    }
    let mut ctx = Ctx::new(
        projection.clone(),
        caps,
        now,
        Origin::Command(command_id.clone()),
        ids,
    );
    match command {
        Command::ThreadArchive { .. } => thread::archive(&mut ctx)?,
        Command::ThreadUnarchive { .. } => thread::unarchive(&mut ctx)?,
        Command::ThreadDelete { only_if_unused, .. } => {
            thread::delete(&mut ctx, only_if_unused.unwrap_or(false))?
        }
        Command::ThreadSettle {
            expected_latest_run_id,
            settled_at,
            ..
        } => thread::settle(&mut ctx, expected_latest_run_id.as_ref(), *settled_at)?,
        Command::ThreadAutoSettle {
            snapshot_at,
            settled_at,
            ..
        } => thread::auto_settle(&mut ctx, *snapshot_at, *settled_at)?,
        Command::ThreadAutoSettleSet { enabled, .. } => thread::auto_settle_set(&mut ctx, *enabled),
        Command::ThreadUnsettle {
            restore_unsettled_at,
            ..
        } => thread::unsettle(&mut ctx, restore_unsettled_at.as_ref())?,
        Command::ThreadSnooze { snoozed_until, .. } => thread::snooze(&mut ctx, snoozed_until)?,
        Command::ThreadUnsnooze { .. } => thread::unsnooze(&mut ctx)?,
        Command::ThreadMarkUnread { .. } => thread::mark_unread(&mut ctx)?,
        Command::ThreadPin { order_key, .. } => thread::pin(&mut ctx, order_key.as_deref())?,
        Command::ThreadUnpin { .. } => thread::unpin(&mut ctx)?,
        Command::ThreadVisit {
            visited_at,
            opened,
            search_query,
            ..
        } => thread::visit(
            &mut ctx,
            visited_at,
            opened.unwrap_or(false),
            search_query.as_deref(),
        )?,
        Command::ThreadMetadataUpdate { .. } => thread::metadata_update(&mut ctx, command)?,
        Command::ThreadTitleRegenerationComplete { .. } => {
            thread::title_complete(&mut ctx, command)
        }
        Command::ThreadPullRequestLink {
            host,
            repository,
            number,
            url,
            source,
            repository_web_url,
            ..
        } => pull_request::link(
            &mut ctx,
            PullRequestKey {
                host: host.clone(),
                repository: repository.clone(),
                number: *number,
            },
            url,
            *source,
            repository_web_url.as_deref(),
        )?,
        Command::ThreadPullRequestUnlink {
            host,
            repository,
            number,
            ..
        } => pull_request::unlink(
            &mut ctx,
            PullRequestKey {
                host: host.clone(),
                repository: repository.clone(),
                number: *number,
            },
        )?,
        Command::ThreadIssueLink {
            tracker,
            host,
            scope,
            key,
            project_id,
            url,
            display_key,
            title,
            source,
            ..
        } => issue::link(
            &mut ctx,
            ThreadIssueKey {
                tracker: tracker.clone(),
                host: host.clone(),
                scope: scope.clone(),
                key: key.clone(),
            },
            issue::LinkInput {
                project_id,
                url,
                display_key,
                title,
                source: *source,
            },
        )?,
        Command::ThreadIssueUnlink {
            tracker,
            host,
            scope,
            key,
            ..
        } => issue::unlink(
            &mut ctx,
            ThreadIssueKey {
                tracker: tracker.clone(),
                host: host.clone(),
                scope: scope.clone(),
                key: key.clone(),
            },
        )?,
        Command::ThreadPullRequestLinkSync { .. } => pull_request::link_sync(&mut ctx, command)?,
        Command::ThreadPullRequestSync { .. } => pull_request::sync(&mut ctx, command)?,
        Command::ThreadPullRequestWatch { .. } => pull_request::watch(&mut ctx, command)?,
        Command::ThreadPullRequestWatchSync { .. } => pull_request::watch_sync(&mut ctx, command)?,
        Command::ThreadProjectAdoptFolder { project_id, .. } => {
            thread::adopt_folder(&mut ctx, project_id)?
        }
        Command::ThreadRuntimeModeSet { runtime_mode, .. } => {
            thread::set_runtime_mode(&mut ctx, *runtime_mode)?
        }
        Command::ThreadInteractionModeSet {
            interaction_mode, ..
        } => thread::set_interaction_mode(&mut ctx, *interaction_mode)?,
        Command::ThreadModelSelectionSet {
            model_selection, ..
        } => switch::set_model_selection(&mut ctx, model_selection)?,
        Command::ProviderSwitch {
            model_selection, ..
        } => switch::switch_provider(&mut ctx, model_selection)?,
        Command::MessageDispatch(message) => message::dispatch(&mut ctx, message)?,
        Command::PreparedRunProgress { run_id, phase, .. } => {
            message::prepared_progress(&mut ctx, run_id, *phase)?
        }
        Command::PreparedRunRelease { run_id, .. } => message::prepared_release(&mut ctx, run_id)?,
        Command::CheckpointRollback {
            scope_id,
            checkpoint_id,
            restore_files,
            ..
        } => checkpoint::rollback(&mut ctx, scope_id, checkpoint_id, *restore_files)?,
        Command::RunInterrupt {
            run_id,
            reason,
            hold_queue,
            ..
        } => run::interrupt(
            &mut ctx,
            run_id,
            reason.as_deref(),
            hold_queue.unwrap_or(false),
        )?,
        Command::ThreadStop { reason, .. } => run::stop(&mut ctx, reason.as_deref())?,
        Command::RuntimeRequestRespond { .. } => run::respond(&mut ctx, command)?,
        Command::ThreadUserInputDismiss {
            command_id,
            thread_id,
            request_id,
        } => run::dismiss(&mut ctx, command_id, thread_id, request_id)?,
        Command::QueuedRunCancel { run_id, .. } => queue::cancel(&mut ctx, run_id)?,
        Command::QueuedRunStart { run_id, .. } => queue::start(&mut ctx, run_id)?,
        Command::QueuedRunEdit { .. } => queue::edit(&mut ctx, command)?,
        Command::QueueResume { .. } => queue::resume(&mut ctx)?,
        Command::QueuedMessagePromoteToSteer {
            queued_run_id,
            target_run_id,
            ..
        } => queue::promote_to_steer(&mut ctx, queued_run_id, target_run_id)?,
        Command::QueuedRunReorder {
            run_id,
            before_run_id,
            ..
        } => queue::reorder(&mut ctx, run_id, before_run_id.as_ref())?,
        Command::DelegatedTaskWakePolicy { .. } => {
            crate::delegation::wake_policy(&mut ctx, command)?
        }
        Command::DelegatedTaskCompletionDeliveryAcknowledge { .. } => {
            crate::delegation::acknowledge(&mut ctx, command)?
        }
        Command::DelegatedTaskCompletionDeliveryDispose { .. } => {
            crate::delegation::dispose(&mut ctx, command)?
        }
        Command::SecretRequestRecord { .. } => secret::record(&mut ctx, command)?,
        Command::LinkRequestRecord { .. } => link::record(&mut ctx, command)?,
        other => return Err(Rejection::Unsupported(other.command_type().to_owned())),
    }
    // Stopping, settling or archiving the thread means the user is done with its link cards.
    if matches!(
        command,
        Command::ThreadArchive { .. } | Command::ThreadSettle { .. } | Command::ThreadStop { .. }
    ) {
        link::close_pending(&mut ctx);
    }
    Ok(ctx.finish())
}

/// Refuses, with `why`, a command that Kiln can't carry out in a Terminal thread's CLI: messages
/// (every way to one passes `message::dispatch`, so none is queued either), rewinding, another
/// model, going on by itself after a usage limit, and stopping a turn that has not begun.
pub(crate) fn refuse_in_terminal(caps: &Caps, why: &'static str) -> Result<(), Rejection> {
    if caps.terminal {
        return Err(Rejection::TerminalThread(why));
    }
    Ok(())
}

/// The idempotency key and thread of the commands this build decides.
fn target(
    command: &Command,
) -> Option<(
    &kiln_protocol::ids::CommandId,
    &kiln_protocol::ids::ThreadId,
)> {
    use Command::*;
    match command {
        ThreadArchive {
            command_id,
            thread_id,
        }
        | ThreadUnarchive {
            command_id,
            thread_id,
        }
        | ThreadDelete {
            command_id,
            thread_id,
            ..
        }
        | ThreadSettle {
            command_id,
            thread_id,
            ..
        }
        | ThreadUnsettle {
            command_id,
            thread_id,
            ..
        }
        | ThreadAutoSettle {
            command_id,
            thread_id,
            ..
        }
        | ThreadAutoSettleSet {
            command_id,
            thread_id,
            ..
        }
        | ThreadPin {
            command_id,
            thread_id,
            ..
        }
        | ThreadUnpin {
            command_id,
            thread_id,
        }
        | ThreadVisit {
            command_id,
            thread_id,
            ..
        }
        | PreparedRunProgress {
            command_id,
            thread_id,
            ..
        }
        | PreparedRunRelease {
            command_id,
            thread_id,
            ..
        }
        | ThreadSnooze {
            command_id,
            thread_id,
            ..
        }
        | ThreadUnsnooze {
            command_id,
            thread_id,
            ..
        }
        | ThreadMarkUnread {
            command_id,
            thread_id,
        }
        | ThreadProjectAdoptFolder {
            command_id,
            thread_id,
            ..
        }
        | ThreadTitleRegenerationComplete {
            command_id,
            thread_id,
            ..
        }
        | ThreadMetadataUpdate {
            command_id,
            thread_id,
            ..
        }
        | ThreadPullRequestLink {
            command_id,
            thread_id,
            ..
        }
        | ThreadPullRequestUnlink {
            command_id,
            thread_id,
            ..
        }
        | ThreadIssueLink {
            command_id,
            thread_id,
            ..
        }
        | ThreadIssueUnlink {
            command_id,
            thread_id,
            ..
        }
        | ThreadPullRequestLinkSync {
            command_id,
            thread_id,
            ..
        }
        | ThreadPullRequestSync {
            command_id,
            thread_id,
            ..
        }
        | ThreadPullRequestWatch {
            command_id,
            thread_id,
            ..
        }
        | ThreadPullRequestWatchSync {
            command_id,
            thread_id,
            ..
        }
        | ThreadRuntimeModeSet {
            command_id,
            thread_id,
            ..
        }
        | ThreadInteractionModeSet {
            command_id,
            thread_id,
            ..
        }
        | ThreadModelSelectionSet {
            command_id,
            thread_id,
            ..
        }
        | ProviderSwitch {
            command_id,
            thread_id,
            ..
        }
        | CheckpointRollback {
            command_id,
            thread_id,
            ..
        }
        | RunInterrupt {
            command_id,
            thread_id,
            ..
        }
        | ThreadStop {
            command_id,
            thread_id,
            ..
        }
        | RuntimeRequestRespond {
            command_id,
            thread_id,
            ..
        }
        | ThreadUserInputDismiss {
            command_id,
            thread_id,
            ..
        }
        | QueuedRunCancel {
            command_id,
            thread_id,
            ..
        }
        | QueuedRunStart {
            command_id,
            thread_id,
            ..
        }
        | QueuedRunEdit {
            command_id,
            thread_id,
            ..
        }
        | QueuedMessagePromoteToSteer {
            command_id,
            thread_id,
            ..
        }
        | QueuedRunReorder {
            command_id,
            thread_id,
            ..
        }
        | QueueResume {
            command_id,
            thread_id,
        }
        | SecretRequestRecord {
            command_id,
            thread_id,
            ..
        }
        | LinkRequestRecord {
            command_id,
            thread_id,
            ..
        } => Some((command_id, thread_id)),
        MessageDispatch(message) => Some((&message.command_id, &message.thread_id)),
        DelegatedTaskWakePolicy {
            command_id,
            parent_thread_id,
            ..
        }
        | DelegatedTaskCompletionDeliveryAcknowledge {
            command_id,
            parent_thread_id,
            ..
        }
        | DelegatedTaskCompletionDeliveryDispose {
            command_id,
            parent_thread_id,
            ..
        } => Some((command_id, parent_thread_id)),
        _ => None,
    }
}
