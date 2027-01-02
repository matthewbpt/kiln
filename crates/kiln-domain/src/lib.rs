//! The pure orchestration core: commands become events, events become projections.
//!
//! No I/O, no clock, no randomness. Everything impure comes in through arguments (`now`, an
//! [`IdSource`], the provider [`Caps`]) so the server and the client share one implementation.
//!
//! - [`apply`] is the reducer: an event is an upsert of the entity it carries.
//! - [`decide`] turns a public [`kiln_protocol::orchestration::Command`] into a [`Plan`].
//! - [`ingest`] turns a [`ProviderInput`] (what a provider adapter reports) into a [`Plan`].
//! - [`thread_shell`] derives the sidebar row from a projection.

pub mod alerts;
mod build;
mod caps;
mod ctx;
mod decide;
mod delegation;
mod effect;
pub mod handoff;
mod ids;
mod ingest;
mod limit_recovery;
mod native_subagent;
pub mod new_thread;
mod projection;
pub mod pull_request_watch;
mod query;
mod rejection;
pub mod schedule;
mod settlement;
mod shell;

pub use caps::{Caps, HandoffCaps, InstanceCaps, TurnCaps};
pub use decide::{
    NativeFork, OTHER_CONVERSATION_MESSAGE, PROVIDER_CHANGED_MESSAGE,
    SHARED_WORKSPACE_RESTORE_MESSAGE, decide, fork_head, native_fork, pending_fork, pending_merges,
};
pub use delegation::{
    RemoteTaskChild, RemoteTaskRequest, TaskSnapshot, TaskStatus, WAKE_INLINE_BYTES, WorkState,
    child_settled, completion_notification, final_answer, follow_up_owner_run, remote_complete,
    remote_request, subagent_follow_up, task_snapshot, wake_settled, wake_text,
    with_executed_model_note, work_state,
};
pub use effect::{Effect, PendingEffect, TitleKind};
pub use ids::{IdSource, SequentialIds};
pub use ingest::{ForkDelivery, ProviderInput, RollbackApplied, TurnOutcome, TurnStarted, ingest};
pub use limit_recovery::{
    LIMIT_RESUME_TEXT, LimitRecoveryPrefs, MAX_OVERDUE_ARM, limit_recovery_command,
    limit_recovery_wake_at,
};
pub use native_subagent::{
    NativeSubagentThread, SubagentInput, SubagentReport, ingest_subagent,
    is_native_subagent_request, is_provider_native_subagent_thread, native_subagent_node,
    orphaned_subagents, subagent_child_thread,
};
pub use projection::{
    apply, empty_projection, fork_timeline, forked_run, refresh_visible_turn_items,
};
pub use query::{
    blocking_run, executed_model, is_provider_wake, promote_steers, queued_in_delivery_order,
    run_message,
};
pub use rejection::Rejection;
pub use settlement::{
    AutoSettleRules, auto_settlement_at, background_work_holds, is_auto_settlement_candidate,
    is_snoozed,
};
pub use shell::{runless_shell_status, running_subagent_count, thread_shell};

use kiln_protocol::orchestration::DomainEvent;

/// What a command or provider input decided: events to append and effects to enqueue, in order.
///
/// The caller commits both in one transaction, applying `events` to the projection with
/// [`apply`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Plan {
    pub events: Vec<DomainEvent>,
    pub effects: Vec<PendingEffect>,
    /// Effects already waiting in the outbox that this plan makes pointless.
    pub cancel_unsettled: Option<CancelUnsettled>,
}

/// `cancelUnsettledEffects`: pending or running outbox rows of these types on the thread are
/// cancelled in the same transaction.
#[derive(Clone, Debug, PartialEq)]
pub struct CancelUnsettled {
    /// Wire names such as `provider-turn.start`.
    pub effect_types: Vec<&'static str>,
    pub reason: String,
}
