//! Peer links between environments (`apps/server/src/peer/`).
//!
//! A *link* is one-way. Environment A signs in to B's `/mcp` as an OAuth outside client with a
//! pairing code B minted. A's agents then call B's T3 tools with A's link token, and B enforces
//! both the link's access and the calling agent's modes. See `fa800c2:docs/reference/mcp-and-peers.md`.
//!
//! - **Receiving** (others link to us): [`crate::oauth`] issues the sessions; the `/mcp` endpoint
//!   accepts them through [`PeerSupport::attach`]; [`thread_routes`] serves our threads read-only.
//! - **Linking** (we link to others): [`PeerLinks`] probes, signs in and stores the link;
//!   [`PeerMcpClient`] forwards tool calls that name a linked environment.

pub mod access_requests;
mod client_pairing;
mod link_back;
mod link_requests;
mod links;
mod mcp_client;
mod orchestrator_source;
mod relay;
mod remote_delegation;
mod rpc;
mod store;
mod thread_routes;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use axum::Router;
use kiln_mcp::{ClientAuthenticator, McpServer, PeerForwarder};

pub use access_requests::{AccessRequests, TailscaleStatus};
pub use link_requests::PeerLinkRequests;
pub use links::{
    LINK_CLIENT_NAME_PREFIX, PeerLinks, ResolvedPeerLink, is_local_loopback_host, is_tailnet_host,
    peer_origin, probe_timeout,
};
pub use mcp_client::PeerMcpClient;
pub use relay::{PeerThreadRelay, ThreadReadError};
pub(crate) use remote_delegation::task_json as remote_task_json;
pub use remote_delegation::{RemoteDelegation, RetrySchedule};
pub use store::{LinkStore, PEER_DB_FILE, StoredLink};
pub use thread_routes::LinkedThreadSource;

use crate::ServerState;
use crate::oauth::{McpOAuth, OAuthAuthenticator};
use crate::rpc::Registry;

/// Whether Linked environments is on (`settings.linkedEnvironmentsEnabled`), shared by every
/// part that gates on it so one switch flips them all.
#[derive(Clone)]
pub struct LinksFlag(Arc<AtomicBool>);

impl LinksFlag {
    pub fn new(on: bool) -> Self {
        LinksFlag(Arc::new(AtomicBool::new(on)))
    }

    pub fn get(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }

    pub fn set(&self, on: bool) {
        self.0.store(on, Ordering::SeqCst);
    }

    pub(crate) fn shared(&self) -> Arc<AtomicBool> {
        self.0.clone()
    }
}

/// Everything peer links add to a server, built once from its state.
pub struct PeerSupport {
    enabled: LinksFlag,
    oauth: Arc<McpOAuth>,
    authenticator: Arc<OAuthAuthenticator>,
    links: Arc<PeerLinks>,
    link_requests: Arc<PeerLinkRequests>,
    client: Arc<PeerMcpClient>,
    relay: Arc<PeerThreadRelay>,
    remote: Arc<RemoteDelegation>,
    state: Arc<ServerState>,
    source: Arc<OnceLock<Arc<dyn LinkedThreadSource>>>,
    /// Serves the Kiln-only link-back and access-request routes.
    extensions: bool,
    access_requests: Arc<AccessRequests>,
}

/// Kiln-only peer-link extensions and their settings.
pub struct Extensions {
    pub enabled: bool,
    pub access_request_ttl: std::time::Duration,
    pub tailscale: Option<TailscaleStatus>,
    /// The server's own tailnet device, which names tailnet callers when it runs.
    pub(crate) tailnet: crate::tailnet::NodeSlot,
}

