//! An agent's MCP token, as injected into its provider session, driving the real orchestrator
//! through `/mcp`: launch a thread, read it back, send to it, wait on it, look at worktrees.

mod support;

use std::time::Duration;

use serde_json::{Value, json};
use support::fake_provider::*;
use support::mcp::Mcp;
use support::{Harness, init_repo};

async fn until(mut ready: impl AsyncFnMut() -> bool) {
    for _ in 0..200 {
        if ready().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("timed out");
}

#[tokio::test]
async fn an_agent_launches_reads_and_messages_threads_through_mcp() {
    let fake = FakeProvider::new();
    let harness = Harness::start_fake(&fake).await;
    let repo = init_repo();
    let mut rpc = harness.rpc().await;
    rpc.ok(
        "projects.mutate",
        json!({"type": "project.create", "commandId": "p", "projectId": "project-1",
               "title": "Demo", "workspaceRoot": repo.path().display().to_string()}),
    )
    .await;
    fake.script(|ctx| reply(ctx, "parent reply"));
    let launched = rpc
        .ok(
            "orchestration.launchThread",
            json!({"commandId": "l", "projectId": "project-1", "title": "Parent",
                   "modelSelection": {"instanceId": "claudeAgent", "model": "fake-model"},
                   "runtimeMode": "full-access", "interactionMode": "default",
                   "workspaceStrategy": {"type": "root"},
                   "initialMessage": {"text": "parent task", "attachments": []}}),
        )
        .await;
    let parent = launched["threadId"].as_str().unwrap().to_owned();

    // The session the orchestrator opened carries the thread's own MCP credential. Wait for the
    // parent's turn to have *started* too: scripts are popped in turn-start order, so launching
    // the child earlier could let its turn take the parent's script (and the parent the child's).
    until(async || !fake.opened().is_empty() && !fake.turns().is_empty()).await;
    let opened = fake.opened();
    let config = opened[0]
        .mcp
        .clone()
        .expect("the T3 MCP server is injected");
    assert!(config.endpoint.ends_with("/mcp"), "{}", config.endpoint);
    let mut mcp = Mcp::connect(&config.endpoint, &config.authorization_header).await;

    fake.script(|ctx| reply(ctx, "child reply"));
    let child = mcp
        .tool(
            "t3_thread_launch",
            json!({"title": "Child", "message": "child task"}),
        )
        .await
        .expect("launch");
    let child_id = child["threadId"].as_str().unwrap().to_owned();
    assert_eq!(child["projectId"], "project-1");
    assert!(child["runId"].is_string());

    let waited = mcp
        .tool(
            "t3_thread_wait",
            json!({"threadId": child_id, "timeoutMs": 10000}),
        )
        .await
        .expect("wait");
    assert_eq!(waited["status"], "completed");
    assert_eq!(waited["timedOut"], false);

    let read = mcp
        .tool("t3_thread_read", json!({"threadId": child_id}))
        .await
        .expect("read");
    let texts: Vec<&str> = read["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["text"].as_str().unwrap())
        .collect();
    assert_eq!(texts, ["child task", "child reply"]);
    assert_eq!(read["thread"]["creationSource"], "mcp");
    assert_eq!(read["thread"]["createdBy"], "agent");

    let listed = mcp.tool("t3_thread_list", json!({})).await.expect("list");
    assert_eq!(listed["currentThreadId"], parent);
    assert!(listed["total"].as_u64().unwrap() >= 2);

    fake.script(|ctx| reply(ctx, "follow-up reply"));
    let sent = mcp
        .tool(
            "t3_thread_send",
            json!({"threadId": child_id, "message": "again"}),
        )
        .await
        .expect("send");
    assert_eq!(sent["delivery"], "started");
    mcp.tool(
        "t3_thread_wait",
        json!({"threadId": child_id, "timeoutMs": 10000}),
    )
    .await
    .expect("wait again");
    assert_eq!(fake.turns().last().unwrap().text, "again");

    let projects = mcp
        .tool("t3_project_list", json!({}))
        .await
        .expect("projects");
    assert_eq!(projects["projects"][0]["id"], "project-1");
    let status = mcp
        .tool("t3_worktree_status", json!({}))
        .await
        .expect("status");
    assert_eq!(status["attached"], false);
    let sibling = tempfile::tempdir().unwrap();
    let path = sibling.path().join("gone");
    let git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(repo.path())
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
    };
    git(&["worktree", "add", "-qb", "vanished", path.to_str().unwrap()]);
    std::fs::remove_dir_all(path).unwrap();
    let refs = mcp
        .tool("t3_worktree_list", json!({}))
        .await
        .expect("worktrees");
    assert_eq!(refs["isRepo"], true);
    assert_eq!(refs["refs"][0]["name"], "main");
    let gone = refs["refs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["name"] == "vanished")
        .unwrap();
    assert_eq!(gone.get("worktreePath"), Some(&Value::Null));
    let preferences = json!({
        "favorites": [{"provider": "claudeAgent", "model": "fake-model"}],
        "providerModelPreferences": {"claudeAgent": {"hiddenModels": [], "modelOrder": ["fake-model"]}}
    });
    rpc.ok("server.updateSettings", json!({"patch": preferences}))
        .await;
    let config_settings = rpc.ok("server.getConfig", json!({})).await;
    for key in ["favorites", "providerModelPreferences"] {
        assert_eq!(config_settings["settings"][key], preferences[key]);
    }
    let caps = mcp
        .tool("orchestrator_capabilities", json!({}))
        .await
        .expect("caps");
    assert_eq!(caps["providers"][0]["providerInstanceId"], "claudeAgent");
    // A search is split into words: the provider's name selects it, the rest filter its models.
    let searched = mcp
        .tool(
            "orchestrator_capabilities",
            json!({"search": "claude fake model"}),
        )
        .await
        .expect("searched caps");
    assert_eq!(
        searched["providers"][0]["models"],
        json!([{"id": "fake-model", "label": "Fake model", "favorite": true, "options": [{"id": "effort", "values": ["high"]}]}])
    );

    let updated = rpc.ok("server.updateSettings", json!({"patch": {
        "setModelFavorites": [{"provider": "claudeAgent", "model": "fake-model", "favorite": false}],
        "providerModelPreferences": {"claudeAgent": {"hiddenModels": ["fake-model"]}}
    }})).await;
    assert_eq!(updated["favorites"], json!([]));
    let hidden = mcp
        .tool("orchestrator_capabilities", json!({"search": "fake-model"}))
        .await
        .unwrap();
    assert_eq!(hidden["providers"][0]["models"], json!([]));

    // Another thread's token cannot be forged: a wrong bearer is refused.
    let bad = reqwest::Client::new()
        .post(&config.endpoint)
        .header("authorization", "Bearer nope")
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}))
        .send()
        .await
        .unwrap();
    assert_eq!(bad.status(), 401);
}

