//! A delegated child's approval and question, answered from its parent (#169): a real server with
//! a scripted provider, the app's `ClientBackend` and its model. The parent delegates over MCP, as
//! an agent does, to a child on each of two providers.

#[path = "../../kiln-server/tests/support/fake_provider.rs"]
#[allow(dead_code)]
mod fake_provider;

use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use fake_provider::*;
use kiln_app::backend::Backend as _;
use kiln_app::client::ClientBackend;
use kiln_app::model::*;
use kiln_client::connection::WsConnector;
use kiln_client::credentials::FileCredentialStore;
use kiln_client::pairing::{ClientIdentity, PairingTarget};
use kiln_client::registry::EnvironmentRegistry;
use kiln_client::supervisor::BackoffPolicy;
use kiln_protocol::auth::AuthScope;
use kiln_providers::events::ApprovalDecision as ProviderDecision;
use kiln_server::auth::{PairingOptions, issue_pairing_credential};
use kiln_server::providers::{ProviderInstanceSpec, ProviderSetup};
use kiln_server::{App, ServerOptions};
use serde_json::{Value, json};

/// The app: its backend and model, kept in step the way the window keeps them.
struct Client {
    backend: ClientBackend,
    updates: async_channel::Receiver<Update>,
    state: AppState,
    watched: Vec<ThreadId>,
}

impl Client {
    /// Applies updates until `done`.
    async fn until(&mut self, what: &str, done: impl Fn(&AppState) -> bool) {
        let wait = async {
            while !done(&self.state) {
                let update = self.updates.recv().await.expect("backend closed");
                self.state.apply(update);
                let watched = self.state.child_request_threads();
                if watched != self.watched {
                    self.watched.clone_from(&watched);
                    self.backend.watch_requests(watched);
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(20), wait)
            .await
            .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
    }

    fn open(&mut self, thread: &ThreadId) {
        let outcome = self.state.select(thread, Utc::now());
        for command in outcome.commands {
            self.backend.execute(command);
        }
        self.backend.select_thread(Some(thread.clone()));
    }
}

async fn eventually(what: &str, done: impl Fn() -> bool) {
    let wait = async {
        while !done() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(20), wait)
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
}

/// A second app on the same server, paired with `scopes` (or a pairing's usual ones).
async fn pair(
    server_home: &std::path::Path,
    address: &str,
    scopes: Option<Vec<AuthScope>>,
) -> (Client, String, tempfile::TempDir) {
    let options = PairingOptions {
        scopes,
        ..PairingOptions::default()
    };
    let code = issue_pairing_credential(server_home, options)
        .unwrap()
        .credential;
    let client_home = tempfile::tempdir().unwrap();
    let registry = Arc::new(EnvironmentRegistry::new(
        Arc::new(FileCredentialStore::new(client_home.path().to_path_buf())),
        Arc::new(WsConnector::default()),
        BackoffPolicy::default(),
    ));
    let target = PairingTarget::from_host_and_code(address, &code).unwrap();
    let paired = registry
        .pair(&target, &ClientIdentity::default())
        .await
        .unwrap();
    let environment_id = paired.record().environment_id;
    let backend = ClientBackend::new(
        tokio::runtime::Handle::current(),
        registry,
        Some(environment_id.clone()),
    );
    let client = Client {
        updates: backend.subscribe(),
        backend,
        state: AppState::default(),
        watched: Vec::new(),
    };
    (client, environment_id, client_home)
}

/// An agent's `delegate_task` call over the server's MCP endpoint.
async fn delegate(mcp: &kiln_providers::provider::McpServerConfig, instance: &str) -> String {
    let http = reqwest::Client::new();
    let request = |body: Value, session: Option<&str>| {
        let mut request = http
            .post(&mcp.endpoint)
            .header("authorization", &mcp.authorization_header)
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream")
            .body(body.to_string());
        if let Some(session) = session {
            request = request.header("mcp-session-id", session);
        }
        request.send()
    };
    let initialized = request(
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "protocolVersion": "2025-06-18", "capabilities": {},
            "clientInfo": {"name": "agent", "version": "1"}}}),
        None,
    )
    .await
    .unwrap();
    let session = initialized.headers()["mcp-session-id"]
        .to_str()
        .unwrap()
        .to_owned();
    let response = request(
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {
            "name": "delegate_task",
            "arguments": {"task": "do the child work", "mode": "async",
                          "target": {"providerInstanceId": instance}}}}),
        Some(&session),
    )
    .await
    .unwrap()
    .text()
    .await
    .unwrap();
    let response: Value = serde_json::from_str(&response).unwrap();
    response["result"]["structuredContent"]["childThreadId"]
        .as_str()
        .unwrap_or_else(|| panic!("no child: {response}"))
        .to_owned()
}

