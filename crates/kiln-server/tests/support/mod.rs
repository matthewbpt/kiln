//! In-process harness: a real server on an ephemeral port with a temp home, driven over real HTTP
//! and WebSocket.

#![allow(dead_code)]

use std::sync::Arc;
use std::time::Duration;

pub mod claude_cli;
pub mod codex_cli;
pub mod fake_provider;
pub mod fake_telegram;
pub mod import;
pub mod mcp;
pub mod oracle;
pub mod peers;
pub mod process;
pub mod rpc;
pub mod telegram;

pub use rpc::Rpc;

use futures::{SinkExt, StreamExt};
use kiln_protocol::auth::AuthScope;
use kiln_server::auth::{PairingOptions, issue_pairing_credential};
use kiln_server::rpc::Registry;
use kiln_server::{App, RunningServer, ServerOptions};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;

pub const TIMEOUT: Duration = Duration::from_secs(5);

pub struct Harness {
    pub home: tempfile::TempDir,
    pub server: RunningServer,
    pub base: String,
    pub http: reqwest::Client,
}

/// Creates the project `project-1` in the folder `root`.
pub async fn project(rpc: &mut Rpc, root: &std::path::Path) {
    rpc.ok(
        "projects.mutate",
        json!({"type": "project.create", "commandId": "cmd-project", "projectId": "project-1",
               "title": "Demo", "workspaceRoot": root.display().to_string()}),
    )
    .await;
}

/// What `orchestration.launchThread` takes for a thread of `project-1` with the message `text`.
pub fn launch(command_id: &str, text: &str) -> Value {
    json!({
        "commandId": command_id, "projectId": "project-1", "title": "New thread",
        "generateTitle": false,
        "modelSelection": {"instanceId": "claudeAgent", "model": "fake-model"},
        "runtimeMode": "full-access", "interactionMode": "default",
        "workspaceStrategy": {"type": "root"},
        "initialMessage": {"text": text, "attachments": []},
    })
}

/// Makes a thread a Terminal thread behind its back, for what one cannot do yet by itself (a turn,
/// a topic). No CLI runs.
pub fn make_terminal(harness: &Harness, thread: &str) {
    let commit = kiln_store::Commit {
        terminal_thread: Some(kiln_store::TerminalThread {
            thread_id: thread.into(),
            native_session_id: Some("session-1".into()),
            first_message: None,
        }),
        ..Default::default()
    };
    harness
        .server
        .orchestrator()
        .store()
        .commit(commit)
        .unwrap();
}

pub fn options(home: &std::path::Path) -> ServerOptions {
    let mut options = ServerOptions::new(home.to_path_buf());
    options.host = "127.0.0.1".into();
    options.port = 0;
    options.telegram.api_base = "http://127.0.0.1:0".into();
    options.heartbeat_interval = Duration::from_millis(300);
    options.providers = kiln_server::providers::ProviderSetup::Explicit(Vec::new());
    // Never the real `gh`: tests do not touch the network. A silent fake knows no pull requests.
    options.source_control = Some(Arc::new(
        kiln_server::pull_requests::FakeSourceControl::new(),
    ));
    // Never a model: commit messages and pull request text come from the plain-words writer.
    options.text_generation = Some(Arc::new(kiln_server::git_actions::text::Heuristic));
    // Keep host discovery out of tests that expect a recorded config stream. Editor and SSH
    // discovery tests override these with their own installation and listener fixtures.
    options.tailscale_status = None;
    options.editor_host = Some(kiln_server::editor::EditorHost::new(
        kiln_server::editor::EditorPlatform::Linux,
        std::iter::empty::<(&str, &str)>(),
        home.to_path_buf(),
        Vec::new(),
    ));
    options.ssh_host = Some(kiln_server::editor::SshHost::new(
        "test-host".into(),
        None,
        |_| false,
        || false,
    ));
    // Never the user's own transcripts, and never the price list on the network.
    options.usage_roots = Some(kiln_server::usage::Roots::within(&home.join("agents")));
    options.usage_prices = Arc::new(kiln_server::usage::StaticPrices::default());
    options
}