#[tokio::test]
async fn a_delegated_task_runs_in_a_child_thread_and_wakes_the_parent_with_its_result() {
    let fake = FakeProvider::new();
    let harness = Harness::start_fake(&fake).await;
    let repo = init_repo();
    let mut rpc = harness.rpc().await;
    rpc.ok(
        "projects.mutate",
        json!({"type": "project.create", "commandId": "p", "projectId": "project-1",
               "title": "Demo", "workspaceRoot": repo.path().display().to_string()}),
    )
    .await;
    fake.script(|ctx| hold_at(ctx, "parent", "parent done"));
    let launched = rpc
        .ok(
            "orchestration.launchThread",
            json!({"commandId": "l", "projectId": "project-1", "title": "Parent",
                   "modelSelection": {"instanceId": "claudeAgent", "model": "fake-model"},
                   "runtimeMode": "full-access", "interactionMode": "default",
                   "workspaceStrategy": {"type": "root"},
                   "initialMessage": {"text": "parent task", "attachments": []}}),
        )
        .await;
    let parent = launched["threadId"].as_str().unwrap().to_owned();
    until(async || !fake.opened().is_empty() && !fake.turns().is_empty()).await;
    let config = fake.opened()[0].mcp.clone().unwrap();
    let mut mcp = Mcp::connect(&config.endpoint, &config.authorization_header).await;
    until(async || {
        rpc.ok(
            "orchestration.getThreadProjection",
            json!({"threadId": parent}),
        )
        .await["runs"][0]["status"]
            == "running"
    })
    .await;

    let capabilities = mcp
        .tool("orchestrator_capabilities", json!({}))
        .await
        .unwrap();
    let option = &capabilities["providers"][0]["models"][0]["options"][0];
    assert_eq!(option["id"], "effort");
    assert_eq!(option["values"], json!(["high"]));

    fake.script(|ctx| reply(ctx, "child result"));
    let task = mcp
        .tool(
            "delegate_task",
            json!({"task": "do the child work", "mode": "async",
                "target": {"options": {(option["id"].as_str().unwrap()): option["values"][0]}}}),
        )
        .await
        .expect("delegate");
    let child = task["childThreadId"].as_str().unwrap().to_owned();
    assert_eq!(
        task["status"]
            .as_str()
            .map(|s| ["starting", "running"].contains(&s)),
        Some(true)
    );

    // The child runs to completion while the parent is still busy.
    until(async || {
        rpc.ok(
            "orchestration.getThreadProjection",
            json!({"threadId": child}),
        )
        .await["runs"][0]["checkpointId"]
            .is_string()
    })
    .await;
    let opened = fake.opened();
    let child_session = opened
        .iter()
        .find(|session| session.thread_id == child)
        .unwrap();
    assert_eq!(
        child_session.model_selection.text_option("effort"),
        Some("high")
    );
    fake.script(|ctx| reply(ctx, "noted"));
    fake.release("parent");

    // The parent's turn ends, and the result arrives as a wake message that starts a new turn.
    until(async || {
        let projection = rpc
            .ok(
                "orchestration.getThreadProjection",
                json!({"threadId": parent}),
            )
            .await;
        projection["runs"][1]["status"] == "completed"
    })
    .await;
    let turns = fake.turns();
    let wake = turns.last().unwrap();
    assert!(wake.text.contains("child result"), "{}", wake.text);
    assert!(wake.text.contains("Delegated task"), "{}", wake.text);

    // The parent's transcript shows the wake as a one-line notification, not the report.
    let projection = rpc
        .ok(
            "orchestration.getThreadProjection",
            json!({"threadId": parent}),
        )
        .await;
    let wake_run = projection["runs"][1]["id"].clone();
    let wake_items: Vec<&Value> = projection["turnItems"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| item["runId"] == wake_run)
        .collect();
    let notice = wake_items
        .iter()
        .find(|item| item["type"] == "notification")
        .expect("a notification item");
    assert_eq!(notice["outcome"], "completed");
    assert_eq!(notice["source"]["kind"], "delegated_task");
    assert_eq!(notice["source"]["childThreadId"], child.as_str());
    let summary = notice["summary"].as_str().unwrap();
    assert!(
        summary.starts_with("Delegated task \"") && summary.ends_with("\" finished"),
        "{summary}"
    );
    assert!(
        !wake_items.iter().any(|item| item["type"] == "user_message"),
        "{wake_items:?}"
    );

    // The task reads as completed, with the child's reply as its result.
    let status = mcp
        .tool("task_status", json!({"taskId": task["taskId"]}))
        .await
        .expect("status");
    assert_eq!(status["status"], "completed");
    assert_eq!(status["summary"], "child result");
}

