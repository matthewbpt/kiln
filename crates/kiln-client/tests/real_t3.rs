//! Compatibility against a REAL T3 server (the installed `t3` CLI), isolated in a temp base dir on
//! a free port. Ignored by default: it needs `~/.t3/bin/t3` (override with `T3_CLI`).
//!
//! `cargo test -p kiln-client --test real_t3 -- --ignored --nocapture`
//!
//! Only the child process this test spawns is ever killed.

mod support;

use std::path::PathBuf;
use std::process::{Child, Stdio};
use std::time::Duration;

use kiln_client::pairing::{ClientIdentity, PairingTarget};
use kiln_client::shell::SyncStatus;
use kiln_client::supervisor::ConnectionState;
use kiln_protocol::ids::{CommandId, ThreadId};
use kiln_protocol::orchestration::Command;
use serde_json::{Value, json};
use support::{reconnected, registry, wait_for};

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
        Self::start_in(cli, tempfile::tempdir().unwrap()).await
    }

    /// With every provider's binary `/usr/bin/false`, as the compat tests' own server has
    /// (`support::TestServer`): a run fails without anything from the provider in its thread.
    async fn start_with_stub_providers(cli: PathBuf) -> Self {
        let base_dir = tempfile::tempdir().unwrap();
        let userdata = base_dir.path().join("userdata");
        std::fs::create_dir_all(&userdata).unwrap();
        let stub =
            |driver: &str| json!({"driver": driver, "config": {"binaryPath": "/usr/bin/false"}});
        let settings = json!({
            "providerInstances": {"claudeAgent": stub("claudeAgent"), "codex": stub("codex")}
        });
        std::fs::write(userdata.join("settings.json"), settings.to_string()).unwrap();
        Self::start_in(cli, base_dir).await
    }

    /// With a Claude binary that answers the SDK's control requests and writes down everything
    /// it is sent: what a provider reads, without a provider. The path is the record.
    #[cfg(unix)]
    async fn start_with_recording_claude(cli: PathBuf) -> (Self, PathBuf) {
        use std::os::unix::fs::PermissionsExt as _;
        let base_dir = tempfile::tempdir().unwrap();
        let record = base_dir.path().join("claude-stdin.jsonl");
        let binary = base_dir.path().join("claude");
        let script = format!(
            r#"#!/usr/bin/env python3
import json, sys
if "--version" in sys.argv:
    print("2.1.300 (Claude Code)")
    sys.exit(0)
for line in sys.stdin:
    with open({record:?}, "a") as record:
        record.write(line)
    message = json.loads(line)
    if message.get("type") == "control_request":
        print(json.dumps({{"type": "control_response", "response": {{
            "subtype": "success", "request_id": message["request_id"],
            "response": {{"commands": [], "agents": [], "models": [], "account": {{}},
                         "output_style": "default", "available_output_styles": [],
                         "added": [], "removed": [], "errors": {{}}}}}}}}), flush=True)
"#
        );
        std::fs::write(&binary, script).unwrap();
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
        let userdata = base_dir.path().join("userdata");
        std::fs::create_dir_all(&userdata).unwrap();
        let settings = json!({"providerInstances": {
            "claudeAgent": {"driver": "claudeAgent", "config": {"binaryPath": binary}},
            "codex": {"driver": "codex", "config": {"binaryPath": "/usr/bin/false"}},
        }});
        std::fs::write(userdata.join("settings.json"), settings.to_string()).unwrap();
        (Self::start_in(cli, base_dir).await, record)
    }

    async fn start_in(cli: PathBuf, base_dir: tempfile::TempDir) -> Self {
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
                "kiln-client test",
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
        .call("projects.createNew", json!({"name": "kiln-client compat"}))
        .await
        .expect("projects.createNew");
    let project_id = created["projectId"].as_str().expect("projectId").to_owned();
    wait_for(client.shell(), |s| {
        s.projects
            .contains_key(&kiln_protocol::ids::ProjectId::new(project_id.clone()))
    })
    .await;

    let provider = config
        .providers
        .first()
        .and_then(|p| p.get("instanceId"))
        .and_then(Value::as_str)
        .unwrap_or("claudeAgent")
        .to_owned();
    let thread_id = "kiln-client-compat-thread";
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

/// Attachments against the real server: our client uploads, the real server claims the upload
/// into the thread when the message is sent, and serves the bytes back.
#[tokio::test]
#[ignore = "needs the local t3 install (~/.t3/bin/t3)"]
async fn uploads_and_sends_an_attachment_through_a_real_t3_server() {
    use kiln_client::attachments::OutgoingAttachment;
    use std::sync::Arc;

    let Some(cli) = t3_cli() else {
        eprintln!("skipping: no t3 CLI at ~/.t3/bin/t3 (set T3_CLI)");
        return;
    };
    let server = ReferenceServer::start(cli).await;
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
    wait_for(client.connection_state(), |s| *s == ConnectionState::Ready).await;

    let png: &[u8] =
        b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x01\0\0\0\x01\x08\x06\0\0\0\x1f\x15\xc4\x89";
    let image = client
        .upload_attachment(&OutgoingAttachment {
            name: "pixel.png".into(),
            mime_type: "image/png".into(),
            bytes: Arc::from(png),
        })
        .await
        .expect("uploading to the real server");
    let notes = client
        .upload_attachment(&OutgoingAttachment {
            name: "notes.txt".into(),
            mime_type: "text/plain".into(),
            bytes: Arc::from(&b"hello"[..]),
        })
        .await
        .expect("uploading a file to the real server");
    println!("uploaded: {image:?} {notes:?}");
    assert_eq!(client.fetch_attachment(&image).await.unwrap(), png);

    let created = client
        .call("projects.createNew", json!({"name": "attachments compat"}))
        .await
        .expect("projects.createNew");
    let project_id = created["projectId"].as_str().expect("projectId").to_owned();
    let thread_id = "attachments-compat-thread";
    client
        .call(
            "orchestration.dispatchCommand",
            json!({
                "type": "thread.create", "commandId": "cmd-att-1", "threadId": thread_id,
                "projectId": project_id, "title": "Attachments", "createdBy": "user",
                "creationSource": "web",
                // A model no provider has, so the run fails at once instead of calling one.
                "modelSelection": {"instanceId": "claudeAgent", "model": "kiln-client-compat-no-such-model"},
                "runtimeMode": "approval-required", "interactionMode": "default",
                "branch": null, "worktreePath": null,
            }),
        )
        .await
        .expect("thread.create");
    client
        .call(
            "orchestration.dispatchCommand",
            json!({
                "type": "message.dispatch", "createdBy": "user", "creationSource": "web",
                "commandId": "cmd-att-2", "threadId": thread_id, "messageId": "message-att-1",
                "text": "what is this?", "attachments": [image, notes],
                "dispatchMode": {"type": "start_immediately"},
            }),
        )
        .await
        .expect("message.dispatch with attachments");

    let subscription = client.subscribe_thread(&ThreadId::new(thread_id));
    wait_for(subscription.state(), |s| {
        s.projection
            .as_ref()
            .is_some_and(|p| p.messages.iter().any(|m| m.id.as_str() == "message-att-1"))
    })
    .await;
    let projection = subscription.state().get().projection.unwrap();
    let message = projection
        .messages
        .iter()
        .find(|m| m.id.as_str() == "message-att-1")
        .unwrap();
    println!("claimed: {:?}", message.attachments);
    assert_eq!(message.attachments.len(), 2);
    for (claimed, sent) in message.attachments.iter().zip([&image, &notes]) {
        assert!(!claimed.id.as_str().starts_with("pending-"), "{claimed:?}");
        assert_eq!(
            (&claimed.name, claimed.size_bytes),
            (&sent.name, sent.size_bytes)
        );
    }
    assert_eq!(
        client
            .fetch_attachment(&message.attachments[0])
            .await
            .unwrap(),
        png
    );
}

/// The file viewer's images: `assets.createUrl` for a `workspace-file`, then the signed GET.
#[tokio::test]
#[ignore = "needs the local t3 install (~/.t3/bin/t3)"]
async fn fetches_a_workspace_image_through_a_real_t3_server() {
    use kiln_client::attachments::AttachmentError;

    let Some(cli) = t3_cli() else {
        eprintln!("skipping: no t3 CLI at ~/.t3/bin/t3 (set T3_CLI)");
        return;
    };
    let server = ReferenceServer::start(cli).await;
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
    wait_for(client.connection_state(), |s| *s == ConnectionState::Ready).await;

    let png: &[u8] =
        b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x01\0\0\0\x01\x08\x06\0\0\0\x1f\x15\xc4\x89";
    let workspace = tempfile::tempdir().unwrap();
    std::fs::write(workspace.path().join("pixel.png"), png).unwrap();
    std::fs::write(workspace.path().join("notes.txt"), "hello").unwrap();
    let root = workspace.path().canonicalize().unwrap();
    client
        .call(
            "projects.mutate",
            json!({"type": "project.create", "commandId": "cmd-ws-1", "projectId": "ws-project",
                   "title": "Workspace images", "workspaceRoot": root.display().to_string()}),
        )
        .await
        .expect("project.create");
    client
        .call(
            "orchestration.dispatchCommand",
            json!({
                "type": "thread.create", "commandId": "cmd-ws-2", "threadId": "ws-thread",
                "projectId": "ws-project", "title": "Images", "createdBy": "user",
                "creationSource": "web",
                "modelSelection": {"instanceId": "claudeAgent", "model": "kiln-client-compat-no-such-model"},
                "runtimeMode": "approval-required", "interactionMode": "default",
                "branch": null, "worktreePath": null,
            }),
        )
        .await
        .expect("thread.create");

    assert_eq!(
        client
            .fetch_workspace_image("ws-thread", "pixel.png", 1024)
            .await
            .unwrap(),
        png
    );
    assert_eq!(
        client
            .fetch_workspace_image("ws-thread", "pixel.png", 4)
            .await
            .unwrap_err(),
        AttachmentError::TooLarge(png.len() as u64)
    );
    // A text file is refused in T3's words, as are a missing file and an unknown thread.
    for (thread, path, message) in [
        (
            "ws-thread",
            "notes.txt",
            "Only browser documents and images can be previewed.",
        ),
        ("ws-thread", "gone.png", "Workspace asset was not found."),
        ("nope", "pixel.png", "Failed to resolve workspace context."),
    ] {
        assert_eq!(
            client
                .fetch_workspace_image(thread, path, 1024)
                .await
                .unwrap_err(),
            AttachmentError::Refused(message.into()),
            "{thread} {path}"
        );
    }
}

/// The composer's wire against the real server: the `@` search, the provider's slash commands and
/// skills in the config, and the queue commands (`queue_after_active`, `queued-run.edit`,
/// `.cancel`, `.start`, a steer sent to an idle thread).
#[tokio::test]
#[ignore = "needs the local t3 install (~/.t3/bin/t3)"]
async fn composer_commands_and_queue_run_against_a_real_t3_server() {
    let Some(cli) = t3_cli() else {
        eprintln!("skipping: no t3 CLI at ~/.t3/bin/t3 (set T3_CLI)");
        return;
    };
    let server = ReferenceServer::start(cli).await;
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
    wait_for(client.connection_state(), |s| *s == ConnectionState::Ready).await;

    // Providers: slashCommands / skills are arrays on every provider.
    let usage: kiln_protocol::usage::UsageSummary = serde_json::from_value(
        client.call("server.getUsageSummary", json!({
            "sinceDay":"2026-12-01","untilDay":"2026-12-15","timeZone":"UTC","awaitRefresh":true
        })).await.unwrap()
    ).unwrap();
    assert!(usage.contract_version >= kiln_protocol::usage::USAGE_MERGE_COMPATIBLE_SINCE);
    let config = client.call("server.getConfig", json!({})).await.unwrap();
    for provider in config["providers"].as_array().unwrap() {
        println!(
            "provider {} slashCommands={} skills={}",
            provider["instanceId"],
            provider["slashCommands"].as_array().map_or(0, Vec::len),
            provider["skills"].as_array().map_or(0, Vec::len)
        );
        assert!(provider["slashCommands"].is_array());
        assert!(provider["skills"].is_array());
    }

    // A project with a few files to search.
    let workspace = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(workspace.path().join("src")).unwrap();
    std::fs::write(workspace.path().join("src/main.rs"), "fn main() {}").unwrap();
    std::fs::write(workspace.path().join("README.md"), "# hi").unwrap();
    let search = client
        .call(
            "projects.searchEntries",
            json!({"cwd": workspace.path().to_str().unwrap(), "query": "", "limit": 80}),
        )
        .await;
    println!("searchEntries: {search:?}");

    let created = client
        .call("projects.createNew", json!({"name": "composer compat"}))
        .await
        .expect("projects.createNew");
    let project_id = created["projectId"].as_str().expect("projectId").to_owned();
    let thread_id = "composer-compat-thread";
    client
        .call(
            "orchestration.dispatchCommand",
            json!({
                "type": "thread.create", "commandId": "cmd-q-1", "threadId": thread_id,
                "projectId": project_id, "title": "Queue", "createdBy": "user",
                "creationSource": "web",
                // A model no provider has, so every run fails at once instead of calling one.
                "modelSelection": {"instanceId": "claudeAgent", "model": "kiln-client-compat-no-such-model"},
                "runtimeMode": "approval-required", "interactionMode": "default",
                "branch": null, "worktreePath": null,
            }),
        )
        .await
        .expect("thread.create");
    let dispatch = |id: &'static str, message: &'static str, text: &'static str, extra: Value| {
        let client = &client;
        async move {
            let mut command = json!({
                "type": "message.dispatch", "createdBy": "user", "creationSource": "web",
                "commandId": id, "threadId": thread_id, "messageId": message, "text": text,
                "attachments": [],
            });
            command
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            client
                .call("orchestration.dispatchCommand", command)
                .await
                .unwrap_or_else(|e| panic!("{id}: {e:?}"))
        }
    };
    // The first run fails at once, which holds whatever is queued behind it.
    dispatch(
        "cmd-q-2",
        "message-q-1",
        "first",
        json!({"deliveryIntent": "auto", "dispatchMode": {"type": "start_immediately"}}),
    )
    .await;
    let subscription = client.subscribe_thread(&ThreadId::new(thread_id));
    wait_for(subscription.state(), |s| {
        s.projection.as_ref().is_some_and(|p| {
            p.runs
                .iter()
                .any(|r| r.status == kiln_protocol::orchestration::RunStatus::Failed)
        })
    })
    .await;
    // Queued the way the composer queues: no intent, `queue_after_active`.
    dispatch(
        "cmd-q-3",
        "message-q-2",
        "queued one",
        json!({"dispatchMode": {"type": "queue_after_active"}}),
    )
    .await;
    // A steer sent while nothing is running starts a new turn (deliveryIntent steer).
    dispatch(
        "cmd-q-4",
        "message-q-3",
        "steered",
        json!({"deliveryIntent": "steer", "dispatchMode": {"type": "start_immediately"}}),
    )
    .await;
    let projection = subscription.state().get().projection.unwrap();
    for run in &projection.runs {
        println!(
            "run {} status={:?} queuePosition={:?} queueHeld={:?}",
            run.id.as_str(),
            run.status,
            run.queue_position,
            run.queue_held
        );
    }
}

