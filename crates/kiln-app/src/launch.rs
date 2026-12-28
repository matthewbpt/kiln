//! Starting the real backend: the app's own server (embedded, or a `kiln-server` of the same home
//! already running), the credential store under the Kiln home, and the [`ClientBackend`] over both.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Context as _;
use kiln_client::connection::{
    ConnectError, Connection, Connector, WsConnector, establish_session,
};
use kiln_client::credentials::{CredentialStore, EnvironmentRecord, FileCredentialStore};
use kiln_client::observable::Observable;
use kiln_client::pairing::{ClientIdentity, PairingTarget};
use kiln_client::registry::EnvironmentRegistry;
use kiln_client::session::RpcSession;
use kiln_client::supervisor::BackoffPolicy;
use kiln_protocol::server_config::ServerConfig;
use kiln_server::auth::{AuthError, PairingOptions, issue_pairing_credential};
use kiln_server::{DEFAULT_PORT, EmbeddedOpenError};
use tokio::runtime::Handle;

use crate::client::ClientBackend;
use crate::host::{HostOptions, HostStatus, Hosting, SeparateServer, ServerControl};
use crate::network::Exposure;

#[derive(Clone, Debug)]
pub struct LaunchOptions {
    /// State directory (`KILN_HOME`): server data and saved environments.
    pub home: PathBuf,
    /// Run the app's own server and register it as "Local".
    pub embedded: bool,
    /// The server's port: [`DEFAULT_PORT`] unless told otherwise, so paired phones keep working.
    /// `0` picks a free one.
    pub port: u16,
    /// Network access for this run, instead of the saved setting.
    pub exposure: Option<Exposure>,
    /// A pairing link to add on startup (scripted setups).
    pub pair: Option<String>,
    /// Where the session import looks for transcripts (tests); `None`: this computer's own.
    pub session_env: Option<kiln_server::import::sessions::SessionEnv>,
    /// Run the app's server as a process of its own, which goes on when the app quits. `None`:
    /// in this process.
    pub separate: Option<SeparateServer>,
}

impl LaunchOptions {
    pub fn new(home: PathBuf) -> Self {
        LaunchOptions {
            home,
            embedded: true,
            port: DEFAULT_PORT,
            exposure: None,
            pair: None,
            session_env: None,
            separate: None,
        }
    }
}

/// The running backend and the server behind it. Dropping it leaves an in-process server running
/// until the process exits; [`Launch::shutdown`] stops it gracefully. A separate server goes on
/// after either, unless it is to [stop with the app](SeparateServer::stop_on_quit).
pub struct Launch {
    pub backend: Arc<ClientBackend>,
    pub host: Option<Arc<ServerControl>>,
}

impl Launch {
    pub fn local_addr(&self) -> Option<std::net::SocketAddr> {
        self.host.as_ref().and_then(|host| host.loopback_addr())
    }

    pub async fn shutdown(self) {
        if let Some(host) = self.host {
            host.shutdown().await;
        }
    }
}

