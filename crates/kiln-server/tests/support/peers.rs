//! Two-environment helpers for peer-link tests: an environment with a scripted provider, and an
//! agent's MCP session in it.

use std::time::Duration;

use super::fake_provider::*;
use super::rpc::Rpc;
use super::{Harness, init_repo};
use kiln_protocol::peer::{McpClientAccess, PairingPurpose};
use kiln_server::auth::{PairingOptions, issue_pairing_credential};
use serde_json::{Value, json};

pub struct Mcp {
    http: reqwest::Client,
    endpoint: String,
    authorization: String,
    session: String,
    next: u64,
}

impl Mcp {
    pub async fn connect(endpoint: &str, authorization: &str) -> Mcp {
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

    pub async fn tool(&mut self, name: &str, arguments: Value) -> Result<Value, Value> {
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

/// An environment with one project, a scripted provider and a connected client.
pub struct Env {
    pub harness: Harness,
    pub fake: FakeProvider,
    pub rpc: Rpc,
    _repo: tempfile::TempDir,
}

impl Env {
    pub async fn start(project: &str) -> Env {
        Self::start_with(project, |_| {}).await
    }

    /// Like [`Self::start`], with `tweak` applied to the server's options first.
    pub async fn start_with(
        project: &str,
        tweak: impl FnOnce(&mut kiln_server::ServerOptions),
    ) -> Env {
        let fake = FakeProvider::new();
        let harness = Harness::start_fake_in_with(tempfile::tempdir().unwrap(), &fake, tweak).await;
        let repo = init_repo();
        let mut rpc = harness.rpc().await;
        rpc.ok(
            "projects.mutate",
            json!({"type": "project.create", "commandId": format!("p-{project}"), "projectId": project,
                   "title": project, "workspaceRoot": repo.path().display().to_string()}),
        )
        .await;
        Env {
            harness,
            fake,
            rpc,
            _repo: repo,
        }
    }

    /// A link code for `access`, minted the way `kiln-server environment link-code` does.
    pub fn link_code(&self, access: McpClientAccess) -> String {
        issue_pairing_credential(
            self.harness.home.path(),
            PairingOptions {
                access: Some(access),
                purpose: Some(PairingPurpose::PeerLink),
                ..PairingOptions::default()
            },
        )
        .unwrap()
        .credential
    }

    /// Starts a thread at `mode` with the scripted provider and connects as the agent in it.
    pub async fn agent(&mut self, project: &str, mode: &str) -> Mcp {
        self.fake.script(|ctx| reply(ctx, "ok"));
        self.agent_thread(project, mode).await.0
    }

    /// Like [`Self::agent`] for a thread whose first turn is already scripted, and its id.
    pub async fn agent_thread(&mut self, project: &str, mode: &str) -> (Mcp, String) {
        let opened_before = self.fake.opened().len();
        let launched = self
            .rpc
            .ok(
                "orchestration.launchThread",
                json!({"commandId": format!("agent-{mode}-{opened_before}"), "projectId": project, "title": "Agent",
                       "modelSelection": {"instanceId": "claudeAgent", "model": "fake-model"},
                       "runtimeMode": mode, "interactionMode": "default",
                       "workspaceStrategy": {"type": "root"},
                       "initialMessage": {"text": "go", "attachments": []}}),
            )
            .await;
        for _ in 0..100 {
            if self.fake.opened().len() > opened_before {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let config = self.fake.opened()[opened_before]
            .mcp
            .clone()
            .expect("MCP is injected");
        (
            Mcp::connect(&config.endpoint, &config.authorization_header).await,
            launched["threadId"].as_str().unwrap().to_owned(),
        )
    }

    /// Stops this server and starts it again on the same home, with the same scripted provider.
    pub async fn restart(self) -> Env {
        self.restart_with(|_| {}).await
    }

    /// Like [`Self::restart`], with `while_stopped` run on the home directory in between: what a
    /// process that died mid-way would have left in the store.
    pub async fn restart_with(self, while_stopped: impl FnOnce(&std::path::Path)) -> Env {
        let Env {
            harness,
            fake,
            rpc,
            _repo,
        } = self;
        drop(rpc);
        let home = harness.stop().await;
        while_stopped(home.path());
        let harness = Harness::start_fake_in(home, &fake).await;
        let rpc = harness.rpc().await;
        Env {
            harness,
            fake,
            rpc,
            _repo,
        }
    }

    /// This environment's id, from its descriptor.
    pub async fn environment_id(&self) -> String {
        let descriptor: Value = self
            .harness
            .http
            .get(self.harness.url("/.well-known/t3/environment"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        descriptor["environmentId"].as_str().unwrap().to_owned()
    }

    /// A thread's projection.
    pub async fn projection(&mut self, id: &str) -> Value {
        self.rpc
            .ok("orchestration.getThreadProjection", json!({"threadId": id}))
            .await
    }

    /// Polls until `ready` holds for the thread's projection.
    pub async fn until(&mut self, id: &str, ready: impl Fn(&Value) -> bool) -> Value {
        for _ in 0..200 {
            let projection = self.projection(id).await;
            if ready(&projection) {
                return projection;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("timed out waiting on thread {id}");
    }

    pub async fn thread(&mut self, id: &str) -> Value {
        self.rpc
            .ok("orchestration.getThreadProjection", json!({"threadId": id}))
            .await["thread"]
            .clone()
    }
}

pub async fn link(a: &mut Env, b: &Env, access: McpClientAccess) -> Value {
    a.rpc
        .ok(
            "peerLinks.link",
            json!({"url": b.harness.base, "pairingCode": b.link_code(access), "access": access}),
        )
        .await
}
