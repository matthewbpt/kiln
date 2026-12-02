//! Issue tracking against a REAL T3 server: links an issue to a thread, reads it back through
//! `issues.*` and watches what the shell and thread streams carry. Ignored by default (needs the
//! local `t3` install, `git`, and a signed-in `gh` for the read-only issue reads).
//!
//! `T3_CAPTURE_DIR=/some/dir cargo test -p kiln-client --test real_t3_issues -- --ignored --nocapture`
//!
//! The issue read is of a public repository's existing issue; nothing is created or edited
//! there. Only the child process this test spawns is ever killed.

mod support;

use std::path::PathBuf;
use std::process::{Child, Stdio};
use std::time::Duration;

use kiln_client::pairing::{ClientIdentity, PairingTarget};
use kiln_client::shell::SyncStatus;
use kiln_client::supervisor::ConnectionState;
use kiln_protocol::ids::ThreadId;
use serde_json::{Value, json};
use support::wait_for;

const REMOTE: &str = "https://github.com/pingdotgg/t3code.git";
const ISSUE_URL: &str = "https://github.com/pingdotgg/t3code/issues/46825";

fn t3_cli() -> Option<PathBuf> {
    let path = std::env::var_os("T3_CLI")
        .map(PathBuf::from)
        .or_else(|| std::env::home_dir().map(|home| home.join(".t3/bin/t3")))?;
    path.exists().then_some(path)
}

struct Reference {
    child: Child,
    base_dir: tempfile::TempDir,
    cli: PathBuf,
    port: u16,
}

impl Reference {
    async fn start(cli: PathBuf) -> Self {
        let base_dir = tempfile::tempdir().unwrap();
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
            .expect("minting a pairing code");
        let body: Value = serde_json::from_slice(&output.stdout).expect("--json output");
        body["credential"].as_str().expect("credential").to_owned()
    }
}

impl Drop for Reference {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn capture(name: &str, value: &Value) {
    println!("{name}: {value}");
    if let Some(dir) = std::env::var_os("T3_CAPTURE_DIR") {
        let path = PathBuf::from(dir).join(format!("{name}.json"));
        std::fs::write(path, serde_json::to_string_pretty(value).unwrap()).unwrap();
    }
}

#[tokio::test]
#[ignore = "needs the local t3 install (~/.t3/bin/t3), git and a signed-in gh"]
async fn a_linked_issue_reads_back_through_the_issues_rpcs() {
    let Some(cli) = t3_cli() else {
        eprintln!("skipping: no t3 CLI at ~/.t3/bin/t3 (set T3_CLI)");
        return;
    };
    let server = Reference::start(cli).await;
    let registry = support::registry();
    let target = PairingTarget::from_host_and_code(
        &format!("127.0.0.1:{}", server.port),
        &server.pairing_code(),
    )
    .unwrap();
    let client = registry
        .pair(&target, &ClientIdentity::default())
        .await
        .expect("pairing");
    wait_for(client.connection_state(), |s| {
        matches!(s, ConnectionState::Ready)
    })
    .await;
    let config = client.config().get().expect("config");
    capture(
        "environment_capabilities",
        &serde_json::to_value(&config.environment.capabilities).unwrap(),
    );
    wait_for(client.shell(), |s| s.status == SyncStatus::Live).await;

    // A project whose folder is a git checkout with a GitHub remote, so its issues resolve.
    let checkout = tempfile::tempdir().unwrap();
    for args in [vec!["init", "-q"], vec!["remote", "add", "origin", REMOTE]] {
        let status = std::process::Command::new("git")
            .arg("-C")
            .arg(checkout.path())
            .args(&args)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    }
    let project_id = "issues-project".to_owned();
    client
        .call(
            "projects.mutate",
            json!({"type": "project.create", "commandId": "cmd-issues-0", "projectId": project_id,
                "title": "issues oracle", "workspaceRoot": checkout.path().display().to_string()}),
        )
        .await
        .expect("project.create");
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
    client
        .call(
            "orchestration.dispatchCommand",
            json!({
                "type": "thread.create", "commandId": "cmd-issues-1", "threadId": "issues-thread",
                "projectId": project_id, "title": "Issues thread", "createdBy": "user",
                "creationSource": "web",
                "modelSelection": {"instanceId": provider, "model": "claude-sonnet-4-5"},
                "runtimeMode": "approval-required", "interactionMode": "default",
                "branch": null, "worktreePath": null,
            }),
        )
        .await
        .expect("thread.create");
    wait_for(client.shell(), |s| {
        s.threads.contains_key(&ThreadId::new("issues-thread"))
    })
    .await;

    let reference = json!({
        "projectId": project_id, "tracker": "github", "host": "github.com",
        "scope": "pingdotgg/t3code", "key": "46825",
    });
    let detail = client
        .call("issues.detail", reference.clone())
        .await
        .expect("issues.detail");
    capture("issues_detail", &detail);

    let link_command = json!({
        "type": "thread.issue.link", "commandId": "cmd-issues-2", "threadId": "issues-thread",
        "tracker": "github", "host": "github.com", "scope": "pingdotgg/t3code", "key": "46825",
        "projectId": project_id, "url": ISSUE_URL,
        "displayKey": detail["displayKey"], "title": detail["title"], "source": "manual",
    });
    client
        .call("orchestration.dispatchCommand", link_command)
        .await
        .expect("thread.issue.link");
    wait_for(client.shell(), |s| {
        s.threads
            .get(&ThreadId::new("issues-thread"))
            .is_some_and(|t| t.issues.as_ref().is_some_and(|i| !i.is_empty()))
    })
    .await;
    let shell = client.shell().get();
    let thread = shell.threads.get(&ThreadId::new("issues-thread")).unwrap();
    capture(
        "shell_issues",
        &serde_json::to_value(&thread.issues).unwrap(),
    );

    let linked = client
        .call(
            "issues.linkedThreads",
            json!({"tracker": "github", "host": "github.com", "scope": "pingdotgg/t3code", "key": "46825"}),
        )
        .await
        .expect("issues.linkedThreads");
    capture("issues_linked_threads", &linked);

    let listed = client
        .call(
            "issues.list",
            json!({"state": "open", "projectId": project_id, "limit": 2}),
        )
        .await
        .expect("issues.list");
    capture("issues_list", &listed);

    let missing = client
        .call(
            "issues.detail",
            json!({"projectId": project_id, "tracker": "github", "host": "github.com",
                "scope": "pingdotgg/t3code", "key": "999999999"}),
        )
        .await;
    capture(
        "issues_detail_missing",
        &json!({"error": format!("{missing:?}")}),
    );
    let comments = client
        .call(
            "issues.comments",
            json!({
            "projectId": project_id, "tracker": "github", "host": "github.com",
            "scope": "pingdotgg/t3code", "key": "46825", "cursor": "x"}),
        )
        .await;
    capture(
        "issues_comments_bad_cursor",
        &json!({"result": format!("{comments:?}")}),
    );

    // Optionally keep the server up so its `/mcp` issue tools can be driven from outside.
    if let Some(seconds) = std::env::var("T3_HOLD_SECS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
    {
        println!(
            "ORACLE port={} base={} project={project_id} thread=issues-thread",
            server.port,
            server.base_dir.path().display()
        );
        tokio::time::sleep(Duration::from_secs(seconds)).await;
    }
}