/// Opens the home, starts (or finds) the server if asked, connects to every saved environment
/// and pairs the local client with the server. Needs a tokio runtime (`handle`).
pub async fn launch(handle: Handle, options: LaunchOptions) -> anyhow::Result<Launch> {
    std::fs::create_dir_all(&options.home)
        .with_context(|| format!("creating {}", options.home.display()))?;

    let mut host = None;
    if options.embedded {
        match ServerControl::start(HostOptions {
            home: options.home.clone(),
            port: options.port,
            exposure: options.exposure,
            session_env: options.session_env.clone(),
            tailnet_launcher: None,
            separate: options.separate.clone(),
        })
        .await
        {
            Ok(control) => host = Some(control),
            // The app is still useful for remote environments.
            Err(error) => tracing::error!("the server failed to start: {error:#}"),
        }
    }
    let status = host.as_ref().map(|host| host.status());
    if let Some(notice) = status.as_ref().and_then(|status| status.notice.as_deref()) {
        tracing::warn!("{notice}");
    }
    // Also while it is stopped: it can be started from the app.
    let local_id = status.as_ref().map(|status| status.environment_id.clone());

    // Without a server of its own the app does not show this machine's own saved record.
    let own_id = kiln_server::environment::load_or_create_environment_id(&options.home).ok();
    let ws = WsConnector::default();
    let connector: Arc<dyn Connector> = match (&host, &local_id) {
        (Some(host), Some(environment_id)) => Arc::new(LocalConnector {
            environment_id: environment_id.clone(),
            host: host.clone(),
            ws,
        }),
        _ => Arc::new(ws),
    };
    let registry = Arc::new(EnvironmentRegistry::new(
        Arc::new(SkipEnvironment {
            inner: FileCredentialStore::new(options.home.join("environments")),
            skipped: if local_id.is_none() { own_id } else { None },
        }),
        connector,
        BackoffPolicy::default(),
    ));
    registry.load()?;
    let mut backend = ClientBackend::new(handle, registry.clone(), local_id.clone())
        .with_home(options.home.clone());
    if let Some(host) = &host {
        backend = backend.with_server(host.clone());
    }
    let launch = Launch {
        backend: Arc::new(backend),
        host,
    };

    if let (Some(addr), Some(local_id)) = (launch.local_addr(), &local_id)
        && let Err(error) = pair_local(&options.home, addr, local_id, &registry).await
    {
        tracing::error!("pairing with the server failed: {error:#}");
    }
    if let Some(host) = &launch.host {
        handle_changes(host, options.home.clone(), &registry);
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

struct LocalConnector {
    environment_id: String,
    host: Arc<ServerControl>,
    ws: WsConnector,
}

#[async_trait::async_trait]
impl Connector for LocalConnector {
    async fn connect(
        &self,
        record: &EnvironmentRecord,
        config: &Observable<Option<ServerConfig>>,
    ) -> Result<Connection, ConnectError> {
        if record.environment_id == self.environment_id
            && let Some(rpc) = self.host.embedded_rpc().await
        {
            self.ws.verify_environment(record).await?;
            match rpc.open(&record.token) {
                Ok((incoming, outgoing)) => {
                    return establish_session(
                        RpcSession::start_embedded(incoming, outgoing),
                        &record.environment_id,
                        config,
                    )
                    .await;
                }
                Err(EmbeddedOpenError::Auth(
                    error @ (AuthError::InvalidCredential | AuthError::MissingCredential),
                )) => {
                    return Err(ConnectError::Auth(error.to_string()));
                }
                Err(EmbeddedOpenError::ServerStopped) => {
                    // The server can shut down after we obtain the handle.
                }
                Err(error) => return Err(ConnectError::Network(error.to_string())),
            }
        }
        self.ws.connect(record, config).await
    }
}

/// The record of this machine's own server is only kept while the app runs it.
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

/// Connects to whatever server has the home next: restarted, or started after a stop or a crash,
/// from this app or elsewhere.
fn handle_changes(host: &Arc<ServerControl>, home: PathBuf, registry: &Arc<EnvironmentRegistry>) {
    let mut changes = host.watch();
    let registry = Arc::downgrade(registry);
    let server = |status: &HostStatus| {
        let process = status.server.process.as_ref()?;
        (status.hosting != Hosting::Stopped).then_some((process.pid, status.port))
    };
    let mut known = server(&changes.borrow_and_update());
    tokio::spawn(async move {
        while changes.changed().await.is_ok() {
            let status = changes.borrow_and_update().clone();
            let now = server(&status);
            if now == known {
                continue;
            }
            known = now;
            let Some(registry) = registry.upgrade() else {
                return;
            };
            if now.is_some() {
                let addr = std::net::SocketAddr::from(([127, 0, 0, 1], status.port));
                let paired = pair_local(&home, addr, &status.environment_id, &registry).await;
                if let Err(error) = paired {
                    tracing::error!("pairing with the server failed: {error:#}");
                }
            }
        }
    });
}

/// Connects the app to its own server. A session kept from an earlier run is reused while the
/// server still accepts it, so devices don't pile up in the paired-devices list; otherwise a
/// pairing code is minted straight from the auth database (same home) and exchanged.
async fn pair_local(
    home: &std::path::Path,
    addr: std::net::SocketAddr,
    local_id: &str,
    registry: &EnvironmentRegistry,
) -> anyhow::Result<()> {
    let base_url = format!("http://{addr}/");
    if let Some(client) = registry.get(local_id) {
        // The token belongs to the home, not to the port: a server that moved is still ours.
        let record = EnvironmentRecord {
            base_url,
            ..client.record()
        };
        if registry.session_is_live(&record).await {
            registry.add(record)?;
            return Ok(());
        }
    }
    let credential = issue_pairing_credential(
        home,
        PairingOptions {
            label: Some("Kiln (this app)".into()),
            ..PairingOptions::default()
        },
    )?;
    let target = PairingTarget::from_host_and_code(&addr.to_string(), &credential.credential)?;
    registry.pair(&target, &ClientIdentity::default()).await?;
    Ok(())
}
