//! The Kiln server: T3 Code's HTTP + WebSocket transport, environment auth and RPC dispatch.
//!
//! ```no_run
//! # async fn run() -> anyhow::Result<()> {
//! let app = kiln_server::App::open(kiln_server::ServerOptions::new(kiln_server::default_home()))?;
//! let registry = app.default_registry();
//! let server = app.serve(registry).await?;
//! println!("listening on {}", server.local_addr());
//! server.wait().await;
//! # Ok(()) }
//! ```

// The tests' fake provider names this crate as its integration tests do.
#[cfg(test)]
extern crate self as kiln_server;

mod access;
pub mod attachments;
pub mod auth;
mod branch_names;
mod capability_models;
pub mod cli;
pub mod control;
pub mod detached;
pub mod editor;
#[cfg(test)]
mod effect_result_tests;
pub mod effects;
pub mod environment;
pub mod git_actions;
pub mod home;
pub mod home_lock;
mod http;
mod image_copy;
pub mod import;
pub mod issues;
pub mod limit_recovery;
mod listener;
pub mod login_shell;
mod mcp_api;
mod mcp_configure;
mod mcp_issues;
mod mcp_manage;
mod mcp_projects;
mod mcp_pull_requests;
mod mcp_queue;
mod mcp_requests;
mod mcp_secrets;
mod mcp_sign_in;
mod mcp_transfer;
mod methods;
pub mod network;
pub mod oauth;
mod orchestration_rpc;
pub mod orchestrator;
pub mod peer;
pub mod provider_settings;
pub mod providers;
pub mod pull_requests;
mod repository_identity;
pub mod rpc;
pub mod runtime_state;
pub mod scheduled_tasks;
mod secrets;
pub mod server_settings;
mod session;
#[cfg(test)]
mod session_harness;
#[cfg(test)]
mod session_module_tests;
#[cfg(test)]
mod session_tests;
mod sessions;
pub mod settings_store;
pub mod settle_scripts;
pub mod settlement;
pub mod stop;
pub mod tailnet;
pub mod telegram;
pub mod terminal;
mod terminal_threads;
mod terminal_turns;
#[cfg(test)]
mod terminal_turns_tests;
mod text_writer;
mod thread_search;
mod thread_titles;
pub mod usage;
mod vcs_rpc;
mod wire;
mod work;
mod workspace;
mod workspace_assets;
mod worktrunk_terminal;

use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use chrono::{DateTime, Utc};
use kiln_protocol::auth::ServerAuthDescriptor;
use kiln_protocol::server_config::ExecutionEnvironmentDescriptor;
use tokio::sync::watch;

use crate::auth::AuthStore;
use crate::orchestrator::Orchestrator;
use crate::providers::{ProviderRegistry, ProviderSetup};
use crate::rpc::Registry;

/// How long a shutdown waits for requests and effects, and then for sessions, to finish.
const SHUTDOWN_WAIT: Duration = Duration::from_secs(5);

/// Default port. T3 Code uses 3773; we stay off it so both can run side by side.
pub const DEFAULT_PORT: u16 = 3774;
pub use home::{HOME_ENV, default_home, env_var};
pub use tailnet::TailscaleOptions;
pub use terminal_threads::TerminalWaits;

/// The log filter for Kiln's binaries: `RUST_LOG`, else `default`.
pub fn log_filter(default: &str) -> tracing_subscriber::EnvFilter {
    tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| default.into())
}

/// The subscriber for Kiln's binaries. `filter` chooses what is logged, except that
/// `tungstenite` is capped at `info` whatever it says: below that the library logs whole
/// WebSocket frames, and RPC frames carry secrets such as a Telegram bot token. The cap is a
/// filter of its own because a directive in `RUST_LOG` for a longer target would override one
/// in `filter`.
pub fn log_subscriber<W>(
    filter: tracing_subscriber::EnvFilter,
    writer: W,
) -> impl tracing::Subscriber + Send + Sync
where
    W: for<'a> tracing_subscriber::fmt::MakeWriter<'a> + Send + Sync + 'static,
{
    log_subscriber_with(filter, writer, true)
}

/// [`log_subscriber`], saying whether to colour.
pub fn log_subscriber_with<W>(
    filter: tracing_subscriber::EnvFilter,
    writer: W,
    ansi: bool,
) -> impl tracing::Subscriber + Send + Sync
where
    W: for<'a> tracing_subscriber::fmt::MakeWriter<'a> + Send + Sync + 'static,
{
    use tracing_subscriber::{Layer as _, layer::SubscriberExt as _};

    let cap = tracing_subscriber::filter::filter_fn(|metadata| {
        let target = metadata.target();
        let frames = target.starts_with("tungstenite") || target.starts_with("tokio_tungstenite");
        !frames || *metadata.level() <= tracing::Level::INFO
    });
    let output = tracing_subscriber::fmt::layer()
        .with_ansi(ansi)
        .with_writer(writer)
        .with_filter(cap);
    tracing_subscriber::registry().with(filter).with(output)
}

