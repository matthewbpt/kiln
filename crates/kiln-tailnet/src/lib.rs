//! The server's own device on the user's tailnet (Kiln-only, TSN1): Tailscale built into Kiln, so
//! the server answers at `https://<hostname>.<tailnet>.ts.net` with a real certificate on machines
//! without Tailscale installed.
//!
//! [`Launcher`] starts a [`Node`]; the node reports its [`Status`] (a sign-in link while it needs
//! one), listens with TLS on its tailnet addresses, and names the tailnet's devices. The real one
//! is Tailscale's tsnet (Go, built with the `tailscale` feature, see `go/`); [`fake`] stands in
//! for it in tests.

pub mod fake;
mod status;

use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;

use tokio::sync::{mpsc, watch};

pub use status::{Status, WhoIs};

/// Whether this build has Tailscale built in (the `tailscale` feature).
pub const AVAILABLE: bool = cfg!(feature = "tailscale");

/// A valid device name made of `text`: a DNS label (`Work Mac` → `work-mac`); `None` when nothing
/// is left of it.
pub fn device_name(text: &str) -> Option<String> {
    let mut name = String::new();
    for c in text.trim().chars() {
        if c.is_ascii_alphanumeric() {
            name.push(c.to_ascii_lowercase());
        } else if c.is_ascii() && !name.is_empty() && !name.ends_with('-') {
            name.push('-');
        }
    }
    name.truncate(63);
    let name = name.trim_end_matches('-');
    (!name.is_empty()).then(|| name.to_owned())
}

/// The device name when none is chosen: `kiln-<machine>` (`kiln-office-macbook`), so the
/// machines of one tailnet do not all ask for `kiln`.
pub fn default_device_name(machine: &str) -> String {
    device_name(&format!("kiln-{machine}")).unwrap_or_else(|| "kiln".to_owned())
}

/// A Tailscale auth key. Never printed: `Debug` shows only that there is one.
#[derive(Clone, PartialEq, Eq)]
pub struct AuthKey(String);

impl AuthKey {
    /// The key in `text`, trimmed; `None` when there is none.
    pub fn new(text: &str) -> Option<AuthKey> {
        let key = text.trim();
        (!key.is_empty()).then(|| AuthKey(key.to_owned()))
    }

    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for AuthKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("AuthKey(…)")
    }
}

#[derive(Clone, Debug)]
pub struct Config {
    /// Where the node keeps its login and keys. Created owner-only.
    pub dir: PathBuf,
    /// The device name on the tailnet (`kiln` → `kiln.<tailnet>.ts.net`).
    pub hostname: String,
    /// Signs in without a browser. Only needed once: the login is kept in `dir`.
    pub auth_key: Option<AuthKey>,
    /// Another coordination server (Headscale). `None`: Tailscale's.
    pub control_url: Option<String>,
}

/// A device on the tailnet.
#[async_trait::async_trait]
pub trait Node: Send + Sync {
    /// The node's state now and as it changes.
    fn status(&self) -> watch::Receiver<Status>;
    /// Listens with TLS (the node's `ts.net` name and certificate) on `port` of its tailnet
    /// addresses, once it is signed in; waits until then. Fails when the tailnet lacks MagicDNS
    /// or HTTPS certificates, saying which to turn on.
    async fn listen_tls(&self, port: u16) -> Result<TailnetListener, String>;
    /// Who the tailnet says has the address `ip`.
    fn whois(&self, ip: IpAddr) -> Option<WhoIs>;
    /// Takes the device off the tailnet: its listeners and connections close.
    async fn close(&self);
}

/// Starts nodes: the real one ([`embedded`]) or a fake.
#[async_trait::async_trait]
pub trait Launcher: Send + Sync + std::fmt::Debug {
    async fn start(&self, config: Config) -> Result<Arc<dyn Node>, String>;
    /// `false`: every start fails, as this build lacks Tailscale.
    fn available(&self) -> bool {
        true
    }
}

/// Tailscale built into this binary, or (without the `tailscale` feature) a launcher that says
/// the build lacks it.
pub fn embedded() -> Arc<dyn Launcher> {
    #[cfg(feature = "tailscale")]
    {
        Arc::new(embedded::Embedded)
    }
    #[cfg(not(feature = "tailscale"))]
    {
        Arc::new(Unavailable)
    }
}

