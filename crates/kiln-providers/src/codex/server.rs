//! The shared `codex app-server` process: owns the JSON-RPC peer, performs the handshake and
//! routes every notification and server request to the session that owns its thread.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use super::elicitation;
use super::mcp_sign_in::SignIns;
use super::reset::{Zone, merge_rate_limits, snapshot_of_read};
use super::usage::usage_windows;
use crate::error::{ProviderError, Result};
use crate::events::UsageWindow;
use crate::jsonrpc::{CallError, Inbound, JsonRpcPeer};
use crate::transport::{LaunchSpec, Launcher};

const INITIALIZE_TIMEOUT: Duration = Duration::from_secs(30);
/// Codex older than this cannot be driven (`model-manifest.json` marks it broken).
const MIN_VERSION: (u64, u64) = (0, 149);
/// Unrouted notifications kept per thread, for a session that has not registered yet.
const UNCLAIMED_PER_THREAD: usize = 512;
const UNCLAIMED_THREADS: usize = 32;

/// What a session receives from the shared app-server.
#[derive(Debug)]
pub(crate) enum Routed {
    Notification {
        method: String,
        params: Value,
    },
    Request {
        id: Value,
        method: String,
        params: Value,
    },
    Usage(Vec<UsageWindow>),
    /// The app-server exited.
    Closed,
}

struct ThreadRoute {
    owner: String,
    sender: mpsc::UnboundedSender<Routed>,
    active_turn_id: Option<String>,
}

#[derive(Default)]
struct Routes {
    threads: HashMap<String, ThreadRoute>,
    /// Notifications that arrived for a thread before its session registered.
    unclaimed: HashMap<String, Vec<Routed>>,
    /// Threads whose session closed; their late traffic is dropped, not buffered.
    released: HashSet<String>,
    /// Threads that only Codex's CLI holds: what they ask is not Kiln's to refuse.
    of_cli: HashSet<String>,
    /// The account's main allowance, merged from every `account/rateLimits/updated`.
    rate_limits: Option<Value>,
    rate_limit_revision: u64,
}

impl Routes {
    fn notification(&mut self, thread: String, routed: Routed) {
        let mut pending = std::collections::VecDeque::from([(thread, routed)]);
        while let Some((thread, routed)) = pending.pop_front() {
            if let Some(route) = self.threads.get_mut(&thread) {
                let Routed::Notification { method, params } = &routed else {
                    continue;
                };
                if method == "turn/started" {
                    route.active_turn_id = params["turn"]["id"].as_str().map(str::to_owned);
                }
                let sender = route.sender.clone();
                let owner = route.owner.clone();
                let children: Vec<_> = super::subagents::spawned(method, &params["item"])
                    .into_iter()
                    .map(str::to_owned)
                    .collect();
                let _ = sender.send(routed);
                for child in children {
                    if self.threads.contains_key(&child) || self.released.contains(&child) {
                        continue;
                    }
                    self.threads.insert(
                        child.clone(),
                        ThreadRoute {
                            owner: owner.clone(),
                            sender: sender.clone(),
                            active_turn_id: None,
                        },
                    );
                    for early in self
                        .unclaimed
                        .remove(&child)
                        .unwrap_or_default()
                        .into_iter()
                        .rev()
                    {
                        pending.push_front((child.clone(), early));
                    }
                }
            } else if !self.released.contains(&thread)
                && (self.unclaimed.len() < UNCLAIMED_THREADS
                    || self.unclaimed.contains_key(&thread))
            {
                let buffer = self.unclaimed.entry(thread).or_default();
                if buffer.len() < UNCLAIMED_PER_THREAD {
                    buffer.push(routed);
                }
            }
        }
    }

    fn update_rate_limits(&mut self, update: &Value) -> bool {
        let Some(snapshot) = merge_rate_limits(self.rate_limits.as_ref(), update) else {
            return false;
        };
        self.rate_limits = Some(snapshot);
        self.rate_limit_revision += 1;
        true
    }
}

pub(crate) struct AppServer {
    pub peer: JsonRpcPeer,
    pub zone: Zone,
    /// Where Codex's own CLI can attach. `None`: it runs on standard input and output.
    pub socket: Option<PathBuf>,
    routes: Arc<Mutex<Routes>>,
    /// MCP sign-ins in flight, by server name: the app-server serves every thread.
    pub(super) sign_ins: Arc<SignIns>,
    router: JoinHandle<()>,
}

impl Drop for AppServer {
    fn drop(&mut self) {
        // The router owns a peer clone; without this the process would outlive the server.
        self.router.abort();
    }
}