/// The orchestration store, in the home.
const DATABASE: &str = "state.sqlite";

/// Whether a newer build has upgraded the home's database, so that a server of this build can't
/// open it. Works while a server runs. `false` when the database can't be read: starting a server
/// reports that.
pub fn database_is_too_new(home: &std::path::Path) -> bool {
    kiln_store::is_too_new(&home.join(DATABASE)).unwrap_or_else(|error| {
        tracing::warn!(%error, "reading the database's schema version");
        false
    })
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
    /// `serverVersion` in the environment descriptor. T3's clients compare it with releases, so
    /// it is the plain version, without the build.
    pub version: String,
    /// Environment label; defaults to the host name.
    pub label: Option<String>,
    /// The desktop app started this server as a process of its own; said in
    /// `server-runtime.json`.
    pub started_by_app: bool,
    /// Interval of the unsolicited `Pong` heartbeat on RPC sockets.
    pub heartbeat_interval: Duration,
    /// Which provider instances the server offers.
    pub providers: ProviderSetup,
    /// Effect workers. A single worker handles ordinary effects while titles use a dedicated worker.
    pub effect_workers: usize,
    /// Linked environments (`settings.linkedEnvironmentsEnabled`): links to other environments
    /// and from them. On by default here; upstream ships it off while in beta.
    pub linked_environments: bool,
    /// Serves Kiln-only peer-link extensions (linking back, and advertises remote worktree tasks).
    /// Off only to stand in for a real T3 peer in tests.
    pub kiln_peer_extensions: bool,
    /// How long an access request waits for the user (Kiln-only).
    pub access_request_ttl: Duration,
    /// Names the Tailscale node an access request came from. `None`: not looked up.
    pub tailscale_status: Option<peer::TailscaleStatus>,
    /// Host editor lookup and launch inputs. Defaults to this computer.
    pub editor_host: Option<editor::EditorHost>,
    /// SSH reachability probes. Defaults to this computer.
    pub ssh_host: Option<editor::SshHost>,
    /// How pull requests are read from their code host. `None`: the GitHub CLI (`gh`).
    pub source_control: Option<Arc<dyn pull_requests::SourceControl>>,
    /// Overrides the writers for git actions, thread titles and branch names.
    pub text_generation: Option<Arc<dyn git_actions::text::TextGeneration>>,
    /// How long a new worktree's branch waits for a model to name it.
    pub branch_name_timeout: std::time::Duration,
    /// What scheduled tasks read time and their zone from. `None`: the system's.
    pub scheduler: Option<scheduled_tasks::SchedulerOptions>,
    /// The Telegram bot's API origin, clock and retry waits.
    pub telegram: telegram::Options,
    /// How long one settle script holds the server-wide settle slot before the next may start.
    pub settle_script_slot_timeout: Duration,
    /// How long Kiln and the CLIs of Terminal threads wait for each other.
    pub terminal_waits: TerminalWaits,
    /// After a restart, how long the CLI of a Terminal thread is taken to be starting: only a few
    /// start at the same time.
    pub terminal_reopen_pause: Duration,
    /// The environment terminal shells start from. `None`: the server's own.
    pub terminal_env: Option<Vec<(String, String)>>,
    /// The transcripts `server.getUsageSummary` reads. `None`: the user's own.
    pub usage_roots: Option<usage::Roots>,
    /// Where the CLI sessions of the session import are looked for. `None`: this computer's own.
    pub session_env: Option<import::sessions::SessionEnv>,
    /// Where usage prices come from.
    pub usage_prices: Arc<dyn usage::PriceSource>,
    /// Built-in Tailscale (Kiln-only): the server is also its own device on the tailnet.
    /// `None`: off. [`RunningServer::set_tailscale`] changes it while running.
    pub tailscale: Option<TailscaleOptions>,
    /// What starts the tailnet device: Tailscale built into this binary, or a fake in tests.
    pub tailnet_launcher: Arc<dyn kiln_tailnet::Launcher>,
}

impl ServerOptions {
    pub fn new(home: PathBuf) -> Self {
        ServerOptions {
            home,
            host: "0.0.0.0".into(),
            port: DEFAULT_PORT,
            version: env!("CARGO_PKG_VERSION").into(),
            label: None,
            started_by_app: false,
            heartbeat_interval: Duration::from_secs(20),
            providers: ProviderSetup::Detect,
            effect_workers: 4,
            linked_environments: true,
            kiln_peer_extensions: true,
            access_request_ttl: peer::access_requests::DEFAULT_TTL,
            tailscale_status: Some(peer::TailscaleStatus(Arc::new(
                peer::access_requests::system_tailscale_status,
            ))),
            editor_host: None,
            ssh_host: None,
            source_control: None,
            text_generation: None,
            branch_name_timeout: branch_names::TIMEOUT,
            scheduler: None,
            telegram: telegram::Options::default(),
            settle_script_slot_timeout: settle_scripts::SLOT_TIMEOUT,
            terminal_waits: TerminalWaits::default(),
            terminal_reopen_pause: terminal_threads::REOPEN_PAUSE,
            terminal_env: None,
            usage_roots: None,
            session_env: None,
            usage_prices: Arc::new(usage::LiteLlm),
            tailscale: None,
            tailnet_launcher: kiln_tailnet::embedded(),
        }
    }
}