impl Harness {
    pub async fn start() -> Self {
        Self::start_with(|_| {}).await
    }

    /// Starts a server whose registry the test may extend.
    pub async fn start_with(extend: impl FnOnce(&mut Registry)) -> Self {
        let home = tempfile::tempdir().unwrap();
        let server = serve(home.path(), extend).await;
        let base = format!("http://{}", server.local_addr());
        Harness {
            home,
            server,
            base,
            http: reqwest::Client::new(),
        }
    }

    /// A server whose only provider is the scripted fake and that reads pull requests through
    /// `source`.
    pub async fn start_fake_with_source(
        fake: &fake_provider::FakeProvider,
        source: Arc<dyn kiln_server::pull_requests::SourceControl>,
    ) -> Self {
        let home = tempfile::tempdir().unwrap();
        let mut options = options(home.path());
        options.source_control = Some(source);
        options.providers = kiln_server::providers::ProviderSetup::Explicit(vec![
            kiln_server::providers::ProviderInstanceSpec {
                instance_id: "claudeAgent".into(),
                driver: "claudeAgent".into(),
                display_name: "Fake".into(),
                instance: fake.instance("claudeAgent"),
                models: fake_provider::FakeProvider::models(),
                version: None,
            },
        ]);
        let app = App::open(options).unwrap();
        let registry = app.default_registry();
        let server = app.serve(registry).await.unwrap();
        let base = format!("http://{}", server.local_addr());
        Harness {
            home,
            server,
            base,
            http: reqwest::Client::new(),
        }
    }

    /// A server whose only provider (`claudeAgent`) is the scripted fake.
    pub async fn start_fake(fake: &fake_provider::FakeProvider) -> Self {
        Self::start_fake_in(tempfile::tempdir().unwrap(), fake).await
    }

    /// A server with one scripted fake per `(instance id, driver)`.
    pub async fn start_fakes(
        fake: &fake_provider::FakeProvider,
        instances: &[(&str, &str)],
    ) -> Self {
        Self::start_fakes_in(tempfile::tempdir().unwrap(), fake, instances).await
    }

    /// Like [`Self::start_fakes`] on an existing home (a restart).
    pub async fn start_fakes_in(
        home: tempfile::TempDir,
        fake: &fake_provider::FakeProvider,
        instances: &[(&str, &str)],
    ) -> Self {
        let mut options = options(home.path());
        options.providers = kiln_server::providers::ProviderSetup::Explicit(
            instances
                .iter()
                .map(
                    |(id, driver)| kiln_server::providers::ProviderInstanceSpec {
                        instance_id: (*id).into(),
                        driver: (*driver).into(),
                        display_name: (*id).into(),
                        instance: fake.instance(id),
                        models: fake_provider::FakeProvider::models(),
                        version: None,
                    },
                )
                .collect(),
        );
        let app = App::open(options).unwrap();
        let registry = app.default_registry();
        let server = app.serve(registry).await.unwrap();
        let base = format!("http://{}", server.local_addr());
        Harness {
            home,
            server,
            base,
            http: reqwest::Client::new(),
        }
    }

    /// Like [`Self::start`] on an existing home (a restart).
    pub async fn start_in(home: tempfile::TempDir) -> Self {
        let app = App::open(options(home.path())).unwrap();
        let registry = app.default_registry();
        let server = app.serve(registry).await.unwrap();
        let base = format!("http://{}", server.local_addr());
        Harness {
            home,
            server,
            base,
            http: reqwest::Client::new(),
        }
    }

    /// Like [`Self::start_fake`] on an existing home (a restart).
    pub async fn start_fake_in(
        home: tempfile::TempDir,
        fake: &fake_provider::FakeProvider,
    ) -> Self {
        Self::start_fake_in_with(home, fake, |_| {}).await
    }

