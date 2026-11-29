//! Who is calling: the context every tool call carries.
//!
//! A provider token resolves to a [`CallerContext`] naming the thread the agent runs in and the
//! modes it may act at. `T3-Mode-Limit` narrows the modes per request. Outside (OAuth) clients
//! and peer links are a later ticket: they will be a second kind of context with `thread: None`.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use t3_protocol::ids::{EnvironmentId, ProjectId, ThreadId};
use t3_protocol::orchestration::{InteractionMode, RuntimeMode};

/// A runtime/interaction mode pair: what a caller may act at, or what a thread runs at.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Modes {
    pub runtime_mode: RuntimeMode,
    pub interaction_mode: InteractionMode,
}

impl Modes {
    /// The broadest modes: the default for a thread.
    pub const FULL: Modes = Modes {
        runtime_mode: RuntimeMode::FullAccess,
        interaction_mode: InteractionMode::Default,
    };

    /// `self` capped at `limit`: each axis takes the narrower of the two. Never widens.
    pub fn narrowed_to(self, limit: Modes) -> Modes {
        Modes {
            runtime_mode: self.runtime_mode.min(limit.runtime_mode),
            interaction_mode: if interaction_rank(limit.interaction_mode)
                < interaction_rank(self.interaction_mode)
            {
                limit.interaction_mode
            } else {
                self.interaction_mode
            },
        }
    }

    /// Parses a `T3-Mode-Limit` value: `<runtimeMode>/<interactionMode>`, e.g. `auto/default`.
    pub fn parse_limit(value: &str) -> Option<Modes> {
        let (runtime, interaction) = value.trim().split_once('/')?;
        if interaction.contains('/') {
            return None;
        }
        Some(Modes {
            runtime_mode: serde_json::from_value(runtime.into()).ok()?,
            interaction_mode: serde_json::from_value(interaction.into()).ok()?,
        })
    }

    pub fn is_within(self, ceiling: Modes) -> bool {
        self.runtime_mode <= ceiling.runtime_mode
            && interaction_rank(self.interaction_mode) <= interaction_rank(ceiling.interaction_mode)
    }
}

/// `plan` allows less than `default`.
pub fn interaction_rank(mode: InteractionMode) -> u8 {
    match mode {
        InteractionMode::Plan => 0,
        InteractionMode::Default => 1,
    }
}

/// What a credential may do (`McpInvocationContext.ts` `McpCapability`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Capability {
    Preview,
    Orchestration,
    Worktree,
    Device,
    PullRequests,
    Issues,
    BackgroundWait,
}

impl Capability {
    /// Granted to every provider session (`McpSessionRegistry.issue`).
    pub fn defaults() -> BTreeSet<Capability> {
        [
            Capability::Orchestration,
            Capability::Worktree,
            Capability::PullRequests,
            Capability::Issues,
        ]
        .into()
    }
}

/// The thread an injected agent runs in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThreadCaller {
    pub thread_id: ThreadId,
    pub project_id: ProjectId,
    /// Names the provider session; it scopes `clientRequestId` idempotency keys.
    pub provider_session_id: String,
}

/// The resolved credential of one request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CallerContext {
    pub environment_id: EnvironmentId,
    /// `None` for an outside client; only tokens minted for threads exist today.
    pub thread: Option<ThreadCaller>,
    /// What this request may act at: the token's ceiling narrowed by `T3-Mode-Limit`.
    pub limits: Modes,
    pub capabilities: BTreeSet<Capability>,
    /// Scopes idempotency keys (`clientRequestId`) to this caller.
    pub request_namespace: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn modes(runtime_mode: RuntimeMode, interaction_mode: InteractionMode) -> Modes {
        Modes {
            runtime_mode,
            interaction_mode,
        }
    }

    #[test]
    fn narrowing_takes_the_narrower_axis_and_never_widens() {
        let ceiling = modes(RuntimeMode::Auto, InteractionMode::Default);
        let wide = modes(RuntimeMode::FullAccess, InteractionMode::Default);
        let narrow = modes(RuntimeMode::ApprovalRequired, InteractionMode::Plan);
        assert_eq!(ceiling.narrowed_to(wide), ceiling);
        assert_eq!(ceiling.narrowed_to(narrow), narrow);
        assert_eq!(
            ceiling.narrowed_to(modes(RuntimeMode::FullAccess, InteractionMode::Plan)),
            modes(RuntimeMode::Auto, InteractionMode::Plan)
        );
    }

    #[test]
    fn parses_mode_limit_headers() {
        assert_eq!(
            Modes::parse_limit("auto/default"),
            Some(modes(RuntimeMode::Auto, InteractionMode::Default))
        );
        assert_eq!(
            Modes::parse_limit(" approval-required/plan "),
            Some(modes(RuntimeMode::ApprovalRequired, InteractionMode::Plan))
        );
        for bad in [
            "",
            "auto",
            "auto/",
            "/default",
            "auto/default/x",
            "bogus",
            "bogus/default",
        ] {
            assert_eq!(Modes::parse_limit(bad), None, "{bad:?}");
        }
    }
}
