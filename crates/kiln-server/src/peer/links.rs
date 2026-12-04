//! Links from this environment to others (`PeerLinks.ts`).
//!
//! Linking signs this environment in to the peer's `/mcp` as an outside agent with a pairing code
//! from the peer: the same OAuth flow an outside agent uses, without a browser. The session
//! token is kept in a secrets file; the sqlite row keeps the rest.

use std::net::IpAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::Utc;
use kiln_protocol::http::WELL_KNOWN_ENVIRONMENT_PATH;
use kiln_protocol::peer::{
    MCP_PEER_LINK_SOFTWARE_ID, McpClientAccess, PeerLink, PeerLinkCreateInput, PeerLinkError,
    PeerLinkFailure, PeerLinkName, PeerLinkRemoveResult, PeerLinkStatus, PeerLinkSummary,
};
use kiln_protocol::server_config::ExecutionEnvironmentDescriptor;
use kiln_protocol::time::Timestamp;
use rand::RngCore;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use url::Url;

use super::store::{LinkStore, StoredLink};

/// A peer cannot make a link live longer than the 30 days it issues.
const MAX_LINK_LIFETIME_SECS: u64 = 30 * 24 * 60 * 60;
/// Sign-in steps against a peer that stops answering.
const SIGN_IN_TIMEOUT: Duration = Duration::from_secs(30);

/// What a link's session is called in the peer's Connections, before this environment's label.
pub const LINK_CLIENT_NAME_PREFIX: &str = "T3 Code · ";

/// The redirect registered for a link. Nothing listens there: the code comes back in the reply.
const LINK_REDIRECT_URI: &str = "http://127.0.0.1/t3code-peer-link";
/// How long a listing waits on a link's addresses; a real call still gives a waking peer
/// [`probe_timeout`].
const LIST_PROBE_TIMEOUT: Duration = Duration::from_secs(3);

pub const LINKED_ENVIRONMENTS_OFF: &str =
    "Linked environments is off on this machine. Turn it on in Settings → Labs.";

/// How long a peer's descriptor or MCP handshake may take before a route counts as unreachable.
/// A tailnet or relayed route to a machine that is waking up takes longer.
pub fn probe_timeout(origin: &str) -> Duration {
    match Url::parse(origin)
        .ok()
        .and_then(|u| u.host_str().map(str::to_owned))
    {
        Some(host) if is_local_loopback_host(&host) => Duration::from_secs(3),
        _ => Duration::from_secs(10),
    }
}

pub fn is_local_loopback_host(host: &str) -> bool {
    let host = host.trim_matches(['[', ']']);
    host == "localhost"
        || host
            .parse::<IpAddr>()
            .map(|ip| ip.is_loopback())
            .unwrap_or(false)
}

/// A Tailscale address (CGNAT range, ULA prefix) or MagicDNS name.
pub fn is_tailnet_host(host: &str) -> bool {
    let host = host.trim_matches(['[', ']']);
    if host.ends_with(".ts.net") {
        return true;
    }
    match host.parse::<IpAddr>() {
        Ok(IpAddr::V4(ip)) => {
            let [a, b, ..] = ip.octets();
            a == 100 && (64..=127).contains(&b)
        }
        Ok(IpAddr::V6(ip)) => ip.segments()[..3] == [0xfd7a, 0x115c, 0xa1e0],
        Err(_) => false,
    }
}

/// The base URL a peer is reached at, normalised to its origin. The pairing code and then the
/// link's token travel to it, so plain http is accepted only where the network already encrypts:
/// this machine, or a Tailscale address.
pub fn peer_origin(url: &str) -> Result<String, PeerLinkError> {
    let unreachable = |message: String| PeerLinkError::new(PeerLinkFailure::Unreachable, message);
    let Some(parsed) = Url::parse(url)
        .ok()
        .filter(|u| matches!(u.scheme(), "http" | "https"))
    else {
        // Never the address as given: it may hold a username, password or query.
        return Err(unreachable(
            "That address is not an http or https address.".into(),
        ));
    };
    let host = parsed.host_str().unwrap_or_default();
    let origin = parsed.origin().ascii_serialization();
    if parsed.scheme() == "http" && !is_local_loopback_host(host) && !is_tailnet_host(host) {
        return Err(unreachable(format!(
            "{origin} is plain http, which would send the link's credentials unencrypted. Use its https address, or its Tailscale address."
        )));
    }
    Ok(origin)
}