    /// A server whose providers are fake drivers of `kinds`, configured by the settings
    /// (`providerInstances`) as the real ones are.
    pub async fn start_fake_drivers(
        fake: &fake_provider::FakeProvider,
        kinds: &[&'static str],
    ) -> Self {
        Self::start_fake_drivers_in(tempfile::tempdir().unwrap(), fake, kinds).await
    }

    /// Like [`Self::start_fake_drivers`] on an existing home.
    pub async fn start_fake_drivers_in(
        home: tempfile::TempDir,
        fake: &fake_provider::FakeProvider,
        kinds: &[&'static str],
    ) -> Self {
        let drivers = kinds.iter().map(|kind| fake.driver_spec(kind)).collect();
        Self::start_drivers(home, drivers).await
    }

    /// A server on `home` whose providers are `drivers`, configured by the settings.
    pub async fn start_drivers(
        home: tempfile::TempDir,
        drivers: Vec<kiln_server::providers::DriverSpec>,
    ) -> Self {
        let mut options = options(home.path());
        options.providers = kiln_server::providers::ProviderSetup::Drivers(drivers);
        let app = App::open(options).unwrap();
        let registry = app.default_registry();
        let server = app.serve(registry).await.unwrap();
        let base = format!("http://{}", server.local_addr());
        Harness {
            home,
            server,
            base,
            http: reqwest::Client::new(),
        }
    }

    /// Like [`Self::start_fake_in`], with `tweak` applied to the options first.
    pub async fn start_fake_in_with(
        home: tempfile::TempDir,
        fake: &fake_provider::FakeProvider,
        tweak: impl FnOnce(&mut ServerOptions),
    ) -> Self {
        let mut options = options(home.path());
        tweak(&mut options);
        options.providers = kiln_server::providers::ProviderSetup::Explicit(vec![
            kiln_server::providers::ProviderInstanceSpec {
                instance_id: "claudeAgent".into(),
                driver: "claudeAgent".into(),
                display_name: "Fake".into(),
                instance: fake.instance("claudeAgent"),
                models: fake_provider::FakeProvider::models(),
                version: None,
            },
        ]);
        let app = App::open(options).unwrap();
        let registry = app.default_registry();
        let server = app.serve(registry).await.unwrap();
        let base = format!("http://{}", server.local_addr());
        Harness {
            home,
            server,
            base,
            http: reqwest::Client::new(),
        }
    }

    /// A server whose only provider is the fake and whose scheduler reads `scheduler`: a test
    /// clock it moves itself and a tick so long that only the test runs due work.
    pub async fn start_scheduled(
        fake: &fake_provider::FakeProvider,
        scheduler: kiln_server::scheduled_tasks::SchedulerOptions,
    ) -> Self {
        let home = tempfile::tempdir().unwrap();
        let mut options = options(home.path());
        options.scheduler = Some(scheduler);
        options.providers = kiln_server::providers::ProviderSetup::Explicit(vec![
            kiln_server::providers::ProviderInstanceSpec {
                instance_id: "claudeAgent".into(),
                driver: "claudeAgent".into(),
                display_name: "Fake".into(),
                instance: fake.instance("claudeAgent"),
                models: fake_provider::FakeProvider::models(),
                version: None,
            },
        ]);
        let app = App::open(options).unwrap();
        let registry = app.default_registry();
        let server = app.serve(registry).await.unwrap();
        let base = format!("http://{}", server.local_addr());
        Harness {
            home,
            server,
            base,
            http: reqwest::Client::new(),
        }
    }

    /// Stops the server and returns its home directory.
    pub async fn stop(self) -> tempfile::TempDir {
        self.server.shutdown().await;
        self.home
    }

    pub async fn rpc(&self) -> rpc::Rpc {
        rpc::Rpc::new(self.connect_mobile().await)
    }

    /// An RPC connection for a session paired with just these scopes.
    pub async fn rpc_with(&self, scopes: Option<Vec<AuthScope>>) -> rpc::Rpc {
        let code = self.pair(scopes);
        let token = self.exchange(&code).await;
        let ticket = self.ticket(&token).await;
        rpc::Rpc::new(self.connect(&ticket, "").await)
    }

    pub fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }

    /// Mints a pairing code the way `kiln-server auth pairing create` does.
    pub fn pair(&self, scopes: Option<Vec<AuthScope>>) -> String {
        issue_pairing_credential(
            self.home.path(),
            PairingOptions {
                label: Some("test".into()),
                scopes,
                ..PairingOptions::default()
            },
        )
        .unwrap()
        .credential
    }

    pub async fn exchange_raw(&self, code: &str) -> reqwest::Response {
        let form = serde_urlencoded::to_string([
            (
                "grant_type",
                "urn:ietf:params:oauth:grant-type:token-exchange",
            ),
            ("subject_token", code),
            (
                "subject_token_type",
                "urn:t3:params:oauth:token-type:environment-bootstrap",
            ),
            (
                "requested_token_type",
                "urn:ietf:params:oauth:token-type:access_token",
            ),
            ("client_label", "iPhone"),
            ("client_device_type", "mobile"),
            ("client_os", "iOS"),
        ])
        .unwrap();
        self.http
            .post(self.url("/oauth/token"))
            .header("content-type", "application/x-www-form-urlencoded")
            .body(form)
            .send()
            .await
            .unwrap()
    }

    pub async fn exchange(&self, code: &str) -> String {
        let response = self.exchange_raw(code).await;
        assert_eq!(response.status(), 200);
        let body: Value = response.json().await.unwrap();
        body["access_token"].as_str().unwrap().to_owned()
    }

    pub async fn ticket(&self, token: &str) -> String {
        let response = self
            .http
            .post(self.url("/api/auth/websocket-ticket/rpc"))
            .bearer_auth(token)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let body: Value = response.json().await.unwrap();
        body["ticket"].as_str().unwrap().to_owned()
    }

    /// Pairs with the standard scopes and opens `/ws` the way mobile does.
    pub async fn connect_mobile(&self) -> Ws {
        let code = self.pair(None);
        let token = self.exchange(&code).await;
        let ticket = self.ticket(&token).await;
        self.connect(&ticket, "").await
    }

    pub async fn connect(&self, ticket: &str, extra_query: &str) -> Ws {
        let url = format!(
            "ws://{}/ws?wsTicket={ticket}&clientSurface=mobile&clientDeviceType=phone&clientOs=iOS&orchestrationProtocol=2&clientCapabilities=settingsSecretReferences,httpUsageLimitSources{extra_query}",
            self.server.local_addr()
        );
        let (socket, _) = tokio_tungstenite::connect_async(url).await.unwrap();
        Ws {
            socket,
            timeout: TIMEOUT,
        }
    }
}

pub async fn serve(home: &std::path::Path, extend: impl FnOnce(&mut Registry)) -> RunningServer {
    let app = App::open(options(home)).unwrap();
    let mut registry = app.default_registry();
    extend(&mut registry);
    app.serve(registry).await.unwrap()
}

pub struct Ws {
    pub timeout: Duration,
    pub socket: tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
}

impl Ws {
    pub async fn send(&mut self, frame: Value) {
        self.socket
            .send(Message::text(frame.to_string()))
            .await
            .unwrap();
    }

