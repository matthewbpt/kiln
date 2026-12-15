//! LINK2 (Kiln-only): `delegate_task` with `isolation: "worktree"` to a linked Kiln machine. The
//! task runs there in a new worktree from that project's default branch on its origin, and is a
//! remote task like any other: followed, listed, cancellable, waking the parent once. A peer that
//! does not advertise the capability (a real T3, or an older Kiln) refuses it clearly.

mod support;

use std::path::Path;
use std::process::Command;
use std::time::Duration;

use kiln_protocol::peer::McpClientAccess;
use serde_json::{Value, json};
use support::fake_provider::*;
use support::peers::*;

fn git(cwd: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(cwd)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "t@example.com")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "t@example.com")
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

/// A bare origin with `main`, a clone of it, and a commit pushed to origin after the clone, so
/// only a worktree started from a fresh `origin/main` has it. Returns the dir, the clone's path
/// and that newest commit.
fn repo_with_origin() -> (tempfile::TempDir, std::path::PathBuf, String) {
    let dir = tempfile::tempdir().unwrap();
    let origin = dir.path().join("origin.git");
    let seed = dir.path().join("seed");
    let clone = dir.path().join("clone");
    git(
        dir.path(),
        &[
            "init",
            "-q",
            "--bare",
            "-b",
            "main",
            origin.to_str().unwrap(),
        ],
    );
    git(
        dir.path(),
        &[
            "clone",
            "-q",
            origin.to_str().unwrap(),
            seed.to_str().unwrap(),
        ],
    );
    std::fs::write(seed.join("README.md"), "one\n").unwrap();
    git(&seed, &["add", "."]);
    git(&seed, &["commit", "-q", "-m", "one"]);
    git(&seed, &["push", "-q", "origin", "HEAD:main"]);
    git(
        dir.path(),
        &[
            "clone",
            "-q",
            origin.to_str().unwrap(),
            clone.to_str().unwrap(),
        ],
    );
    std::fs::write(seed.join("README.md"), "two\n").unwrap();
    git(&seed, &["commit", "-q", "-am", "two"]);
    git(&seed, &["push", "-q", "origin", "HEAD:main"]);
    let newest = git(&seed, &["rev-parse", "HEAD"]);
    (dir, clone, newest)
}

async fn add_project(env: &mut Env, id: &str, root: &Path) {
    env.rpc
        .ok(
            "projects.mutate",
            json!({"type": "project.create", "commandId": format!("p-{id}"), "projectId": id,
                   "title": id, "workspaceRoot": root.display().to_string()}),
        )
        .await;
}

fn running(projection: &Value) -> bool {
    projection["runs"][0]["status"] == "running"
}

#[tokio::test]
async fn a_worktree_task_on_a_linked_kiln_runs_in_a_new_worktree_from_origin_and_wakes_the_parent_once()
 {
    let mut a = Env::start("project-a").await;
    let mut b = Env::start("project-b").await;
    let (_dir, clone, newest) = repo_with_origin();
    add_project(&mut b, "project-origin", &clone).await;
    let b_env = link(&mut a, &b, McpClientAccess::FullAccess).await["environmentId"]
        .as_str()
        .unwrap()
        .to_owned();
    a.fake.script(|ctx| hold_at(ctx, "parent", "parent done"));
    let (mut agent, parent) = a.agent_thread("project-a", "full-access").await;
    a.until(&parent, running).await;

    b.fake.script(|ctx| reply(ctx, "worktree result"));
    let task = agent
        .tool(
            "delegate_task",
            json!({"task": "work in a worktree", "title": "Isolated", "isolation": "worktree",
                   "target": {"environmentId": b_env, "projectId": "project-origin"}}),
        )
        .await
        .expect("delegate");
    let remote = task["remoteChild"]["threadId"].as_str().unwrap().to_owned();
    assert_eq!(task["childThreadId"], json!(null));

    // There: a thread of its own in a new worktree on a `kiln/…` branch from a fresh origin/main.
    // Wait for its run to finish there, so the worktree exists and the agent's session is open.
    let thread = b
        .until(&remote, |p| {
            p["thread"]["worktreePath"].is_string() && p["runs"][0]["status"] == "completed"
        })
        .await["thread"]
        .clone();
    assert_eq!(thread["delegatedFrom"]["threadId"], parent);
    let worktree = thread["worktreePath"].as_str().unwrap().to_owned();
    assert_ne!(Path::new(&worktree), clone.as_path());
    assert_eq!(git(Path::new(&worktree), &["rev-parse", "HEAD"]), newest);
    // The temporary `kiln/<hex>` branch is renamed once the thread is titled; wait until the
    // thread and the worktree agree on the name.
    let thread = b
        .until(&remote, |p| {
            p["thread"]["branch"].as_str().is_some_and(|recorded| {
                git(Path::new(&worktree), &["rev-parse", "--abbrev-ref", "HEAD"]) == recorded
            })
        })
        .await["thread"]
        .clone();
    let branch = thread["branch"].as_str().unwrap();
    assert!(branch.starts_with("kiln/"), "{branch}");
    // The project's own checkout is untouched.
    assert_eq!(git(&clone, &["rev-parse", "--abbrev-ref", "HEAD"]), "main");
    // Observe the completed task while the parent is held. Calling task_status here
    // would acknowledge the result and cancel its queued wake.
    let queued = a
        .until(&parent, |p| {
            p["subagents"][0]["result"] == "worktree result" && p["runs"][1]["status"] == "queued"
        })
        .await;
    let task_row = &queued["subagents"][0];
    assert_eq!(task_row["id"], task["taskId"]);
    assert_eq!(task_row["remoteChild"]["threadId"], remote);
    a.fake.script(|ctx| reply(ctx, "noted"));
    a.fake.release("parent");
    let projection = a
        .until(&parent, |p| {
            p["runs"][1]["status"] == "completed"
                && p["subagents"][0]["completionDelivery"]["state"] == "delivered"
        })
        .await;
    assert_eq!(projection["runs"].as_array().unwrap().len(), 2, "one wake");
    let wake = a.fake.turns().last().unwrap().text.clone();
    assert!(wake.contains("worktree result"), "{wake}");
    let status = agent
        .tool("task_status", json!({"taskId": task["taskId"]}))
        .await
        .unwrap();
    assert_eq!(status["status"], "completed");
    assert_eq!(status["summary"], "worktree result");
    assert_eq!(status["remoteChild"]["threadId"], remote);
    // A finished task's worktree stays there, as a local task's does.
    assert!(Path::new(&worktree).is_dir());
}

