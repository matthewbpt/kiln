//! A new worktree's branch is named by the text generation model, from the first message.

mod support;

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use kiln_server::git_actions::text::{
    CommitInput, GeneratedCommit, GeneratedPullRequest, PromptInput, PullRequestInput,
    TextGeneration,
};
use serde_json::{Value, json};
use support::fake_provider::*;
use support::rpc::Rpc;
use support::{Harness, init_repo};
use tokio::sync::{mpsc, oneshot};

/// What the model was asked, and where the test puts its answer. A dropped request closes
/// `answer`.
struct Asked {
    selection: Value,
    prompt: String,
    answer: oneshot::Sender<Result<String, String>>,
}

#[derive(Debug)]
struct Model(mpsc::UnboundedSender<Asked>);

impl std::fmt::Debug for Asked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Asked")
    }
}

#[async_trait]
impl TextGeneration for Model {
    async fn branch_name(&self, input: &PromptInput<'_>) -> Result<String, String> {
        let (answer, answered) = oneshot::channel();
        self.0
            .send(Asked {
                selection: input.selection.clone(),
                prompt: input.request.prompt.to_owned(),
                answer,
            })
            .unwrap();
        answered.await.unwrap_or_else(|_| Err("no answer".into()))
    }

    async fn commit_message(&self, _: &CommitInput<'_>) -> Result<GeneratedCommit, String> {
        unreachable!("these tests only name branches")
    }

    async fn pull_request(&self, _: &PullRequestInput<'_>) -> Result<GeneratedPullRequest, String> {
        unreachable!("these tests only name branches")
    }
}

struct Setup {
    fake: FakeProvider,
    harness: Harness,
    repo: tempfile::TempDir,
    rpc: Rpc,
    asked: mpsc::UnboundedReceiver<Asked>,
}

async fn setup(timeout: Option<Duration>, settings: Option<&str>) -> Setup {
    let fake = FakeProvider::new();
    let (send, asked) = mpsc::unbounded_channel();
    let home = tempfile::tempdir().unwrap();
    if let Some(settings) = settings {
        std::fs::write(home.path().join("settings.json"), settings).unwrap();
    }
    let harness = Harness::start_fake_in_with(home, &fake, |options| {
        options.text_generation = Some(Arc::new(Model(send)));
        if let Some(timeout) = timeout {
            options.branch_name_timeout = timeout;
        }
    })
    .await;
    let repo = init_repo();
    let mut rpc = harness.rpc().await;
    rpc.ok(
        "projects.mutate",
        json!({"type": "project.create", "commandId": "p", "projectId": "project-1",
               "title": "Demo", "workspaceRoot": repo.path().display().to_string(), "scripts": []}),
    )
    .await;
    fake.script(|ctx| reply(ctx, "ok"));
    Setup {
        fake,
        harness,
        repo,
        rpc,
        asked,
    }
}

impl Setup {
    /// Launches into a new worktree and returns the thread's id and the run's.
    async fn launch(&mut self, message: &str, branch: Option<&str>) -> (String, Value) {
        let mut strategy = json!({"type": "worktree", "baseRef": "main"});
        if let Some(branch) = branch {
            strategy["branch"] = json!(branch);
        }
        let launched = self
            .rpc
            .ok(
                "orchestration.launchThread",
                json!({
                    "commandId": "cmd-launch", "projectId": "project-1", "title": "Work",
                    "generateTitle": false,
                    "modelSelection": {"instanceId": "claudeAgent", "model": "fake-model"},
                    "runtimeMode": "full-access", "interactionMode": "default",
                    "workspaceStrategy": strategy,
                    "initialMessage": {"text": message, "attachments": []},
                }),
            )
            .await;
        (
            launched["threadId"].as_str().unwrap().to_owned(),
            launched["projection"]["runs"][0]["id"].clone(),
        )
    }

    async fn asked(&mut self) -> Asked {
        tokio::time::timeout(Duration::from_secs(8), self.asked.recv())
            .await
            .expect("the model was never asked")
            .unwrap()
    }

    async fn projection(&mut self, thread: &str) -> Value {
        self.rpc
            .ok(
                "orchestration.getThreadProjection",
                json!({"threadId": thread}),
            )
            .await
    }

