//! Access levels (`McpToolAccess.ts`) and the mode rules they enforce.
//!
//! Every tool is declared with one [`Access`] level, checked in one place, in front of dispatch,
//! so no tool can skip it. Only the levels the current tools use are here; the rest
//! (`actsAsCaller`, `writes`, `writesEnvironment`, …) arrive with their tools.

use kiln_protocol::ids::ThreadId;
use kiln_protocol::orchestration::{InteractionMode, RuntimeMode};
use serde::Serialize;

use crate::caller::{CallerContext, Capability, Modes, interaction_rank};
use crate::error::{FailureCode, McpFailure};
use crate::fence;
use kiln_protocol::peer::McpClientAccess;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    /// No caller needed beyond the credential.
    Reads,
    /// Acts on the calling thread, so an outside client has none (`thread_credential_required`).
    ReadsAsCaller,
    /// Acts as the calling thread (its run, its tasks): needs an agent inside T3 Code.
    ActsAsCaller,
    /// Changes existing threads. The implementation checks each target against the caller's
    /// limits ([`assert_target_within_limits`]).
    WritesThreads,
    /// Starts threads. The requested modes are resolved against the caller's limits here, so
    /// a call can never start broader work than its caller may.
    StartsThreads,
    /// Writes outside any thread (an issue tracker): the handler checks what it needs, but
    /// fenced linked work may not start work here that is not its link's
    /// (`writesWithCapability`).
    WritesWithCapability,
    /// Uses this environment's links (`t3_environment_links`): reads, but fenced work may not.
    UsesLinks,
    /// Changes the environment (projects, settings, links): needs a full-access caller, and a
    /// fenced link never may.
    WritesEnvironment,
    /// Registers or clones a project. A fenced link gets a refusal that names its access.
    AddsProject,
    /// Forwarding checks modes here and leaves link fencing to the receiving environment.
    ForwardsProjectWrite,
}

impl Access {
    /// A level that changes something: a read-only client is refused.
    pub fn writes(self) -> bool {
        matches!(
            self,
            Access::ActsAsCaller
                | Access::WritesThreads
                | Access::StartsThreads
                | Access::WritesWithCapability
                | Access::WritesEnvironment
                | Access::AddsProject
                | Access::ForwardsProjectWrite
        )
    }
}

/// Where a tool is listed. Listing is discovery only: [`check`] still refuses the call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Visibility {
    Everyone,
    /// `hiddenWhileLinksOff`: tools that only serve links.
    WhileLinksOn,
    /// `hiddenFromOutsideClients`: tools that act as the calling thread.
    ThreadsOnly,
    /// Threads whose credential has the capability (`hiddenWithoutBackgroundWait`: a thread
    /// whose provider can hold for background work).
    ThreadsWith(Capability),
    /// Everyone but threads whose credential lacks the capability.
    OutsideOrThreadsWith(Capability),
}

impl Visibility {
    pub fn shows_to(self, caller: &CallerContext) -> bool {
        match self {
            Visibility::Everyone => true,
            Visibility::WhileLinksOn => caller.links_enabled,
            Visibility::ThreadsOnly => caller.thread.is_some(),
            Visibility::ThreadsWith(capability) => {
                caller.thread.is_some() && caller.capabilities.contains(&capability)
            }
            Visibility::OutsideOrThreadsWith(capability) => {
                caller.thread.is_none() || caller.capabilities.contains(&capability)
            }
        }
    }
}

