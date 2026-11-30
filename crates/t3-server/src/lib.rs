//! The t3-rust server: T3 Code's HTTP + WebSocket transport, environment auth and RPC dispatch.
//!
//! ```no_run
//! # async fn run() -> anyhow::Result<()> {
//! let app = t3_server::App::open(t3_server::ServerOptions::new(t3_server::default_home()))?;
//! let registry = app.default_registry();
//! let server = app.serve(registry).await?;
//! println!("listening on {}", server.local_addr());
//! server.wait().await;
//! # Ok(()) }
//! ```

pub mod auth;
pub mod cli;
pub mod environment;
mod http;
mod methods;
pub mod oauth;
pub mod peer;
pub mod rpc;
pub mod runtime_state;
mod session;

use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use chrono::{DateTime, Utc};
use t3_protocol::auth::ServerAuthDescriptor;
use t3_protocol::server_config::ExecutionEnvironmentDescriptor;
use tokio::sync::watch;

use crate::auth::AuthStore;
use crate::rpc::Registry;

/// Default port. T3 Code uses 3773; we stay off it so both can run side by side.
pub const DEFAULT_PORT: u16 = 3774;
/// Environment variable naming the T3R home directory.
pub const HOME_ENV: &str = "T3R_HOME";

/// `$T3R_HOME`, or `~/.t3r`.
pub fn default_home() -> PathBuf {
    if let Some(home) = std::env::var_os(HOME_ENV).filter(|h| !h.is_empty()) {
        return PathBuf::from(home);
    }
    std::env::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".t3r")
}

#[derive(Debug, Clone)]
pub struct ServerOptions {
    /// State directory: environment id, auth database, runtime state.
    pub home: PathBuf,
    /// Bind address. The default (`0.0.0.0`) is reachable from phones on the LAN; every request
    /// still needs a credential.
    pub host: String,
    /// `0` picks a free port.
    pub port: u16,
    /// `serverVersion` in the environment descriptor.
    pub version: String,
    /// Environment label; defaults to the host name.
    pub label: Option<String>,
    /// Interval of the unsolicited `Pong` heartbeat on RPC sockets.
    pub heartbeat_interval: Duration,
    /// Linked environments (`settings.linkedEnvironmentsEnabled`): links to other environments
    /// and from them. On by default here; upstream ships it off while in beta.
    pub linked_environments: bool,
}

impl ServerOptions {
    pub fn new(home: PathBuf) -> Self {
        ServerOptions {
            home,
            host: "0.0.0.0".into(),
            port: DEFAULT_PORT,
            version: env!("CARGO_PKG_VERSION").into(),
            label: None,
            heartbeat_interval: Duration::from_secs(20),
            linked_environments: true,
        }
    }
}

/// State shared by every route and RPC handler.
pub(crate) struct ServerState {
    pub descriptor: ExecutionEnvironmentDescriptor,
    pub auth: ServerAuthDescriptor,
    pub auth_store: AuthStore,
    pub home: PathBuf,
    pub cwd: String,
    pub started_at: DateTime<Utc>,
    pub heartbeat_interval: Duration,
    pub shutdown: watch::Receiver<bool>,
}

/// A server that has loaded its home directory but is not listening yet.
pub struct App {
    state: Arc<ServerState>,
    options: ServerOptions,
    shutdown: watch::Sender<bool>,
    /// Routes of other crates (such as `/mcp`), served beside the built-in ones.
    extra_routes: Option<axum::Router>,
    peer: Arc<peer::PeerSupport>,
}

impl App {
    pub fn open(options: ServerOptions) -> anyhow::Result<App> {
        let environment_id = environment::load_or_create_environment_id(&options.home)
            .with_context(|| format!("reading environment id in {}", options.home.display()))?;
        let label = options
            .label
            .clone()
            .unwrap_or_else(environment::default_label);
        let loopback_only = options
            .host
            .parse::<IpAddr>()
            .map(|ip| ip.is_loopback())
            .unwrap_or(options.host == "localhost");
        let (shutdown, shutdown_rx) = watch::channel(false);
        let state = ServerState {
            descriptor: environment::descriptor(&environment_id, &label, &options.version),
            auth: environment::auth_descriptor(loopback_only),
            auth_store: AuthStore::open(&options.home).context("opening auth database")?,
            home: options.home.clone(),
            cwd: std::env::current_dir()
                .map(|cwd| cwd.display().to_string())
                .unwrap_or_else(|_| "/".into()),
            started_at: Utc::now(),
            heartbeat_interval: options.heartbeat_interval,
            shutdown: shutdown_rx,
        };
        let state = Arc::new(state);
        let peer = Arc::new(
            peer::PeerSupport::new(state.clone(), options.linked_environments)
                .context("setting up peer links")?,
        );
        Ok(App {
            state,
            options,
            shutdown,
            extra_routes: None,
            peer,
        })
    }

    /// Serves `routes` beside the built-in routes, outside their CORS layer. Used to mount
    /// `t3_mcp::McpServer::router()` at `/mcp`.
    pub fn merge_routes(mut self, routes: axum::Router) -> Self {
        self.extra_routes = Some(match self.extra_routes.take() {
            Some(existing) => existing.merge(routes),
            None => routes,
        });
        self
    }

    /// The built-in methods. Callers may register more before serving.
    pub fn default_registry(&self) -> Registry {
        let mut registry = Registry::default();
        methods::register(&mut registry, self.state.clone());
        self.peer.register(&mut registry);
        registry
    }

    pub fn environment(&self) -> &ExecutionEnvironmentDescriptor {
        &self.state.descriptor
    }

    /// OAuth sign-in for outside agents, peer links to and from other environments.
    pub fn peer(&self) -> Arc<peer::PeerSupport> {
        self.peer.clone()
    }

    /// Binds and starts serving in the background.
    pub async fn serve(self, registry: Registry) -> anyhow::Result<RunningServer> {
        let listener =
            tokio::net::TcpListener::bind((self.options.host.as_str(), self.options.port))
                .await
                .with_context(|| format!("binding {}:{}", self.options.host, self.options.port))?;
        let addr = listener.local_addr()?;
        runtime_state::write(
            &self.options.home,
            &runtime_state::RuntimeState {
                host: self.options.host.clone(),
                port: addr.port(),
                pid: std::process::id(),
            },
        )
        .context("writing runtime state")?;
        let mut router = http::router(self.state.clone(), registry).merge(self.peer.routes());
        if let Some(extra) = self.extra_routes {
            router = router.merge(extra);
        }
        let mut stopping = self.state.shutdown.clone();
        let task = tokio::spawn(async move {
            let served = axum::serve(listener, router)
                .with_graceful_shutdown(async move {
                    let _ = stopping.wait_for(|stop| *stop).await;
                })
                .await;
            if let Err(error) = served {
                tracing::error!(%error, "server stopped");
            }
        });
        Ok(RunningServer {
            addr,
            shutdown: self.shutdown,
            task,
        })
    }
}

pub struct RunningServer {
    addr: SocketAddr,
    shutdown: watch::Sender<bool>,
    task: tokio::task::JoinHandle<()>,
}

impl RunningServer {
    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    /// Closes every RPC socket and stops listening.
    pub async fn shutdown(self) {
        let _ = self.shutdown.send(true);
        let _ = self.task.await;
    }

    /// Runs until the server stops.
    pub async fn wait(self) {
        let _ = self.task.await;
    }
}
