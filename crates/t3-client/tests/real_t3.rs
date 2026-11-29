//! Compatibility against a REAL T3 server (the installed `t3` CLI), isolated in a temp base dir on
//! a free port. Ignored by default: it needs `~/.t3/bin/t3` (override with `T3_CLI`).
//!
//! `cargo test -p t3-client --test real_t3 -- --ignored --nocapture`
//!
//! Only the child process this test spawns is ever killed.

mod support;

use std::path::PathBuf;
use std::process::{Child, Stdio};
use std::time::Duration;

use serde_json::{Value, json};
use support::{reconnected, registry, wait_for};
use t3_client::pairing::{ClientIdentity, PairingTarget};
use t3_client::shell::SyncStatus;
use t3_client::supervisor::ConnectionState;
use t3_protocol::ids::{CommandId, ThreadId};
use t3_protocol::orchestration::Command;

fn t3_cli() -> Option<PathBuf> {
    let path = std::env::var_os("T3_CLI")
        .map(PathBuf::from)
        .or_else(|| std::env::home_dir().map(|home| home.join(".t3/bin/t3")))?;
    path.exists().then_some(path)
}

struct ReferenceServer {
    child: Child,
    base_dir: tempfile::TempDir,
    cli: PathBuf,
    port: u16,
}

impl ReferenceServer {
    async fn start(cli: PathBuf) -> Self {
        let base_dir = tempfile::tempdir().unwrap();
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let child = Self::spawn(&cli, base_dir.path(), port);
        let server = ReferenceServer {
            child,
            base_dir,
            cli,
            port,
        };
        server.wait_until_up().await;
        server
    }