/// State shared by every route and RPC handler.
pub(crate) struct ServerState {
    pub descriptor: ExecutionEnvironmentDescriptor,
    /// Follows the bind host: the policy says whether other machines can reach the server.
    pub auth: std::sync::RwLock<ServerAuthDescriptor>,
    pub auth_store: AuthStore,
    pub home: PathBuf,
    pub cwd: String,
    pub started_at: DateTime<Utc>,
    pub heartbeat_interval: Duration,
    pub shutdown: watch::Receiver<bool>,
    pub orchestrator: Orchestrator,
    pub terminals: terminal::TerminalManager,
    pub connections: Arc<access::Connections>,
    pub attachments: attachments::AttachmentStore,
    /// `ServerSettings` and `server.updateSettings`.
    pub settings: settings_store::ServerSettings,
    pub editor: Arc<editor::EditorHost>,
    pub editor_discovery: editor::EditorDiscovery,
    pub ssh_host: editor::SshHost,
    pub tailscale_status: Option<peer::TailscaleStatus>,
    /// What `server-runtime.json` says; the auth policy follows it.
    pub runtime: std::sync::Mutex<runtime_state::RuntimeState>,
    /// The tailnet device's state (`None`: off).
    pub tailnet_status: watch::Sender<Option<kiln_tailnet::Status>>,
    /// The tailnet device while there is one, to name who calls from the tailnet.
    pub tailnet_node: tailnet::NodeSlot,
}

impl ServerState {
    /// [`Self::descriptor`] with what has been learnt of the providers since the start.
    pub fn current_descriptor(&self) -> ExecutionEnvironmentDescriptor {
        let mut descriptor = self.descriptor.clone();
        let support = self.orchestrator.inner.providers.terminal_support();
        descriptor.capabilities.other.insert(
            kiln_protocol::terminal_thread::CAPABILITY.to_owned(),
            serde_json::json!(support),
        );
        descriptor
    }

    /// Writes `server-runtime.json` after `change`, and has the auth policy follow: other
    /// machines can reach the server through a host that is not loopback, or the tailnet device.
    fn update_runtime(
        &self,
        change: impl FnOnce(&mut runtime_state::RuntimeState),
    ) -> std::io::Result<()> {
        let mut runtime = self.runtime.lock().unwrap();
        change(&mut runtime);
        let tailnet_serving = matches!(
            runtime.tailscale,
            Some(kiln_tailnet::Status::Running { .. })
        );
        *self.auth.write().unwrap() =
            environment::auth_descriptor(is_loopback_host(&runtime.host) && !tailnet_serving);
        runtime_state::write(&self.home, &runtime)
    }

    /// Publishes the tailnet device's state to `server-runtime.json` and watchers.
    pub(crate) fn publish_tailnet(&self, status: Option<kiln_tailnet::Status>) {
        self.tailnet_status.send_replace(status.clone());
        if let Err(error) = self.update_runtime(|runtime| runtime.tailscale = status) {
            tracing::warn!(%error, "writing the runtime state");
        }
    }
}

/// Locks `home` for a server, refusing real T3 Code's. Fails with a [`home_lock::HomeInUse`] in the
/// error when a server runs on it.
pub(crate) fn lock_home(home: &std::path::Path) -> anyhow::Result<home_lock::HomeLock> {
    if let Some(user_home) = std::env::home_dir() {
        home::refuse_t3_home(home, &user_home).map_err(anyhow::Error::msg)?;
    }
    match home_lock::HomeLock::acquire(home) {
        Ok(lock) => Ok(lock),
        Err(home_lock::LockError::InUse(in_use)) => Err(in_use.into()),
        Err(error) => Err(error).with_context(|| format!("in {}", home.display())),
    }
}

/// A server that has loaded its home directory but is not listening yet.
pub struct App {
    /// Shared with whoever ends the providers after the server is gone; see [`App::home_lock`].
    home_lock: Arc<home_lock::HomeLock>,
    state: Arc<ServerState>,
    options: ServerOptions,
    shutdown: watch::Sender<bool>,
    /// Set by the control socket.
    stop_requested: watch::Sender<bool>,
    /// Routes of other crates (such as `/mcp`), served beside the built-in ones.
    extra_routes: Option<axum::Router>,
    peer: Arc<peer::PeerSupport>,
    pull_requests: pull_requests::PullRequestSync,
    pull_request_watcher: pull_requests::PullRequestWatcher,
    issues: issues::IssueService,
    scheduled_tasks: scheduled_tasks::ScheduledTaskService,
    telegram: telegram::Service,
}

