//! `import.scanSessions` / `import.readSession` (IMP2): the CLI sessions on this computer are
//! listed, read as settled threads, written with `import.applyThread`, and continued.

mod support;

use std::path::{Path, PathBuf};
use std::time::Duration;

use kiln_providers::provider::NativeThread;
use serde_json::{Value, json};
use support::fake_provider::*;
use support::import::create_project;
use support::rpc::Rpc;
use support::{Harness, init_repo};

struct Agents {
    dir: tempfile::TempDir,
}

impl Agents {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("home")).unwrap();
        Self { dir }
    }

    fn claude(&self) -> PathBuf {
        self.dir.path().join("claude")
    }

    fn codex(&self) -> PathBuf {
        self.dir.path().join("codex")
    }

    fn home(&self) -> PathBuf {
        self.dir.path().join("home")
    }

    fn env(&self) -> kiln_server::import::sessions::SessionEnv {
        kiln_server::import::sessions::SessionEnv {
            home: self.home(),
            vars: vec![
                (
                    "CLAUDE_CONFIG_DIR".into(),
                    self.claude().display().to_string(),
                ),
                ("CODEX_HOME".into(), self.codex().display().to_string()),
            ],
            // The test folders live under the system's temp folder.
            temp_folders: Vec::new(),
        }
    }

    /// A Claude transcript of one request and one reply.
    fn claude_session(
        &self,
        session: &str,
        cwd: &Path,
        entrypoint: &str,
        request: &str,
    ) -> PathBuf {
        let path = self
            .claude()
            .join("projects/-project")
            .join(format!("{session}.jsonl"));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let lines = [
            json!({"type": "user", "timestamp": "2026-12-01T09:00:00Z", "sessionId": session,
                   "cwd": cwd, "entrypoint": entrypoint, "gitBranch": "main",
                   "message": {"role": "user", "content": request}}),
            json!({"type": "assistant", "timestamp": "2026-12-01T09:00:05Z", "sessionId": session,
                   "message": {"role": "assistant", "model": "claude-opus-5-5",
                               "content": [{"type": "text", "text": "On it."}]}}),
        ];
        write_lines(&path, &lines);
        path
    }
}

fn write_lines(path: &Path, lines: &[Value]) {
    let text: Vec<String> = lines.iter().map(Value::to_string).collect();
    std::fs::write(path, text.join("\n") + "\n").unwrap();
}

async fn harness(fake: &FakeProvider, agents: &Agents) -> Harness {
    let env = agents.env();
    Harness::start_fake_in_with(tempfile::tempdir().unwrap(), fake, move |options| {
        options.session_env = Some(env);
    })
    .await
}

async fn scan(rpc: &mut Rpc) -> Vec<Value> {
    let result = rpc.ok("import.scanSessions", json!({})).await;
    result["sessions"].as_array().unwrap().clone()
}

async fn import_session(rpc: &mut Rpc, session: &str, project: &str, on_existing: &str) -> Value {
    let read = rpc
        .ok(
            "import.readSession",
            json!({"providerInstanceId": "claudeAgent", "sessionId": session}),
        )
        .await;
    rpc.ok(
        "import.applyThread",
        json!({"sourceId": "cli-sessions", "projection": read["projection"],
               "targetProjectId": project, "pathMap": [], "sameMachine": true,
               "onExisting": on_existing}),
    )
    .await
}