    fn spawn(cli: &std::path::Path, base_dir: &std::path::Path, port: u16) -> Child {
        std::process::Command::new(cli)
            .args(["serve", "--base-dir"])
            .arg(base_dir)
            .args(["--port", &port.to_string(), "--no-browser"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawning the reference t3 server")
    }

    async fn wait_until_up(&self) {
        let http = reqwest::Client::new();
        let url = format!("http://127.0.0.1:{}/.well-known/t3/environment", self.port);
        for _ in 0..120 {
            if http
                .get(&url)
                .send()
                .await
                .is_ok_and(|r| r.status().is_success())
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        panic!("the reference server did not come up on port {}", self.port);
    }

    /// Kills our child and starts a new one on the same base dir and port.
    async fn restart(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        self.child = Self::spawn(&self.cli, self.base_dir.path(), self.port);
        self.wait_until_up().await;
    }

    fn pairing_code(&self) -> String {
        let output = std::process::Command::new(&self.cli)
            .args([
                "auth",
                "pairing",
                "create",
                "--json",
                "--label",
                "t3-client test",
                "--base-dir",
            ])
            .arg(self.base_dir.path())
            .output()
            .expect("minting a pairing code with the t3 CLI");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let body: Value = serde_json::from_slice(&output.stdout).expect("--json output");
        body["credential"].as_str().expect("credential").to_owned()
    }
}

impl Drop for ReferenceServer {
    fn drop(&mut self) {
        // Our own child only, by handle: never by name.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[tokio::test]
#[ignore = "needs the local t3 install (~/.t3/bin/t3)"]
async fn pairs_with_a_real_t3_server_reaches_ready_and_decodes_its_shell() {
    let Some(cli) = t3_cli() else {
        eprintln!("skipping: no t3 CLI at ~/.t3/bin/t3 (set T3_CLI)");
        return;
    };
    let mut server = ReferenceServer::start(cli).await;
    let registry = registry();
    let target = PairingTarget::from_host_and_code(
        &format!("127.0.0.1:{}", server.port),
        &server.pairing_code(),
    )
    .unwrap();
    let client = registry
        .pair(&target, &ClientIdentity::default())
        .await
        .expect("pairing with the real server");

    // Ready only after the first subscribeServerConfig snapshot, which decoded with our types.
    wait_for(client.connection_state(), |s| {
        matches!(
            s,
            ConnectionState::Ready | ConnectionState::AuthFailed { .. }
        ) || matches!(s, ConnectionState::Backoff { .. })
    })
    .await;
    assert_eq!(client.connection_state().get(), ConnectionState::Ready);
    let config = client.config().get().expect("config snapshot");
    assert_eq!(config.environment.environment_id, client.environment_id());
    println!(
        "real server {} v{} (protocol {:?})",
        config.environment.label,
        config.environment.server_version,
        config.environment.orchestration_protocol_version
    );

    // The shell snapshot decodes and the stream catches up.
    wait_for(client.shell(), |s| {
        s.status == SyncStatus::Live || s.error.is_some()
    })
    .await;
    let shell = client.shell().get();
    assert_eq!(shell.error, None, "shell stream failed to decode");
    assert!(shell.cursor.is_some());
    println!(
        "shell snapshot @{:?}: {} projects, {} threads",
        shell.cursor,
        shell.projects.len(),
        shell.threads.len()
    );

    // A richer decode: make a project and a thread, then watch both arrive and open the thread.
    let created = client
        .call("projects.createNew", json!({"name": "t3-client compat"}))
        .await
        .expect("projects.createNew");
    let project_id = created["projectId"].as_str().expect("projectId").to_owned();
    wait_for(client.shell(), |s| {
        s.projects
            .contains_key(&t3_protocol::ids::ProjectId::new(project_id.clone()))
    })
    .await;

    let provider = config
        .providers
        .first()
        .and_then(|p| p.get("instanceId"))
        .and_then(Value::as_str)
        .unwrap_or("claudeAgent")
        .to_owned();
    let thread_id = "t3-client-compat-thread";
    let sequence = client
        .call(
            "orchestration.dispatchCommand",
            json!({
                "type": "thread.create",
                "commandId": "cmd-compat-1",
                "threadId": thread_id,
                "projectId": project_id,
                "title": "Compat thread",
                "createdBy": "user",
                "creationSource": "web",
                "modelSelection": {"instanceId": provider, "model": "claude-sonnet-4-5"},
                "runtimeMode": "approval-required",
                "interactionMode": "default",
                "branch": null,
                "worktreePath": null,
            }),
        )
        .await
        .expect("thread.create");
    println!("thread.create committed at {sequence}");

    wait_for(client.shell(), |s| {
        s.threads.contains_key(&ThreadId::new(thread_id))
    })
    .await;
    let subscription = client.subscribe_thread(&ThreadId::new(thread_id));
    wait_for(subscription.state(), |s| {
        s.status == SyncStatus::Live || s.error.is_some()
    })
    .await;
    let thread = subscription.state().get();
    assert_eq!(thread.error, None, "thread stream failed to decode");
    let projection = thread.projection.expect("thread snapshot");
    assert_eq!(projection.thread.title, "Compat thread");
    println!("thread snapshot @{:?} decoded", thread.cursor);

    // A rename arrives as an event on the open subscription and is applied by the reducer.
    let renamed = client
        .dispatch(
            &serde_json::from_value::<Command>(json!({
                "type": "thread.metadata.update",
                "commandId": CommandId::new("cmd-compat-2"),
                "threadId": thread_id,
                "title": "Renamed",
            }))
            .expect("a valid command"),
        )
        .await
        .expect("thread.metadata.update");
    wait_for(subscription.state(), |s| {
        s.projection
            .as_ref()
            .is_some_and(|p| p.thread.title == "Renamed")
    })
    .await;
    assert!(subscription.state().get().cursor >= Some(renamed.sequence));
    wait_for(client.shell(), |s| {
        s.threads
            .get(&ThreadId::new(thread_id))
            .is_some_and(|t| t.title == "Renamed")
    })
    .await;
    println!("live rename applied to the thread projection and the shell");

    // Kill the server and start it again over the same data: the supervisor reconnects with the
    // stored token and both streams resume from their cursors (or accept a fresh snapshot).
    let shell_cursor = client.shell().get().cursor;
    let thread_cursor = subscription.state().get().cursor;
    let old = client.session().unwrap();
    server.restart().await;
    reconnected(&client, &old).await;
    wait_for(client.shell(), |s| {
        s.status == SyncStatus::Live || s.error.is_some()
    })
    .await;
    wait_for(subscription.state(), |s| {
        s.status == SyncStatus::Live || s.error.is_some()
    })
    .await;
    let shell = client.shell().get();
    let thread = subscription.state().get();
    println!(
        "after restart: shell cursor {:?} projects {} threads {:?}; thread error {:?} cursor {:?}",
        shell.cursor,
        shell.projects.len(),
        shell.threads.keys().collect::<Vec<_>>(),
        thread.error,
        thread.cursor
    );
    assert_eq!(shell.error, None);
    assert_eq!(thread.error, None);
    assert!(shell.cursor >= shell_cursor && thread.cursor >= thread_cursor);
    // The real server answers a shell resume with a full snapshot (the fallback we accept), and
    // that snapshot omits a thread with no items yet, so only the project is asserted.
    assert_eq!(shell.projects.len(), 1);
    assert_eq!(thread.projection.unwrap().thread.title, "Renamed");
    println!(
        "after restart: shell cursor {shell_cursor:?} -> {:?}, thread cursor {thread_cursor:?} -> {:?}",
        shell.cursor, thread.cursor
    );
}