impl App {
    /// Fails with a [`home_lock::HomeInUse`] in the error, having changed nothing, when another
    /// server runs on the home.
    pub fn open(options: ServerOptions) -> anyhow::Result<App> {
        // Before anything else: all that follows belongs to the one server of this home.
        let home_lock = lock_home(&options.home)?;
        App::open_locked(options, home_lock)
    }

    /// [`App::open`], for a caller that has locked `options.home`.
    pub(crate) fn open_locked(
        options: ServerOptions,
        home_lock: home_lock::HomeLock,
    ) -> anyhow::Result<App> {
        let home_lock = Arc::new(home_lock);
        let environment_id = environment::load_or_create_environment_id(&options.home)
            .with_context(|| format!("reading environment id in {}", options.home.display()))?;
        let label = options
            .label
            .clone()
            .unwrap_or_else(environment::default_label);
        let (shutdown, shutdown_rx) = watch::channel(false);
        let store = kiln_store::Store::open_with_clock(
            options.home.join(DATABASE),
            std::sync::Arc::new(kiln_store::SystemClock),
        )
        .context("opening the orchestration store")?;
        let auth_store = AuthStore::open(&options.home).context("opening auth database")?;
        let attachments = attachments::AttachmentStore::new(
            options.home.join("attachments"),
            auth::named_secret(
                &auth_store.db,
                attachments::AttachmentStore::signing_secret_name(),
            )
            .context("loading the attachment signing key")?,
        );
        let mut terminal_options = terminal::ManagerOptions::default();
        if let Some(env) = &options.terminal_env {
            terminal_options.base_env = env.clone();
        }
        let providers = ProviderRegistry::new(&options.providers, &options.home);
        terminal_options.processes = providers.processes().clone();
        let terminals = terminal::TerminalManager::new(terminal_options);
        let orchestrator = Orchestrator::new(crate::orchestrator::OrchestratorParts {
            attachments: attachments.clone(),
            store,
            clock: std::sync::Arc::new(kiln_store::SystemClock),
            environment_id: environment_id.clone(),
            worktrees_dir: options.home.join("worktrees"),
            home: options.home.clone(),
            descriptor: environment::descriptor(&environment_id, &label, &options.version),
            providers,
            session_env: options.session_env.clone(),
            terminals: terminals.clone(),
            launch_pauses: options.telegram.pauses.clone(),
        });
        let links = peer::LinksFlag::new(options.linked_environments);
        let mut served = environment::descriptor(&environment_id, &label, &options.version);
        if !options.kiln_peer_extensions {
            served
                .capabilities
                .other
                .remove(kiln_mcp::forward::KILN_REMOTE_WORKTREE_TASKS);
        }
        let state = ServerState {
            descriptor: served,
            auth: std::sync::RwLock::new(environment::auth_descriptor(is_loopback_host(
                &options.host,
            ))),
            auth_store,
            home: options.home.clone(),
            cwd: std::env::current_dir()
                .map(|cwd| cwd.display().to_string())
                .unwrap_or_else(|_| "/".into()),
            started_at: Utc::now(),
            heartbeat_interval: options.heartbeat_interval,
            shutdown: shutdown_rx,
            orchestrator,
            terminals,
            connections: Arc::new(access::Connections::new()),
            attachments,
            editor: Arc::new(
                options
                    .editor_host
                    .clone()
                    .unwrap_or_else(editor::EditorHost::system),
            ),
            editor_discovery: editor::EditorDiscovery::default(),
            ssh_host: options
                .ssh_host
                .clone()
                .unwrap_or_else(editor::SshHost::system),
            tailscale_status: options.tailscale_status.clone(),
            settings: settings_store::ServerSettings::open(
                &options.home,
                links.clone(),
                options.linked_environments,
            ),
            runtime: std::sync::Mutex::new(runtime_state::RuntimeState {
                host: options.host.clone(),
                port: options.port,
                pid: std::process::id(),
                started_by_app: options.started_by_app,
                server_version: Some(options.version.clone()),
                build: Some(kiln_build::Build::this().clone()),
                started_at: Some(Utc::now()),
                tailscale: None,
            }),
            tailnet_status: watch::channel(None).0,
            tailnet_node: Default::default(),
        };
        let state = Arc::new(state);
        let peer = Arc::new(
            peer::PeerSupport::new(
                state.clone(),
                links,
                peer::Extensions {
                    enabled: options.kiln_peer_extensions,
                    access_request_ttl: options.access_request_ttl,
                    tailscale: options.tailscale_status.clone(),
                    tailnet: state.tailnet_node.clone(),
                },
            )
            .context("setting up peer links")?,
        );
        let source: Arc<dyn pull_requests::SourceControl> = options
            .source_control
            .clone()
            .unwrap_or_else(|| Arc::new(pull_requests::GhCli::default()));
        let issues = issues::IssueService::new(state.orchestrator.clone(), source.clone());
        let pull_request_watcher =
            pull_requests::PullRequestWatcher::new(state.orchestrator.clone(), source.clone());
        let pull_requests = pull_requests::PullRequestSync::new(state.orchestrator.clone(), source);
        let scheduled_tasks = scheduled_tasks::ScheduledTaskService::new(
            state.orchestrator.clone(),
            options.scheduler.clone().unwrap_or_default(),
        );
        let telegram =
            telegram::Service::new(state.clone(), &options.home, options.telegram.clone());
        Ok(App {
            home_lock,
            state,
            options,
            shutdown,
            stop_requested: watch::channel(false).0,
            extra_routes: None,
            peer,
            pull_requests,
            pull_request_watcher,
            issues,
            scheduled_tasks,
            telegram,
        })
    }