#[tokio::test]
async fn a_task_delegated_to_another_provider_is_recorded_under_that_providers_driver() {
    let fake = FakeProvider::new();
    let harness =
        Harness::start_fakes(&fake, &[("claudeAgent", "claudeAgent"), ("codex", "codex")]).await;
    let repo = init_repo();
    let mut rpc = harness.rpc().await;
    rpc.ok(
        "projects.mutate",
        json!({"type": "project.create", "commandId": "p", "projectId": "project-1",
               "title": "Demo", "workspaceRoot": repo.path().display().to_string()}),
    )
    .await;
    fake.script(|ctx| hold_at(ctx, "parent", "parent done"));
    let launched = rpc
        .ok(
            "orchestration.launchThread",
            json!({"commandId": "l", "projectId": "project-1", "title": "Parent",
                   "modelSelection": {"instanceId": "claudeAgent", "model": "fake-model"},
                   "runtimeMode": "full-access", "interactionMode": "default",
                   "workspaceStrategy": {"type": "root"},
                   "initialMessage": {"text": "parent task", "attachments": []}}),
        )
        .await;
    let parent = launched["threadId"].as_str().unwrap().to_owned();
    until(async || !fake.opened().is_empty() && !fake.turns().is_empty()).await;
    let config = fake.opened()[0].mcp.clone().unwrap();
    let mut mcp = Mcp::connect(&config.endpoint, &config.authorization_header).await;
    until(async || {
        rpc.ok(
            "orchestration.getThreadProjection",
            json!({"threadId": parent}),
        )
        .await["runs"][0]["status"]
            == "running"
    })
    .await;
    fake.script(|ctx| reply(ctx, "child result"));
    let task = mcp
        .tool(
            "delegate_task",
            json!({"task": "work", "mode": "async", "target": {"providerInstanceId": "codex"}}),
        )
        .await
        .expect("delegate");
    let child = task["childThreadId"].as_str().unwrap().to_owned();
    let projection = rpc
        .ok(
            "orchestration.getThreadProjection",
            json!({"threadId": child}),
        )
        .await;
    assert_eq!(projection["thread"]["providerInstanceId"], "codex");
    let drivers: Vec<&Value> = projection["providerThreads"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| &t["driver"])
        .collect();
    assert!(
        !drivers.is_empty() && drivers.iter().all(|d| **d == "codex"),
        "{drivers:?}"
    );
    fake.release("parent");
}