#[tokio::test]
#[ignore = "needs the local t3 install (~/.t3/bin/t3)"]
async fn thread_search_answers_as_a_real_t3_server_does() {
    let Some(cli) = t3_cli() else {
        eprintln!("skipping: no t3 CLI at ~/.t3/bin/t3 (set T3_CLI)");
        return;
    };
    // Stubbed as ours is: a real provider would answer the unknown model in the thread, and the
    // searches would count its message.
    let server = ReferenceServer::start_with_stub_providers(cli).await;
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
    wait_for(client.connection_state(), |s| *s == ConnectionState::Ready).await;
    support::search::seed(&client).await;
    let answers = support::search::answers(&client).await;
    let config = client.call("server.getConfig", json!({})).await.unwrap();
    println!("CONFIG-FEATURES {}", config["features"]);
    let opens = support::search::open_from_search(&client, "  Fix  SIDEBAR ").await;
    println!("OPENS-AFTER-PICK {opens}");
    let opens = support::search::open_from_search(&client, "cafe").await;
    println!("OPENS-AFTER-SECOND {opens}");
    println!(
        "SEARCH-ANSWERS {}",
        serde_json::to_string_pretty(&answers).unwrap()
    );
    if let Ok(path) = std::env::var("T3_CAPTURE_SEARCH") {
        std::fs::write(path, serde_json::to_string_pretty(&answers).unwrap()).unwrap();
    }
}