    /// Serves `routes` beside the built-in routes, outside their CORS layer. Used to mount
    /// `kiln_mcp::McpServer::router()` at `/mcp`.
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
        self.telegram.register(&mut registry);
        mcp_sign_in::register(&mut registry, self.state.clone());
        editor::register(&mut registry, self.state.editor.clone());
        access::register(&mut registry, self.state.clone());
        orchestration_rpc::register(&mut registry, &self.state.orchestrator);
        terminal_threads::register(&mut registry, &self.state.orchestrator);
        secrets::register(&mut registry, &self.state.orchestrator);
        import::register(&mut registry, &self.state.orchestrator);
        thread_search::register(&mut registry, &self.state.orchestrator);
        usage::register(
            &mut registry,
            self.state.home.clone(),
            self.options
                .usage_roots
                .clone()
                .unwrap_or_else(|| usage::Roots::of_home(&user_home())),
            self.options.usage_prices.clone(),
            self.state.orchestrator.clone(),
        );
        self.peer.register(&mut registry);
        workspace::register(&mut registry, &self.state.orchestrator);
        vcs_rpc::register(
            &mut registry,
            &self.state.orchestrator,
            self.pull_requests.source().clone(),
        );
        pull_requests::register(&mut registry, &self.state.orchestrator, &self.pull_requests);
        git_actions::register(
            &mut registry,
            git_actions::Deps {
                source: self.pull_requests.source().clone(),
                text: self.options.text_generation.clone().unwrap_or_else(|| {
                    Arc::new(
                        git_actions::text::ClaudeCli::default().supervised(
                            self.state.orchestrator.inner.providers.processes().clone(),
                        ),
                    )
                }),
                orchestrator: self.state.orchestrator.clone(),
                sync: self.pull_requests.clone(),
            },
        );
        issues::register(&mut registry, &self.state.orchestrator, &self.issues);
        scheduled_tasks::register(&mut registry, &self.scheduled_tasks);
        terminal::register(&mut registry, &self.state.terminals);
        attachments::register(
            &mut registry,
            &self.state.attachments,
            &self.state.orchestrator,
        );
        registry
    }

    pub fn environment(&self) -> &ExecutionEnvironmentDescriptor {
        &self.state.descriptor
    }

    /// OAuth sign-in for outside agents, peer links to and from other environments.
    pub fn peer(&self) -> Arc<peer::PeerSupport> {
        self.peer.clone()
    }

    /// The orchestrator behind the RPC methods and `/mcp`.
    pub fn orchestrator(&self) -> &Orchestrator {
        &self.state.orchestrator
    }

    /// The home stays locked while a copy of this is held, for a caller that still has the
    /// server's processes to end once the server itself is dropped.
    pub fn home_lock(&self) -> Arc<home_lock::HomeLock> {
        self.home_lock.clone()
    }

    /// Asks over the control socket to stop this server. Whoever runs it acts on them, as on a
    /// signal; the socket takes them from the start of [`App::serve`].
    pub fn stop_requests(&self) -> control::StopRequests {
        control::StopRequests(self.stop_requested.subscribe())
    }

    /// Binds and starts serving in the background.
    pub async fn serve(self, registry: Registry) -> anyhow::Result<RunningServer> {
        let listener =
            tokio::net::TcpListener::bind((self.options.host.as_str(), self.options.port))
                .await
                .with_context(|| format!("binding {}:{}", self.options.host, self.options.port))?;
        let addr = listener.local_addr()?;
        // Before the port is published: whoever finds that can use the socket.
        let stop_requests = self.stop_requests();
        let (network_ready, network) = watch::channel(None);
        let (current, closing) = (self.state.clone(), self.state.clone());
        let work = control::AskWork {
            current: Arc::new(move || {
                let state = current.clone();
                Box::pin(async move { work::current(&state).await })
            }),
            close_if_idle: Arc::new(move || {
                let state = closing.clone();
                Box::pin(async move { work::close_if_idle(&state).await })
            }),
        };
        let control =
            control::ControlSocket::listen(&self.state.home, self.stop_requested, work, network)
                // It serves anyway: signals still stop it.
                .inspect_err(|error| tracing::error!(%error, "the control socket did not open"))
                .ok();
        self.state
            .update_runtime(|runtime| runtime.port = addr.port())
            .context("writing runtime state")?;
        self.home_lock
            .listening_on(addr.port())
            .context("writing the home's lock")?;
        let orchestrator = self.state.orchestrator.clone();
        let _ = orchestrator
            .inner
            .mcp_endpoint
            .set(kiln_mcp::mcp_endpoint(addr));
        // Learn up front whether scratch threads are possible; configs read the answer.
        let _ = orchestrator.scratch_workspace_root().await;
        // Providers that a crash or `kill -9` left running would go on working in the threads'
        // checkouts.
        orchestrator.inner.providers.processes().recover().await;
        terminal_threads::remove_stale_files(&self.state.home);
        let hooks = terminal_threads::listen_for_hooks(
            &orchestrator,
            self.options.terminal_waits,
            self.state.shutdown.clone(),
        )
        .await
        .context("listening for the hooks of Terminal threads")?;
        // Settled before the first request can start a run for recovery to interrupt.
        let writer = text_writer::TextWriter {
            settings: self.state.settings.subscribe(),
            generator: self.options.text_generation.clone().unwrap_or_else(|| {
                Arc::new(
                    git_actions::text::ClaudeCli::default()
                        .supervised(orchestrator.inner.providers.processes().clone()),
                )
            }),
        };
        let _ = orchestrator
            .inner
            .branch_namer
            .set(branch_names::BranchNamer {
                writer: writer.clone(),
                timeout: self.options.branch_name_timeout,
            });
        let effect_handler = Arc::new(effects::OrchestratorEffects {
            orchestrator: orchestrator.clone(),
            titles: thread_titles::ThreadTitles { writer },
        });
        let settling = effects::recover(&orchestrator, effect_handler.as_ref()).await;
        let mcp = kiln_mcp::McpServer::new(
            std::sync::Arc::new(
                crate::mcp_api::OrchestratorApi::new(orchestrator.clone())
                    .with_remote(self.peer.remote_delegation())
                    .with_settings(self.state.settings.subscribe())
                    .with_link_requests(self.peer.link_requests())
                    .with_pull_requests(self.pull_requests.clone())
                    .with_issues(self.issues.clone()),
            ),
            orchestrator.mcp_tokens().clone(),
        )
        .with_html(std::sync::Arc::new(kiln_html::HtmlRender::new(
            std::sync::Arc::new(kiln_html::chrome::ChromeRenderer::system()),
            std::sync::Arc::new(self.state.attachments.clone()),
        )));
        let mcp = self.peer.attach(mcp);
        let registry = Arc::new(registry);
        let mut router = http::router(self.state.clone(), registry.clone())
            .merge(self.peer.routes())
            .merge(attachments::routes(self.state.attachments.clone()))
            .merge(mcp.router());
        if let Some(extra) = self.extra_routes {
            router = router.merge(extra);
        }
        let tailnet = tailnet::Tailnet::new(
            self.options.tailnet_launcher.clone(),
            self.state.clone(),
            router.clone(),
        );
        if let Some(options) = self.options.tailscale.clone()
            && let Err(error) = tailnet.set(Some(options)).await
        {
            // The server serves anyway; the runtime state says why the device is missing.
            tracing::error!(%error, "built-in Tailscale did not start");
        }
        let (listener, rebinder) = listener::switchable(listener);
        let network = Arc::new(network::Network::new(
            self.state.clone(),
            rebinder,
            addr,
            tailnet,
            self.options.tailscale.as_ref(),
        ));
        network_ready.send_replace(Some(network.clone()));
        let mut stopping = self.state.shutdown.clone();
        let task = tokio::spawn(async move {
            // Linking back reads the address a request came from.
            let served = axum::serve(
                listener,
                router.into_make_service_with_connect_info::<listener::RemoteAddr>(),
            )
            .with_graceful_shutdown(async move {
                let _ = stopping.wait_for(|stop| *stop).await;
            })
            .await;
            if let Err(error) = served {
                tracing::error!(%error, "server stopped");
            }
        });
        let mut workers = effects::spawn_workers(
            &orchestrator,
            self.state.shutdown.clone(),
            self.options.effect_workers.max(1),
            effect_handler,
        );
        workers.push(settling);
        workers.push(hooks);
        workers.push(settlement::spawn(
            orchestrator.clone(),
            self.state.home.clone(),
            self.state.shutdown.clone(),
        ));
        workers.push(settle_scripts::spawn(
            orchestrator.clone(),
            self.state.terminals.clone(),
            self.options.settle_script_slot_timeout,
            self.state.shutdown.clone(),
        ));
        workers.push(providers::spawn_settings_follower(
            orchestrator.clone(),
            self.state.settings.subscribe(),
            PathBuf::from(&self.state.cwd),
            self.state.shutdown.clone(),
        ));
        workers.push(providers::spawn_health_refresher(
            orchestrator.clone(),
            self.state.settings.subscribe(),
            PathBuf::from(&self.state.cwd),
            self.state.shutdown.clone(),
        ));
        workers.push(limit_recovery::spawn(
            orchestrator.clone(),
            self.state.settings.subscribe(),
            self.state.shutdown.clone(),
        ));
        // Linked pull requests stay fresh, and threads' branches are looked up for theirs.
        workers.push(
            self.pull_requests
                .clone()
                .watch_events(self.state.shutdown.clone()),
        );
        workers.push(
            self.pull_requests
                .clone()
                .spawn(self.state.shutdown.clone()),
        );
        // Watched pull requests wake their agents with what changed.
        workers.push(
            self.pull_request_watcher
                .clone()
                .watch_events(self.state.shutdown.clone()),
        );
        workers.push(
            self.pull_request_watcher
                .clone()
                .spawn(self.state.shutdown.clone()),
        );
        workers.extend(self.scheduled_tasks.spawn(self.state.shutdown.clone()));
        workers.push(self.telegram.spawn(self.state.shutdown.clone()));
        // Recovery is done, so none of them is still in its conversation.
        workers.push(terminal_threads::reopen_clis(
            orchestrator.clone(),
            self.options.terminal_reopen_pause,
            self.state.shutdown.clone(),
        ));
        orchestrator.wake_effects();
        // Tasks that were waiting on another environment when the last run stopped.
        self.peer.remote_delegation().resume().await;
        let probe = orchestrator.clone();
        let cwd = PathBuf::from(&self.state.cwd);
        tokio::spawn(async move { probe.inner.providers.probe_models(cwd).await });
        Ok(RunningServer {
            control,
            stop_requests,
            home_lock: self.home_lock,
            network,
            registry,
            state: self.state.clone(),
            shutdown: self.shutdown,
            task,
            workers,
            orchestrator,
            terminals: self.state.terminals.clone(),
            pull_requests: self.pull_requests,
            issues: self.issues,
            scheduled_tasks: self.scheduled_tasks,
        })
    }
}