#[tokio::test]
async fn a_delegated_childs_approval_and_question_are_answered_from_the_parent() {
    let fake = FakeProvider::new();
    let server_home = tempfile::tempdir().unwrap();
    let mut options = ServerOptions::new(server_home.path().to_path_buf());
    options.host = "127.0.0.1".into();
    options.port = 0;
    // Never the user's own transcripts, and never the price list on the network.
    options.usage_roots = Some(kiln_server::usage::Roots::within(
        &server_home.path().join("agents"),
    ));
    options.usage_prices = Arc::new(kiln_server::usage::StaticPrices::default());
    options.providers = ProviderSetup::Explicit(
        ["claudeAgent", "codex"]
            .map(|id| ProviderInstanceSpec {
                instance_id: id.into(),
                driver: id.into(),
                display_name: id.into(),
                instance: fake.instance(id),
                models: FakeProvider::models(),
                version: None,
            })
            .into(),
    );
    let app = App::open(options).unwrap();
    let providers = app.default_registry();
    let server = app.serve(providers).await.unwrap();

    let address = server.local_addr().to_string();
    let (mut client, environment_id, _client_home) = pair(server_home.path(), &address, None).await;
    client
        .until("the machine", |s| {
            s.environments()
                .iter()
                .any(|e| e.connection == ConnectionState::Connected)
        })
        .await;

    fake.script(|ctx| hold_at(ctx, "parent", "parent done"));
    let parent = ThreadId::new("parent");
    client.backend.execute(Command::LaunchThread {
        thread_id: parent.clone(),
        message_id: ItemId::new("message-parent"),
        environment_id: EnvironmentId::new(environment_id),
        target: LaunchTarget::NoProject,
        text: "parent task".into(),
        model: ModelSelection::new(ProviderKind::ClaudeAgent, "fake-model"),
        runtime_mode: RuntimeMode::ApprovalRequired,
        workspace: WorkspacePlan::Root { branch: None },
        attachments: Vec::new(),
        surface: Surface::Chat,
    });
    client
        .until("the parent", |s| s.thread(&parent).is_some())
        .await;
    client.open(&parent);
    eventually("the parent's session", || !fake.turns().is_empty()).await;
    let mcp = fake.opened()[0].mcp.clone().unwrap();

    for instance in ["claudeAgent", "codex"] {
        let approval = format!("approval-{instance}");
        let id = approval.clone();
        fake.script(move |ctx| approval_then_reply(ctx, &id, "done"));
        let child = ThreadId::new(delegate(&mcp, instance).await);

        client
            .until("the child's approval", |s| !s.child_requests().is_empty())
            .await;
        assert_eq!(client.state.child_requests()[0].thread, &child);
        assert!(client.state.pending_approval().is_none());
        let command = client
            .state
            .respond_to_approval(&RequestId::new(&approval), ApprovalDecision::Approve)
            .expect("answerable from the parent");
        client.backend.execute(command);
        eventually("the decision to reach the child", || {
            fake.responses().iter().any(|response| {
                response.request_id == approval
                    && response.decision == Some(ProviderDecision::Accept)
            })
        })
        .await;
        client
            .until("the approval to clear", |s| {
                s.child_request_threads().is_empty()
            })
            .await;

        let question = format!("question-{instance}");
        let id = question.clone();
        fake.script(move |ctx| question_then_reply(ctx, &id, "done"));
        delegate(&mcp, instance).await;
        client
            .until("the child's question", |s| !s.child_requests().is_empty())
            .await;
        let request = RequestId::new(&question);
        client
            .state
            .toggle_question_option(&request, "post", "Post");
        let command = client
            .state
            .submit_question(&request)
            .expect("answerable from the parent");
        client.backend.execute(command);
        eventually("the answer to reach the child", || {
            fake.responses().iter().any(|response| {
                response.request_id == question
                    && response
                        .answers
                        .as_ref()
                        .is_some_and(|a| a["post"] == "Post")
            })
        })
        .await;
        client
            .until("the question to clear", |s| {
                s.child_request_threads().is_empty()
            })
            .await;
    }

    // A request that ends unanswered (the child is stopped) leaves the parent too.
    fake.script(|ctx| approval_then_reply(ctx, "approval-stopped", "done"));
    let child = ThreadId::new(delegate(&mcp, "claudeAgent").await);
    client
        .until("the last approval", |s| !s.child_requests().is_empty())
        .await;
    // An answer the server refuses (this pairing may only read) puts the card back.
    let (mut reader, _, _reader_home) = pair(
        server_home.path(),
        &address,
        Some(vec![AuthScope::OrchestrationRead]),
    )
    .await;
    reader
        .until("the reader's parent", |s| s.thread(&parent).is_some())
        .await;
    reader.open(&parent);
    reader
        .until("the reader's card", |s| !s.child_requests().is_empty())
        .await;
    let command = reader
        .state
        .respond_to_approval(
            &RequestId::new("approval-stopped"),
            ApprovalDecision::Approve,
        )
        .unwrap();
    assert!(reader.state.child_requests().is_empty());
    reader.backend.execute(command);
    reader
        .until("the refused card to come back", |s| {
            !s.child_requests().is_empty()
        })
        .await;

    client.backend.execute(Command::Stop { thread_id: child });
    client
        .until("the stopped child's approval to clear", |s| {
            s.child_requests().is_empty()
        })
        .await;
    server.shutdown().await;
}