/// The checks that run before a tool's handler.
pub fn check(
    caller: &CallerContext,
    access: Access,
    capability: Option<Capability>,
) -> Result<(), McpFailure> {
    if let Some(capability) = capability
        && !caller.capabilities.contains(&capability)
    {
        return Err(McpFailure::capability_denied(match capability {
            Capability::Worktree => "This credential cannot inspect worktrees.",
            Capability::Issues => "MCP credential does not grant the issues capability.",
            _ => "This credential cannot control threads.",
        }));
    }
    if matches!(access, Access::ReadsAsCaller | Access::ActsAsCaller) && caller.thread.is_none() {
        return Err(McpFailure::new(
            FailureCode::ThreadCredentialRequired,
            "This tool acts as the calling T3 thread, so it needs an agent running inside T3 Code. This MCP client signed in from outside a thread.",
        ));
    }
    if access.writes() {
        refuse_read_only_client(caller)?;
    }
    match access {
        Access::UsesLinks => fence::assert_not_linked(caller, "use this environment's links")?,
        Access::WritesWithCapability => {
            fence::assert_not_linked(caller, "start work here that is not its link's")?
        }
        Access::WritesEnvironment | Access::AddsProject | Access::ForwardsProjectWrite => {
            if access == Access::WritesEnvironment {
                fence::assert_not_linked(caller, CHANGES_ENVIRONMENT)?;
            }
            let full = caller.limits.runtime_mode == RuntimeMode::FullAccess
                && caller.limits.interaction_mode == InteractionMode::Default;
            if !full {
                if access == Access::AddsProject
                    && let Some(origin) = caller.fencing_link_origin()
                {
                    let mode = origin
                        .access
                        .as_deref()
                        .map_or(String::new(), |mode| format!("{mode} "));
                    return Err(fence::outside_link(
                        &origin,
                        &format!(
                            "it has that link's {mode}access, which is below the full access needed to {CHANGES_ENVIRONMENT}."
                        ),
                    ));
                }
                return Err(McpFailure::capability_denied(
                    "Changing projects or environment settings needs a live full-access/default calling thread or a full-access client.",
                ));
            }
        }
        _ => {}
    }
    Ok(())
}

const CHANGES_ENVIRONMENT: &str = "change projects or environment settings";

/// `refuseReadOnlyClient`: a client approved for read-only access changes nothing.
pub fn refuse_read_only_client(caller: &CallerContext) -> Result<(), McpFailure> {
    match &caller.client {
        Some(client) if client.access == McpClientAccess::ReadOnly => {
            Err(McpFailure::capability_denied(
                "This tool changes the environment, and this MCP client was approved for read-only access.",
            ))
        }
        _ => Ok(()),
    }
}

fn name<T: Serialize>(value: &T) -> String {
    serde_json::to_value(value)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_default()
}

/// The runtime mode a started thread runs at: the one asked for, or the parent's, never broader
/// than the parent's (`resolveRuntimeMode`).
pub fn resolve_runtime_mode(
    parent: RuntimeMode,
    requested: Option<RuntimeMode>,
) -> Result<RuntimeMode, McpFailure> {
    let resolved = requested.unwrap_or(parent);
    if resolved > parent {
        return Err(McpFailure::new(
            FailureCode::RuntimeModeEscalationDenied,
            format!(
                "Child runtime mode {} is broader than parent mode {}.",
                name(&resolved),
                name(&parent)
            ),
        ));
    }
    Ok(resolved)
}

/// The same, for interaction modes.
pub fn resolve_interaction_mode(
    parent: InteractionMode,
    requested: Option<InteractionMode>,
) -> Result<InteractionMode, McpFailure> {
    let resolved = requested.unwrap_or(parent);
    if interaction_rank(resolved) > interaction_rank(parent) {
        return Err(McpFailure::new(
            FailureCode::InteractionModeEscalationDenied,
            format!(
                "Child interaction mode {} is broader than parent mode {}.",
                name(&resolved),
                name(&parent)
            ),
        ));
    }
    Ok(resolved)
}

/// The modes a started agent runs at: each requested one, or the caller's own, never broader.
pub fn resolve_modes(
    parent: Modes,
    runtime_mode: Option<RuntimeMode>,
    interaction_mode: Option<InteractionMode>,
) -> Result<Modes, McpFailure> {
    match (
        resolve_runtime_mode(parent.runtime_mode, runtime_mode),
        resolve_interaction_mode(parent.interaction_mode, interaction_mode),
    ) {
        (Ok(runtime_mode), Ok(interaction_mode)) => Ok(Modes {
            runtime_mode,
            interaction_mode,
        }),
        (Err(denied), _) | (_, Err(denied)) => Err(denied),
    }
}

