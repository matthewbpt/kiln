//! The server's own device on the tailnet (Kiln-only, TSN1): with built-in Tailscale on, the same
//! router also answers at `https://<hostname>.<tailnet>.ts.net`, beside the normal listener.
//! Pairing still gates every client; the tailnet decides only who can reach the device.

use std::sync::{Arc, RwLock};
use std::time::Duration;

use kiln_tailnet::{AuthKey, Config, Launcher, Node, Status};
use tokio::sync::watch;

use crate::ServerState;
use crate::listener::RemoteAddr;

/// The port the device serves HTTPS on.
pub const HTTPS_PORT: u16 = 443;

/// Built-in Tailscale's settings (`serve --tailscale`).
#[derive(Clone, Debug, PartialEq)]
pub struct TailscaleOptions {
    /// The device name: `kiln-mac` → `https://kiln-mac.<tailnet>.ts.net`.
    pub hostname: String,
    /// Signs the device in without a browser; needed once, the login is kept.
    pub auth_key: Option<AuthKey>,
    /// Another coordination server (Headscale). `None`: Tailscale's.
    pub control_url: Option<String>,
}

/// The device name when none is chosen: `kiln-<this machine's name>`.
pub fn default_hostname() -> String {
    kiln_tailnet::default_device_name(&crate::environment::default_label())
}

impl TailscaleOptions {
    /// The device `hostname`, signed in through the browser, on Tailscale's coordination server.
    pub fn named(hostname: String) -> TailscaleOptions {
        TailscaleOptions {
            hostname,
            auth_key: None,
            control_url: None,
        }
    }
}

impl Default for TailscaleOptions {
    fn default() -> Self {
        TailscaleOptions::named(default_hostname())
    }
}

/// Where the device keeps its login and keys.
pub fn state_dir(home: &std::path::Path) -> std::path::PathBuf {
    home.join("tailscale")
}

/// The running node, for lookups (who has a tailnet address) off the serving path.
pub(crate) type NodeSlot = Arc<RwLock<Option<Arc<dyn Node>>>>;

pub(crate) struct Tailnet {
    launcher: Arc<dyn Launcher>,
    state: Arc<ServerState>,
    router: axum::Router,
    active: tokio::sync::Mutex<Option<Active>>,
}

struct Active {
    node: Arc<dyn Node>,
    stop: watch::Sender<bool>,
    task: tokio::task::JoinHandle<()>,
}

impl Active {
    async fn stop(self) {
        let _ = self.stop.send(true);
        self.node.close().await;
        let mut task = self.task;
        if tokio::time::timeout(Duration::from_secs(5), &mut task)
            .await
            .is_err()
        {
            task.abort();
        }
    }
}

impl Tailnet {
    pub(crate) fn new(
        launcher: Arc<dyn Launcher>,
        state: Arc<ServerState>,
        router: axum::Router,
    ) -> Tailnet {
        Tailnet {
            launcher,
            state,
            router,
            active: tokio::sync::Mutex::new(None),
        }
    }

    /// Whether a device can be started at all.
    pub(crate) fn available(&self) -> bool {
        self.launcher.available()
    }

    /// Puts the device on the tailnet with `options`, or (`None`) takes it off. Whatever runs
    /// besides (the normal listener, its clients, turns) carries on.
    pub(crate) async fn set(&self, options: Option<TailscaleOptions>) -> anyhow::Result<()> {
        let mut active = self.active.lock().await;
        if let Some(old) = active.take() {
            *self.state.tailnet_node.write().unwrap() = None;
            old.stop().await;
        }
        let Some(options) = options else {
            self.state.publish_tailnet(None);
            return Ok(());
        };
        self.state.publish_tailnet(Some(Status::Starting));
        let config = Config {
            dir: state_dir(&self.state.home),
            hostname: options.hostname,
            auth_key: options.auth_key,
            control_url: options.control_url,
        };
        let node = match self.launcher.start(config).await {
            Ok(node) => node,
            Err(reason) => {
                self.state.publish_tailnet(Some(Status::Failed {
                    reason: reason.clone(),
                }));
                anyhow::bail!(reason);
            }
        };
        *self.state.tailnet_node.write().unwrap() = Some(node.clone());
        let (stop, stopping) = watch::channel(false);
        let task = tokio::spawn(run(
            node.clone(),
            self.router.clone(),
            self.state.clone(),
            stopping,
        ));
        *active = Some(Active { node, stop, task });
        Ok(())
    }
}

/// Publishes the node's state as it changes, and serves the router on it once it is signed in.
/// The device counts as running only once its TLS listener is up: until then (the first
/// certificate can take half a minute) it reads as starting. A device that cannot serve is taken
/// off the tailnet, and the reason published.
async fn run(
    node: Arc<dyn Node>,
    router: axum::Router,
    state: Arc<ServerState>,
    stopping: watch::Receiver<bool>,
) {
    let (listening_tx, mut listening) = watch::channel(false);
    let mut status = node.status();
    let following = {
        let state = state.clone();
        async move {
            loop {
                let now = match status.borrow_and_update().clone() {
                    Status::Running { .. } if !*listening.borrow_and_update() => Status::Starting,
                    now => now,
                };
                state.publish_tailnet(Some(now));
                tokio::select! {
                    changed = status.changed() => if changed.is_err() {
                        return std::future::pending::<()>().await;
                    },
                    _ = listening.changed() => {}
                }
            }
        }
    };
    let serving = {
        let node = node.clone();
        let mut stop = stopping.clone();
        let mut server_stop = state.shutdown.clone();
        async move {
            let listener = node.listen_tls(HTTPS_PORT).await?;
            listening_tx.send_replace(true);
            axum::serve(
                listener,
                router.into_make_service_with_connect_info::<RemoteAddr>(),
            )
            .with_graceful_shutdown(async move {
                tokio::select! {
                    _ = stop.wait_for(|stop| *stop) => {}
                    _ = server_stop.wait_for(|stop| *stop) => {}
                }
            })
            .await
            .map_err(|error| error.to_string())
        }
    };
    tokio::select! {
        served = serving => {
            if let Err(reason) = served
                && !*stopping.borrow()
            {
                tracing::warn!(%reason, "the tailnet device is not serving");
                node.close().await;
                state.publish_tailnet(Some(Status::Failed { reason }));
            }
        }
        _ = following => {}
    }
}
