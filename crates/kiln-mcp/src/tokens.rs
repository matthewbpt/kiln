//! Per-thread bearer tokens for injected agents (`McpSessionRegistry.ts`).
//!
//! The server mints one token per provider session with [`McpTokens::issue`] and hands it to the
//! agent CLI as `Authorization: Bearer <token>`. Only the sha256 of a token is kept, in memory.
//! A token stops working after 24 hours without a request; a live provider turn revives it with
//! [`McpTokens::touch_thread`]. Revoking removes it for good.

use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use kiln_protocol::ids::{EnvironmentId, ThreadId};
use kiln_protocol::orchestration::LinkOrigin;
use rand::RngCore;
use sha2::{Digest, Sha256};

use crate::caller::{CallerContext, Capability, Modes, ThreadCaller};
use crate::clock::{Clock, SystemClock};

/// A token idle longer than this stops authenticating.
pub const LIVENESS_WINDOW_MS: u64 = 24 * 60 * 60 * 1000;

/// What a freshly minted token may do.
#[derive(Clone, Debug)]
pub struct TokenGrant {
    pub environment_id: EnvironmentId,
    pub thread: ThreadCaller,
    /// The broadest modes this agent may act at (its thread's modes when the token is minted).
    pub limits: Modes,
    pub capabilities: BTreeSet<Capability>,
    /// The link that started the thread, when one did: the agent is fenced by it too.
    pub link_origin: Option<LinkOrigin>,
    /// Whether the token stops working after [`LIVENESS_WINDOW_MS`] without a request.
    pub expires_when_idle: bool,
}

impl TokenGrant {
    /// A grant with the default capabilities.
    pub fn new(
        environment_id: impl Into<EnvironmentId>,
        thread: ThreadCaller,
        limits: Modes,
    ) -> Self {
        TokenGrant {
            environment_id: environment_id.into(),
            thread,
            limits,
            capabilities: Capability::defaults(),
            link_origin: None,
            expires_when_idle: true,
        }
    }

    /// The thread was started by a peer link; its agent stays within that link's fence.
    pub fn with_link_origin(mut self, origin: LinkOrigin) -> Self {
        self.link_origin = Some(origin);
        self
    }

    pub fn with_capability(mut self, capability: Capability) -> Self {
        self.capabilities.insert(capability);
        self
    }

    pub fn without_capability(mut self, capability: Capability) -> Self {
        self.capabilities.remove(&capability);
        self
    }

    /// The token works until it is revoked, however long its agent makes no request.
    pub fn until_revoked(mut self) -> Self {
        self.expires_when_idle = false;
        self
    }
}

#[derive(Clone, Debug)]
pub struct IssuedToken {
    /// The bearer secret. Shown once; only its hash is stored.
    pub token: String,
    /// `Bearer <token>`: the `Authorization` header value for the agent's MCP config.
    pub authorization_header: String,
    pub provider_session_id: String,
}

struct Record {
    context: CallerContext,
    last_wall_ms: u64,
    last_monotonic_ms: u64,
    expires_when_idle: bool,
    expired: bool,
}

struct Store {
    records: HashMap<[u8; 32], Record>,
}

/// The token registry. Clones share state.
#[derive(Clone)]
pub struct McpTokens {
    store: Arc<Mutex<Store>>,
    clock: Arc<dyn Clock>,
}

fn hash(token: &str) -> [u8; 32] {
    Sha256::digest(token.as_bytes()).into()
}

impl McpTokens {
    pub fn new() -> Self {
        Self::with_clock(Arc::new(SystemClock::new()))
    }

    pub fn with_clock(clock: Arc<dyn Clock>) -> Self {
        McpTokens {
            store: Arc::new(Mutex::new(Store {
                records: HashMap::new(),
            })),
            clock,
        }
    }