    /// The thread's branch once its run has completed.
    async fn finished_branch(&mut self, thread: &str) -> String {
        for _ in 0..300 {
            let p = self.projection(thread).await;
            if p["runs"][0]["status"] == "completed" {
                return p["thread"]["branch"].as_str().unwrap().to_owned();
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("the run never completed");
    }

    fn git(&self, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(self.repo.path())
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn branches(&self) -> Vec<String> {
        self.git(&["branch", "--format=%(refname:short)"])
            .lines()
            .map(str::to_owned)
            .collect()
    }
}

#[tokio::test]
async fn the_model_names_the_branch_from_the_first_message() {
    let mut s = setup(None, Some(r#"{"worktreeBranchPrefix": "team/"}"#)).await;
    let (thread, _) = s.launch("Can you make signing in less flaky", None).await;
    let asked = s.asked().await;
    assert_eq!(
        asked.selection,
        json!({"instanceId": "claudeAgent", "model": "claude-haiku-5-5"})
    );
    assert!(
        asked
            .prompt
            .starts_with("You generate concise git branch names.\n"),
        "{}",
        asked.prompt
    );
    assert!(
        asked
            .prompt
            .ends_with("User message:\nCan you make signing in less flaky"),
        "{}",
        asked.prompt
    );
    asked.answer.send(Ok("Fix flaky Sign-in!".into())).unwrap();
    assert_eq!(s.finished_branch(&thread).await, "team/fix-flaky-sign-in");
    assert!(s.branches().contains(&"team/fix-flaky-sign-in".to_owned()));
    // The temporary `team/<hex>` branch is gone.
    assert_eq!(s.branches().len(), 2, "{:?}", s.branches());
    drop((s.fake, s.harness));
}

#[tokio::test]
async fn a_taken_name_gets_a_suffix() {
    let mut s = setup(None, None).await;
    s.git(&["branch", "kiln/fix-login"]);
    let (thread, _) = s.launch("login", None).await;
    s.asked().await.answer.send(Ok("fix-login".into())).unwrap();
    assert_eq!(s.finished_branch(&thread).await, "kiln/fix-login-1");
}

#[tokio::test]
async fn a_failed_request_falls_back_to_the_messages_first_words() {
    let mut s = setup(None, None).await;
    let (thread, _) = s.launch("Fix the login bug", None).await;
    s.asked().await.answer.send(Err("boom".into())).unwrap();
    assert_eq!(s.finished_branch(&thread).await, "kiln/fix-the-login-bug");
}

#[tokio::test]
async fn a_model_that_does_not_answer_is_given_up_on() {
    let mut s = setup(Some(Duration::from_millis(300)), None).await;
    let (thread, _) = s.launch("Fix the login bug", None).await;
    let mut asked = s.asked().await;
    assert_eq!(s.finished_branch(&thread).await, "kiln/fix-the-login-bug");
    // The request was dropped, not left running.
    asked.answer.closed().await;
}

#[tokio::test]
async fn a_typed_branch_name_asks_no_model() {
    let mut s = setup(None, None).await;
    let (thread, _) = s.launch("Fix the login bug", Some("mine/login")).await;
    assert_eq!(s.finished_branch(&thread).await, "mine/login");
    assert!(s.asked.try_recv().is_err());
}

#[tokio::test]
async fn interrupting_while_the_model_thinks_stops_the_request_and_renames_nothing() {
    let mut s = setup(None, None).await;
    let (thread, run) = s.launch("Fix the login bug", None).await;
    let mut asked = s.asked().await;
    s.rpc
        .ok(
            "orchestration.dispatchCommand",
            json!({"type": "run.interrupt", "commandId": "stop", "threadId": thread, "runId": run}),
        )
        .await;
    tokio::time::timeout(Duration::from_secs(8), asked.answer.closed())
        .await
        .expect("the request was not stopped");
    let after = s.projection(&thread).await;
    assert_eq!(after["runs"][0]["status"], "interrupted");
    let branches = s.branches();
    assert!(
        !branches.contains(&"kiln/fix-the-login-bug".to_owned()),
        "{branches:?}"
    );
    assert!(s.fake.opened().is_empty(), "the agent never started");
}

#[tokio::test]
async fn a_message_of_only_attachments_keeps_the_temporary_branch_when_the_model_fails() {
    let mut s = setup(None, None).await;
    let minted = s
        .rpc
        .ok(
            "attachments.createUploadUrl",
            json!({"type": "file", "name": "notes.txt", "mimeType": "text/plain", "sizeBytes": 2}),
        )
        .await;
    let status = s
        .harness
        .http
        .post(s.harness.url(minted["relativeUrl"].as_str().unwrap()))
        .body("hi")
        .send()
        .await
        .unwrap()
        .status();
    assert_eq!(status, 204);
    let launched = s
        .rpc
        .ok(
            "orchestration.launchThread",
            json!({
                "commandId": "cmd-launch", "projectId": "project-1", "title": "Work",
                "generateTitle": false,
                "modelSelection": {"instanceId": "claudeAgent", "model": "fake-model"},
                "runtimeMode": "full-access", "interactionMode": "default",
                "workspaceStrategy": {"type": "worktree", "baseRef": "main"},
                "initialMessage": {"text": "", "attachments": [{
                    "type": "file", "id": minted["attachmentId"], "name": "notes.txt",
                    "mimeType": "text/plain", "sizeBytes": 2,
                }]},
            }),
        )
        .await;
    let thread = launched["threadId"].as_str().unwrap().to_owned();
    s.asked().await.answer.send(Err("boom".into())).unwrap();
    let branch = s.finished_branch(&thread).await;
    let token = branch.strip_prefix("kiln/").unwrap();
    assert!(
        token.len() == 8 && token.bytes().all(|b| b.is_ascii_hexdigit()),
        "{branch}"
    );
}
