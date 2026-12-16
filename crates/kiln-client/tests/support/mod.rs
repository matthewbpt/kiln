//! In-process `kiln-server` on an ephemeral port with a temp home.
#![allow(dead_code)]

pub mod search;

use std::net::SocketAddr;
use std::time::Duration;

use kiln_server::auth::{PairingOptions, issue_pairing_credential};
use kiln_server::rpc::Registry;
use kiln_server::{App, RunningServer, ServerOptions};

pub struct TestServer {
    pub home: tempfile::TempDir,
    pub server: Option<RunningServer>,
    pub addr: SocketAddr,
}

/// Settings that point Claude and Codex at a program that exits at once: threads can be made for
/// them on a machine without their CLIs, and a run never reaches a real one.
fn stub_providers(home: &std::path::Path) {
    let stub = |driver: &str| serde_json::json!({"driver": driver, "config": {"binaryPath": "/usr/bin/false"}});
    let settings = serde_json::json!({
        "providerInstances": {"claudeAgent": stub("claudeAgent"), "codex": stub("codex")}
    });
    std::fs::write(home.join("settings.json"), settings.to_string()).unwrap();
}

fn options(home: &std::path::Path, port: u16) -> ServerOptions {
    let mut options = ServerOptions::new(home.to_path_buf());
    options.host = "127.0.0.1".into();
    options.port = port;
    options.heartbeat_interval = Duration::from_millis(300);
    options
}

impl TestServer {
    pub async fn start() -> Self {
        Self::start_with(|_| {}).await
    }

    pub async fn start_with(extend: impl FnOnce(&mut Registry)) -> Self {
        Self::start_tweaked(|_| {}, extend).await
    }

    /// With `tweak` applied to the server's options first.
    pub async fn start_tweaked(
        tweak: impl FnOnce(&mut ServerOptions),
        extend: impl FnOnce(&mut Registry),
    ) -> Self {
        let home = tempfile::tempdir().unwrap();
        stub_providers(home.path());
        let mut options = options(home.path(), 0);
        tweak(&mut options);
        let app = App::open(options).unwrap();
        let mut registry = app.default_registry();
        extend(&mut registry);
        let server = app.serve(registry).await.unwrap();
        let addr = server.local_addr();
        TestServer {
            home,
            server: Some(server),
            addr,
        }
    }

    pub fn base_url(&self) -> String {
        format!("http://{}/", self.addr)
    }

    pub fn pairing_code(&self) -> String {
        issue_pairing_credential(
            self.home.path(),
            PairingOptions {
                label: Some("client test".into()),
                ..PairingOptions::default()
            },
        )
        .unwrap()
        .credential
    }

    /// Stops the server (dropping every socket) and starts a fresh one on the same port and home.
    pub async fn restart(&mut self, extend: impl Fn(&mut Registry)) {
        if let Some(server) = self.server.take() {
            server.shutdown().await;
        }
        let mut last_error = String::new();
        for _ in 0..50 {
            let app = App::open(options(self.home.path(), self.addr.port())).unwrap();
            let mut registry = app.default_registry();
            extend(&mut registry);
            // Rebinding the port can race the old listener's teardown; retry briefly.
            match app.serve(registry).await {
                Ok(server) => {
                    self.server = Some(server);
                    return;
                }
                Err(error) => {
                    last_error = format!("{error:#}");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            }
        }
        panic!("could not restart the server: {last_error}");
    }
}

pub async fn serve(
    home: &std::path::Path,
    port: u16,
    extend: impl FnOnce(&mut Registry),
) -> RunningServer {
    let app = App::open(options(home, port)).unwrap();
    let mut registry = app.default_registry();
    extend(&mut registry);
    app.serve(registry).await.unwrap()
}

use std::sync::Arc;

use kiln_client::connection::WsConnector;
use kiln_client::credentials::MemoryCredentialStore;
use kiln_client::observable::Observable;
use kiln_client::registry::EnvironmentRegistry;
use kiln_client::supervisor::BackoffPolicy;
use serde_json::Value;

/// Fast retries so reconnect tests finish quickly.
pub fn fast_policy() -> BackoffPolicy {
    BackoffPolicy {
        base: Duration::from_millis(10),
        max: Duration::from_millis(100),
        stable_after: Duration::from_secs(30),
        session_loss_delay: Duration::from_millis(20),
        random: Arc::new(|| 0.0),
    }
}

pub fn registry() -> EnvironmentRegistry {
    EnvironmentRegistry::new(
        Arc::new(MemoryCredentialStore::default()),
        Arc::new(WsConnector::default()),
        fast_policy(),
    )
}

/// Waits until `predicate` holds for the observable's value.
pub async fn wait_for<T: std::fmt::Debug>(
    observable: &Observable<T>,
    predicate: impl Fn(&T) -> bool,
) {
    let mut subscription = observable.subscribe();
    let wait = async {
        loop {
            if predicate(&observable.read()) {
                return;
            }
            if !subscription.changed().await {
                panic!("observable dropped while waiting");
            }
        }
    };
    if tokio::time::timeout(Duration::from_secs(10), wait)
        .await
        .is_err()
    {
        let value = format!("{:?}", *observable.read());
        panic!(
            "timed out waiting for a condition; last value: {}",
            &value[..value.len().min(1500)]
        );
    }
}

/// The frames of the checked-in real-server trace.
pub fn trace_frames() -> Vec<Value> {
    let path = format!(
        "{}/../../docs/reference/fixtures/ws/mobile-session.json",
        env!("CARGO_MANIFEST_DIR")
    );
    serde_json::from_str::<Vec<Value>>(&std::fs::read_to_string(path).unwrap())
        .unwrap()
        .into_iter()
        .map(|entry| entry["frame"].clone())
        .collect()
}

/// Waits until the client has dropped `old` and is ready on a new session.
pub async fn reconnected(
    client: &kiln_client::environment::EnvironmentClient,
    old: &kiln_client::session::RpcSession,
) {
    let wait = async {
        loop {
            if old.is_closed()
                && client.connection_state().get()
                    == kiln_client::supervisor::ConnectionState::Ready
                && client.session().is_some()
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    if tokio::time::timeout(Duration::from_secs(60), wait)
        .await
        .is_err()
    {
        panic!(
            "never reconnected; state {:?}",
            client.connection_state().get()
        );
    }
}