impl PeerSupport {
    pub(crate) fn new(
        state: Arc<ServerState>,
        enabled: LinksFlag,
        extensions: Extensions,
    ) -> anyhow::Result<PeerSupport> {
        let access_requests = Arc::new(AccessRequests::new(
            &state.home,
            extensions.access_request_ttl,
            extensions.tailscale.clone(),
            extensions.tailnet.clone(),
        ));
        let extensions = extensions.enabled;
        let store = LinkStore::open(&state.home).map_err(|e| anyhow::anyhow!(e.message))?;
        let links = Arc::new(PeerLinks::new(
            store,
            enabled.shared(),
            state.descriptor.environment_id.clone(),
            state.descriptor.label.clone(),
        ));
        let oauth = Arc::new(McpOAuth::new(state.clone(), enabled.shared())?);
        let source: Arc<OnceLock<Arc<dyn LinkedThreadSource>>> = Arc::new(OnceLock::new());
        // Linked environments read our threads from the orchestrator.
        let _ = source.set(Arc::new(orchestrator_source::OrchestratorThreadSource(
            state.orchestrator.clone(),
        )));
        let client = Arc::new(PeerMcpClient::new(links.clone()));
        let remote = RemoteDelegation::new(
            state.orchestrator.clone(),
            client.clone() as Arc<dyn PeerForwarder>,
            state.shutdown.clone(),
            RetrySchedule::default(),
        );
        let link_requests = Arc::new(PeerLinkRequests::new(
            state.orchestrator.clone(),
            links.clone(),
        ));
        Ok(PeerSupport {
            link_requests,
            authenticator: Arc::new(OAuthAuthenticator {
                state: state.clone(),
                links_enabled: enabled.shared(),
            }),
            client,
            remote,
            relay: Arc::new(PeerThreadRelay::new(links.clone())),
            enabled,
            oauth,
            links,
            state,
            source,
            extensions,
            access_requests,
        })
    }

    /// Tasks delegated to linked environments, and the followers that wait for their results.
    pub fn remote_delegation(&self) -> Arc<RemoteDelegation> {
        self.remote.clone()
    }

    /// Links agents ask the user to make (`t3_environment_link`).
    pub fn link_requests(&self) -> Arc<PeerLinkRequests> {
        self.link_requests.clone()
    }

    /// The links this environment holds to others.
    pub fn links(&self) -> &Arc<PeerLinks> {
        &self.links
    }

    /// Turns Linked environments on or off for this run (`server.updateSettings` also saves it).
    /// Upstream ships it off; `ServerOptions::linked_environments` turns it on from the start
    /// here unless `<home>/settings.json` says otherwise.
    pub fn set_enabled(&self, on: bool) {
        self.enabled.set(on);
    }

    /// Accepts OAuth and peer-link sessions on `/mcp`, and forwards tool calls that name a
    /// linked environment. Apply before the server is cloned.
    pub fn attach(&self, mcp: McpServer) -> McpServer {
        mcp.with_client_authenticator(self.authenticator.clone() as Arc<dyn ClientAuthenticator>)
            .with_forwarder(self.client.clone() as Arc<dyn PeerForwarder>)
    }

    /// OAuth discovery and sign-in, and the read-only thread routes for links.
    pub(crate) fn routes(&self) -> Router {
        let mut router = crate::oauth::router(self.oauth.clone());
        if self.extensions {
            router = router.merge(link_back::router(link_back::LinkBackRoutes {
                state: self.state.clone(),
                enabled: self.enabled.clone(),
                links: self.links.clone(),
                requests: self.access_requests.clone(),
            }));
            router = router.merge(access_requests::router(
                access_requests::AccessRequestRoutes {
                    requests: self.access_requests.clone(),
                    enabled: self.enabled.clone(),
                },
            ));
        }
        router
            .merge(client_pairing::router(
                client_pairing::ClientPairingRoutes {
                    state: self.state.clone(),
                    enabled: self.enabled.clone(),
                },
            ))
            .merge(thread_routes::router(thread_routes::ThreadRoutes {
                state: self.state.clone(),
                enabled: self.enabled.clone(),
                source: self.source.clone(),
            }))
    }

    pub(crate) fn register(&self, registry: &mut Registry) {
        rpc::register(registry, self.links.clone());
        rpc::register_answer(registry, self.link_requests.clone());
        rpc::register_link_back(registry, self.state.clone(), self.links.clone());
        access_requests::register(
            registry,
            self.access_requests.clone(),
            self.state.clone(),
            self.links.clone(),
        );
        rpc::register_relay(registry, self.relay.clone());
    }
}