/// `t3_background_wait` marks the calling thread's background shells as waited on: the thread
/// shell carries them as awaited `pendingBackgroundTasks`, which clients show as Working. An
/// id the session does not run is refused with T3's words.
#[tokio::test]
async fn background_wait_marks_the_threads_running_background_work_as_awaited() {
    let fake = FakeProvider::new();
    let harness = Harness::start_fake(&fake).await;
    let repo = init_repo();
    let mut rpc = harness.rpc().await;
    rpc.ok(
        "projects.mutate",
        json!({"type": "project.create", "commandId": "p", "projectId": "project-1",
               "title": "Demo", "workspaceRoot": repo.path().display().to_string()}),
    )
    .await;
    fake.set_background(&["bnwpph4sl"]);
    let launched = rpc
        .ok(
            "orchestration.launchThread",
            json!({"commandId": "l", "projectId": "project-1", "title": "Waits",
                   "modelSelection": {"instanceId": "claudeAgent", "model": "fake-model"},
                   "runtimeMode": "full-access", "interactionMode": "default",
                   "workspaceStrategy": {"type": "root"},
                   "initialMessage": {"text": "run the tests in the background", "attachments": []}}),
        )
        .await;
    let thread = launched["threadId"].as_str().unwrap().to_owned();
    until(async || !fake.opened().is_empty()).await;
    let config = fake.opened()[0].mcp.clone().unwrap();
    let mut mcp = Mcp::connect(&config.endpoint, &config.authorization_header).await;

    let refused = mcp
        .tool("t3_background_wait", json!({"taskIds": ["nope"]}))
        .await
        .unwrap_err();
    assert_eq!(refused["code"], "invalid_request");
    assert!(
        refused["message"]
            .as_str()
            .unwrap()
            .starts_with("None of these IDs is running background work on this thread"),
        "{refused}"
    );

    let waited = mcp
        .tool(
            "t3_background_wait",
            json!({"taskIds": ["bnwpph4sl", "other"]}),
        )
        .await
        .unwrap();
    assert_eq!(
        waited,
        json!({"matched": ["bnwpph4sl"], "unmatched": ["other"]})
    );
    until(async || {
        let shell = rpc
            .ok(
                "orchestration.getThreadProjection",
                json!({"threadId": thread}),
            )
            .await;
        shell["providerThreads"][0]["pendingBackgroundTasks"]
            == json!([{"kind": "command", "taskId": "bnwpph4sl", "awaited": true}])
    })
    .await;
}