async fn wait_for_run(rpc: &mut Rpc, thread: &str) -> Value {
    for _ in 0..100 {
        let p = rpc
            .ok(
                "orchestration.getThreadProjection",
                json!({"threadId": thread}),
            )
            .await;
        if p["runs"][0]["status"] == "completed" {
            return p;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("the run never completed");
}

#[tokio::test]
async fn sessions_are_listed_by_folder_without_the_ones_that_are_never_listed() {
    let agents = Agents::new();
    let repo = init_repo();
    std::fs::create_dir_all(repo.path().join("crates/x")).unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    agents.claude_session(
        "mine",
        &repo.path().join("crates/x"),
        "cli",
        "Fix the build",
    );
    agents.claude_session("made-by-app", repo.path(), "sdk-ts", "App prompt");
    agents.claude_session("loose", elsewhere.path(), "cli", "Loose folder");
    agents.claude_session("at-home", &agents.home(), "cli", "In the home folder");
    agents.claude_session(
        "gone",
        &elsewhere.path().join("deleted"),
        "cli",
        "Missing folder",
    );

    let harness = harness(&FakeProvider::new(), &agents).await;
    let mut rpc = harness.rpc().await;
    create_project(&mut rpc, "project-1", repo.path()).await;

    let sessions = scan(&mut rpc).await;
    let ids: Vec<&str> = sessions
        .iter()
        .map(|s| s["sessionId"].as_str().unwrap())
        .collect();
    assert!(ids.contains(&"mine") && ids.contains(&"made-by-app") && ids.contains(&"loose"));
    assert!(
        !ids.contains(&"at-home") && !ids.contains(&"gone"),
        "{ids:?}"
    );
    let by = |id: &str| sessions.iter().find(|s| s["sessionId"] == id).unwrap();
    // A subfolder of a project belongs to the project, without asking.
    assert_eq!(by("mine")["projectRoot"], repo.path().display().to_string());
    assert_eq!(by("mine")["title"], "Fix the build");
    assert_eq!(by("mine")["startedByApp"], false);
    assert_eq!(by("mine")["status"], "new");
    assert_eq!(by("mine")["providerInstanceId"], "claudeAgent");
    assert_eq!(by("made-by-app")["startedByApp"], true);
    // A folder with no project is its own.
    assert_eq!(
        by("loose")["projectRoot"],
        elsewhere.path().display().to_string()
    );
}

#[tokio::test]
async fn an_imported_session_is_a_settled_thread_that_continues_the_same_session() {
    let agents = Agents::new();
    let repo = init_repo();
    agents.claude_session("sess-1", repo.path(), "cli", "Fix the build");
    let fake = FakeProvider::new();
    let harness = harness(&fake, &agents).await;
    let mut rpc = harness.rpc().await;
    create_project(&mut rpc, "project-1", repo.path()).await;

    let result = import_session(&mut rpc, "sess-1", "project-1", "skip").await;
    assert_eq!(result["outcome"], "imported");
    let thread = "import:claudeAgent:sess-1";
    let imported = rpc
        .ok(
            "orchestration.getThreadProjection",
            json!({"threadId": thread}),
        )
        .await;
    assert_eq!(imported["runs"], json!([]));
    assert_eq!(imported["thread"]["settledOverride"], "settled");
    let texts: Vec<&str> = imported["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["text"].as_str().unwrap())
        .collect();
    assert_eq!(texts, ["Fix the build", "On it."]);

    // It is listed as imported and cannot be imported twice.
    assert_eq!(scan(&mut rpc).await[0]["status"], "imported");
    let again = import_session(&mut rpc, "sess-1", "project-1", "skip").await;
    assert_eq!(again["outcome"], "skipped");

    // The next message resumes the provider's own session.
    fake.script(|ctx| reply(ctx, "continuing"));
    rpc.ok(
        "orchestration.dispatchCommand",
        json!({"type": "message.dispatch", "commandId": "m1", "createdBy": "user",
               "creationSource": "web", "threadId": thread, "messageId": "m1",
               "text": "and now?", "attachments": [], "dispatchMode": {"type": "start_immediately"}}),
    )
    .await;
    wait_for_run(&mut rpc, thread).await;
    let opened = fake.opened();
    assert_eq!(opened.len(), 1);
    assert!(
        matches!(&opened[0].native_thread, NativeThread::Resume(id) if id == "sess-1"),
        "{:?}",
        opened[0].native_thread
    );
    assert_eq!(opened[0].append_system_prompt, None);

    // Once it has run here, it is left alone.
    assert_eq!(scan(&mut rpc).await[0]["status"], "imported");
    let error = rpc
        .call(
            "import.readSession",
            json!({"providerInstanceId": "claudeAgent", "sessionId": "sess-1"}),
        )
        .await
        .unwrap_err();
    assert!(error.to_string().contains("has run here"), "{error}");
}

#[tokio::test]
async fn a_session_that_grew_can_update_a_thread_that_has_not_run() {
    let agents = Agents::new();
    let repo = init_repo();
    let path = agents.claude_session("sess-1", repo.path(), "cli", "Fix the build");
    let harness = harness(&FakeProvider::new(), &agents).await;
    let mut rpc = harness.rpc().await;
    create_project(&mut rpc, "project-1", repo.path()).await;
    import_session(&mut rpc, "sess-1", "project-1", "skip").await;
    let thread = "import:claudeAgent:sess-1";
    // The user renames the thread here.
    rpc.ok(
        "orchestration.dispatchCommand",
        json!({"type": "thread.metadata.update", "commandId": "rename", "threadId": thread,
               "title": "My name for it"}),
    )
    .await;

    // The CLI session carries on.
    let mut text = std::fs::read_to_string(&path).unwrap();
    text.push_str(
        &json!({"type": "user", "timestamp": "2026-12-01T09:05:00Z", "sessionId": "sess-1",
        "cwd": repo.path(), "message": {"role": "user", "content": "One more thing"}})
        .to_string(),
    );
    text.push('\n');
    std::fs::write(&path, text).unwrap();
    let future = std::time::SystemTime::now() + Duration::from_secs(60);
    std::fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(future)
        .unwrap();

    assert_eq!(scan(&mut rpc).await[0]["status"], "changed");
    let updated = import_session(&mut rpc, "sess-1", "project-1", "update").await;
    assert_eq!(updated["outcome"], "updated");
    let p = rpc
        .ok(
            "orchestration.getThreadProjection",
            json!({"threadId": thread}),
        )
        .await;
    assert_eq!(p["messages"].as_array().unwrap().len(), 3);
    assert_eq!(p["thread"]["title"], "My name for it");
    assert_eq!(scan(&mut rpc).await[0]["status"], "imported");
}

#[tokio::test]
async fn a_session_whose_transcript_is_gone_starts_fresh_with_the_earlier_conversation() {
    let agents = Agents::new();
    let repo = init_repo();
    let path = agents.claude_session("sess-1", repo.path(), "cli", "Fix the build");
    let fake = FakeProvider::new();
    let harness = harness(&fake, &agents).await;
    let mut rpc = harness.rpc().await;
    create_project(&mut rpc, "project-1", repo.path()).await;
    import_session(&mut rpc, "sess-1", "project-1", "skip").await;
    // Claude Code deletes old transcripts.
    std::fs::remove_file(path).unwrap();

    let thread = "import:claudeAgent:sess-1";
    fake.script(|ctx| reply(ctx, "continuing"));
    rpc.ok(
        "orchestration.dispatchCommand",
        json!({"type": "message.dispatch", "commandId": "m1", "createdBy": "user",
               "creationSource": "web", "threadId": thread, "messageId": "m1",
               "text": "and now?", "attachments": [], "dispatchMode": {"type": "start_immediately"}}),
    )
    .await;
    let p = wait_for_run(&mut rpc, thread).await;
    let opened = fake.opened();
    assert!(
        matches!(opened[0].native_thread, NativeThread::Start(_)),
        "{:?}",
        opened[0].native_thread
    );
    let prompt = opened[0]
        .append_system_prompt
        .clone()
        .expect("the earlier conversation");
    assert!(prompt.contains("User: Fix the build"), "{prompt}");
    assert!(prompt.contains("Assistant: On it."), "{prompt}");
    let notices: Vec<String> = p["turnItems"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|i| i["type"] == "system_notice")
        .map(|i| i["message"].as_str().unwrap().to_owned())
        .collect();
    assert!(
        notices
            .iter()
            .any(|n| n.contains("no longer on this computer")),
        "{notices:?}"
    );
}

#[tokio::test]
async fn a_new_provider_session_still_gets_the_imported_conversation_in_a_preamble() {
    // The same, with the transcript present but the thread switched to a fresh session: the
    // preamble also carries messages that belong to no run.
    let agents = Agents::new();
    let repo = init_repo();
    agents.claude_session("sess-1", repo.path(), "cli", "Fix the build");
    let fake = FakeProvider::new();
    let harness = harness(&fake, &agents).await;
    let mut rpc = harness.rpc().await;
    create_project(&mut rpc, "project-1", repo.path()).await;
    import_session(&mut rpc, "sess-1", "project-1", "skip").await;
    let thread = "import:claudeAgent:sess-1";
    fake.script(|ctx| reply(ctx, "fresh"));
    rpc.ok(
        "orchestration.dispatchCommand",
        json!({"type": "message.dispatch", "commandId": "m1", "createdBy": "user",
               "creationSource": "web", "threadId": thread, "messageId": "m1",
               "text": "start over", "attachments": [], "freshContext": true,
               "dispatchMode": {"type": "start_immediately"}}),
    )
    .await;
    wait_for_run(&mut rpc, thread).await;
    let opened = fake.opened();
    assert!(matches!(opened[0].native_thread, NativeThread::Start(_)));
    let prompt = opened[0]
        .append_system_prompt
        .clone()
        .expect("the earlier conversation");
    assert!(
        prompt.contains("User: Fix the build") && prompt.contains("Assistant: On it."),
        "{prompt}"
    );
}

#[tokio::test]
async fn a_session_that_another_thread_here_holds_is_never_listed() {
    let agents = Agents::new();
    let repo = init_repo();
    agents.claude_session("sess-1", repo.path(), "cli", "Fix the build");
    let harness = harness(&FakeProvider::new(), &agents).await;
    let mut rpc = harness.rpc().await;
    create_project(&mut rpc, "project-1", repo.path()).await;
    // A thread of this server that holds the session's native id (here, one made by hand).
    let read = rpc
        .ok(
            "import.readSession",
            json!({"providerInstanceId": "claudeAgent", "sessionId": "sess-1"}),
        )
        .await;
    let text = read["projection"]
        .to_string()
        .replace("import:claudeAgent:sess-1", "t-own");
    let projection: Value = serde_json::from_str(&text).unwrap();
    rpc.ok(
        "import.applyThread",
        json!({"sourceId": "someone-else", "projection": projection, "targetProjectId": "project-1",
               "pathMap": [], "sameMachine": true, "onExisting": "skip"}),
    )
    .await;
    assert!(scan(&mut rpc).await.is_empty());
}

#[tokio::test]
async fn a_session_that_a_terminal_thread_holds_is_never_listed() {
    let agents = Agents::new();
    let repo = init_repo();
    // The one `make_terminal` gives the thread.
    agents.claude_session("session-1", repo.path(), "cli", "Fix the build");
    let harness = harness(&FakeProvider::new(), &agents).await;
    let mut rpc = harness.rpc().await;
    create_project(&mut rpc, "project-1", repo.path()).await;
    assert_eq!(scan(&mut rpc).await.len(), 1);
    let created = json!({
        "type": "thread.create", "commandId": "c", "threadId": "t-own", "projectId": "project-1",
        "createdBy": "user", "creationSource": "web", "title": "In the terminal",
        "modelSelection": {"instanceId": "claudeAgent", "model": "fake-model"},
        "runtimeMode": "full-access", "interactionMode": "default",
        "branch": null, "worktreePath": null,
    });
    rpc.ok("orchestration.dispatchCommand", created).await;
    support::make_terminal(&harness, "t-own");
    assert!(scan(&mut rpc).await.is_empty());
}

/// Open question 2, pinned: a thread the user deleted is listed as new again (it is gone), but an
/// import never brings it back, as the wizard has always done for any deleted thread: the server
/// still holds it, so the result says it was already here and nothing is written.
#[tokio::test]
async fn a_deleted_imported_thread_stays_deleted_when_imported_again() {
    let agents = Agents::new();
    let repo = init_repo();
    agents.claude_session("sess-1", repo.path(), "cli", "Fix the build");
    let harness = harness(&FakeProvider::new(), &agents).await;
    let mut rpc = harness.rpc().await;
    create_project(&mut rpc, "project-1", repo.path()).await;
    import_session(&mut rpc, "sess-1", "project-1", "skip").await;
    let thread = "import:claudeAgent:sess-1";
    rpc.ok(
        "orchestration.dispatchCommand",
        json!({"type": "thread.delete", "commandId": "del", "threadId": thread}),
    )
    .await;
    assert_eq!(scan(&mut rpc).await[0]["status"], "new");
    // The plan updates what it finds (a changed session), and still leaves a deleted thread be.
    let again = import_session(&mut rpc, "sess-1", "project-1", "update").await;
    assert_eq!(again["outcome"], "skipped");
    let shell = rpc
        .subscribe("orchestration.subscribeShell", json!({}))
        .await;
    let snapshot = rpc.next(shell).await;
    let threads = snapshot["snapshot"]["threads"].as_array().unwrap();
    assert!(!threads.iter().any(|t| t["id"] == thread), "{threads:?}");
}