impl AppServer {
    /// Launches the process and completes the `initialize` / `initialized` handshake.
    pub async fn start(launcher: &dyn Launcher, spec: LaunchSpec) -> Result<Arc<Self>> {
        let tz = spec
            .env
            .iter()
            .rev()
            .find_map(|(key, value)| (key == "TZ").then(|| value.clone()))
            .or_else(|| {
                if spec.env_remove.iter().any(|key| key == "TZ") {
                    None
                } else {
                    std::env::var("TZ").ok()
                }
            });
        let transport = launcher.launch(spec).await?;
        let socket = transport.socket.clone();
        let (peer, inbound) = JsonRpcPeer::start(transport);
        let routes = Arc::new(Mutex::new(Routes::default()));
        let sign_ins = Arc::new(SignIns::default());
        let router = tokio::spawn(route(
            peer.clone(),
            inbound,
            routes.clone(),
            sign_ins.clone(),
        ));
        let server = Arc::new(Self {
            peer,
            zone: Zone::from_env(tz.as_deref()),
            socket,
            routes,
            sign_ins,
            router,
        });
        server.initialize().await?;
        Ok(server)
    }

    async fn initialize(&self) -> Result<()> {
        let params = json!({
            "clientInfo": {"name": "T3 Code", "title": "T3 Code", "version": env!("CARGO_PKG_VERSION")},
            "capabilities": {
                "experimentalApi": true,
                "optOutNotificationMethods": ["turn/diff/updated"],
                "extensions": {"io.modelcontextprotocol/ui": {"mimeTypes": ["text/html;profile=mcp-app"]}},
            },
        });
        let result = self
            .peer
            .request_with_timeout("initialize", params, INITIALIZE_TIMEOUT)
            .await;
        match result {
            Ok(response) => {
                if let Some(version) = response["userAgent"].as_str().and_then(user_agent_version)
                    && version < MIN_VERSION
                {
                    return Err(ProviderError::Protocol(format!(
                        "Codex {}.{} is too old to drive; update to 0.{}.0 or newer.",
                        version.0, version.1, MIN_VERSION.1
                    )));
                }
            }
            // Interruption can leave Codex initialized before we noted it.
            Err(CallError::Rpc(error))
                if error.code == -32600 && error.message == "Already initialized" => {}
            Err(CallError::Closed) => {
                return Err(ProviderError::Spawn(
                    self.peer
                        .diagnostics()
                        .unwrap_or_else(|| "codex app-server exited during startup".into()),
                ));
            }
            Err(CallError::Timeout) => {
                return Err(ProviderError::Protocol(
                    "Codex app-server did not answer initialize".into(),
                ));
            }
            Err(CallError::Rpc(error)) => return Err(ProviderError::Protocol(error.message)),
        }
        self.peer
            .notify("initialized", Value::Null)
            .await
            .map_err(|_| ProviderError::SessionClosed)
    }

    /// The latest main-allowance snapshot Codex has pushed or we have read.
    pub fn rate_limits(&self) -> Option<Value> {
        self.routes.lock().expect("routes").rate_limits.clone()
    }

    /// Reads the allowance when no usable snapshot is cached. A push received during the
    /// request takes precedence over its reply.
    pub async fn read_rate_limits(&self, timeout: Duration) -> std::result::Result<(), CallError> {
        let revision = self.routes.lock().expect("routes").rate_limit_revision;
        let reply = self
            .peer
            .request_with_timeout("account/rateLimits/read", json!({}), timeout)
            .await?;
        let mut routes = self.routes.lock().expect("routes");
        if routes.rate_limit_revision == revision {
            routes.update_rate_limits(snapshot_of_read(&reply));
        }
        Ok(())
    }

    pub fn is_closed(&self) -> bool {
        self.peer.is_closed()
    }

    /// Forgets what is left of an earlier session on a thread about to be resumed, so its
    /// stale traffic is not replayed into the new one.
    pub fn prepare(&self, thread_id: &str) {
        let mut routes = self.routes.lock().expect("routes");
        routes.released.remove(thread_id);
        routes.unclaimed.remove(thread_id);
    }

    /// Claims a thread's traffic. Anything that arrived for it already is delivered first.
    pub fn register(&self, thread_id: &str) -> mpsc::UnboundedReceiver<Routed> {
        let (tx, rx) = mpsc::unbounded_channel();
        let mut routes = self.routes.lock().expect("routes");
        routes.released.remove(thread_id);
        let early = routes.unclaimed.remove(thread_id).unwrap_or_default();
        // The process may have exited between the thread's response and this call.
        if self.peer.is_closed() {
            let _ = tx.send(Routed::Closed);
        }
        routes.threads.insert(
            thread_id.to_string(),
            ThreadRoute {
                owner: thread_id.to_owned(),
                sender: tx,
                active_turn_id: None,
            },
        );
        for notification in early {
            routes.notification(thread_id.to_owned(), notification);
        }
        rx
    }