/// A quote of a response, alone and beside terminal output, a comment on a diff, and requests to
/// fix a pull request's check, review thread and review: a real server keeps the message as sent,
/// and what its provider reads is what [`project_for_provider`] makes of it.
///
/// [`project_for_provider`]: kiln_protocol::composer_context::project_for_provider
#[cfg(unix)]
#[tokio::test]
#[ignore = "needs the local t3 install (~/.t3/bin/t3)"]
async fn quotes_and_excerpts_round_trip_and_expand_as_a_real_t3_server_does() {
    use kiln_protocol::assistant_citation::{AssistantCitation, collect};
    use kiln_protocol::composer_context::project_for_provider;

    let Some(cli) = t3_cli() else {
        eprintln!("skipping: no t3 CLI at ~/.t3/bin/t3 (set T3_CLI)");
        return;
    };
    let (server, record) = ReferenceServer::start_with_recording_claude(cli).await;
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
    wait_for(client.connection_state(), |s| *s == ConnectionState::Ready).await;
    let created = client
        .call("projects.createNew", json!({"name": "citation compat"}))
        .await
        .expect("projects.createNew");
    let project_id = created["projectId"].as_str().expect("projectId").to_owned();

    let rendered = "Café 🦀: use (a) <mutex> & \"lock\" it [now]!\nThen go.";
    let start = rendered.find("🦀").unwrap();
    let end = rendered.find("\nThen").unwrap();
    let quote = AssistantCitation::from_selection(
        client.environment_id().as_str(),
        "cited-thread",
        "cited message/1",
        rendered,
        start..end,
    )
    .unwrap()
    .with_comment("Why <this>?\n\"Really\" & how");
    let marker = quote.marker();
    let link = "[Build lines 12-13](t3-context://v1/terminal/terminal_abc)";
    let context = json!({"version": 1, "records": [{
        "version": 1, "kind": "terminal", "contextId": "terminal_abc",
        "label": "Build lines 12-13", "terminalId": "term-1", "terminalLabel": "Build",
        "lineStart": 12, "lineEnd": 13, "text": "error: one\nerror: <two>",
    }]});
    use kiln_protocol::composer_context::review_comment::{ExcerptLine, LineChange, ReviewComment};
    let line = |change, old, new, content: &str| ExcerptLine {
        change,
        old,
        new,
        content: content.to_owned(),
    };
    let review = ReviewComment::on_lines(
        "4f2a",
        ("turn:2", "Turn 2"),
        "src/a \"b\" & <c>.ts",
        &[
            line(LineChange::Removed, 2, 2, "two </context>"),
            line(LineChange::Added, 3, 2, "\tTWO  "),
            line(LineChange::Context, 30, 30, ""),
        ],
        0..=2,
        "\n Keep </t3_context>\n\n  this. \n",
    )
    .unwrap();
    let review_text = format!("About {}: do {}", review.reference(), review.reference());
    let review_context = json!({"version": 1, "records": [review.record()]});
    use kiln_protocol::composer_context::pull_request_fix::PullRequestContext;
    let pull_request = PullRequestContext {
        number: 42,
        title: "Fix <!-- the --> \"sidebar\" </context>".to_owned(),
        url: "https://github.com/pingdotgg/t3code/pull/42".to_owned(),
        head_branch: "feat/page".to_owned(),
        base_branch: "main".to_owned(),
        state: kiln_protocol::orchestration::PullRequestState::Open,
        is_draft: true,
    };
    let fix = pull_request.fix_check("Linux", Some("Failing after 3m"));
    let fix_records: Vec<Value> = fix.attachments.iter().map(|a| a.record()).collect();
    let said = |id: &str, author: Value, body: &str| {
        json!({
            "id": id, "author": author, "body": body, "createdAt": "2026-12-01T10:00:00Z",
            "url": null,
        })
    };
    let octo = json!({"login": "octo", "name": null, "avatarUrl": null});
    let thread = |id: &str, path: &str, line: Value, side: &str| {
        serde_json::from_value(json!({
            "id": id, "path": path, "line": line, "side": side, "isResolved": false,
            "isOutdated": line.is_null(),
            "comments": [
                said("c1", octo.clone(), "<!-- bot -->\nPass </t3_context> & \"it\" in.\n\n    code"),
                said("c2", Value::Null, &"🦀 long ".repeat(400)),
            ],
        }))
        .unwrap()
    };
    let mut review = said("r1", octo.clone(), "Add a <test>.\n\n<!-- bot -->\n- one");
    review["kind"] = "review".into();
    review["path"] = Value::Null;
    review["reviewState"] = "CHANGES_REQUESTED".into();
    let on_line = thread(
        "PRRT_kwDOABCDEF4abcde",
        "src/a \"b\" & <c>.ts",
        7.into(),
        "left",
    );
    let outdated = thread("PRRT_2", "Makefile", Value::Null, "right");
    let mut comments_text = "Keep it small.".to_owned();
    let mut comments_records = Vec::new();
    for handoff in [
        pull_request.fix_thread(&on_line),
        pull_request.fix_review(&serde_json::from_value(review).unwrap()),
        pull_request.fix_thread(&outdated),
    ] {
        comments_text = handoff.add_to(&comments_text);
        for record in handoff.attachments.iter().map(ReviewComment::record) {
            if !comments_records.contains(&record) {
                comments_records.push(record);
            }
        }
    }
    assert_eq!(comments_records.len(), 3);
    let messages = [
        ("review", review_text, Some(review_context)),
        (
            "fix",
            fix.add_to("Keep it small."),
            Some(json!({"version": 1, "records": fix_records})),
        ),
        (
            "fix-comments",
            comments_text,
            Some(json!({"version": 1, "records": comments_records})),
        ),
        ("alone", format!("{marker} and again {marker}."), None),
        (
            "both",
            format!("Does {link} follow from {marker}?"),
            Some(context),
        ),
    ];
    for (name, text, context) in &messages {
        let thread = format!("citation-{name}");
        client
            .call(
                "orchestration.dispatchCommand",
                json!({
                    "type": "thread.create", "commandId": format!("c-{name}"),
                    "threadId": thread, "projectId": project_id, "title": "Citations",
                    "createdBy": "user", "creationSource": "web",
                    "modelSelection": {"instanceId": "claudeAgent", "model": "claude-sonnet-5"},
                    "runtimeMode": "approval-required", "interactionMode": "default",
                    "branch": null, "worktreePath": null,
                }),
            )
            .await
            .expect("thread.create");
        let mut command = json!({
            "type": "message.dispatch", "createdBy": "user", "creationSource": "web",
            "commandId": format!("m-{name}"), "threadId": thread,
            "messageId": format!("message-{name}"), "text": text, "attachments": [],
            "dispatchMode": {"type": "start_immediately"},
        });
        if let Some(context) = context {
            command["context"] = context.clone();
        }
        client
            .call("orchestration.dispatchCommand", command)
            .await
            .expect("message.dispatch");

        let subscription = client.subscribe_thread(&ThreadId::new(&*thread));
        wait_for(subscription.state(), |s| {
            s.projection
                .as_ref()
                .is_some_and(|p| !p.messages.is_empty())
        })
        .await;
        let projection = subscription.state().get().projection.unwrap();
        let stored = &projection.messages[0];
        assert_eq!(&stored.text, text);
        assert_eq!(&stored.context, context);
        assert!(collect(&stored.text).iter().all(|c| c.citation == quote));

        let expected = project_for_provider(text, context.as_ref());
        let mut read = Vec::new();
        for _ in 0..60 {
            read = std::fs::read_to_string(&record)
                .unwrap_or_default()
                .lines()
                .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                .filter(|line| line["type"] == "user")
                .map(|line| match &line["message"]["content"] {
                    Value::String(text) => text.clone(),
                    blocks => blocks[0]["text"].as_str().unwrap_or_default().to_owned(),
                })
                .collect();
            if read.iter().any(|text| text.contains(&expected)) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        assert!(
            read.iter().any(|text| text.contains(&expected)),
            "{name}: the provider read {read:#?}\nnot {expected:#?}"
        );
    }
}