#[cfg(not(feature = "tailscale"))]
#[derive(Debug)]
struct Unavailable;

#[cfg(not(feature = "tailscale"))]
#[async_trait::async_trait]
impl Launcher for Unavailable {
    fn available(&self) -> bool {
        false
    }

    async fn start(&self, _: Config) -> Result<Arc<dyn Node>, String> {
        Err(
            "this build of Kiln has no built-in Tailscale (built without the `tailscale` feature)"
                .to_owned(),
        )
    }
}

#[cfg(feature = "tailscale")]
mod embedded;

/// Makes `dir` (and its parents) and leaves it readable by its owner only: it holds the node key.
pub fn prepare_dir(dir: &std::path::Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(dir)?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
}

/// A connection from the tailnet: a local socket joined to it, and the caller's tailnet address.
pub type Incoming = (std::os::unix::net::UnixStream, SocketAddr);

/// Connections arriving on a node's tailnet address, for `axum::serve`. Its `Addr` is the
/// caller's tailnet address, never this machine's.
pub struct TailnetListener {
    incoming: mpsc::Receiver<Incoming>,
    local: SocketAddr,
    on_drop: Option<Box<dyn FnOnce() + Send>>,
}

impl TailnetListener {
    /// A listener at `local` fed through the returned sender; `on_drop` runs when it is dropped
    /// (the node stops accepting for it).
    pub fn new(
        local: SocketAddr,
        on_drop: impl FnOnce() + Send + 'static,
    ) -> (mpsc::Sender<Incoming>, TailnetListener) {
        let (sender, incoming) = mpsc::channel(16);
        (
            sender,
            TailnetListener {
                incoming,
                local,
                on_drop: Some(Box::new(on_drop)),
            },
        )
    }
}

impl Drop for TailnetListener {
    fn drop(&mut self) {
        if let Some(on_drop) = self.on_drop.take() {
            on_drop();
        }
    }
}

impl axum::serve::Listener for TailnetListener {
    type Io = tokio::net::UnixStream;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, SocketAddr) {
        loop {
            // A closed node sends nothing more; the server stops this listener itself.
            let Some((stream, addr)) = self.incoming.recv().await else {
                return std::future::pending().await;
            };
            let converted = stream
                .set_nonblocking(true)
                .and_then(|()| tokio::net::UnixStream::from_std(stream));
            match converted {
                Ok(stream) => return (stream, addr),
                Err(error) => tracing::warn!(%error, "tailnet connection dropped"),
            }
        }
    }

    fn local_addr(&self) -> std::io::Result<SocketAddr> {
        Ok(self.local)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_device_name_is_a_dns_label() {
        assert_eq!(device_name("Work Mac").as_deref(), Some("work-mac"));
        assert_eq!(
            device_name("  kiln_mbp.local ").as_deref(),
            Some("kiln-mbp-local")
        );
        assert_eq!(device_name("--a  --b--").as_deref(), Some("a-b"));
        assert_eq!(device_name("Café").as_deref(), Some("caf"));
        assert_eq!(device_name(&"x".repeat(80)).unwrap().len(), 63);
        assert_eq!(device_name(" ✓ "), None);
    }

    #[test]
    fn the_default_device_name_carries_the_machine_name() {
        assert_eq!(default_device_name("office-macbook"), "kiln-office-macbook");
        assert_eq!(
            default_device_name("Ada's MacBook Pro"),
            "kiln-ada-s-macbook-pro"
        );
        assert_eq!(default_device_name(""), "kiln");
        assert!(default_device_name(&"m".repeat(80)).len() <= 63);
    }

    #[test]
    fn an_auth_key_never_shows_in_debug_output() {
        let key = AuthKey::new("  tskey-auth-secret\n").unwrap();
        assert_eq!(key.expose(), "tskey-auth-secret");
        assert!(!format!("{key:?}").contains("secret"));
        assert!(!format!("{:?}", Some(key)).contains("tskey"));
        assert_eq!(AuthKey::new(" \n"), None);
    }

    #[test]
    fn the_state_dir_is_owner_only_even_when_it_already_existed() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("a/tailscale");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        prepare_dir(&dir).unwrap();
        let mode = std::fs::metadata(&dir).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
    }
}