/// A usable link: where to reach the peer and the token to send there.
#[derive(Debug, Clone)]
pub struct ResolvedPeerLink {
    pub link: PeerLink,
    /// The first address that answered as this peer.
    pub url: String,
    pub token: String,
    /// The peer serves its threads to a link (`capabilities.linkThreadStream`).
    pub serves_threads: bool,
    /// The peer mints a client's pairing for a full-access link (`capabilities.linkClientPairing`).
    pub client_pairing: bool,
    /// And a link pairing code (`capabilities.linkPairingForLink`).
    pub pairing_for_link: bool,
    /// Kiln-only: runs a delegated task in a worktree of its own
    /// (`capabilities.kilnRemoteWorktreeTasks`, LINK2).
    pub remote_worktree_tasks: bool,
}

/// Whether a peer holds a linked agent to its limits and keeps its work within its link.
fn link_limits_hold(peer: &ExecutionEnvironmentDescriptor) -> bool {
    let flag = |name: &str| peer.capabilities.other.get(name) == Some(&Value::Bool(true));
    flag("mcpModeLimitHeader") && flag("linkFence")
}

pub struct PeerLinks {
    store: LinkStore,
    http: reqwest::Client,
    enabled: Arc<AtomicBool>,
    own_environment_id: String,
    own_label: String,
}