#[tokio::test]
async fn cancelling_a_remote_worktree_task_stops_its_thread_there() {
    let mut a = Env::start("project-a").await;
    let mut b = Env::start("project-b").await;
    let (_dir, clone, _) = repo_with_origin();
    add_project(&mut b, "project-origin", &clone).await;
    let b_env = link(&mut a, &b, McpClientAccess::FullAccess).await["environmentId"]
        .as_str()
        .unwrap()
        .to_owned();
    a.fake.script(|ctx| hold_at(ctx, "parent", "parent done"));
    let (mut agent, parent) = a.agent_thread("project-a", "full-access").await;
    a.until(&parent, running).await;

    b.fake.script(|ctx| hold_at(ctx, "remote", "remote done"));
    let task = agent
        .tool(
            "delegate_task",
            json!({"task": "long job", "isolation": "worktree",
                   "target": {"environmentId": b_env, "projectId": "project-origin"}}),
        )
        .await
        .unwrap();
    let remote = task["remoteChild"]["threadId"].as_str().unwrap().to_owned();
    let projection = b.until(&remote, running).await;
    assert!(projection["thread"]["worktreePath"].is_string());
    let parent_id = kiln_protocol::ids::ThreadId::new(&parent);
    let store = a.harness.server.orchestrator().store();
    assert_eq!(
        store
            .thread_shell(&parent_id)
            .unwrap()
            .unwrap()
            .running_subagent_count,
        Some(1)
    );
    let status = agent
        .tool("task_status", json!({"taskId": task["taskId"]}))
        .await
        .unwrap();
    assert_eq!(status["status"], "running");

    let cancelled = agent
        .tool("task_cancel", json!({"taskId": task["taskId"]}))
        .await
        .unwrap();
    assert_eq!(cancelled["status"], "cancel_requested");
    b.until(&remote, |p| {
        p["runs"][0]["status"] == "interrupted" || p["runs"][0]["status"] == "cancelled"
    })
    .await;
    let after = agent
        .tool("task_status", json!({"taskId": task["taskId"]}))
        .await
        .unwrap();
    assert_eq!(after["status"], "cancelled");
    assert_eq!(
        a.harness
            .server
            .orchestrator()
            .store()
            .thread_shell(&parent_id)
            .unwrap()
            .unwrap()
            .running_subagent_count,
        None
    );
}

#[tokio::test]
async fn a_peer_without_remote_worktree_tasks_refuses_them_clearly() {
    let mut a = Env::start("project-a").await;
    // Stands in for a real T3 (or an older Kiln): no Kiln-only capabilities.
    let b = Env::start_with("project-b", |options| options.kiln_peer_extensions = false).await;
    let b_env = link(&mut a, &b, McpClientAccess::FullAccess).await["environmentId"]
        .as_str()
        .unwrap()
        .to_owned();
    a.fake.script(|ctx| hold_at(ctx, "parent", "parent done"));
    let (mut agent, parent) = a.agent_thread("project-a", "full-access").await;
    a.until(&parent, running).await;
    let refused = agent
        .tool(
            "delegate_task",
            json!({"task": "x", "isolation": "worktree",
                   "target": {"environmentId": b_env, "projectId": "project-b"}}),
        )
        .await
        .unwrap_err();
    assert_eq!(refused["code"], "invalid_request");
    let message = refused["message"].as_str().unwrap();
    assert!(
        message.contains("does not support tasks in a worktree of their own"),
        "{message}"
    );
    // Nothing was started there.
    assert!(b.fake.turns().is_empty());
    a.fake.release("parent");
}