pub struct RunningServer {
    /// Before the lock, as fields are dropped in order. `None`: it could not be opened.
    control: Option<control::ControlSocket>,
    stop_requests: control::StopRequests,
    home_lock: Arc<home_lock::HomeLock>,
    network: Arc<network::Network>,
    registry: Arc<Registry>,
    state: Arc<ServerState>,
    shutdown: watch::Sender<bool>,
    task: tokio::task::JoinHandle<()>,
    workers: Vec<tokio::task::JoinHandle<()>>,
    orchestrator: Orchestrator,
    terminals: terminal::TerminalManager,
    pull_requests: pull_requests::PullRequestSync,
    issues: issues::IssueService,
    scheduled_tasks: scheduled_tasks::ScheduledTaskService,
}

/// An RPC endpoint available only to code holding a handle to the running server.
#[derive(Clone)]
pub struct EmbeddedRpc {
    state: Arc<ServerState>,
    registry: Arc<Registry>,
}

pub type EmbeddedChannels = (
    tokio::sync::mpsc::Receiver<kiln_protocol::rpc::EmbeddedMessage>,
    tokio::sync::mpsc::UnboundedSender<kiln_protocol::rpc::ClientMessage>,
);

#[derive(Debug, thiserror::Error)]
pub enum EmbeddedOpenError {
    #[error("server is shutting down")]
    ServerStopped,
    #[error(transparent)]
    Auth(#[from] auth::AuthError),
}

impl EmbeddedRpc {
    /// Reuses the desktop's HTTP session identity, without issuing a WebSocket ticket.
    ///
    /// The request channel is deliberately unbounded. Only the trusted desktop client in this
    /// process may hold its sender. The reply channel is bounded to 64 messages, so a slow reader
    /// still applies backpressure to the server. Never expose this endpoint to untrusted callers.
    pub fn open(&self, token: &str) -> Result<EmbeddedChannels, EmbeddedOpenError> {
        if self.state.shutdown.has_changed().is_err() || *self.state.shutdown.borrow() {
            return Err(EmbeddedOpenError::ServerStopped);
        }
        let revoked = self.state.connections.subscribe_revocations();
        let session = Arc::new(self.state.auth_store.authenticate_access_token(token)?);
        self.state.auth_store.record_connection(&session.id);
        let connected = self.state.connections.connect(&session.id);
        let (outgoing, requests) = tokio::sync::mpsc::unbounded_channel();
        let (replies, incoming) = tokio::sync::mpsc::channel(64);
        let registry = self.registry.clone();
        let shutdown = self.state.shutdown.clone();
        tokio::spawn(async move {
            session::run_embedded(requests, replies, registry, session, shutdown, revoked).await;
            drop(connected);
        });
        Ok((incoming, outgoing))
    }
}

impl RunningServer {
    pub fn embedded_rpc(&self) -> EmbeddedRpc {
        EmbeddedRpc {
            state: self.state.clone(),
            registry: self.registry.clone(),
        }
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.network.local_addr()
    }