    /// Mints a token for one provider session.
    pub fn issue(&self, grant: TokenGrant) -> IssuedToken {
        let mut secret = [0u8; 32];
        rand::rng().fill_bytes(&mut secret);
        let token = URL_SAFE_NO_PAD.encode(secret);
        let provider_session_id = grant.thread.provider_session_id.clone();
        let context = CallerContext {
            environment_id: grant.environment_id,
            thread: Some(grant.thread),
            client: None,
            link_origin: grant.link_origin,
            links_enabled: false,
            limits: grant.limits,
            capabilities: grant.capabilities,
            request_namespace: provider_session_id.clone(),
        };
        let record = Record {
            context,
            last_wall_ms: self.clock.now_ms(),
            last_monotonic_ms: self.clock.monotonic_ms(),
            expires_when_idle: grant.expires_when_idle,
            expired: false,
        };
        self.store
            .lock()
            .unwrap()
            .records
            .insert(hash(&token), record);
        IssuedToken {
            authorization_header: format!("Bearer {token}"),
            token,
            provider_session_id,
        }
    }

    /// The caller behind `token`, refreshing its idle clock. `None` for an unknown, revoked or
    /// idle-expired token.
    pub fn resolve(&self, token: &str) -> Option<CallerContext> {
        if token.is_empty() {
            return None;
        }
        let (wall, monotonic) = (self.clock.now_ms(), self.clock.monotonic_ms());
        let mut store = self.store.lock().unwrap();
        let record = store.records.get_mut(&hash(token))?;
        if record.expired {
            return None;
        }
        // The larger elapsed reading wins: stepping the wall clock back cannot extend a token,
        // and wall time that passes while the host sleeps still counts.
        let idle = wall
            .saturating_sub(record.last_wall_ms)
            .max(monotonic.saturating_sub(record.last_monotonic_ms));
        if record.expires_when_idle && idle > LIVENESS_WINDOW_MS {
            record.expired = true;
            return None;
        }
        record.last_wall_ms = wall;
        record.last_monotonic_ms = monotonic;
        Some(record.context.clone())
    }

    /// A provider turn is live for `thread`: refresh and revive its tokens.
    pub fn touch_thread(&self, thread: &ThreadId) {
        let (wall, monotonic) = (self.clock.now_ms(), self.clock.monotonic_ms());
        let mut store = self.store.lock().unwrap();
        for record in store.records.values_mut() {
            if record.context.thread.as_ref().map(|t| &t.thread_id) == Some(thread) {
                record.last_wall_ms = wall;
                record.last_monotonic_ms = monotonic;
                record.expired = false;
            }
        }
    }

    /// Ends one token, leaving any other its thread has.
    pub fn revoke(&self, token: &str) {
        self.store.lock().unwrap().records.remove(&hash(token));
    }

    pub fn revoke_provider_session(&self, provider_session_id: &str) {
        self.revoke_where(|c| {
            c.thread.as_ref().map(|t| t.provider_session_id.as_str()) == Some(provider_session_id)
        });
    }

    pub fn revoke_thread(&self, thread: &ThreadId) {
        self.revoke_where(|c| c.thread.as_ref().map(|t| &t.thread_id) == Some(thread));
    }

    pub fn revoke_all(&self) {
        self.store.lock().unwrap().records.clear();
    }

    fn revoke_where(&self, predicate: impl Fn(&CallerContext) -> bool) {
        self.store
            .lock()
            .unwrap()
            .records
            .retain(|_, record| !predicate(&record.context));
    }
}

impl Default for McpTokens {
    fn default() -> Self {
        Self::new()
    }
}

