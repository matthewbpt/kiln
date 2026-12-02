//! `/mcp` sign-in for MCP clients (`McpClientAuthenticator`): the OAuth session a bearer token
//! belongs to, as the caller context the tools run for.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use axum::http::HeaderMap;
use kiln_mcp::{CallerContext, Capability, ClientAuthenticator, ClientCaller, Modes};
use kiln_protocol::orchestration::InteractionMode;
use kiln_protocol::time::Timestamp;

use crate::ServerState;

/// Signs in outside agents and peer links with the sessions [`super::McpOAuth`] issued.
pub struct OAuthAuthenticator {
    pub(crate) state: Arc<ServerState>,
    pub(crate) links_enabled: Arc<AtomicBool>,
}

impl ClientAuthenticator for OAuthAuthenticator {
    fn authenticate(&self, token: &str, _headers: &HeaderMap) -> Option<CallerContext> {
        let session = match self.state.auth_store.authenticate_mcp_client(token) {
            Ok(session) => session,
            Err(crate::auth::AuthError::Internal(error)) => {
                tracing::warn!(%error, "MCP client authentication failed");
                return None;
            }
            Err(_) => return None,
        };
        let capabilities: BTreeSet<Capability> = [
            Capability::Orchestration,
            Capability::Worktree,
            Capability::PullRequests,
        ]
        .into();
        Some(CallerContext {
            environment_id: self.state.descriptor.environment_id.as_str().into(),
            thread: None,
            client: Some(ClientCaller {
                session_id: session.session_id.clone(),
                label: session.label,
                access: session.access,
                linked: session.peer_link,
                link_expires_at: session
                    .link_expires_at
                    .map(|at| Timestamp::from(at).to_string()),
                sender_thread: None,
            }),
            link_origin: None,
            links_enabled: false,
            // What this client's writes are capped at; `T3-Mode-Limit` narrows it per request.
            limits: Modes {
                runtime_mode: session.access.runtime_mode(),
                interaction_mode: InteractionMode::Default,
            },
            capabilities,
            request_namespace: format!("client:{}", session.session_id),
        })
    }

    fn links_enabled(&self) -> bool {
        self.links_enabled.load(Ordering::SeqCst)
    }
}
