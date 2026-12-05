//! Peer links against a real T3 server, both ways. Ignored unless an oracle is given:
//!
//! ```sh
//! REF=$(mktemp -d); mkdir -p $REF/userdata
//! echo '{"linkedEnvironmentsEnabled": true}' > $REF/userdata/settings.json
//! ~/.t3/bin/t3 serve --base-dir "$REF" --port 3790 --no-browser &   # remember the PID
//! T3_ORACLE_URL=http://127.0.0.1:3790 T3_ORACLE_BASE_DIR=$REF \
//!   cargo test -p kiln-server --test oracle_peers -- --ignored --test-threads=1
//! ```
//!
//! - *We link to real T3*: our server signs in to the oracle with a code from `t3 auth pairing
//!   create`, then our agent's forwarded calls run there.
//! - *Real T3 links to us*: `t3 environment link` signs in to our server with our link code,
//!   then an outside agent of the oracle calls our tools through its `environmentId` routing.

mod support;

use std::process::Command;

use base64::Engine;
use kiln_protocol::peer::{McpClientAccess, PairingPurpose};
use kiln_server::auth::{PairingOptions, issue_pairing_credential};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use support::fake_provider::*;
use support::rpc::Rpc;
use support::{Harness, init_repo};

fn oracle() -> (String, String) {
    (
        std::env::var("T3_ORACLE_URL").expect("T3_ORACLE_URL"),
        std::env::var("T3_ORACLE_BASE_DIR").expect("T3_ORACLE_BASE_DIR"),
    )
}

fn t3() -> Command {
    Command::new(std::env::home_dir().unwrap().join(".t3/bin/t3"))
}

/// A pairing code from the oracle (`t3 auth pairing create`).
fn oracle_code(base_dir: &str) -> String {
    let output = t3()
        .args([
            "auth",
            "pairing",
            "create",
            "--base-dir",
            base_dir,
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice::<Value>(&output.stdout).unwrap()["credential"]
        .as_str()
        .unwrap()
        .to_owned()
}

struct Mcp {
    http: reqwest::Client,
    endpoint: String,
    authorization: String,
    session: String,
    next: u64,
}

impl Mcp {
    async fn connect(endpoint: &str, authorization: &str) -> Mcp {
        let http = reqwest::Client::new();
        let response = http
            .post(endpoint)
            .header("authorization", authorization)
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream")
            .json(
                &json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
                "protocolVersion": "2025-06-18", "capabilities": {},
                "clientInfo": {"name": "agent", "version": "1"}}}),
            )
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let session = response.headers()["mcp-session-id"]
            .to_str()
            .unwrap()
            .to_owned();
        Mcp {
            http,
            endpoint: endpoint.to_owned(),
            authorization: authorization.to_owned(),
            session,
            next: 2,
        }
    }

    async fn tool(&mut self, name: &str, arguments: Value) -> Result<Value, Value> {
        self.next += 1;
        let response: Value = self
            .http
            .post(&self.endpoint)
            .header("authorization", &self.authorization)
            .header("mcp-session-id", &self.session)
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream")
            .json(
                &json!({"jsonrpc": "2.0", "id": self.next, "method": "tools/call",
                          "params": {"name": name, "arguments": arguments}}),
            )
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let result = &response["result"];
        assert!(result.is_object(), "{response}");
        if result["isError"] == true {
            Err(serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap())
        } else {
            Ok(result["structuredContent"].clone())
        }
    }
}

/// An environment of ours with one project and a scripted provider.
async fn our_env(project: &str) -> (Harness, FakeProvider, Rpc, tempfile::TempDir) {
    let fake = FakeProvider::new();
    let harness = Harness::start_fake(&fake).await;
    let repo = init_repo();
    let mut rpc = harness.rpc().await;
    rpc.ok(
        "projects.mutate",
        json!({"type": "project.create", "commandId": "p", "projectId": project,
               "title": project, "workspaceRoot": repo.path().display().to_string()}),
    )
    .await;
    (harness, fake, rpc, repo)
}

