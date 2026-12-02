//! Reading a REAL T3 server's thread through one of our servers that links to it
//! (`peerLinks.subscribeThread`): the real server sends the bounded snapshot, our relay passes it
//! on, and the client decodes it. Ignored by default: it needs `~/.t3/bin/t3` (override with
//! `T3_CLI`). Only the child this test spawns is ever killed.
//!
//! `cargo test -p kiln-client --test real_t3_linked -- --ignored --nocapture`

mod support;

use std::path::PathBuf;
use std::process::{Child, Stdio};
use std::time::Duration;

use kiln_client::linked::ReadFailure;
use kiln_client::pairing::{ClientIdentity, PairingTarget};
use kiln_client::shell::SyncStatus;
use kiln_client::supervisor::ConnectionState;
use kiln_protocol::ids::ThreadId;
use serde_json::{Value, json};
use support::{TestServer, registry, wait_for};

struct Reference {
    child: Child,
    base_dir: tempfile::TempDir,
    cli: PathBuf,
    port: u16,
}

impl Reference {
    async fn start(cli: PathBuf) -> Self {
        let base_dir = tempfile::tempdir().unwrap();
        // Links are off in a fresh install: the relay route answers 403 until they are on.
        std::fs::create_dir_all(base_dir.path().join("userdata")).unwrap();
        std::fs::write(
            base_dir.path().join("userdata/settings.json"),
            r#"{"linkedEnvironmentsEnabled": true}"#,
        )
        .unwrap();
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let child = std::process::Command::new(&cli)
            .args(["serve", "--base-dir"])
            .arg(base_dir.path())
            .args(["--port", &port.to_string(), "--no-browser"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawning the reference t3 server");
        let server = Reference {
            child,
            base_dir,
            cli,
            port,
        };
        let http = reqwest::Client::new();
        let url = format!("http://127.0.0.1:{port}/.well-known/t3/environment");
        for _ in 0..120 {
            if http
                .get(&url)
                .send()
                .await
                .is_ok_and(|r| r.status().is_success())
            {
                return server;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        panic!("the reference server did not come up on port {port}");
    }

    fn pairing_code(&self) -> String {
        let output = std::process::Command::new(&self.cli)
            .args(["auth", "pairing", "create", "--json", "--base-dir"])
            .arg(self.base_dir.path())
            .output()
            .expect("minting a pairing code with the t3 CLI");
        assert!(output.status.success());
        let body: Value = serde_json::from_slice(&output.stdout).unwrap();
        body["credential"].as_str().unwrap().to_owned()
    }
}

impl Drop for Reference {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[tokio::test]
#[ignore = "needs the local t3 install (~/.t3/bin/t3)"]
async fn a_real_t3_threads_are_read_through_our_relay() {
    let cli = std::env::var_os("T3_CLI")
        .map(PathBuf::from)
        .or_else(|| std::env::home_dir().map(|home| home.join(".t3/bin/t3")))
        .filter(|path| path.exists());
    let Some(cli) = cli else {
        eprintln!("skipping: no t3 CLI at ~/.t3/bin/t3 (set T3_CLI)");
        return;
    };
    let real = Reference::start(cli).await;
    let registry = registry();

    // The real server gets a project and a thread with a message of its own.
    let direct = registry
        .pair(
            &PairingTarget::from_host_and_code(
                &format!("127.0.0.1:{}", real.port),
                &real.pairing_code(),
            )
            .unwrap(),
            &ClientIdentity::default(),
        )
        .await
        .expect("pairing with the real server");
    wait_for(direct.connection_state(), |s| *s == ConnectionState::Ready).await;
    let real_env = direct.environment_id();
    let config = direct.config().get().unwrap();
    let provider = config.providers[0]["instanceId"]
        .as_str()
        .unwrap_or("claudeAgent")
        .to_owned();
    let created = direct
        .call("projects.createNew", json!({"name": "linked read"}))
        .await
        .unwrap();
    direct
        .call(
            "orchestration.dispatchCommand",
            json!({
                "type": "thread.create", "commandId": "cmd-linked-1",
                "threadId": "linked-read-thread",
                "projectId": created["projectId"],
                "title": "Thread on the real server", "createdBy": "user", "creationSource": "web",
                "modelSelection": {"instanceId": provider, "model": "claude-sonnet-4-5"},
                "runtimeMode": "approval-required", "interactionMode": "default",
                "branch": null, "worktreePath": null,
            }),
        )
        .await
        .expect("thread.create");

    // One of our servers links to it, and a client of ours reads the thread through that one.
    let ours = TestServer::start().await;
    let client = registry
        .pair(
            &PairingTarget::from_host_and_code(&ours.addr.to_string(), &ours.pairing_code())
                .unwrap(),
            &ClientIdentity::default(),
        )
        .await
        .unwrap();
    wait_for(client.connection_state(), |s| *s == ConnectionState::Ready).await;
    let link = client
        .call(
            "peerLinks.link",
            json!({"url": format!("http://127.0.0.1:{}", real.port),
                   "pairingCode": real.pairing_code(), "access": "read-only"}),
        )
        .await
        .expect("linking to the real server");
    assert_eq!(link["environmentId"], real_env.as_str());

    let thread = client.subscribe_linked_thread(&real_env, &ThreadId::new("linked-read-thread"));
    wait_for(thread.state(), |s| {
        s.status == SyncStatus::Live || s.error.is_some()
    })
    .await;
    {
        let state = thread.state().read();
        assert!(state.error.is_none(), "{:?}", state.error);
        let projection = state.projection.as_ref().expect("the bounded snapshot");
        assert_eq!(projection.thread.title, "Thread on the real server");
        println!(
            "relayed snapshot @{}: cursor {:?}, {} rows",
            state.sequence,
            state.history_cursor,
            projection.visible_turn_items.len()
        );
    }

    // A thread that is not there is said so, by the real server's own refusal.
    let missing = client.subscribe_linked_thread(&real_env, &ThreadId::new("never-existed"));
    wait_for(missing.state(), |s| s.error.is_some()).await;
    assert_eq!(
        missing.state().read().error.as_ref().unwrap().reason,
        ReadFailure::ThreadNotFound
    );
}