/// Refuses a send to a thread that runs above the caller's limits (`assertTargetWithinLimits`).
pub fn assert_target_within_limits(
    limits: Modes,
    target: &ThreadId,
    target_modes: Modes,
) -> Result<(), McpFailure> {
    let denied = resolve_runtime_mode(limits.runtime_mode, Some(target_modes.runtime_mode))
        .map(|_| ())
        .and_then(|()| {
            resolve_interaction_mode(limits.interaction_mode, Some(target_modes.interaction_mode))
                .map(|_| ())
        });
    denied.map_err(|error| {
        McpFailure::new(
            error.code,
            format!(
                "Thread \"{target}\" runs in {}/{}, above this caller's {}/{} limit. For linked calls, this limit is also capped by the link's approved access. This call does not create an approval request. Have the user act directly in the target thread through an authorized client.",
                name(&target_modes.runtime_mode),
                name(&target_modes.interaction_mode),
                name(&limits.runtime_mode),
                name(&limits.interaction_mode),
            ),
        )
    })
}

/// Refuses an answer into a turn that started in broader modes than the caller's limits: the
/// thread was lowered since, but the turn keeps the modes it started with (`escalationDenied`).
pub fn assert_turn_within_limits(
    limits: Modes,
    target: &ThreadId,
    started: Modes,
) -> Result<(), McpFailure> {
    let code = if started.runtime_mode > limits.runtime_mode {
        FailureCode::RuntimeModeEscalationDenied
    } else if interaction_rank(started.interaction_mode) > interaction_rank(limits.interaction_mode)
    {
        FailureCode::InteractionModeEscalationDenied
    } else {
        return Ok(());
    };
    Err(McpFailure::new(
        code,
        format!(
            "Thread {target} now runs in {}/{} mode, above this caller's. Its user changed it while this call ran.",
            name(&started.runtime_mode),
            name(&started.interaction_mode),
        ),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requested_modes_resolve_against_the_parent_and_never_escalate() {
        assert_eq!(
            resolve_runtime_mode(RuntimeMode::Auto, None).unwrap(),
            RuntimeMode::Auto
        );
        assert_eq!(
            resolve_runtime_mode(RuntimeMode::Auto, Some(RuntimeMode::ApprovalRequired)).unwrap(),
            RuntimeMode::ApprovalRequired
        );
        let denied =
            resolve_runtime_mode(RuntimeMode::Auto, Some(RuntimeMode::FullAccess)).unwrap_err();
        assert_eq!(denied.code, FailureCode::RuntimeModeEscalationDenied);
        assert_eq!(
            denied.message,
            "Child runtime mode full-access is broader than parent mode auto."
        );
        let denied =
            resolve_interaction_mode(InteractionMode::Plan, Some(InteractionMode::Default))
                .unwrap_err();
        assert_eq!(denied.code, FailureCode::InteractionModeEscalationDenied);
        assert_eq!(
            denied.message,
            "Child interaction mode default is broader than parent mode plan."
        );
    }

    #[test]
    fn an_answer_into_a_broader_turn_is_refused_with_the_turn_modes() {
        let thread = ThreadId::new("thr-1");
        let limits = Modes {
            runtime_mode: RuntimeMode::Auto,
            interaction_mode: InteractionMode::Default,
        };
        let started = |runtime_mode, interaction_mode| Modes {
            runtime_mode,
            interaction_mode,
        };
        assert!(
            assert_turn_within_limits(
                limits,
                &thread,
                started(RuntimeMode::Auto, InteractionMode::Default)
            )
            .is_ok()
        );
        let denied = assert_turn_within_limits(
            limits,
            &thread,
            started(RuntimeMode::FullAccess, InteractionMode::Default),
        )
        .unwrap_err();
        assert_eq!(denied.code, FailureCode::RuntimeModeEscalationDenied);
        assert_eq!(
            denied.message,
            "Thread thr-1 now runs in full-access/default mode, above this caller's. Its user changed it while this call ran."
        );
    }

    #[test]
    fn a_target_above_the_callers_limits_is_refused_with_upstreams_message() {
        let limits = Modes {
            runtime_mode: RuntimeMode::Auto,
            interaction_mode: InteractionMode::Default,
        };
        let target = Modes {
            runtime_mode: RuntimeMode::FullAccess,
            interaction_mode: InteractionMode::Default,
        };
        let denied = assert_target_within_limits(limits, &"t9".into(), target).unwrap_err();
        assert_eq!(denied.code, FailureCode::RuntimeModeEscalationDenied);
        assert!(denied.message.starts_with(
            "Thread \"t9\" runs in full-access/default, above this caller's auto/default limit."
        ));
        assert!(assert_target_within_limits(limits, &"t9".into(), limits).is_ok());
    }
}