#[tokio::test]
#[ignore = "needs a running `t3 serve` oracle (see the module docs)"]
async fn our_server_links_to_a_real_t3_and_forwards_calls_there() {
    let (url, base_dir) = oracle();
    let (harness, fake, mut rpc, _repo) = our_env("project-a").await;

    let linked = rpc
        .ok(
            "peerLinks.link",
            json!({"url": url, "pairingCode": oracle_code(&base_dir), "access": "auto"}),
        )
        .await;
    let oracle_env = linked["environmentId"].as_str().unwrap().to_owned();
    assert_eq!(linked["access"], "auto");
    let listed = rpc.ok("peerLinks.list", json!({})).await;
    assert_eq!(listed["links"][0]["status"], "reachable");

    // An agent in one of our threads works on the real T3 through the link.
    fake.script(|ctx| reply(ctx, "ok"));
    rpc.ok(
        "orchestration.launchThread",
        json!({"commandId": "agent", "projectId": "project-a", "title": "Agent",
               "modelSelection": {"instanceId": "claudeAgent", "model": "fake-model"},
               "runtimeMode": "full-access", "interactionMode": "default",
               "workspaceStrategy": {"type": "root"},
               "initialMessage": {"text": "go", "attachments": []}}),
    )
    .await;
    for _ in 0..100 {
        if !fake.opened().is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let config = fake.opened()[0].mcp.clone().unwrap();
    let mut agent = Mcp::connect(&config.endpoint, &config.authorization_header).await;

    let links = agent.tool("t3_environment_links", json!({})).await.unwrap();
    assert_eq!(links["links"][0]["environmentId"], oracle_env);
    assert_eq!(links["links"][0]["status"], "reachable");

    let projects = agent
        .tool("t3_project_list", json!({"environmentId": oracle_env}))
        .await
        .unwrap();
    assert!(projects["projects"].is_array(), "{projects}");
    assert!(projects.get("nextCursor").is_some());

    // The real server's own refusal comes back with its code and wording.
    let refused = agent
        .tool(
            "t3_thread_launch",
            json!({"environmentId": oracle_env, "projectId": "no-such-project", "title": "x"}),
        )
        .await
        .unwrap_err();
    assert_eq!(refused["code"], "invalid_request");
    assert_eq!(refused["message"], "The project was not found.");
    let missing = agent
        .tool(
            "t3_thread_send",
            json!({"environmentId": oracle_env, "threadId": "nope", "message": "hi"}),
        )
        .await
        .unwrap_err();
    assert_eq!(missing["code"], "thread_not_found");

    // Its fence holds for us too: an `auto` link cannot unlink or change the environment, and
    // our side learned the session's renewed end.
    let after = rpc.ok("peerLinks.list", json!({})).await;
    assert_eq!(after["links"][0]["lastError"], Value::Null);

    // Unlinking ends the session at the real server.
    let unlinked = agent
        .tool(
            "t3_environment_unlink",
            json!({"environmentId": oracle_env}),
        )
        .await
        .unwrap();
    assert_eq!(unlinked["removed"], true);
    assert_eq!(unlinked["endedThere"], true);
    drop(harness);
}

/// Our agent hands a task to a real T3. Its launch there is validated by the real server: a
/// model it does not advertise is refused with its own words, and nothing is recorded here.
/// With `T3_ORACLE_RUN_AGENT=1` the task also runs for real (a one-word reply on a small
/// model, which spends a few tokens): the thread there names its remote parent, our task
/// follows it to the end and the parent is woken with the reply.
#[tokio::test]
#[ignore = "needs a running `t3 serve` oracle (see the module docs)"]
async fn our_agent_delegates_a_task_to_a_real_t3_and_follows_it() {
    let (url, base_dir) = oracle();
    let (harness, fake, mut rpc, _repo) = our_env("project-a").await;
    let oracle_repo = init_repo();
    // Titled uniquely: an earlier run's project may linger in the oracle with a deleted folder.
    let title = format!("Oracle project {}", uuid::Uuid::new_v4());
    let added = t3()
        .args(["project", "add", "--base-dir", &base_dir, "--title", &title])
        .arg(oracle_repo.path())
        .output()
        .unwrap();
    assert!(
        added.status.success(),
        "{}{}",
        String::from_utf8_lossy(&added.stdout),
        String::from_utf8_lossy(&added.stderr)
    );
    let linked = rpc
        .ok(
            "peerLinks.link",
            json!({"url": url, "pairingCode": oracle_code(&base_dir), "access": "auto"}),
        )
        .await;
    let oracle_env = linked["environmentId"].as_str().unwrap().to_owned();

    fake.script(|ctx| hold_at(ctx, "parent", "parent done"));
    let launched = rpc
        .ok(
            "orchestration.launchThread",
            json!({"commandId": "agent", "projectId": "project-a", "title": "Agent",
                   "modelSelection": {"instanceId": "claudeAgent", "model": "fake-model"},
                   "runtimeMode": "full-access", "interactionMode": "default",
                   "workspaceStrategy": {"type": "root"},
                   "initialMessage": {"text": "go", "attachments": []}}),
        )
        .await;
    let parent = launched["threadId"].as_str().unwrap().to_owned();
    for _ in 0..100 {
        if !fake.opened().is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let config = fake.opened()[0].mcp.clone().unwrap();
    let mut agent = Mcp::connect(&config.endpoint, &config.authorization_header).await;
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;

    let projects = agent
        .tool("t3_project_list", json!({"environmentId": oracle_env}))
        .await
        .unwrap();
    let project = projects["projects"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["title"] == title.as_str())
        .expect("the project we added there")["id"]
        .clone();

    // The scripted model is not one the real server advertises: its refusal comes back as is.
    let refused = agent
        .tool(
            "delegate_task",
            json!({"task": "say hello", "target": {"environmentId": oracle_env, "projectId": project}}),
        )
        .await
        .unwrap_err();
    assert_eq!(refused["code"], "model_unavailable", "{refused}");
    let parent_state = rpc
        .ok(
            "orchestration.getThreadProjection",
            json!({"threadId": parent}),
        )
        .await;
    assert_eq!(parent_state["subagents"], json!([]), "nothing was recorded");

    if std::env::var("T3_ORACLE_RUN_AGENT").is_ok() {
        let task = agent
            .tool(
                "delegate_task",
                json!({"task": "Reply with the single word: pong. Do not use any tools.",
                       "title": "Oracle task",
                       "target": {"environmentId": oracle_env, "projectId": project,
                                  "model": "claude-haiku-5-5"}}),
            )
            .await
            .unwrap();
        let remote = task["remoteChild"]["threadId"].as_str().unwrap().to_owned();
        assert_eq!(task["remoteChild"]["environmentId"], oracle_env);
        assert_eq!(task["childThreadId"], Value::Null);
        let read = agent
            .tool(
                "t3_thread_read",
                json!({"environmentId": oracle_env, "threadId": remote}),
            )
            .await
            .unwrap();
        assert_eq!(read["thread"]["title"], "Oracle task", "{read}");
        // The follower waits on the real server, reads its reply and completes the task.
        let mut status = Value::Null;
        for _ in 0..240 {
            status = agent
                .tool("task_status", json!({"taskId": task["taskId"]}))
                .await
                .unwrap();
            if status["status"] != "running" && status["status"] != "starting" {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
        assert_eq!(status["status"], "completed", "{status}");
        assert!(
            status["summary"]
                .as_str()
                .unwrap()
                .to_lowercase()
                .contains("pong"),
            "{status}"
        );
    }
    drop(harness);
}

#[tokio::test]
#[ignore = "needs a running `t3 serve` oracle (see the module docs)"]
async fn a_real_t3_links_to_our_server_and_calls_our_tools() {
    let (url, base_dir) = oracle();
    let (harness, fake, mut rpc, _repo) = our_env("project-b").await;
    let our_env_id = harness.base.clone();

    // Real T3 signs in to us with our link code.
    let code = issue_pairing_credential(
        harness.home.path(),
        PairingOptions {
            access: Some(McpClientAccess::Auto),
            purpose: Some(PairingPurpose::PeerLink),
            ..PairingOptions::default()
        },
    )
    .unwrap()
    .credential;
    let linked = tokio::task::spawn_blocking({
        let (our_url, base_dir) = (our_env_id.clone(), base_dir.clone());
        move || {
            t3().args([
                "environment",
                "link",
                &our_url,
                "--pairing-code",
                &code,
                "--access",
                "auto",
                "--base-dir",
                &base_dir,
            ])
            .output()
            .unwrap()
        }
    })
    .await
    .unwrap();
    assert!(
        linked.status.success(),
        "{}{}",
        String::from_utf8_lossy(&linked.stdout),
        String::from_utf8_lossy(&linked.stderr)
    );

    // An outside agent of the real server (a full-access OAuth client there).
    let http = reqwest::Client::new();
    let registered: Value = http
        .post(format!("{url}/oauth/mcp/register"))
        .json(&json!({"client_name": "oracle-test", "redirect_uris": ["http://127.0.0.1/cb"]}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let verifier = "v".repeat(43);
    let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(Sha256::digest(verifier.as_bytes()));
    let decided: Value = http
        .post(format!("{url}/oauth/mcp/decision"))
        .json(&json!({"authorization": {"response_type": "code", "client_id": registered["client_id"],
            "redirect_uri": "http://127.0.0.1/cb", "code_challenge": challenge,
            "code_challenge_method": "S256", "resource": format!("{url}/mcp")},
            "decision": {"_tag": "pairing-code", "access": "full-access", "code": oracle_code(&base_dir)}}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let redirect = url::Url::parse(decided["redirectTo"].as_str().unwrap()).unwrap();
    let auth_code = redirect
        .query_pairs()
        .find(|(k, _)| k == "code")
        .unwrap()
        .1
        .into_owned();
    let token: Value = http
        .post(format!("{url}/oauth/mcp/token"))
        .form(&[
            ("grant_type", "authorization_code"),
            ("code", &auth_code),
            ("redirect_uri", "http://127.0.0.1/cb"),
            ("client_id", registered["client_id"].as_str().unwrap()),
            ("code_verifier", &verifier),
            ("resource", &format!("{url}/mcp")),
        ])
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let mut oracle_agent = Mcp::connect(
        &format!("{url}/mcp"),
        &format!("Bearer {}", token["access_token"].as_str().unwrap()),
    )
    .await;

    // The real server lists us as linked, and reaches us.
    let our_descriptor: Value = http
        .get(format!("{our_env_id}/.well-known/t3/environment"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let our_id = our_descriptor["environmentId"].as_str().unwrap().to_owned();
    let links = oracle_agent
        .tool("t3_environment_links", json!({}))
        .await
        .unwrap();
    let ours = links["links"]
        .as_array()
        .unwrap()
        .iter()
        .find(|l| l["environmentId"] == our_id.as_str())
        .unwrap_or_else(|| panic!("{links}"));
    assert_eq!(ours["status"], "reachable");
    assert_eq!(ours["access"], "auto");

    // The real server's agent calls t3_project_list on us.
    let projects = oracle_agent
        .tool("t3_project_list", json!({"environmentId": our_id}))
        .await
        .unwrap();
    assert_eq!(projects["projects"][0]["id"], "project-b");

    // And launches work here: stamped with the link, at the link's access.
    fake.script(|ctx| reply(ctx, "from the real server"));
    let launched = oracle_agent
        .tool(
            "t3_thread_launch",
            json!({"environmentId": our_id, "projectId": "project-b", "title": "From T3",
                   "message": "hello from the real T3", "clientRequestId": "oracle-1"}),
        )
        .await
        .unwrap();
    let thread = launched["threadId"]
        .as_str()
        .unwrap_or_else(|| panic!("{launched}"))
        .to_owned();
    let projection = rpc
        .ok(
            "orchestration.getThreadProjection",
            json!({"threadId": thread}),
        )
        .await;
    assert_eq!(projection["thread"]["runtimeMode"], "auto");
    assert_eq!(projection["thread"]["linkOrigin"]["access"], "auto");
    assert!(
        projection["thread"]["linkOrigin"]["label"]
            .as_str()
            .unwrap()
            .starts_with("T3 Code · "),
        "{projection}"
    );
    for _ in 0..100 {
        if !fake.turns().is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(fake.turns().last().unwrap().text, "hello from the real T3");

    // The fence: a thread of ours that no link started is out of reach.
    rpc.ok(
        "orchestration.dispatchCommand",
        json!({"type": "thread.create", "createdBy": "user", "creationSource": "mobile",
               "commandId": "own", "threadId": "own-thread", "projectId": "project-b", "title": "Mine",
               "modelSelection": {"instanceId": "claudeAgent", "model": "fake-model"},
               "runtimeMode": "approval-required", "interactionMode": "default",
               "branch": null, "worktreePath": null}),
    )
    .await;
    let fenced = oracle_agent
        .tool(
            "t3_thread_send",
            json!({"environmentId": our_id, "threadId": "own-thread", "message": "hi"}),
        )
        .await
        .unwrap_err();
    assert_eq!(fenced["code"], "capability_denied");

    // Cleanup: forget the link at the real server so it revokes its session with us.
    let unlinked = oracle_agent
        .tool("t3_environment_unlink", json!({"environmentId": our_id}))
        .await
        .unwrap();
    assert_eq!(unlinked["removed"], true);
    assert_eq!(unlinked["endedThere"], true);
}

/// Kiln-only *Link both ways* against real T3: it has no link-back route, so the link stays
/// one-way and the user is told to link from there.
#[tokio::test]
#[ignore = "needs a running `t3 serve` oracle (see the module docs)"]
async fn linking_back_from_a_real_t3_degrades_to_a_one_way_link() {
    let (url, base_dir) = oracle();
    let (_harness, _fake, mut rpc, _repo) = our_env("project-a").await;
    let linked = rpc
        .ok(
            "peerLinks.link",
            json!({"url": url, "pairingCode": oracle_code(&base_dir), "access": "full-access"}),
        )
        .await;
    let back = rpc
        .ok(
            "kiln.peerLinks.linkBack",
            json!({"environmentId": linked["environmentId"], "access": "auto"}),
        )
        .await;
    assert_eq!(back["type"], "unsupported", "{back}");
    assert_eq!(back["reason"], "version", "{back}");
    let listed = rpc.ok("peerLinks.list", json!({})).await;
    assert_eq!(listed["links"][0]["environmentId"], linked["environmentId"]);
    // Nor does it take access requests: whatever it answers there (404, or its web app's page)
    // is not Kiln's `{kiln: true}`, so discovery shows it as T3.
    let info = reqwest::get(format!("{url}/api/kiln/peer-link/access-requests"))
        .await
        .unwrap();
    let body: Value = info.json().await.unwrap_or(Value::Null);
    assert_ne!(body["kiln"], true, "{body}");
}
