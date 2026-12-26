//! Who is calling: the context every tool call carries.
//!
//! A provider token resolves to a [`CallerContext`] naming the thread the agent runs in and the
//! modes it may act at. `T3-Mode-Limit` narrows the modes per request. Outside (OAuth) clients
//! and peer links are a later ticket: they will be a second kind of context with `thread: None`.

use std::collections::BTreeSet;

use kiln_protocol::ids::{EnvironmentId, ProjectId, ThreadId};
use kiln_protocol::orchestration::{InteractionMode, LinkOrigin, RuntimeMode};
use kiln_protocol::peer::{LinkedSender, McpClientAccess};
use serde::{Deserialize, Serialize};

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
    /// Kiln-only: the thread's agent runs in a session the server holds, so the server can send
    /// it messages and move it. The CLI of a Terminal thread does not.
    LiveSession,
}

impl Capability {
    /// Granted to every provider session (`McpSessionRegistry.issue`).
    pub fn defaults() -> BTreeSet<Capability> {
        [
            Capability::Orchestration,
            Capability::Worktree,
            Capability::PullRequests,
            Capability::Issues,
            Capability::LiveSession,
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

/// An outside MCP client: an agent that signed in with OAuth, or another environment's peer link
/// (`McpClientCaller`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClientCaller {
    /// The client's session; fenced work is stamped with it.
    pub session_id: String,
    pub label: String,
    /// What the client was approved for.
    pub access: McpClientAccess,
    /// Another environment's peer link: what it starts here stays within the link.
    pub linked: bool,
    /// When a peer link's session ends unless used again, answered as `T3-Link-Expires-At`
    /// (ISO 8601).
    pub link_expires_at: Option<String>,
    /// The linked environment's thread this request is made for (`T3-Sender-Thread`).
    pub sender_thread: Option<LinkedSender>,
}

impl ClientCaller {
    /// The link this client acts for: its own session.
    pub fn link_origin(&self) -> Option<LinkOrigin> {
        self.linked.then(|| LinkOrigin {
            session_id: self.session_id.clone(),
            label: self.label.clone(),
            access: Some(self.access.as_str().to_owned()),
        })
    }
}

/// The resolved credential of one request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CallerContext {
    pub environment_id: EnvironmentId,
    /// `None` for an outside client.
    pub thread: Option<ThreadCaller>,
    /// Set for an outside client (OAuth session or peer link); `None` for provider tokens.
    pub client: Option<ClientCaller>,
    /// The link that started this caller's thread (`TokenGrant::with_link_origin`).
    pub link_origin: Option<LinkOrigin>,
    /// Whether Linked environments is on, per request (`McpInvocationScope.linkedEnvironments`).
    pub links_enabled: bool,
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
