//! The in-crate session harness: an orchestrator over a temporary store, the scripted
//! [`FakeProvider`] behind the provider traits, and today's effect handler. No HTTP server and no
//! effect worker: a test sends commands, then runs the effects they queued itself.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use kiln_protocol::ids::{RunId, ThreadId};
use kiln_protocol::orchestration::{RunStatus, ThreadProjection};
use kiln_store::EffectRecord;
use serde_json::{Value, json};

use crate::effects::{EffectHandler, OrchestratorEffects};
use crate::orchestrator::{Orchestrator, OrchestratorParts};
use crate::providers::{ProviderInstanceSpec, ProviderRegistry, ProviderSetup};

/// The integration tests' fake, compiled into this crate as well.
#[allow(dead_code)]
#[path = "../tests/support/fake_provider.rs"]
pub(crate) mod fake_provider;

use fake_provider::FakeProvider;

const TIMEOUT: Duration = Duration::from_secs(10);

pub(crate) struct SessionHarness {
    pub fake: FakeProvider,
    pub orchestrator: Orchestrator,
    /// Today's effect handler; [`Self::run_effects`] calls it.
    pub effects: OrchestratorEffects,
    commands: AtomicU64,
    workspace: PathBuf,
    _dir: tempfile::TempDir,
}

impl SessionHarness {
    /// The fake as the instances `claudeAgent` and `codex`, with one project (`project-1`) in an
    /// empty directory that is not a git repository.
    pub async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        // Canonical, as the provider is told it (macOS' temporary directory is behind a link).
        let root = dir.path().canonicalize().unwrap();
        let (home, workspace) = (root.join("home"), root.join("workspace"));
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&workspace).unwrap();

        let fake = FakeProvider::new();
        let instances = ["claudeAgent", "codex"]
            .map(|id| ProviderInstanceSpec {
                instance_id: id.into(),
                driver: id.into(),
                display_name: id.into(),
                instance: fake.instance(id),
                models: FakeProvider::models(),
                version: None,
            })
            .to_vec();
        let clock = Arc::new(kiln_store::SystemClock);
        let orchestrator = Orchestrator::new(OrchestratorParts {
            attachments: crate::attachments::AttachmentStore::new(
                home.join("attachments"),
                b"test".to_vec(),
            ),
            store: kiln_store::Store::open_with_clock(home.join("state.sqlite"), clock.clone())
                .unwrap(),
            clock,
            environment_id: "environment-test".into(),
            worktrees_dir: home.join("worktrees"),
            home: home.clone(),
            descriptor: crate::environment::descriptor("environment-test", "Test", "0.0.0"),
            providers: ProviderRegistry::new(&ProviderSetup::Explicit(instances), &home),
            // Never the transcripts of whoever runs the tests.
            session_env: Some(crate::import::sessions::SessionEnv {
                home: root.clone(),
                vars: Vec::new(),
                temp_folders: Vec::new(),
            }),
            terminals: crate::terminal::TerminalManager::new(Default::default()),
            launch_pauses: Default::default(),
        });
        // Nothing listens: it only makes opening a session grant an MCP token, as in a server.
        let _ = orchestrator
            .inner
            .mcp_endpoint
            .set("http://127.0.0.1:9/mcp".into());
        let effects = OrchestratorEffects {
            orchestrator: orchestrator.clone(),
            titles: crate::thread_titles::ThreadTitles {
                writer: crate::text_writer::TextWriter {
                    settings: tokio::sync::watch::channel(json!({})).1,
                    generator: Arc::new(crate::git_actions::text::Heuristic),
                },
            },
        };
        orchestrator
            .mutate_project(json!({
                "type": "project.create", "commandId": "project", "projectId": "project-1",
                "title": "Demo", "workspaceRoot": workspace.display().to_string(),
            }))
            .await
            .unwrap();
        SessionHarness {
            fake,
            orchestrator,
            effects,
            commands: AtomicU64::new(0),
            workspace,
            _dir: dir,
        }
    }

    /// Where Claude would keep the transcript of `session_id`.
    pub fn transcript(&self, session_id: &str) -> PathBuf {
        self.workspace
            .with_file_name(".claude/projects/-workspace")
            .join(format!("{session_id}.jsonl"))
    }

    pub fn workspace(&self) -> &Path {
        &self.workspace
    }

    /// A command id no other command of this harness has.
    pub fn command_id(&self) -> String {
        format!("command-{}", self.commands.fetch_add(1, Ordering::Relaxed))
    }

    /// Dispatches a command written as it is on the wire.
    pub async fn dispatch(&self, command: Value) {
        let command = serde_json::from_value(command).unwrap();
        self.orchestrator.dispatch(command).await.unwrap();
    }

    /// A full-access thread on `claudeAgent` in the project's workspace.
    pub async fn create_thread(&self, thread_id: &str) {
        self.dispatch(json!({
            "type": "thread.create", "createdBy": "user", "creationSource": "mobile",
            "commandId": self.command_id(), "threadId": thread_id, "projectId": "project-1",
            "title": "Session", "branch": null, "worktreePath": null,
            "modelSelection": {"instanceId": "claudeAgent", "model": "fake-model"},
            "runtimeMode": "full-access", "interactionMode": "default",
        }))
        .await;
    }

    /// The `message.dispatch` that starts a run at once. Change its fields, then
    /// [`Self::dispatch`] it, to send something else (a `modelSelection`, say).
    pub fn message(&self, thread_id: &str, text: &str) -> Value {
        let command_id = self.command_id();
        json!({
            "type": "message.dispatch", "createdBy": "user", "creationSource": "mobile",
            "commandId": command_id, "threadId": thread_id,
            "messageId": format!("message-{command_id}"), "text": text, "attachments": [],
            "dispatchMode": {"type": "start_immediately"},
        })
    }

    /// Sends a message and returns the run it made. Nothing reaches the provider until the
    /// effects run.
    pub async fn send(&self, thread_id: &str, text: &str) -> RunId {
        self.start(self.message(thread_id, text)).await
    }

    /// Dispatches a [`Self::message`] and returns the run it made.
    pub async fn start(&self, message: Value) -> RunId {
        let thread_id = message["threadId"].as_str().unwrap().to_owned();
        let message_id = message["messageId"].as_str().unwrap().to_owned();
        self.dispatch(message).await;
        self.projection(&thread_id)
            .await
            .runs
            .into_iter()
            .find(|run| run.user_message_id.as_str() == message_id)
            .expect("the message started a run")
            .id
    }

    /// Takes the next due effect off the outbox, to hand to [`Self::effects`] by hand.
    pub fn claim(&self) -> Option<EffectRecord> {
        self.orchestrator
            .store()
            .claim_next_effect("session-harness", chrono::Duration::minutes(5))
            .unwrap()
    }

    /// Runs every due effect through the handler, including those they queue. An effect that
    /// fails fails the test; use [`Self::claim`] where failure is the point.
    pub async fn run_effects(&self) {
        while let Some(record) = self.claim() {
            if let Err(error) = self.effects.run(&record).await {
                panic!("effect {} failed: {error}", record.effect_type);
            }
            self.orchestrator.store().succeed_effect(&record).unwrap();
        }
    }

    /// Settles what a finished turn queued (its checkpoint, say) without starting any turn: a
    /// test calling the session module starts those itself.
    pub async fn settle(&self) {
        self.settle_until(None).await;
    }

    /// [`Self::settle`], stopping at the first effect of type `wanted`, which is returned
    /// claimed and not run.
    pub async fn settle_until(&self, wanted: Option<&str>) -> Option<EffectRecord> {
        while let Some(record) = self.claim() {
            if Some(record.effect_type.as_str()) == wanted {
                return Some(record);
            }
            if record.effect_type != "provider-turn.start" {
                self.effects.run(&record).await.unwrap();
            }
            self.orchestrator.store().succeed_effect(&record).unwrap();
        }
        None
    }

    pub async fn projection(&self, thread_id: &str) -> ThreadProjection {
        self.orchestrator
            .projection(&ThreadId::from(thread_id))
            .await
            .unwrap()
            .expect("the thread exists")
    }

    /// The projection once `ready` says so; events arrive from the session on their own time.
    pub async fn wait_for(
        &self,
        thread_id: &str,
        ready: impl Fn(&ThreadProjection) -> bool,
    ) -> ThreadProjection {
        // Subscribed before the first look, so no commit falls between a look and the wait.
        let mut commits = self.orchestrator.subscribe();
        let waiting = async {
            loop {
                let projection = self.projection(thread_id).await;
                if ready(&projection) {
                    return projection;
                }
                // Lagging only means there is something new to look at.
                let _ = commits.recv().await;
            }
        };
        match tokio::time::timeout(TIMEOUT, waiting).await {
            Ok(projection) => projection,
            Err(_) => panic!(
                "the thread never reached the expected state: {:#?}",
                self.projection(thread_id).await
            ),
        }
    }

    pub async fn wait_for_run(
        &self,
        thread_id: &str,
        run_id: &RunId,
        status: RunStatus,
    ) -> ThreadProjection {
        self.wait_for(thread_id, |projection| {
            projection
                .runs
                .iter()
                .any(|run| &run.id == run_id && run.status == status)
        })
        .await
    }
}
