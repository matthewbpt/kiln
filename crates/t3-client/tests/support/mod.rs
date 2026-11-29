//! In-process `t3-server` on an ephemeral port with a temp home.
#![allow(dead_code)]

use std::net::SocketAddr;
use std::time::Duration;

use t3_server::auth::{PairingOptions, issue_pairing_credential};
use t3_server::rpc::Registry;
use t3_server::{App, RunningServer, ServerOptions};

pub struct TestServer {
    pub home: tempfile::TempDir,
    pub server: Option<RunningServer>,
    pub addr: SocketAddr,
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
        let home = tempfile::tempdir().unwrap();
        let server = serve(home.path(), 0, extend).await;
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
        self.server.take().unwrap().shutdown().await;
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
