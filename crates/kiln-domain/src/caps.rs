use std::collections::BTreeMap;

use kiln_protocol::ids::{ProviderDriverKind, ProviderInstanceId, ProviderSessionId};
use kiln_protocol::orchestration::{ProviderThreadForkedFrom, ThreadProjection, TurnCapabilities};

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
    /// The thread's live session still runs background agents or commands, which leaving its
    /// provider would end.
    pub session_busy: bool,
    /// The native conversation a fork's first message will branch, when it can do that.
    pub fork_from: Option<ProviderThreadForkedFrom>,
    /// The fork whose own turns a merge-back records or consumes.
    pub transfer_source: Option<Box<ThreadProjection>>,
    /// The thread runs in its provider's own CLI (Kiln-only, a Terminal thread).
    pub terminal: bool,
    /// The usable instances a run of this thread may move to. One that is missing is taken to be
    /// the thread's own.
    pub instances: BTreeMap<ProviderInstanceId, InstanceCaps>,
}

/// What a switch needs to know of the provider it goes to.
#[derive(Clone, Debug, PartialEq)]
pub struct InstanceCaps {
    pub driver: ProviderDriverKind,
    /// The session this thread has on the instance.
    pub provider_session_id: ProviderSessionId,
    pub handoff: HandoffCaps,
}

/// Which handoffs an instance takes (`ensureContextHandoff`): the whole conversation, or what it
/// missed since it last ran.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HandoffCaps {
    pub full: bool,
    pub delta: bool,
}

impl Caps {
    pub(crate) fn driver_of(&self, instance: &ProviderInstanceId) -> &ProviderDriverKind {
        self.instances
            .get(instance)
            .map_or(&self.driver, |caps| &caps.driver)
    }

    pub(crate) fn session_of(&self, instance: &ProviderInstanceId) -> &ProviderSessionId {
        self.instances
            .get(instance)
            .map_or(&self.provider_session_id, |caps| &caps.provider_session_id)
    }

    pub(crate) fn handoff_of(&self, instance: &ProviderInstanceId) -> HandoffCaps {
        self.instances.get(instance).map_or(
            HandoffCaps {
                full: true,
                delta: true,
            },
            |caps| caps.handoff,
        )
    }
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
