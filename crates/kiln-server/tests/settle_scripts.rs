//! SETTLE1: a project's `runOnSettle` script runs when a thread settles, as T3's
//! `ThreadSettlementService.runSettleScript`: only in the thread's own worktree, once per
//! settlement, one script at a time.

mod support;

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Value, json};
use support::fake_provider::FakeProvider;
use support::rpc::Rpc;
use support::{Harness, init_repo};

const MARKER: &str = "settled.marker";

/// A settle script that appends a line to `settled.marker` in its working directory.
fn settle_script() -> Value {
    json!([{"id": "clean", "name": "Clean", "icon": "build", "runOnWorktreeCreate": false,
            "runOnSettle": true, "command": format!("echo ran >> {MARKER}")}])
}

async fn project(rpc: &mut Rpc, repo: &Path, scripts: Value) {
    rpc.ok(
        "projects.mutate",
        json!({"type": "project.create", "commandId": "p", "projectId": "project-1",
               "title": "Demo", "workspaceRoot": repo.display().to_string(), "scripts": scripts}),
    )
    .await;
}

/// `git worktree add` a new worktree of `repo` on branch `name`.
fn add_worktree(repo: &Path, name: &str) -> PathBuf {
    let path = repo.parent().unwrap().join(format!(
        "{}-{name}",
        repo.file_name().unwrap().to_string_lossy()
    ));
    let out = std::process::Command::new("git")
        .args(["worktree", "add", "-q", "-b", name])
        .arg(&path)
        .current_dir(repo)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    path
}

async fn create_thread(rpc: &mut Rpc, thread: &str, worktree: Option<&Path>) {
    rpc.ok(
        "orchestration.dispatchCommand",
        json!({
            "type": "thread.create", "createdBy": "user", "creationSource": "mobile",
            "commandId": format!("create-{thread}"), "threadId": thread, "projectId": "project-1",
            "title": thread,
            "modelSelection": {"instanceId": "claudeAgent", "model": "fake-model"},
            "runtimeMode": "full-access", "interactionMode": "default",
            "branch": null, "worktreePath": worktree.map(|p| p.display().to_string()),
        }),
    )
    .await;
}

async fn settle(rpc: &mut Rpc, thread: &str, command: &str) {
    rpc.ok(
        "orchestration.dispatchCommand",
        json!({"type": "thread.settle", "commandId": command, "threadId": thread}),
    )
    .await;
}

fn runs_in(dir: &Path) -> usize {
    std::fs::read_to_string(dir.join(MARKER))
        .map(|text| text.lines().count())
        .unwrap_or(0)
}

async fn until(mut ready: impl FnMut() -> bool) {
    for _ in 0..200 {
        if ready() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("timed out");
}

#[tokio::test]
async fn settling_a_thread_runs_the_settle_script_in_its_worktree() {
    let fake = FakeProvider::new();
    let harness = Harness::start_fake(&fake).await;
    let repo = init_repo();
    let worktree = add_worktree(repo.path(), "work");
    let mut rpc = harness.rpc().await;
    project(&mut rpc, repo.path(), settle_script()).await;
    create_thread(&mut rpc, "t", Some(&worktree)).await;

    settle(&mut rpc, "t", "settle-1").await;
    until(|| runs_in(&worktree) == 1).await;
    assert_eq!(runs_in(repo.path()), 0, "never in the main checkout");
    harness.stop().await;
}

fn alive(pid: u64) -> bool {
    // SAFETY: signal 0 only checks that the process exists.
    unsafe { libc::kill(pid as i32, 0) == 0 }
}

/// `terminals.closeOnSettle`: settling stops the thread's `stopOnSettle` terminals (a dev
/// server, say) and leaves its other terminals alone, worktree or not.
#[tokio::test]
async fn settling_stops_the_threads_stop_on_settle_terminals_only() {
    let fake = FakeProvider::new();
    let harness = Harness::start_fake(&fake).await;
    let repo = init_repo();
    let mut rpc = harness.rpc().await;
    project(&mut rpc, repo.path(), json!([])).await;
    create_thread(&mut rpc, "t", None).await;
    let open = |terminal: &str, stop: bool| {
        json!({"threadId": "t", "terminalId": terminal, "cwd": repo.path().display().to_string(),
               "env": {"T3CODE_TERMINAL_SHELL": "/bin/sh", "PS1": "$ ", "ENV": ""},
               "stopOnSettle": stop})
    };
    let dev = rpc.ok("terminal.open", open("dev", true)).await["pid"]
        .as_u64()
        .unwrap();
    let shell = rpc.ok("terminal.open", open("shell", false)).await["pid"]
        .as_u64()
        .unwrap();
    // Another thread's stopOnSettle terminal is not this settlement's business.
    create_thread(&mut rpc, "other", None).await;
    let mut elsewhere = open("dev", true);
    elsewhere["threadId"] = json!("other");
    let other = rpc.ok("terminal.open", elsewhere).await["pid"]
        .as_u64()
        .unwrap();

    settle(&mut rpc, "t", "settle-1").await;
    until(|| !alive(dev)).await;
    assert!(alive(shell), "a plain terminal keeps running");
    assert!(alive(other), "another thread's terminal keeps running");
    harness.stop().await;
}