    /// Next text frame, raw.
    pub async fn recv_text(&mut self) -> String {
        loop {
            let message = tokio::time::timeout(self.timeout, self.socket.next())
                .await
                .expect("timed out waiting for a frame")
                .expect("socket closed")
                .unwrap();
            if let Message::Text(text) = message {
                return text.to_string();
            }
        }
    }

    /// Next frame that is not a heartbeat `Pong`.
    pub async fn recv(&mut self) -> Value {
        let deadline = tokio::time::Instant::now() + self.timeout;
        loop {
            let text = tokio::time::timeout_at(deadline, self.recv_text())
                .await
                .expect("timed out waiting for a frame");
            let frame: Value = serde_json::from_str(&text).unwrap();
            if frame != json!({"_tag": "Pong"}) {
                return frame;
            }
        }
    }

    /// Frames (Pongs excluded) that arrive within `window`.
    pub async fn drain(&mut self, window: Duration) -> Vec<Value> {
        let mut frames = Vec::new();
        let deadline = tokio::time::Instant::now() + window;
        while let Ok(Some(Ok(message))) =
            tokio::time::timeout_at(deadline, self.socket.next()).await
        {
            if let Message::Text(text) = message {
                let frame: Value = serde_json::from_str(&text).unwrap();
                if frame != json!({"_tag": "Pong"}) {
                    frames.push(frame);
                }
            }
        }
        frames
    }
}

pub fn ws_schema_validator(def: &str) -> jsonschema::Validator {
    let path = format!(
        "{}/../../docs/reference/schemas/ws-rpc.schema.json",
        env!("CARGO_MANIFEST_DIR")
    );
    let doc: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let schema = json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "$defs": doc["definitions"],
        "$ref": format!("#/$defs/{def}"),
    });
    jsonschema::validator_for(&schema).unwrap()
}