fn git_out(dir: &std::path::Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

/// Starts a parent thread in the project's root checkout, mid-run, with its MCP client.
async fn delegating_parent(
    fake: &FakeProvider,
    harness: &Harness,
    repo: &std::path::Path,
) -> (support::Rpc, Mcp) {
    let mut rpc = harness.rpc().await;
    rpc.ok(
        "projects.mutate",
        json!({"type": "project.create", "commandId": "p", "projectId": "project-1",
               "title": "Demo", "workspaceRoot": repo.display().to_string()}),
    )
    .await;
    fake.script(|ctx| hold_at(ctx, "parent", "parent done"));
    let launched = rpc
        .ok(
            "orchestration.launchThread",
            json!({"commandId": "l", "projectId": "project-1", "title": "Parent",
                   "modelSelection": {"instanceId": "claudeAgent", "model": "fake-model"},
                   "runtimeMode": "full-access", "interactionMode": "default",
                   "workspaceStrategy": {"type": "root"},
                   "initialMessage": {"text": "parent task", "attachments": []}}),
        )
        .await;
    let parent = launched["threadId"].as_str().unwrap().to_owned();
    until(async || !fake.opened().is_empty() && !fake.turns().is_empty()).await;
    let config = fake.opened()[0].mcp.clone().unwrap();
    let mcp = Mcp::connect(&config.endpoint, &config.authorization_header).await;
    until(async || {
        rpc.ok(
            "orchestration.getThreadProjection",
            json!({"threadId": parent}),
        )
        .await["runs"][0]["status"]
            == "running"
    })
    .await;
    (rpc, mcp)
}

async fn child_finished(rpc: &mut support::Rpc, child: &str) -> Value {
    until(async || {
        rpc.ok(
            "orchestration.getThreadProjection",
            json!({"threadId": child}),
        )
        .await["runs"][0]["checkpointId"]
            .is_string()
    })
    .await;
    rpc.ok(
        "orchestration.getThreadProjection",
        json!({"threadId": child}),
    )
    .await
}

#[tokio::test]
async fn a_worktree_delegate_gets_its_own_worktree_and_never_touches_the_parents_checkout() {
    let fake = FakeProvider::new();
    let harness = Harness::start_fake(&fake).await;
    let repo = init_repo();
    let (mut rpc, mut mcp) = delegating_parent(&fake, &harness, repo.path()).await;
    let head = git_out(repo.path(), &["rev-parse", "HEAD"]);

    fake.script(|ctx| reply(ctx, "child result"));
    let task = mcp
        .tool(
            "delegate_task",
            json!({"task": "isolated work", "mode": "async", "isolation": "worktree"}),
        )
        .await
        .expect("delegate");
    let child = task["childThreadId"].as_str().unwrap().to_owned();
    let projection = child_finished(&mut rpc, &child).await;

    let worktree = projection["thread"]["worktreePath"]
        .as_str()
        .expect("the child is bound to a worktree")
        .to_owned();
    let branch = projection["thread"]["branch"].as_str().unwrap().to_owned();
    // T3 names it `t3/<slug of the task>`; ours takes the configured prefix, `kiln` by default.
    assert_eq!(branch, "kiln/isolated-work");
    let worktree_path = std::path::Path::new(&worktree);
    assert_ne!(
        worktree_path.canonicalize().unwrap(),
        repo.path().canonicalize().unwrap()
    );
    assert_eq!(git_out(worktree_path, &["rev-parse", "HEAD"]), head);
    assert_eq!(
        git_out(worktree_path, &["branch", "--show-current"]),
        branch
    );
    // The child's turn ran in the worktree.
    let child_turn = fake.turns().into_iter().last().unwrap();
    assert_eq!(child_turn.text, "isolated work");
    assert_eq!(
        child_turn.cwd.canonicalize().unwrap(),
        worktree_path.canonicalize().unwrap()
    );
    // The parent's checkout is exactly as it was.
    assert_eq!(git_out(repo.path(), &["branch", "--show-current"]), "main");
    assert_eq!(git_out(repo.path(), &["rev-parse", "HEAD"]), head);
    assert_eq!(git_out(repo.path(), &["status", "--porcelain"]), "");
    let listed = git_out(repo.path(), &["worktree", "list", "--porcelain"]);
    assert_eq!(listed.matches("worktree ").count(), 2, "{listed}");
    fake.release("parent");
}

#[tokio::test]
async fn a_shared_delegate_runs_in_the_parents_checkout() {
    let fake = FakeProvider::new();
    let harness = Harness::start_fake(&fake).await;
    let repo = init_repo();
    let (mut rpc, mut mcp) = delegating_parent(&fake, &harness, repo.path()).await;

    fake.script(|ctx| reply(ctx, "child result"));
    let task = mcp
        .tool(
            "delegate_task",
            json!({"task": "shared work", "mode": "async", "isolation": "shared"}),
        )
        .await
        .expect("delegate");
    let child = task["childThreadId"].as_str().unwrap().to_owned();
    let projection = child_finished(&mut rpc, &child).await;
    assert!(projection["thread"]["worktreePath"].is_null());
    let child_turn = fake.turns().into_iter().last().unwrap();
    assert_eq!(child_turn.text, "shared work");
    assert_eq!(
        child_turn.cwd.canonicalize().unwrap(),
        repo.path().canonicalize().unwrap()
    );
    let listed = git_out(repo.path(), &["worktree", "list", "--porcelain"]);
    assert_eq!(listed.matches("worktree ").count(), 1, "{listed}");
    fake.release("parent");
}

#[tokio::test]
async fn a_send_to_a_finished_delegate_is_a_new_task_whose_result_wakes_the_parent() {
    let fake = FakeProvider::new();
    let harness = Harness::start_fake(&fake).await;
    let repo = init_repo();
    let (mut rpc, mut mcp) = delegating_parent(&fake, &harness, repo.path()).await;
    fake.script(|ctx| reply(ctx, "child result"));
    let task = mcp
        .tool(
            "delegate_task",
            json!({"task": "do the child work", "mode": "async"}),
        )
        .await
        .expect("delegate");
    let child = task["childThreadId"].as_str().unwrap().to_owned();
    child_finished(&mut rpc, &child).await;

    // The parent resumes the finished child: the send starts a new task and names it.
    fake.script(|ctx| reply(ctx, "follow-up result"));
    let sent = mcp
        .tool(
            "t3_thread_send",
            json!({"threadId": child, "message": "carry on"}),
        )
        .await
        .expect("send");
    let follow_up = sent["taskId"].as_str().expect("a taskId").to_owned();
    assert_ne!(follow_up, task["taskId"].as_str().unwrap());
    let projection = rpc
        .ok(
            "orchestration.getThreadProjection",
            json!({"threadId": child}),
        )
        .await;
    assert_eq!(projection["runs"][1]["id"], sent["runId"]);
    assert_eq!(projection["runs"][1]["delegatedTaskId"], follow_up.as_str());

    // The follow-up runs to completion; the parent's next turn carries its result.
    until(async || {
        rpc.ok(
            "orchestration.getThreadProjection",
            json!({"threadId": child}),
        )
        .await["runs"][1]["checkpointId"]
            .is_string()
    })
    .await;
    fake.script(|ctx| reply(ctx, "noted"));
    fake.release("parent");
    until(async || {
        fake.turns()
            .iter()
            .any(|turn| turn.text.contains("follow-up result"))
    })
    .await;
    let wake = fake
        .turns()
        .into_iter()
        .find(|turn| turn.text.contains("follow-up result"))
        .unwrap();
    assert!(wake.text.contains(&follow_up), "{}", wake.text);

    let status = mcp
        .tool("task_status", json!({"taskId": follow_up}))
        .await
        .expect("status");
    assert_eq!(status["status"], "completed");
    assert_eq!(status["summary"], "follow-up result");
    assert_eq!(status["childRunId"], sent["runId"]);
}

#[tokio::test]
async fn a_worktree_delegates_branch_takes_the_configured_prefix() {
    let fake = FakeProvider::new();
    let harness = Harness::start_fake(&fake).await;
    std::fs::write(
        harness.home.path().join("settings.json"),
        r#"{"worktreeBranchPrefix": "team/"}"#,
    )
    .unwrap();
    let repo = init_repo();
    let (mut rpc, mut mcp) = delegating_parent(&fake, &harness, repo.path()).await;

    fake.script(|ctx| reply(ctx, "child result"));
    let task = mcp
        .tool(
            "delegate_task",
            json!({"task": "Fix the login bug", "title": "Login fix", "mode": "async",
                   "isolation": "worktree"}),
        )
        .await
        .expect("delegate");
    let child = task["childThreadId"].as_str().unwrap().to_owned();
    let projection = child_finished(&mut rpc, &child).await;
    let branch = projection["thread"]["branch"].as_str().unwrap();
    // Named from the task, as T3 names it from the initial message, not from the title.
    assert_eq!(branch, "team/fix-the-login-bug");
    let worktree = std::path::Path::new(projection["thread"]["worktreePath"].as_str().unwrap());
    assert_eq!(git_out(worktree, &["branch", "--show-current"]), branch);
    fake.release("parent");
}

#[tokio::test]
async fn project_create_registers_a_folder_once() {
    let mut env = support::peers::Env::start("caller").await;
    env.fake.script(|ctx| hold_at(ctx, "project-tools", "done"));
    let (mut mcp, _) = env.agent_thread("caller", "full-access").await;
    let folder = tempfile::tempdir().unwrap();
    let root = folder.path().join("new-project");
    let args = json!({"title": "New project", "workspaceRoot": root, "createWorkspaceRootIfMissing": true});
    let created = mcp.tool("t3_project_create", args.clone()).await.unwrap();
    assert!(root.is_dir());
    assert_eq!(created["title"], "New project");
    assert_eq!(created["workspaceRoot"], root.to_str().unwrap());
    assert!(created["id"].is_string());
    assert_eq!(created["scripts"], json!([]));
    assert_eq!(created.get("deletedAt"), Some(&Value::Null));
    assert_eq!(
        mcp.tool("t3_project_create", args).await.unwrap_err(),
        json!({"_tag": "OrchestratorMcpFailure", "code": "invalid_request",
               "message": "The workspace is already registered to a project."})
    );
}

#[tokio::test]
async fn project_clone_accepts_new_and_empty_destinations_without_registering_them() {
    let mut env = support::peers::Env::start("caller").await;
    env.fake.script(|ctx| hold_at(ctx, "project-tools", "done"));
    let (mut mcp, _) = env.agent_thread("caller", "full-access").await;
    let source = init_repo();
    let folder = tempfile::tempdir().unwrap();
    let new = folder.path().join("nested/new");
    let empty = folder.path().join("empty");
    std::fs::create_dir(&empty).unwrap();
    for destination in [new, empty] {
        let args = json!({"remoteUrl": source.path(), "destinationPath": destination});
        let cloned = mcp.tool("t3_project_clone", args.clone()).await.unwrap();
        assert_eq!(
            cloned,
            json!({"cwd": destination, "remoteUrl": source.path(), "repository": null})
        );
        assert!(destination.join(".git").is_dir());
        let error = mcp.tool("t3_project_clone", args).await.unwrap_err();
        assert_eq!(error["code"], "orchestration_error");
        assert_eq!(
            error["message"],
            "Destination path already exists and is not empty."
        );
    }
    let listed = mcp.tool("t3_project_list", json!({})).await.unwrap();
    assert_eq!(listed["projects"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn project_create_from_title_scaffolds_a_repository_and_registers_it() {
    let mut env = support::peers::Env::start("caller").await;
    env.fake.script(|ctx| hold_at(ctx, "project-tools", "done"));
    let (mut mcp, _) = env.agent_thread("caller", "full-access").await;
    let refused = mcp
        .tool(
            "t3_project_create",
            json!({"title": "New", "createWorkspaceRootIfMissing": false}),
        )
        .await
        .unwrap_err();
    assert_eq!(
        refused["message"],
        "A project started from its title takes only a title; set scripts or defaultModelSelection afterwards with t3_project_update."
    );
    let created = mcp
        .tool(
            "t3_project_create",
            json!({"title": "My Cool Project", "defaultModelSelection": null}),
        )
        .await
        .unwrap();
    let root = env.harness.home.path().join("projects/my-cool-project");
    assert_eq!(created["workspaceRoot"], root.to_str().unwrap());
    assert!(created.get("hasCustomTitle").is_none());
    let readme = std::fs::read_to_string(root.join("README.md")).unwrap();
    assert!(readme.contains("# My Cool Project"));
    assert!(root.join("assets/icon.svg").is_file());
    let head = kiln_git::repo::run_git(&root, &["log", "-1", "--format=%s"])
        .await
        .unwrap();
    if let Some(reason) = created.get("commitError") {
        assert!(reason.as_str().is_some_and(|reason| !reason.is_empty()));
        assert_ne!(head.code, Some(0));
    } else {
        assert_eq!(head.stdout.trim(), "Initial commit");
    }
    let read = mcp
        .tool("t3_project_read", json!({"projectId": created["id"]}))
        .await
        .unwrap();
    assert_eq!(read["workspaceRoot"], created["workspaceRoot"]);
}

#[tokio::test]
async fn project_update_changes_only_requested_fields_and_checks_the_icon() {
    let mut env = support::peers::Env::start("caller").await;
    env.fake.script(|ctx| hold_at(ctx, "project-tools", "done"));
    let (mut mcp, _) = env.agent_thread("caller", "full-access").await;
    let folder = tempfile::tempdir().unwrap();
    let tracked = tempfile::tempdir().unwrap();
    let scripts = json!([{"id": "test", "name": "Test", "command": "cargo test",
                         "icon": "test", "runOnWorktreeCreate": false}]);
    let created = mcp
        .tool(
            "t3_project_create",
            json!({
                "title": "Original", "workspaceRoot": folder.path(), "scripts": scripts,
                "trackedFolders": [{"path": tracked.path(), "name": "Extra"}],
            }),
        )
        .await
        .unwrap();
    let id = &created["id"];
    let model = json!({"instanceId": "claudeAgent", "model": "fake-model"});
    let updated = mcp
        .tool(
            "t3_project_update",
            json!({
                "projectId": id, "title": "Renamed", "defaultModelSelection": model,
                "autoPull": true, "pinned": true
            }),
        )
        .await
        .unwrap();
    assert_eq!(updated["title"], "Renamed");
    assert_eq!(updated["defaultModelSelection"], model);
    assert_eq!(updated["autoPull"], true);
    assert!(updated["pinnedAt"].is_string());
    assert_eq!(updated["scripts"], scripts);
    assert_eq!(
        updated["trackedFolders"],
        json!([{"path": tracked.path(), "name": "Extra"}])
    );
    assert_eq!(updated["workspaceRoot"], created["workspaceRoot"]);
    let cleared = mcp
        .tool(
            "t3_project_update",
            json!({
                "projectId": id, "defaultModelSelection": null, "trackedFolders": []
            }),
        )
        .await
        .unwrap();
    assert_eq!(cleared.get("defaultModelSelection"), Some(&Value::Null));
    assert_eq!(cleared["trackedFolders"], json!([]));
    assert_eq!(cleared["pinnedAt"], updated["pinnedAt"]);
    let error = mcp
        .tool(
            "t3_project_update",
            json!({
                "projectId": id, "projectIcon": {"kind": "monogram", "text": "ABC", "color": "blue"}
            }),
        )
        .await
        .unwrap_err();
    assert_eq!(error["code"], "invalid_request");
    assert_eq!(
        error["message"],
        "Project monograms must contain at most two characters."
    );
}

#[tokio::test]
async fn project_delete_requires_force_for_any_threads_and_leaves_the_checkout() {
    let mut env = support::peers::Env::start("caller").await;
    env.fake.script(|ctx| hold_at(ctx, "project-tools", "done"));
    let (mut mcp, _) = env.agent_thread("caller", "full-access").await;
    let folder = tempfile::tempdir().unwrap();
    let target = mcp
        .tool(
            "t3_project_create",
            json!({
                "title": "Target", "workspaceRoot": folder.path()
            }),
        )
        .await
        .unwrap();
    let id = &target["id"];
    let thread = mcp
        .tool(
            "t3_thread_launch",
            json!({"projectId": id, "title": "A thread"}),
        )
        .await
        .unwrap();
    let refusal = mcp
        .tool("t3_project_delete", json!({"projectId": id}))
        .await
        .unwrap_err();
    assert_eq!(refusal["code"], "invalid_request");
    assert_eq!(
        refusal["message"],
        "The project is not empty; force=true is required to delete it."
    );
    let deleted = mcp
        .tool("t3_project_delete", json!({"projectId": id, "force": true}))
        .await
        .unwrap();
    assert_eq!(deleted["id"], target["id"]);
    assert!(deleted["deletedAt"].is_string());
    assert_eq!(deleted["updatedAt"], deleted["deletedAt"]);
    assert!(folder.path().is_dir());
    assert!(
        mcp.tool("t3_thread_read", json!({"threadId": thread["threadId"]}))
            .await
            .is_err()
    );
    let missing = mcp
        .tool("t3_project_delete", json!({"projectId": id}))
        .await
        .unwrap_err();
    assert_eq!(missing["message"], "The project was not found.");
}

#[tokio::test]
async fn project_writes_require_a_live_full_access_caller() {
    let mut env = support::peers::Env::start("caller").await;
    env.fake.script(|ctx| hold_at(ctx, "narrow", "done"));
    let (mut narrow, _) = env.agent_thread("caller", "auto").await;
    let refusal = narrow
        .tool("t3_project_create", json!({"title": "New"}))
        .await
        .unwrap_err();
    assert_eq!(refusal["code"], "capability_denied");
    assert_eq!(
        refusal["message"],
        "Changing projects or environment settings needs a live full-access/default calling thread or a full-access client."
    );

    let mut full = env.agent("caller", "full-access").await;
    let thread = env.fake.opened().last().unwrap().thread_id.clone();
    let waited = full
        .tool(
            "t3_thread_wait",
            json!({"threadId": thread, "timeoutMs": 5000}),
        )
        .await
        .unwrap();
    assert_eq!(waited["status"], "completed");
    let refusal = full
        .tool("t3_project_create", json!({"title": "New"}))
        .await
        .unwrap_err();
    assert_eq!(refusal["code"], "parent_not_active");
    assert_eq!(
        refusal["message"],
        "The calling provider no longer owns an active thread run."
    );
}

#[tokio::test]
async fn project_writes_obey_the_receiving_environments_link_access() {
    use kiln_protocol::peer::McpClientAccess;
    use support::peers::{Env, link};

    let mut origin = Env::start("origin").await;
    let narrow = Env::start("narrow").await;
    let trusted = Env::start("trusted").await;
    link(&mut origin, &narrow, McpClientAccess::Auto).await;
    link(&mut origin, &trusted, McpClientAccess::FullAccess).await;
    origin
        .fake
        .script(|ctx| hold_at(ctx, "link-project-tools", "done"));
    let (mut mcp, _) = origin.agent_thread("origin", "full-access").await;
    let narrow_id = narrow.environment_id().await;
    let trusted_id = trusted.environment_id().await;
    let refused = mcp
        .tool(
            "t3_project_update",
            json!({
                "environmentId": narrow_id, "projectId": "narrow", "title": "Changed"
            }),
        )
        .await
        .unwrap_err();
    assert_eq!(refused["code"], "capability_denied");
    assert!(
        refused["message"]
            .as_str()
            .unwrap()
            .contains("cannot change projects or environment settings")
    );
    let folder = tempfile::tempdir().unwrap();
    let refused = mcp
        .tool(
            "t3_project_create",
            json!({
                "environmentId": narrow_id, "title": "New", "workspaceRoot": folder.path()
            }),
        )
        .await
        .unwrap_err();
    assert_eq!(refused["code"], "capability_denied");
    assert!(
        refused["message"]
            .as_str()
            .unwrap()
            .contains("that link's auto access")
    );

    let updated = mcp
        .tool(
            "t3_project_update",
            json!({
                "environmentId": trusted_id, "projectId": "trusted", "title": "Renamed"
            }),
        )
        .await
        .unwrap();
    assert_eq!(updated["title"], "Renamed");
    let created = mcp
        .tool(
            "t3_project_create",
            json!({
                "environmentId": trusted_id, "title": "New", "workspaceRoot": folder.path()
            }),
        )
        .await
        .unwrap();
    assert_eq!(created["workspaceRoot"], folder.path().to_str().unwrap());
}

/// `task` once its result is recorded on the parent, which follows the child ending.
async fn recorded(mcp: &mut Mcp, task: &Value) -> Value {
    let mut status = task.clone();
    until(async || {
        status = mcp
            .tool("task_status", json!({"taskId": task["taskId"]}))
            .await
            .expect("status");
        !status["summary"].is_null()
    })
    .await;
    status
}

#[tokio::test]
async fn a_thread_read_and_a_local_task_say_which_model_the_provider_ran() {
    let fake = FakeProvider::new();
    let harness = Harness::start_fake(&fake).await;
    let repo = init_repo();
    let mut rpc = harness.rpc().await;
    rpc.ok(
        "projects.mutate",
        json!({"type": "project.create", "commandId": "p", "projectId": "project-1",
               "title": "Demo", "workspaceRoot": repo.path().display().to_string()}),
    )
    .await;
    fake.script(|ctx| hold_at(ctx, "parent", "parent done"));
    rpc.ok(
        "orchestration.launchThread",
        json!({"commandId": "l", "projectId": "project-1", "title": "Parent",
               "modelSelection": {"instanceId": "claudeAgent", "model": "fake-model"},
               "runtimeMode": "full-access", "interactionMode": "default",
               "workspaceStrategy": {"type": "root"},
               "initialMessage": {"text": "parent task", "attachments": []}}),
    )
    .await;
    until(async || !fake.opened().is_empty() && !fake.turns().is_empty()).await;
    let config = fake.opened()[0].mcp.clone().expect("MCP server");
    let mut mcp = Mcp::connect(&config.endpoint, &config.authorization_header).await;

    // A provider that says nothing of the model: none is claimed, though one was asked for.
    fake.script(|ctx| reply(ctx, "quiet"));
    let quiet = mcp
        .tool(
            "delegate_task",
            json!({"task": "say nothing", "mode": "wait"}),
        )
        .await
        .expect("delegate");
    let quiet = recorded(&mut mcp, &quiet).await;
    assert_eq!(quiet["executedModel"], json!(null));
    assert_eq!(quiet["summary"], "quiet");
    let read = mcp
        .tool(
            "t3_thread_read",
            json!({"threadId": quiet["childThreadId"]}),
        )
        .await
        .expect("read");
    assert_eq!(read["recentRuns"][0]["executedModel"], json!(null));

    fake.script(|ctx| reply_on(ctx, "other-model", "done"));
    let task = mcp
        .tool(
            "delegate_task",
            json!({"task": "run elsewhere", "mode": "wait"}),
        )
        .await
        .expect("delegate");
    let task = recorded(&mut mcp, &task).await;
    let asked = task["model"].as_str().unwrap();
    let noted =
        format!("Requested model {asked}; the provider reported running other-model.\n\ndone");
    assert_eq!(task["executedModel"], "other-model");
    assert_eq!(task["summary"], noted.as_str());
    let read = mcp
        .tool("t3_thread_read", json!({"threadId": task["childThreadId"]}))
        .await
        .expect("read");
    assert_eq!(read["recentRuns"][0]["executedModel"], "other-model");
    fake.release("parent");
}