    /// Listens on `host` instead, on the same port, without stopping anything else: running
    /// turns, provider sessions and open sockets carry on. The advertised auth policy follows
    /// the host (remote clients need pairing either way). On failure the old address keeps
    /// serving.
    pub async fn rebind(&self, host: &str) -> anyhow::Result<SocketAddr> {
        self.network.rebind(host).await
    }

    /// Puts the server's own device on the tailnet (built-in Tailscale) with `options`, or
    /// (`None`) takes it off, without stopping anything else. Its progress (a sign-in link, the
    /// `ts.net` address, a failure) is in [`Self::tailnet_status`] and `server-runtime.json`.
    pub async fn set_tailscale(&self, options: Option<TailscaleOptions>) -> anyhow::Result<()> {
        self.network.set_tailscale(options).await
    }

    /// Network access and built-in Tailscale, for whoever may switch them.
    pub fn network(&self) -> Arc<network::Network> {
        self.network.clone()
    }

    /// The tailnet device's state, now and as it changes (`None`: off).
    pub fn tailnet_status(&self) -> watch::Receiver<Option<kiln_tailnet::Status>> {
        self.state.tailnet_status.subscribe()
    }

    /// See [`App::stop_requests`].
    pub fn stop_requests(&self) -> control::StopRequests {
        self.stop_requests.clone()
    }

