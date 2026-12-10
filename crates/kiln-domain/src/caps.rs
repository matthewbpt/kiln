use kiln_protocol::ids::{ProviderDriverKind, ProviderSessionId};
use kiln_protocol::orchestration::TurnCapabilities;

/// Provider capabilities and workspace facts supplied by the caller.
#[derive(Clone, Debug, PartialEq)]
pub struct Caps {
    pub driver: ProviderDriverKind,
    /// The session a new provider thread of this thread binds to.
    pub provider_session_id: ProviderSessionId,
    /// Where runs execute when the thread has no worktree: the project's workspace root.
    pub workspace_root: String,
    pub turns: TurnCaps,
    /// The provider can rewind its own conversation (`threads.canRollbackThread`); a
    /// `checkpoint.rollback` is refused without it.
    pub can_rollback_thread: bool,
    /// Whether the rollback scope can be restored without touching another thread's workspace.
    pub checkpoint_restore_isolated: bool,
}

/// The `turns` flags of `OrchestrationV2ProviderCapabilities` that command policy branches on.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TurnCaps {
    pub supports_active_steering: bool,
    pub supports_queued_messages: bool,
    pub supports_steering_by_interrupt_restart: bool,
    pub supports_interrupt: bool,
}

impl From<&TurnCapabilities> for TurnCaps {
    fn from(turns: &TurnCapabilities) -> Self {
        Self {
            supports_active_steering: turns.supports_active_steering,
            supports_queued_messages: turns.supports_queued_messages,
            supports_steering_by_interrupt_restart: turns.supports_steering_by_interrupt_restart,
            supports_interrupt: turns.supports_interrupt,
        }
    }
}

impl TurnCaps {
    /// A provider that cannot restart its turn for new input takes a switch after the turn
    /// (`providerSwitchWaitsForTurn`).
    pub fn waits_for_turn(&self) -> bool {
        self.supports_queued_messages
            && !(self.supports_interrupt && self.supports_steering_by_interrupt_restart)
    }
}