/// TASK1: the remote worktree task fails on the usage limit there; the parent sends to the
/// thread there, which records a follow-up task here (T3's `RemoteDelegation.followUp`): the
/// reply carries its `taskId`, the panel's row works, and its completion wakes the parent once.
/// Its links name the machine the thread runs on, not this one.
#[tokio::test]
async fn a_send_to_a_failed_remote_worktree_task_records_a_follow_up_that_wakes_the_parent_once() {
    let mut a = Env::start("project-a").await;
    let mut b = Env::start("project-b").await;
    let (_dir, clone, _) = repo_with_origin();
    add_project(&mut b, "project-origin", &clone).await;
    let b_env = link(&mut a, &b, McpClientAccess::FullAccess).await["environmentId"]
        .as_str()
        .unwrap()
        .to_owned();
    a.fake.script(|ctx| hold_at(ctx, "parent", "parent done"));
    let (mut agent, parent) = a.agent_thread("project-a", "full-access").await;
    a.until(&parent, running).await;

    b.fake
        .script(|ctx| usage_limited(ctx, "2099-01-01T00:00:00.000Z"));
    let task = agent
        .tool(
            "delegate_task",
            json!({"task": "build PROV1", "title": "PROV1", "isolation": "worktree",
                   "target": {"environmentId": b_env, "projectId": "project-origin"}}),
        )
        .await
        .expect("delegate");
    let remote = task["remoteChild"]["threadId"].as_str().unwrap().to_owned();
    let remote_link = format!("t3-thread://v2/{b_env}/{remote}");
    assert!(
        task["link"].as_str().unwrap().contains(&remote_link),
        "{}",
        task["link"]
    );
    a.until(&parent, |p| p["subagents"][0]["status"] == "failed")
        .await;
    let failed = agent
        .tool("task_status", json!({"taskId": task["taskId"]}))
        .await
        .unwrap();
    assert_eq!(failed["status"], "failed");
    assert!(
        failed["link"].as_str().unwrap().contains(&remote_link),
        "{}",
        failed["link"]
    );

    // The parent sends to its finished remote child: a fresh task, as for a local child.
    b.fake
        .script(|ctx| hold_at(ctx, "resumed", "resumed result"));
    let sent = agent
        .tool(
            "t3_thread_send",
            json!({"environmentId": b_env, "threadId": remote, "message": "Continue where you left off."}),
        )
        .await
        .expect("send");
    let follow_up = sent["taskId"].as_str().expect("taskId").to_owned();
    assert_ne!(follow_up, task["taskId"].as_str().unwrap());
    let projection = a
        .until(&parent, |p| p["subagents"].as_array().unwrap().len() == 2)
        .await;
    let row = projection["subagents"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["id"] == follow_up)
        .unwrap()
        .clone();
    assert_eq!(row["status"], "running");
    assert_eq!(row["remoteChild"]["threadId"], remote);
    assert_eq!(row["remoteChild"]["environmentId"], b_env);
    assert_eq!(row["prompt"], "Continue where you left off.");
    let working = agent
        .tool("task_status", json!({"taskId": follow_up}))
        .await
        .unwrap();
    assert_eq!(working["workState"], "working", "{working}");
    assert!(
        working["link"].as_str().unwrap().contains(&remote_link),
        "{}",
        working["link"]
    );
    // The first task keeps its result.
    let first = agent
        .tool("task_status", json!({"taskId": task["taskId"]}))
        .await
        .unwrap();
    assert_eq!(first["status"], "failed");

    b.fake.release("resumed");
    a.until(&parent, |p| {
        p["subagents"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["id"] == follow_up && t["result"] == "resumed result")
    })
    .await;
    a.fake.script(|ctx| reply(ctx, "noted"));
    a.fake.release("parent");
    // The first task's wake was dropped when the agent read that result (`task_status`), so
    // the follow-up's wake is the one that runs.
    let settled = |p: &Value| {
        let runs = p["runs"].as_array().unwrap();
        runs.len() >= 2
            && runs
                .iter()
                .all(|r| ["completed", "cancelled"].contains(&r["status"].as_str().unwrap()))
    };
    a.until(&parent, settled).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    let projection = a.projection(&parent).await;
    assert!(settled(&projection), "{}", projection["runs"]);
    let wakes: Vec<String> = a
        .fake
        .turns()
        .iter()
        .map(|t| t.text.clone())
        .filter(|t| t.contains("resumed result"))
        .collect();
    assert_eq!(wakes.len(), 1, "{wakes:?}");
    let done = agent
        .tool("task_status", json!({"taskId": follow_up}))
        .await
        .unwrap();
    assert_eq!(done["status"], "completed");
    assert_eq!(done["summary"], "resumed result");
}
