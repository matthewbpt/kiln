//! Starting the real backend: the embedded server (in-process, loopback), the credential store
//! under the T3R home, and the [`ClientBackend`] over both.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Context as _;
use t3_client::connection::WsConnector;
use t3_client::credentials::{CredentialStore, EnvironmentRecord, FileCredentialStore};
use t3_client::pairing::{ClientIdentity, PairingTarget};
use t3_client::registry::EnvironmentRegistry;
use t3_client::supervisor::BackoffPolicy;
use t3_server::auth::{PairingOptions, issue_pairing_credential};
use t3_server::{App, RunningServer, ServerOptions};
use tokio::runtime::Handle;

use crate::client::ClientBackend;

#[derive(Clone, Debug)]
pub struct LaunchOptions {
    /// State directory (`T3R_HOME`): server data and saved environments.
    pub home: PathBuf,
    /// Run the embedded server and register it as "Local".
    pub embedded: bool,
    /// Embedded server port; `0` picks a free one.
    pub port: u16,
    /// A pairing link to add on startup (scripted setups).
    pub pair: Option<String>,
}

impl LaunchOptions {
    pub fn new(home: PathBuf) -> Self {
        LaunchOptions {
            home,
            embedded: true,
            port: 0,
            pair: None,
        }
    }
}

/// The running embedded server. Dropping it leaves the server running until the process
/// exits; [`Launch::shutdown`] stops it gracefully.
pub struct Launch {
    pub backend: Arc<ClientBackend>,
    server: Option<RunningServer>,
}

impl Launch {
    pub fn local_addr(&self) -> Option<std::net::SocketAddr> {
        self.server.as_ref().map(RunningServer::local_addr)
    }

    pub async fn shutdown(self) {
        if let Some(server) = self.server {
            server.shutdown().await;
        }
    }
}

/// Saved environments live under `<home>/environments`, except the embedded server's own: it
/// is re-paired on every launch (its port changes), so a stale record would only mislead.
struct SkipEnvironment {
    inner: FileCredentialStore,
    skipped: Option<String>,
}

impl SkipEnvironment {
    fn skips(&self, id: &str) -> bool {
        self.skipped.as_deref() == Some(id)
    }
}

impl CredentialStore for SkipEnvironment {
    fn list(&self) -> std::io::Result<Vec<EnvironmentRecord>> {
        let mut records = self.inner.list()?;
        records.retain(|r| !self.skips(&r.environment_id));
        Ok(records)
    }

    fn get(&self, id: &str) -> std::io::Result<Option<EnvironmentRecord>> {
        if self.skips(id) {
            return Ok(None);
        }
        self.inner.get(id)
    }

    fn put(&self, record: &EnvironmentRecord) -> std::io::Result<()> {
        if self.skips(&record.environment_id) {
            return Ok(());
        }
        self.inner.put(record)
    }

    fn remove(&self, id: &str) -> std::io::Result<()> {
        self.inner.remove(id)
    }
}

/// Opens the home, starts the embedded server if asked, connects to every saved environment
/// and pairs the local client with the embedded server. Needs a tokio runtime (`handle`).
pub async fn launch(handle: Handle, options: LaunchOptions) -> anyhow::Result<Launch> {
    std::fs::create_dir_all(&options.home)
        .with_context(|| format!("creating {}", options.home.display()))?;

    let mut local_id = None;
    let mut server = None;
    if options.embedded {
        match start_embedded(&options.home, options.port).await {
            Ok((id, running)) => {
                local_id = Some(id);
                server = Some(running);
            }
            // The app is still useful for remote environments.
            Err(error) => tracing::error!("embedded server failed to start: {error:#}"),
        }
    }

    let registry = Arc::new(EnvironmentRegistry::new(
        Arc::new(SkipEnvironment {
            inner: FileCredentialStore::new(options.home.join("environments")),
            skipped: local_id.clone(),
        }),
        Arc::new(WsConnector::default()),
        BackoffPolicy::default(),
    ));
    registry.load()?;
    let backend = Arc::new(ClientBackend::new(handle, registry.clone(), local_id));
    let launch = Launch { backend, server };

    if let Some(addr) = launch.local_addr() {
        if let Err(error) = pair_local(&options.home, addr, &registry).await {
            tracing::error!("pairing with the embedded server failed: {error:#}");
        }
    }
    if let Some(link) = &options.pair {
        match PairingTarget::parse(link) {
            Ok(target) => {
                if let Err(error) = registry.pair(&target, &ClientIdentity::default()).await {
                    tracing::error!("pairing with {link}: {error}");
                }
            }
            Err(error) => tracing::error!("--pair: {error}"),
        }
    }
    Ok(launch)
}

async fn start_embedded(home: &Path, port: u16) -> anyhow::Result<(String, RunningServer)> {
    let mut options = ServerOptions::new(home.to_path_buf());
    options.host = "127.0.0.1".into();
    options.port = port;
    let app = App::open(options)?;
    let environment_id = app.environment().environment_id.clone();
    let registry = app.default_registry();
    Ok((environment_id, app.serve(registry).await?))
}

/// Mints a pairing code straight from the embedded server's auth database and exchanges it.
async fn pair_local(
    home: &Path,
    addr: std::net::SocketAddr,
    registry: &EnvironmentRegistry,
) -> anyhow::Result<()> {
    let credential = issue_pairing_credential(
        home,
        PairingOptions {
            label: Some("t3r (this app)".into()),
            ..PairingOptions::default()
        },
    )?;
    let target = PairingTarget::from_host_and_code(&addr.to_string(), &credential.credential)?;
    registry.pair(&target, &ClientIdentity::default()).await?;
    Ok(())
}