impl PeerLinks {
    pub fn new(
        store: LinkStore,
        enabled: Arc<AtomicBool>,
        own_environment_id: String,
        own_label: String,
    ) -> PeerLinks {
        let http = reqwest::Client::builder()
            // Credentials must never follow a redirect to another origin, or to plain http.
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(10))
            .build()
            .expect("an HTTP client builds");
        PeerLinks {
            store,
            http,
            enabled,
            own_environment_id,
            own_label,
        }
    }

    /// Links of the environment in `home`, for the command line: no server needs to run.
    pub fn open_in_home(home: &std::path::Path) -> Result<PeerLinks, PeerLinkError> {
        let environment_id =
            crate::environment::load_or_create_environment_id(home).map_err(|e| {
                PeerLinkError::new(
                    PeerLinkFailure::Storage,
                    format!("Could not read the environment id: {e}"),
                )
            })?;
        Ok(PeerLinks::new(
            LinkStore::open(home)?,
            Arc::new(AtomicBool::new(true)),
            environment_id,
            crate::environment::default_label(),
        ))
    }

    /// The stored link, without asking the peer.
    pub(crate) fn stored(&self, environment_id: &str) -> Result<Option<StoredLink>, PeerLinkError> {
        self.store.get(environment_id)
    }

    pub(crate) fn http(&self) -> &reqwest::Client {
        &self.http
    }

    /// Whether Linked environments is on here.
    pub fn enabled(&self) -> bool {
        self.enabled.load(Ordering::SeqCst)
    }

    /// The environment answering at `origin`, or why nothing there answers as T3 Code.
    pub async fn probe(
        &self,
        origin: &str,
    ) -> Result<ExecutionEnvironmentDescriptor, PeerLinkError> {
        let timeout = probe_timeout(origin);
        let attempt = || async {
            self.http
                .get(format!("{origin}{WELL_KNOWN_ENVIRONMENT_PATH}"))
                .timeout(timeout)
                .send()
                .await
        };
        // A brief network drop must not list a live peer as down.
        let response = match attempt().await {
            Ok(response) => Ok(response),
            Err(_) => {
                tokio::time::sleep(Duration::from_secs(1)).await;
                attempt().await
            }
        };
        let not_t3 = || {
            PeerLinkError::new(
                PeerLinkFailure::NotAT3Environment,
                format!(
                    "{origin} answered, but not as a T3 Code environment this version understands."
                ),
            )
        };
        match response {
            Err(error) if error.is_timeout() => Err(PeerLinkError::new(
                PeerLinkFailure::Unreachable,
                format!(
                    "{origin} did not answer within {} seconds.",
                    timeout.as_secs()
                ),
            )),
            Err(_) => Err(PeerLinkError::new(
                PeerLinkFailure::Unreachable,
                format!("{origin} did not answer."),
            )),
            Ok(response) if !response.status().is_success() => Err(not_t3()),
            // No cause: a decode error can carry the response body to the client.
            Ok(response) => response.json().await.map_err(|_| not_t3()),
        }
    }

    /// Whether `url` answers as `environment_id`, counting any failure as no.
    async fn answers_as(
        &self,
        url: &str,
        environment_id: &str,
    ) -> Option<ExecutionEnvironmentDescriptor> {
        self.probe(url)
            .await
            .ok()
            .filter(|peer| peer.environment_id == environment_id)
    }

    /// Signs in to the peer's `/mcp` with a pairing code: register, decide, exchange.
    async fn sign_in(
        &self,
        origin: &str,
        input: &PeerLinkCreateInput,
        client_name: &str,
    ) -> Result<(String, u64), PeerLinkError> {
        let transport = |_: reqwest::Error| {
            PeerLinkError::new(
                PeerLinkFailure::Unreachable,
                format!("{origin} stopped answering while linking."),
            )
        };
        let incompatible = || {
            PeerLinkError::new(
                PeerLinkFailure::Incompatible,
                format!(
                    "{origin} answered the sign-in in a shape this version does not understand. Update both environments."
                ),
            )
        };
        let rejected =
            |message: String| PeerLinkError::new(PeerLinkFailure::PairingRejected, message);

        let registered = self
            .http
            .post(format!("{origin}/oauth/mcp/register"))
            .timeout(SIGN_IN_TIMEOUT)
            .json(&json!({
                "client_name": client_name,
                "redirect_uris": [LINK_REDIRECT_URI],
                "software_id": MCP_PEER_LINK_SOFTWARE_ID,
            }))
            .send()
            .await
            .map_err(transport)?;
        let status = registered.status();
        let body: Value = registered.json().await.map_err(|_| incompatible())?;
        if status == reqwest::StatusCode::BAD_REQUEST
            && let Some(description) = body["error_description"].as_str()
        {
            return Err(rejected(format!(
                "The peer refused to register this environment: {description}"
            )));
        }
        let client_id = body["client_id"]
            .as_str()
            .filter(|_| status.is_success())
            .ok_or_else(incompatible)?
            .to_owned();

        let mut verifier_bytes = [0u8; 32];
        rand::rng().fill_bytes(&mut verifier_bytes);
        let verifier = URL_SAFE_NO_PAD.encode(verifier_bytes);
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
        let mut state_bytes = [0u8; 16];
        rand::rng().fill_bytes(&mut state_bytes);
        let state = URL_SAFE_NO_PAD.encode(state_bytes);
        let resource = format!("{origin}/mcp");

        let decided = self
            .http
            .post(format!("{origin}/oauth/mcp/decision"))
            .timeout(SIGN_IN_TIMEOUT)
            .json(&json!({
                "authorization": {
                    "response_type": "code", "client_id": client_id,
                    "redirect_uri": LINK_REDIRECT_URI, "code_challenge": challenge,
                    "code_challenge_method": "S256", "state": state, "resource": resource,
                },
                "decision": {"_tag": "pairing-code", "access": input.access, "code": input.pairing_code},
            }))
            .send()
            .await
            .map_err(transport)?;
        let status = decided.status();
        let body: Value = decided.json().await.map_err(|_| incompatible())?;
        if status == reqwest::StatusCode::BAD_REQUEST && body["_tag"] == "AuthMcpApprovalError" {
            return Err(rejected(
                body["message"].as_str().unwrap_or_default().to_owned(),
            ));
        }
        let redirect = body["redirectTo"]
            .as_str()
            .and_then(|r| Url::parse(r).ok())
            .ok_or_else(|| {
                PeerLinkError::new(
                    PeerLinkFailure::Incompatible,
                    format!("{origin} answered the sign-in with an address this version cannot read. Update both environments."),
                )
            })?;
        let query = |name: &str| {
            redirect
                .query_pairs()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.into_owned())
        };
        let (Some(code), true) = (query("code"), query("state").as_deref() == Some(&state)) else {
            return Err(rejected(query("error_description").unwrap_or_else(|| {
                "The peer did not approve the link. Check the pairing code and try again.".into()
            })));
        };

        let exchanged = self
            .http
            .post(format!("{origin}/oauth/mcp/token"))
            .timeout(SIGN_IN_TIMEOUT)
            .form(&[
                ("grant_type", "authorization_code"),
                ("code", code.as_str()),
                ("redirect_uri", LINK_REDIRECT_URI),
                ("client_id", client_id.as_str()),
                ("code_verifier", verifier.as_str()),
                ("resource", resource.as_str()),
            ])
            .send()
            .await
            .map_err(transport)?;
        let status = exchanged.status();
        let body: Value = exchanged.json().await.map_err(|_| incompatible())?;
        if status == reqwest::StatusCode::BAD_REQUEST
            && let Some(description) = body["error_description"].as_str()
        {
            return Err(rejected(format!(
                "The peer refused the sign-in: {description}"
            )));
        }
        match (body["access_token"].as_str(), body["expires_in"].as_u64()) {
            (Some(token), Some(expires_in)) if status.is_success() => {
                Ok((token.to_owned(), expires_in))
            }
            _ => Err(incompatible()),
        }
    }

    /// The addresses that answer as `expected`, with what the first answered. Addresses this
    /// environment would not send credentials to are skipped; when none answers, the failure
    /// says why for each.
    async fn answering_as(
        &self,
        urls: &[String],
        expected: &str,
        name: &str,
    ) -> Result<(String, ExecutionEnvironmentDescriptor, Vec<String>), PeerLinkError> {
        let mut matching = Vec::new();
        let mut failures: Vec<PeerLinkError> = Vec::new();
        for url in urls {
            let checked = async {
                let origin = peer_origin(url)?;
                let descriptor = self.probe(&origin).await?;
                if descriptor.environment_id != expected {
                    return Err(PeerLinkError {
                        answered_as: Some(descriptor.label.clone()),
                        ..PeerLinkError::new(
                            PeerLinkFailure::Unreachable,
                            format!(
                                "{origin} answered as another environment, {}.",
                                descriptor.label
                            ),
                        )
                    });
                }
                Ok((origin, descriptor))
            }
            .await;
            match checked {
                Ok(found) => matching.push(found),
                Err(error) => failures.push(error),
            }
        }
        let Some((primary, peer)) = matching.first().cloned() else {
            let answered_as = failures.iter().find_map(|f| f.answered_as.clone());
            return Err(PeerLinkError {
                answered_as,
                ..PeerLinkError::new(
                    PeerLinkFailure::Unreachable,
                    format!(
                        "This environment could not reach {name}: {}",
                        failures
                            .iter()
                            .map(|f| f.message.as_str())
                            .collect::<Vec<_>>()
                            .join(" ")
                    ),
                )
            });
        };
        let mut origins: Vec<String> = Vec::new();
        for (origin, _) in &matching {
            if !origins.contains(origin) {
                origins.push(origin.clone());
            }
        }
        Ok((primary, peer, origins))
    }

    /// The peer at `urls[0]`, with every address checked for credentials first.
    async fn answering_at(
        &self,
        urls: &[String],
    ) -> Result<(String, ExecutionEnvironmentDescriptor, Vec<String>), PeerLinkError> {
        let origins = urls
            .iter()
            .map(|u| peer_origin(u))
            .collect::<Result<Vec<_>, _>>()?;
        let primary = origins[0].clone();
        let peer = self.probe(&primary).await?;
        // The token later goes to every kept address, so each must answer as this peer now.
        let mut kept = vec![primary.clone()];
        for origin in origins.iter().skip(1) {
            if !kept.contains(origin)
                && self
                    .answers_as(origin, &peer.environment_id)
                    .await
                    .is_some()
            {
                kept.push(origin.clone());
            }
        }
        Ok((primary, peer, kept))
    }

    fn stored_unexpired(&self, environment_id: &str) -> Result<Option<StoredLink>, PeerLinkError> {
        Ok(self.store.get(environment_id)?.filter(|stored| {
            // A token from before fencing is treated as expired.
            stored.fenced && stored.link.expires_at.as_datetime() > Utc::now()
        }))
    }

    /// Links to the peer at `input.url`. With `keep_linked`, a peer whose link has not expired
    /// is left as it is and its pairing code unused.
    pub async fn link_with(
        &self,
        input: &PeerLinkCreateInput,
        keep_linked: bool,
    ) -> Result<(PeerLink, bool), PeerLinkError> {
        if !self.enabled() {
            return Err(PeerLinkError::new(
                PeerLinkFailure::Disabled,
                LINKED_ENVIRONMENTS_OFF,
            ));
        }
        let mut urls = vec![input.url.clone()];
        urls.extend(input.alternate_urls.clone().unwrap_or_default());
        // The user picked a machine: link through the addresses that answer as it, so one that
        // now answers as another never receives the pairing code.
        let (primary, peer, origins) = match &input.expected_environment_id {
            None => self.answering_at(&urls).await?,
            Some(expected) => {
                let name = input.expected_label.as_deref().unwrap_or(expected);
                self.answering_as(&urls, expected, name).await?
            }
        };
        let current = self.stored_unexpired(&peer.environment_id)?;
        if keep_linked && let Some(current) = &current {
            return Ok((current.link.clone(), true));
        }
        // Anything can answer as a linked machine, so an address alone renews its link only
        // where the link already reaches it, and never moves it.
        if input.expected_environment_id.is_none()
            && let Some(current) = &current
            && !current.link.urls.contains(&primary)
        {
            return Err(PeerLinkError::new(
                PeerLinkFailure::PairingRejected,
                format!(
                    "{primary} answers as {label}, which is already linked at another address. If {label} moved, forget that link first.",
                    label = current.link.label
                ),
            ));
        }
        if peer.environment_id == self.own_environment_id {
            return Err(PeerLinkError::new(
                PeerLinkFailure::SelfLink,
                "That address is this environment.",
            ));
        }
        if !link_limits_hold(&peer) {
            return Err(PeerLinkError::new(
                PeerLinkFailure::Incompatible,
                format!(
                    "{} runs a T3 Code version that cannot keep a linked agent's limits. Update it, then link again.",
                    peer.label
                ),
            ));
        }
        let (token, expires_in) = self
            .sign_in(
                &primary,
                input,
                &format!("{LINK_CLIENT_NAME_PREFIX}{}", self.own_label),
            )
            .await?;
        let now = Utc::now();
        let link = PeerLink {
            environment_id: peer.environment_id.clone(),
            label: peer.label.clone(),
            urls: origins,
            access: input.access,
            linked_at: Timestamp::from(now),
            expires_at: Timestamp::from(
                now + chrono::Duration::seconds(expires_in.min(MAX_LINK_LIFETIME_SECS) as i64),
            ),
            last_reached_at: Some(Timestamp::from(now)),
            last_error: None,
        };
        // The token goes under a name of its own before the row points at it, so the row and
        // its token are replaced together.
        let mut random = [0u8; 16];
        rand::rng().fill_bytes(&mut random);
        let secret_name = format!("peer-link-{}", hex::encode(random));
        self.store.secret_set(&secret_name, &token)?;
        match self.store.upsert(&link, &secret_name) {
            Ok(previous) => {
                // Linking again replaces the old token.
                if let Some(previous) = previous {
                    self.store.secret_remove(&previous);
                }
            }
            Err(error) => {
                // A token no row names could never be removed.
                self.store.secret_remove(&secret_name);
                return Err(error);
            }
        }
        Ok((link, false))
    }

    pub async fn link(&self, input: &PeerLinkCreateInput) -> Result<PeerLink, PeerLinkError> {
        Ok(self.link_with(input, false).await?.0)
    }

    async fn status_of(&self, link: PeerLink) -> PeerLinkSummary {
        let now = Utc::now();
        let status = if link.expires_at.as_datetime() <= now {
            PeerLinkStatus::Expired
        } else if link.urls.is_empty() {
            PeerLinkStatus::Unreachable
        } else {
            let id = link.environment_id.as_str();
            let probes = link
                .urls
                .iter()
                .map(|url| Box::pin(async move { self.answers_as(url, id).await }));
            match tokio::time::timeout(LIST_PROBE_TIMEOUT, first_some(probes)).await {
                Ok(Some(peer)) => {
                    // A peer's label follows its machine name.
                    if peer.label != link.label {
                        self.store.set_label(&link.environment_id, &peer.label);
                        return PeerLinkSummary {
                            link: PeerLink {
                                label: peer.label,
                                ..link
                            },
                            status: PeerLinkStatus::Reachable,
                        };
                    }
                    PeerLinkStatus::Reachable
                }
                _ => PeerLinkStatus::Unreachable,
            }
        };
        PeerLinkSummary { link, status }
    }

    /// Every link with whether it answers now.
    pub async fn list(&self) -> Result<Vec<PeerLinkSummary>, PeerLinkError> {
        let links = self.store.list()?;
        let summaries = links.into_iter().map(|stored| {
            let link = if stored.fenced {
                stored.link
            } else {
                // Its token predates link fencing: only a new pairing code brings it back.
                PeerLink {
                    expires_at: stored.link.linked_at,
                    ..stored.link
                }
            };
            self.status_of(link)
        });
        Ok(futures::future::join_all(summaries).await)
    }

    /// The unexpired links' names, from what is stored, without asking any peer.
    pub fn names(&self) -> Result<Vec<PeerLinkName>, PeerLinkError> {
        Ok(self
            .store
            .list()?
            .into_iter()
            .filter(|s| s.fenced && s.link.expires_at.as_datetime() > Utc::now())
            .map(|s| PeerLinkName {
                environment_id: s.link.environment_id,
                label: s.link.label,
            })
            .collect())
    }

    /// The stored link, without asking the peer whether it answers.
    pub fn get(&self, environment_id: &str) -> Result<Option<PeerLink>, PeerLinkError> {
        Ok(self.store.get(environment_id)?.map(|s| {
            if s.fenced {
                s.link
            } else {
                PeerLink {
                    expires_at: s.link.linked_at,
                    ..s.link
                }
            }
        }))
    }

    /// Forgets the link here, then asks the peer to end the link's session.
    pub async fn unlink(
        &self,
        environment_id: &str,
    ) -> Result<PeerLinkRemoveResult, PeerLinkError> {
        let Some((secret_name, urls)) = self.store.delete(environment_id)? else {
            return Ok(PeerLinkRemoveResult {
                removed: false,
                ended_there: Some(false),
            });
        };
        // Unreadable only skips the revocation; the secret is still removed.
        let token = self.store.secret_get(&secret_name).unwrap_or(None);
        self.store.secret_remove(&secret_name);
        let ended_there = match token {
            Some(token) => self.revoke_at_peer(environment_id, &urls, &token).await,
            None => false,
        };
        Ok(PeerLinkRemoveResult {
            removed: true,
            ended_there: Some(ended_there),
        })
    }

    /// Best effort: a peer that is gone or too old to revoke lets its session expire instead.
    async fn revoke_at_peer(&self, environment_id: &str, urls: &[String], token: &str) -> bool {
        let attempts = urls.iter().map(|url| {
            Box::pin(async move {
                // An address can change hands after linking; only the linked peer may see the token.
                self.answers_as(url, environment_id).await?;
                let response = self
                    .http
                    .post(format!("{url}/oauth/mcp/revoke"))
                    .form(&[("token", token)])
                    .timeout(probe_timeout(url))
                    .send()
                    .await
                    .ok()?;
                response.status().is_success().then_some(())
            })
        });
        first_some(attempts).await.is_some()
    }

    /// An address that answers as the linked peer, with its token, ready to call.
    pub async fn resolve(&self, environment_id: &str) -> Result<ResolvedPeerLink, PeerLinkError> {
        let not_linked = || {
            PeerLinkError::new(
                PeerLinkFailure::UnknownLink,
                format!(
                    "This environment is not linked to {environment_id}. t3_environment_links lists the linked ones."
                ),
            )
        };
        let stored = self.store.get(environment_id)?.ok_or_else(not_linked)?;
        let link = stored.link.clone();
        if !stored.fenced || link.expires_at.as_datetime() <= Utc::now() {
            return Err(PeerLinkError::new(
                PeerLinkFailure::Expired,
                format!(
                    "The link to {label} expired. Link it again with a new pairing code from {label}.",
                    label = link.label
                ),
            ));
        }
        let Some(token) = self.store.secret_get(&stored.secret_name)? else {
            if self.store.get(environment_id)?.is_none() {
                return Err(not_linked());
            }
            return Err(PeerLinkError::new(
                PeerLinkFailure::UnknownLink,
                format!(
                    "The link to {} lost its credential. Link it again.",
                    link.label
                ),
            ));
        };
        // The token goes only to an address that still answers as this peer. The addresses
        // race, so a silent one never delays one that answers.
        let attempts = link.urls.iter().map(|url| {
            Box::pin(async move {
                let peer = self.answers_as(url, environment_id).await?;
                Some((url.clone(), peer))
            })
        });
        let Some((url, peer)) = first_some(attempts).await else {
            return Err(PeerLinkError::new(
                PeerLinkFailure::Unreachable,
                format!("{} did not answer at {}.", link.label, link.urls.join(", ")),
            ));
        };
        // A link made before the peer had to fence linked work, or a peer moved back to such a
        // version, would carry work past those limits.
        if !link_limits_hold(&peer) {
            return Err(PeerLinkError::new(
                PeerLinkFailure::Incompatible,
                format!(
                    "{} runs a T3 Code version that cannot keep a linked agent's limits. Update it, then link again.",
                    link.label
                ),
            ));
        }
        if peer.label != link.label {
            self.store.set_label(environment_id, &peer.label);
        }
        let flag = |name: &str| peer.capabilities.other.get(name) == Some(&Value::Bool(true));
        let (serves_threads, client_pairing, pairing_for_link) = (
            flag("linkThreadStream"),
            flag("linkClientPairing"),
            flag("linkPairingForLink"),
        );
        Ok(ResolvedPeerLink {
            link: PeerLink {
                label: peer.label,
                ..link
            },
            url,
            token,
            serves_threads,
            client_pairing,
            pairing_for_link,
            remote_worktree_tasks: flag(kiln_mcp::forward::KILN_REMOTE_WORKTREE_TASKS),
        })
    }

    /// Records the outcome of a call.
    pub fn record_outcome(&self, environment_id: &str, error: Option<&str>) {
        self.store.record_outcome(environment_id, error);
    }

    /// Records a later end the peer gives the link's session.
    pub fn record_expiry(&self, environment_id: &str, expires_at: chrono::DateTime<Utc>) {
        self.store.record_expiry(environment_id, expires_at);
    }

    /// Access of a stored link, for forwarding checks.
    pub fn access_of(&self, environment_id: &str) -> Option<McpClientAccess> {
        self.store
            .get(environment_id)
            .ok()
            .flatten()
            .map(|s| s.link.access)
    }
}