/// The URL an agent on this machine uses to reach `/mcp` on a server bound to `addr`
/// (`McpSessionRegistry` `endpoint`). An unspecified bind address becomes loopback.
pub fn mcp_endpoint(addr: std::net::SocketAddr) -> String {
    let ip = if addr.ip().is_unspecified() {
        match addr.ip() {
            std::net::IpAddr::V4(_) => std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
            std::net::IpAddr::V6(_) => std::net::IpAddr::V6(std::net::Ipv6Addr::LOCALHOST),
        }
    } else {
        addr.ip()
    };
    format!(
        "http://{}{}",
        std::net::SocketAddr::new(ip, addr.port()),
        crate::MCP_PATH
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use kiln_protocol::orchestration::{InteractionMode, RuntimeMode};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;

    #[derive(Default)]
    struct Manual(AtomicU64);
    impl Clock for Manual {
        fn now_ms(&self) -> u64 {
            self.0.load(Ordering::SeqCst)
        }
    }

    fn grant(thread: &str, session: &str) -> TokenGrant {
        TokenGrant::new(
            "env",
            ThreadCaller {
                thread_id: thread.into(),
                project_id: "proj".into(),
                provider_session_id: session.into(),
            },
            Modes {
                runtime_mode: RuntimeMode::Auto,
                interaction_mode: InteractionMode::Default,
            },
        )
    }

    #[test]
    fn tokens_are_random_urlsafe_and_resolve_to_their_grant() {
        let tokens = McpTokens::with_clock(Arc::new(Manual::default()));
        let a = tokens.issue(grant("t1", "s1"));
        let b = tokens.issue(grant("t1", "s2"));
        assert_ne!(a.token, b.token);
        assert_eq!(a.token.len(), 43, "32 bytes in base64url");
        assert!(!a.token.contains('.'), "registry tokens contain no dot");
        assert_eq!(a.authorization_header, format!("Bearer {}", a.token));
        let context = tokens.resolve(&a.token).unwrap();
        assert_eq!(context.environment_id.as_str(), "env");
        assert_eq!(context.thread.unwrap().thread_id.as_str(), "t1");
        assert_eq!(context.request_namespace, "s1");
        assert_eq!(context.limits.runtime_mode, RuntimeMode::Auto);
        assert_eq!(context.capabilities, Capability::defaults());
        assert!(tokens.resolve("").is_none());
        assert!(tokens.resolve("nope").is_none());
    }

    #[test]
    fn revocation_is_per_provider_session_per_thread_or_total() {
        let tokens = McpTokens::with_clock(Arc::new(Manual::default()));
        let a = tokens.issue(grant("t1", "s1"));
        let b = tokens.issue(grant("t1", "s2"));
        let c = tokens.issue(grant("t2", "s3"));
        tokens.revoke_provider_session("s1");
        assert!(tokens.resolve(&a.token).is_none());
        assert!(tokens.resolve(&b.token).is_some());
        tokens.revoke_thread(&"t1".into());
        assert!(tokens.resolve(&b.token).is_none());
        assert!(tokens.resolve(&c.token).is_some());
        tokens.revoke_all();
        assert!(tokens.resolve(&c.token).is_none());
    }

    #[test]
    fn the_larger_elapsed_reading_wins() {
        struct Skewed {
            wall: AtomicU64,
            monotonic: AtomicU64,
        }
        impl Clock for Skewed {
            fn now_ms(&self) -> u64 {
                self.wall.load(Ordering::SeqCst)
            }
            fn monotonic_ms(&self) -> u64 {
                self.monotonic.load(Ordering::SeqCst)
            }
        }
        let clock = Arc::new(Skewed {
            wall: AtomicU64::new(10_000_000_000),
            monotonic: AtomicU64::new(0),
        });
        let tokens = McpTokens::with_clock(clock.clone());
        let issued = tokens.issue(grant("t1", "s1"));
        // The wall clock is stepped back, but the monotonic clock shows 25 hours passed.
        clock.wall.store(1, Ordering::SeqCst);
        clock.monotonic.store(
            Duration::from_secs(25 * 3600).as_millis() as u64,
            Ordering::SeqCst,
        );
        assert!(tokens.resolve(&issued.token).is_none());
    }

    #[test]
    fn one_token_can_outlast_silence_and_be_revoked_alone() {
        let clock = Arc::new(Manual::default());
        let tokens = McpTokens::with_clock(clock.clone());
        let kept = tokens.issue(grant("t1", "s1").until_revoked());
        let other = tokens.issue(grant("t1", "s1"));
        clock.0.store(LIVENESS_WINDOW_MS + 1, Ordering::SeqCst);
        assert!(tokens.resolve(&other.token).is_none());
        assert!(tokens.resolve(&kept.token).is_some());
        let next = tokens.issue(grant("t1", "s1"));
        tokens.revoke(&kept.token);
        assert!(tokens.resolve(&kept.token).is_none());
        assert!(tokens.resolve(&next.token).is_some());
    }

    #[test]
    fn endpoint_uses_loopback_for_an_unspecified_bind() {
        assert_eq!(
            mcp_endpoint("0.0.0.0:3774".parse().unwrap()),
            "http://127.0.0.1:3774/mcp"
        );
        assert_eq!(
            mcp_endpoint("[::]:9".parse().unwrap()),
            "http://[::1]:9/mcp"
        );
        assert_eq!(
            mcp_endpoint("192.168.1.2:80".parse().unwrap()),
            "http://192.168.1.2:80/mcp"
        );
    }
}