    pub fn set_active_turn(&self, thread_id: &str, turn_id: Option<&str>) {
        let mut routes = self.routes.lock().expect("routes");
        if let Some(route) = routes.threads.get_mut(thread_id) {
            route.active_turn_id = turn_id.map(str::to_owned);
        }
    }

    /// The CLI alone deals with this thread, which is not kept.
    pub fn leave_to_cli(&self, thread_id: &str) {
        self.unregister(thread_id);
        let mut routes = self.routes.lock().expect("routes");
        routes.of_cli.insert(thread_id.to_owned());
    }

    pub fn unregister(&self, thread_id: &str) {
        let mut routes = self.routes.lock().expect("routes");
        let children: Vec<_> = routes
            .threads
            .iter()
            .filter(|(_, route)| route.owner == thread_id)
            .map(|(id, _)| id.clone())
            .collect();
        for child in children {
            routes.threads.remove(&child);
            routes.released.insert(child);
        }
        routes.unclaimed.remove(thread_id);
        routes.released.insert(thread_id.to_string());
    }
}

/// `"<originator>/<version> (…)"` → `(major, minor)`.
fn user_agent_version(user_agent: &str) -> Option<(u64, u64)> {
    let version = user_agent.split_once('/')?.1.split_whitespace().next()?;
    let mut parts = version.split('.');
    Some((parts.next()?.parse().ok()?, parts.next()?.parse().ok()?))
}

fn thread_of(method: &str, params: &Value) -> Option<String> {
    let id = if method == "thread/started" {
        &params["thread"]["id"]
    } else {
        &params["threadId"]
    };
    id.as_str().map(String::from)
}

async fn route(
    peer: JsonRpcPeer,
    mut inbound: mpsc::Receiver<Inbound>,
    routes: Arc<Mutex<Routes>>,
    sign_ins: Arc<SignIns>,
) {
    while let Some(message) = inbound.recv().await {
        match message {
            Inbound::Notification { method, params } => {
                if method == "account/rateLimits/updated" {
                    let mut routes = routes.lock().expect("routes");
                    let update = &params["rateLimits"];
                    if routes.update_rate_limits(update) {
                        let windows = usage_windows(update);
                        for (id, route) in &routes.threads {
                            if *id != route.owner {
                                continue;
                            }
                            let _ = route.sender.send(Routed::Usage(windows.clone()));
                        }
                    }
                    continue;
                }
                if method == "mcpServer/oauthLogin/completed" {
                    if let Some(name) = params["name"].as_str() {
                        sign_ins.finish(
                            params["threadId"].as_str(),
                            name,
                            params["success"] == true,
                        );
                    }
                    continue;
                }
                let Some(thread) = thread_of(&method, &params) else {
                    tracing::debug!(method, "ignoring a thread-less Codex notification");
                    continue;
                };
                routes
                    .lock()
                    .expect("routes")
                    .notification(thread, Routed::Notification { method, params });
            }
            Inbound::Request { id, method, params } => {
                let route = {
                    let routes = routes.lock().expect("routes");
                    if thread_of(&method, &params).is_some_and(|id| routes.of_cli.contains(&id)) {
                        continue;
                    }
                    let by_turn = if method == elicitation::METHOD {
                        params["turnId"].as_str().and_then(|turn_id| {
                            routes
                                .threads
                                .values()
                                .find(|route| route.active_turn_id.as_deref() == Some(turn_id))
                        })
                    } else {
                        None
                    };
                    by_turn
                        .or_else(|| {
                            thread_of(&method, &params)
                                .and_then(|thread| routes.threads.get(&thread))
                        })
                        .map(|route| route.sender.clone())
                };
                let routed = Routed::Request {
                    id: id.clone(),
                    method: method.clone(),
                    params,
                };
                if route.is_some_and(|route| route.send(routed).is_ok()) {
                    continue;
                }
                if method == elicitation::METHOD {
                    tracing::warn!("cancelled an MCP elicitation without a Codex session");
                    let _ = peer.respond(id, elicitation::cancel()).await;
                } else {
                    tracing::debug!(method, "refusing a Codex request nobody owns");
                    let _ = peer
                        .respond_error(id, -32601, "No T3 session owns this request.")
                        .await;
                }
            }
        }
    }
    // The process is gone: tell every session.
    let mut routes = routes.lock().expect("routes");
    for (_, route) in routes.threads.drain() {
        let _ = route.sender.send(Routed::Closed);
    }
    routes.unclaimed.clear();
}