pub fn http_schema_validator(def: &str) -> jsonschema::Validator {
    let path = format!(
        "{}/../../docs/reference/schemas/http-api.schema.json",
        env!("CARGO_MANIFEST_DIR")
    );
    let doc: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let schema = json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "$defs": doc["definitions"],
        "$ref": format!("#/$defs/{def}"),
    });
    jsonschema::validator_for(&schema).unwrap()
}

pub fn fixture(path: &str) -> Value {
    let path = format!(
        "{}/../../docs/reference/fixtures/{path}",
        env!("CARGO_MANIFEST_DIR")
    );
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

/// Whether a thread projection (`orchestration.getThreadProjection`) has settled: no run is queued
/// or going, and no `completed` run still awaits its checkpoint. A run reads `completed` before its
/// capture lands; the capture then adds a turn item, stamps `checkpointId`, moves `updatedAt` and
/// reads the thread's projection. Waiting on `completed` alone races all of that.
///
/// The wire form of the domain's `awaits_checkpoint_capture`, and as narrow: an `interrupted` or
/// `cancelled` run captures only if its provider turn ended, which the projection does not say,
/// so those are not waited on.
pub fn settled(projection: &Value) -> bool {
    let awaits_capture = |run: &Value| {
        run["checkpointId"].is_null()
            && projection["nodes"].as_array().is_some_and(|nodes| {
                nodes.iter().any(|node| {
                    node["id"] == run["rootNodeId"] && !node["checkpointScopeId"].is_null()
                })
            })
    };
    projection["runs"].as_array().is_some_and(|runs| {
        runs.iter().all(|run| match run["status"].as_str() {
            Some("completed") => !awaits_capture(run),
            Some("failed" | "interrupted" | "cancelled" | "rolled_back") => true,
            _ => false,
        })
    })
}

/// The status of each of a thread's runs.
pub fn statuses(thread: &Value) -> Vec<&str> {
    let runs = thread["runs"].as_array().unwrap().iter();
    runs.map(|run| run["status"].as_str().unwrap()).collect()
}

/// The text of each notice in a thread.
pub fn notices(thread: &Value) -> Vec<&str> {
    let items = thread["turnItems"].as_array().unwrap().iter();
    items
        .filter(|item| item["type"] == "system_notice")
        .map(|item| item["message"].as_str().unwrap())
        .collect()
}

/// A git repository with one commit, as a project workspace.
pub fn init_repo() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(dir.path())
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
    };
    git(&["init", "-q", "-b", "main"]);
    git(&["config", "user.email", "t@example.com"]);
    git(&["config", "user.name", "Test"]);
    std::fs::write(dir.path().join("README.md"), "hello\n").unwrap();
    git(&["add", "."]);
    git(&["commit", "-q", "-m", "init"]);
    dir
}