    /// Closes every RPC socket, stops listening, and ends every provider process. Bounded: a
    /// request or an effect that does not finish cannot keep the providers running.
    pub async fn shutdown(self) {
        let home_lock = self.home_lock;
        if let Err(error) = home_lock.stopping() {
            tracing::warn!(%error, "writing the home's lock");
        }
        let processes = self.orchestrator.inner.providers.processes().clone();
        if tokio::time::timeout(SHUTDOWN_WAIT, self.network.close())
            .await
            .is_err()
        {
            tracing::warn!("the tailnet device did not stop");
        }
        let _ = self.shutdown.send(true);
        let mut tasks = self.workers;
        tasks.push(self.task);
        let running: Vec<_> = tasks.iter().map(|task| task.abort_handle()).collect();
        let finished = async {
            for task in tasks {
                let _ = task.await;
            }
        };
        if tokio::time::timeout(SHUTDOWN_WAIT, finished).await.is_err() {
            tracing::warn!("still busy; stopping anyway");
            running.iter().for_each(|task| task.abort());
        }
        self.terminals.shutdown();
        // Together, so that one slow session does not keep the others from being closed.
        let mut sessions = sessions::end_all_sessions(&self.orchestrator);
        let mut clis = terminal_threads::ending(&self.orchestrator);
        let closed = async {
            while sessions.join_next().await.is_some() {}
            while clis.join_next().await.is_some() {}
        };
        if tokio::time::timeout(SHUTDOWN_WAIT, closed).await.is_err() {
            tracing::warn!("a provider session did not close");
        }
        // Whatever is left: probes and one-shot calls in flight, and stragglers of the above.
        processes.shutdown().await;
        drop(self.control);
        // Only now may the next server have the home.
        drop(home_lock);
    }

    pub fn orchestrator(&self) -> &Orchestrator {
        &self.orchestrator
    }

    /// The terminals, for a test or tool that runs a program in one as the server does.
    pub fn terminals(&self) -> &terminal::TerminalManager {
        &self.terminals
    }

    /// The scheduler, for a test or tool that drives due work itself.
    pub fn scheduled_tasks(&self) -> &scheduled_tasks::ScheduledTaskService {
        &self.scheduled_tasks
    }

    /// The pull request tracking service, for sweeps a test or tool wants to run itself.
    pub fn issues(&self) -> &issues::IssueService {
        &self.issues
    }

    pub fn pull_requests(&self) -> &pull_requests::PullRequestSync {
        &self.pull_requests
    }

    /// Runs until the server stops.
    pub async fn wait(self) {
        let _ = self.task.await;
    }
}

pub(crate) fn process_alive(pid: u32) -> bool {
    // SAFETY: signal 0 only checks that the process exists.
    let alive = unsafe { libc::kill(pid as libc::pid_t, 0) } == 0;
    alive || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

fn is_loopback_host(host: &str) -> bool {
    host.parse::<IpAddr>()
        .map(|ip| ip.is_loopback())
        .unwrap_or(host == "localhost")
}

/// The home directory whose agent transcripts the usage summary reads.
fn user_home() -> PathBuf {
    std::env::home_dir().unwrap_or_else(|| PathBuf::from("/"))
}
