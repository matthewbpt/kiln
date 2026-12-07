//! `linkOrigin` fencing (`apps/server/src/mcp/linkOrigin.ts`).
//!
//! Work another environment starts here through a peer link carries that link's session as its
//! `linkOrigin`. Below full access it is *fenced*: it may change only work from the same link,
//! never the user's own threads, projects, settings or links. Reads are not fenced. A full-access
//! link is not fenced at all: its agents already run as this environment's user.
//!
//! The tool layer applies [`assert_not_linked`] itself. The checks that need a target thread are
//! the [`T3Api`](crate::T3Api) implementation's, since only it can load the thread: call
//! [`assert_same_link`] with the target's stored `linkOrigin` before changing a thread, and stamp
//! threads a linked caller starts with [`CallerContext::link_origin`].

use kiln_protocol::orchestration::LinkOrigin;

use crate::caller::CallerContext;
use crate::error::McpFailure;

/// `linkOriginIsFenced`: below full access. An origin stamped before access was recorded stays
/// fenced.
pub fn is_fenced(origin: &LinkOrigin) -> bool {
    origin.access.as_deref() != Some("full-access")
}

impl CallerContext {
    /// The link this caller acts for: the one that started its thread, or its own session when
    /// it is a peer link (`callerLinkOrigin`). Threads a linked caller starts get this stamp.
    pub fn link_origin(&self) -> Option<LinkOrigin> {
        self.link_origin
            .clone()
            .or_else(|| self.client.as_ref().and_then(|c| c.link_origin()))
    }

    /// The link that fences this caller, if any: one paired below full access.
    pub fn fencing_link_origin(&self) -> Option<LinkOrigin> {
        self.link_origin().filter(is_fenced)
    }
}

pub(crate) fn outside_link(origin: &LinkOrigin, message: &str) -> McpFailure {
    McpFailure::capability_denied(format!(
        "This work was started from {} through a linked environment, so {message} A link paired with full access is not limited this way.",
        origin.label
    ))
}

/// A thread a fenced caller may change: one its own link started.
pub fn assert_same_link(
    caller: &CallerContext,
    target: Option<&LinkOrigin>,
) -> Result<(), McpFailure> {
    match caller.fencing_link_origin() {
        Some(origin) if target.map(|t| t.session_id.as_str()) != Some(&origin.session_id) => Err(
            outside_link(&origin, "it may change only threads that link started."),
        ),
        _ => Ok(()),
    }
}

/// Fenced work never changes what the environment already has: projects, settings, scheduled
/// runs, links. `what` completes "it cannot …".
pub fn assert_not_linked(caller: &CallerContext, what: &str) -> Result<(), McpFailure> {
    match caller.fencing_link_origin() {
        Some(origin) => Err(outside_link(&origin, &format!("it cannot {what}."))),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::caller::{CallerContext, ClientCaller, Modes};
    use kiln_protocol::peer::McpClientAccess;

    fn link(access: McpClientAccess) -> CallerContext {
        CallerContext {
            environment_id: "env".into(),
            thread: None,
            client: Some(ClientCaller {
                session_id: "s1".into(),
                label: "T3 Code · laptop".into(),
                access,
                linked: true,
                link_expires_at: None,
                sender_thread: None,
            }),
            link_origin: None,
            links_enabled: true,
            limits: Modes::FULL,
            capabilities: Default::default(),
            request_namespace: "client:s1".into(),
        }
    }

    fn origin(session: &str) -> LinkOrigin {
        LinkOrigin {
            session_id: session.into(),
            label: "x".into(),
            access: None,
        }
    }

    #[test]
    fn a_fenced_link_may_change_only_its_own_threads() {
        let caller = link(McpClientAccess::Auto);
        assert!(assert_same_link(&caller, Some(&origin("s1"))).is_ok());
        let denied = assert_same_link(&caller, Some(&origin("other"))).unwrap_err();
        assert_eq!(
            denied.message,
            "This work was started from T3 Code · laptop through a linked environment, so it may change only threads that link started. A link paired with full access is not limited this way."
        );
        assert!(
            assert_same_link(&caller, None).is_err(),
            "the user's own thread"
        );
    }

    #[test]
    fn a_full_access_link_is_not_fenced() {
        let caller = link(McpClientAccess::FullAccess);
        assert!(assert_same_link(&caller, None).is_ok());
        assert!(assert_not_linked(&caller, "change projects").is_ok());
    }

    #[test]
    fn a_fenced_link_cannot_change_the_environment() {
        let denied = assert_not_linked(
            &link(McpClientAccess::Auto),
            "change projects or environment settings",
        )
        .unwrap_err();
        assert!(denied.message.ends_with("so it cannot change projects or environment settings. A link paired with full access is not limited this way."));
    }

    #[test]
    fn an_agent_in_a_thread_a_link_started_is_fenced_by_that_link() {
        let mut caller = link(McpClientAccess::Auto);
        caller.client = None;
        caller.link_origin = Some(LinkOrigin {
            session_id: "s1".into(),
            label: "T3 Code · laptop".into(),
            access: Some("auto".into()),
        });
        assert!(assert_not_linked(&caller, "x").is_err());
        assert!(assert_same_link(&caller, Some(&origin("s1"))).is_ok());
        // A stamp without an access level stays fenced.
        caller.link_origin = Some(origin("s1"));
        assert!(assert_not_linked(&caller, "x").is_err());
    }
}