/// The first future to produce `Some`, or `None` when all of them end without one. A race over
/// no addresses never settles, so an empty set is `None` at once.
async fn first_some<T, F>(futures: impl IntoIterator<Item = F>) -> Option<T>
where
    F: std::future::Future<Output = Option<T>> + Unpin,
{
    let mut pending: Vec<F> = futures.into_iter().collect();
    while !pending.is_empty() {
        let (found, _, rest) = futures::future::select_all(pending).await;
        if found.is_some() {
            return found;
        }
        pending = rest;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_http_is_for_this_machine_and_tailnets_only() {
        assert_eq!(
            peer_origin("http://127.0.0.1:3774/x?y=1").unwrap(),
            "http://127.0.0.1:3774"
        );
        assert_eq!(
            peer_origin("http://localhost:1").unwrap(),
            "http://localhost:1"
        );
        assert_eq!(
            peer_origin("http://100.101.102.103:3774").unwrap(),
            "http://100.101.102.103:3774"
        );
        assert_eq!(
            peer_origin("http://box.tail1234.ts.net").unwrap(),
            "http://box.tail1234.ts.net"
        );
        assert_eq!(
            peer_origin("https://example.com/path").unwrap(),
            "https://example.com"
        );
        let plain = peer_origin("http://192.168.1.5:3774").unwrap_err();
        assert_eq!(plain.reason, PeerLinkFailure::Unreachable);
        assert!(
            plain
                .message
                .starts_with("http://192.168.1.5:3774 is plain http")
        );
        let junk = peer_origin("ftp://user:pw@host").unwrap_err();
        // Never the address as given.
        assert_eq!(
            junk.message,
            "That address is not an http or https address."
        );
    }

    #[test]
    fn a_peer_must_advertise_the_limits_it_enforces() {
        let mut peer = crate::environment::descriptor("e", "L", "1");
        peer.capabilities.other.clear();
        assert!(!link_limits_hold(&peer));
        peer.capabilities
            .other
            .insert("mcpModeLimitHeader".into(), Value::Bool(true));
        assert!(!link_limits_hold(&peer));
        peer.capabilities
            .other
            .insert("linkFence".into(), Value::Bool(true));
        assert!(link_limits_hold(&peer));
    }

    #[tokio::test]
    async fn the_first_answer_wins_and_none_means_none() {
        let slow = Box::pin(async {
            tokio::time::sleep(Duration::from_millis(200)).await;
            Some("slow")
        });
        let fast = Box::pin(async { Some("fast") });
        let nothing = Box::pin(async { None });
        let futures: Vec<
            std::pin::Pin<Box<dyn std::future::Future<Output = Option<&str>> + Send>>,
        > = vec![slow, nothing, fast];
        assert_eq!(first_some(futures).await, Some("fast"));
        let none: Vec<std::pin::Pin<Box<dyn std::future::Future<Output = Option<u8>> + Send>>> =
            vec![];
        assert_eq!(first_some(none).await, None);
    }
}
