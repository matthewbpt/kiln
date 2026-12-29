//! SETTLE1: a project's `runOnSettle` script runs when a thread settles, as T3's
//! `ThreadSettlementService.runSettleScript`: only in the thread's own worktree, once per
//! settlement, one script at a time.

mod support;

use std::path::{Path, PathBuf};
use std::time::Duration;

use kiln_server::control::{self, Reply, Request, Work};
use serde_json::{Value, json};
use support::fake_provider::FakeProvider;
use support::rpc::Rpc;
use support::{Harness, init_repo};

const MARKER: &str = "settled.marker";

/// A settle script that logs its start and end to `<root>/settle.log`, marks its working
/// directory, and waits while `<root>/hold` exists.
fn settle_script() -> Value {
    let command = format!(
        "echo start >> \"$T3CODE_PROJECT_ROOT/settle.log\"; echo ran >> {MARKER}; \
         while [ -f \"$T3CODE_PROJECT_ROOT/hold\" ]; do sleep 0.02; done; \
         echo end >> \"$T3CODE_PROJECT_ROOT/settle.log\""
    );
    json!([{"id": "clean", "name": "Clean", "icon": "build", "runOnWorktreeCreate": false,
            "runOnSettle": true, "command": command}])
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
    let path = repo.join("wt").join(name);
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

fn log(repo: &Path) -> Vec<String> {
    std::fs::read_to_string(repo.join("settle.log"))
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

/// Settles a fresh thread in a fresh worktree and waits for its script: settle scripts run in
/// settlement order, so every settlement before it has been decided once this returns.
async fn probe(rpc: &mut Rpc, repo: &Path, name: &str) {
    let worktree = add_worktree(repo, name);
    create_thread(rpc, name, Some(&worktree)).await;
    settle(rpc, name, &format!("settle-{name}")).await;
    until(|| runs_in(&worktree) == 1).await;
}

/// Starts a script that holds the runner until [`release`]; returns once it is running.
async fn hold(rpc: &mut Rpc, repo: &Path) {
    std::fs::write(repo.join("hold"), "").unwrap();
    let worktree = add_worktree(repo, "blocker");
    create_thread(rpc, "blocker", Some(&worktree)).await;
    settle(rpc, "blocker", "settle-blocker").await;
    until(|| runs_in(&worktree) == 1).await;
}

fn release(repo: &Path) {
    std::fs::remove_file(repo.join("hold")).unwrap();
}

async fn rpc_setup(harness: &Harness, repo: &Path) -> Rpc {
    let mut rpc = harness.rpc().await;
    project(&mut rpc, repo, settle_script()).await;
    rpc
}

#[tokio::test]
async fn a_thread_in_the_main_checkout_runs_no_settle_script() {
    let fake = FakeProvider::new();
    let harness = Harness::start_fake(&fake).await;
    let repo = init_repo();
    let mut rpc = rpc_setup(&harness, repo.path()).await;
    create_thread(&mut rpc, "t", None).await;
    settle(&mut rpc, "t", "settle-1").await;
    probe(&mut rpc, repo.path(), "probe").await;
    assert_eq!(runs_in(repo.path()), 0);
    assert_eq!(log(repo.path()).len(), 2, "only the probe ran");
    harness.stop().await;
}

#[tokio::test]
async fn a_settlement_runs_its_script_once_and_a_new_settlement_runs_it_again() {
    let fake = FakeProvider::new();
    let harness = Harness::start_fake(&fake).await;
    let repo = init_repo();
    let worktree = add_worktree(repo.path(), "work");
    let mut rpc = rpc_setup(&harness, repo.path()).await;
    create_thread(&mut rpc, "t", Some(&worktree)).await;
    let at = "2026-01-01T00:00:00.000Z";
    rpc.ok(
        "orchestration.dispatchCommand",
        json!({"type": "thread.settle", "commandId": "s1", "threadId": "t", "settledAt": at}),
    )
    .await;
    until(|| runs_in(&worktree) == 1).await;
    // Settled again at the same moment: the same settlement, so no second run.
    let again = rpc
        .call(
            "orchestration.dispatchCommand",
            json!({"type": "thread.settle", "commandId": "s2", "threadId": "t", "settledAt": at}),
        )
        .await;
    probe(&mut rpc, repo.path(), "probe-1").await;
    assert_eq!(runs_in(&worktree), 1, "settle again: {again:?}");

    rpc.ok(
        "orchestration.dispatchCommand",
        json!({"type": "thread.unsettle", "commandId": "u1", "threadId": "t", "reason": "user"}),
    )
    .await;
    settle(&mut rpc, "t", "s3").await;
    until(|| runs_in(&worktree) == 2).await;
    harness.stop().await;
}

#[tokio::test]
async fn a_thread_deleted_or_unsettled_while_queued_runs_no_script() {
    let fake = FakeProvider::new();
    let harness = Harness::start_fake(&fake).await;
    let repo = init_repo();
    let mut rpc = rpc_setup(&harness, repo.path()).await;
    hold(&mut rpc, repo.path()).await;
    let (deleted, unsettled) = (
        add_worktree(repo.path(), "deleted"),
        add_worktree(repo.path(), "unsettled"),
    );
    create_thread(&mut rpc, "deleted", Some(&deleted)).await;
    create_thread(&mut rpc, "unsettled", Some(&unsettled)).await;
    settle(&mut rpc, "deleted", "s1").await;
    settle(&mut rpc, "unsettled", "s2").await;
    rpc.ok(
        "orchestration.dispatchCommand",
        json!({"type": "thread.delete", "commandId": "d", "threadId": "deleted"}),
    )
    .await;
    rpc.ok(
        "orchestration.dispatchCommand",
        json!({"type": "thread.unsettle", "commandId": "u", "threadId": "unsettled", "reason": "user"}),
    )
    .await;
    release(repo.path());
    probe(&mut rpc, repo.path(), "probe").await;
    assert_eq!(runs_in(&deleted), 0);
    assert_eq!(runs_in(&unsettled), 0);
    harness.stop().await;
}

#[tokio::test]
async fn a_thread_whose_worktree_moved_while_queued_runs_no_script() {
    let fake = FakeProvider::new();
    let harness = Harness::start_fake(&fake).await;
    let repo = init_repo();
    let mut rpc = rpc_setup(&harness, repo.path()).await;
    hold(&mut rpc, repo.path()).await;
    let (before, after) = (
        add_worktree(repo.path(), "before"),
        add_worktree(repo.path(), "after"),
    );
    create_thread(&mut rpc, "t", Some(&before)).await;
    settle(&mut rpc, "t", "s1").await;
    rpc.ok(
        "orchestration.dispatchCommand",
        json!({"type": "thread.metadata.update", "commandId": "m", "threadId": "t",
               "worktreePath": after.display().to_string()}),
    )
    .await;
    release(repo.path());
    probe(&mut rpc, repo.path(), "probe").await;
    assert_eq!(runs_in(&before), 0);
    assert_eq!(runs_in(&after), 0);
    harness.stop().await;
}

#[tokio::test]
async fn a_worktree_that_no_longer_exists_runs_no_script() {
    let fake = FakeProvider::new();
    let harness = Harness::start_fake(&fake).await;
    let repo = init_repo();
    let mut rpc = rpc_setup(&harness, repo.path()).await;
    let gone = add_worktree(repo.path(), "gone");
    create_thread(&mut rpc, "t", Some(&gone)).await;
    std::fs::remove_dir_all(&gone).unwrap();
    settle(&mut rpc, "t", "s1").await;
    probe(&mut rpc, repo.path(), "probe").await;
    assert!(!gone.exists(), "the script did not recreate it");
    assert_eq!(log(repo.path()).len(), 2, "only the probe ran");
    harness.stop().await;
}

#[tokio::test]
async fn settle_scripts_run_one_at_a_time_in_settlement_order() {
    let fake = FakeProvider::new();
    let harness = Harness::start_fake(&fake).await;
    let repo = init_repo();
    let mut rpc = rpc_setup(&harness, repo.path()).await;
    hold(&mut rpc, repo.path()).await;
    let (a, b) = (
        add_worktree(repo.path(), "a"),
        add_worktree(repo.path(), "b"),
    );
    create_thread(&mut rpc, "a", Some(&a)).await;
    create_thread(&mut rpc, "b", Some(&b)).await;
    settle(&mut rpc, "a", "s1").await;
    settle(&mut rpc, "b", "s2").await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        (runs_in(&a), runs_in(&b)),
        (0, 0),
        "queued behind the running script"
    );
    release(repo.path());
    until(|| log(repo.path()).len() == 6).await;
    assert_eq!(
        log(repo.path()),
        ["start", "end", "start", "end", "start", "end"]
    );
    assert_eq!((runs_in(&a), runs_in(&b)), (1, 1));
    harness.stop().await;
}

/// T3's `SETTLE_SCRIPT_SLOT_TIMEOUT`: a script still running after the timeout keeps running
/// but no longer holds back the next settlement's.
#[tokio::test]
async fn a_script_that_outlives_the_slot_timeout_lets_the_next_one_start() {
    let fake = FakeProvider::new();
    let harness = Harness::start_fake_in_with(tempfile::tempdir().unwrap(), &fake, |options| {
        options.settle_script_slot_timeout = Duration::from_millis(300);
    })
    .await;
    let repo = init_repo();
    let mut rpc = rpc_setup(&harness, repo.path()).await;
    hold(&mut rpc, repo.path()).await;
    probe(&mut rpc, repo.path(), "probe").await;
    assert_eq!(log(repo.path()), ["start", "start"], "the first still runs");
    release(repo.path());
    until(|| log(repo.path()).len() == 4).await;
    harness.stop().await;
}

async fn work(harness: &Harness) -> Work {
    match control::request(harness.home.path(), &Request::Work).await {
        Ok(Reply::Work(work)) => work,
        other => panic!("{other:?}"),
    }
}

/// From the settlement on, as the next server doesn't make up for it.
#[tokio::test]
async fn a_settle_script_is_work_from_the_settlement_until_it_ends() {
    let fake = FakeProvider::new();
    let harness = Harness::start_fake_in_with(tempfile::tempdir().unwrap(), &fake, |options| {
        options.settle_script_slot_timeout = Duration::from_millis(300);
    })
    .await;
    let repo = init_repo();
    let mut rpc = rpc_setup(&harness, repo.path()).await;
    let scripts = |scripts| Work {
        scripts,
        ..Work::default()
    };
    assert_eq!(work(&harness).await, Work::default());

    std::fs::write(repo.path().join("hold"), "").unwrap();
    for (name, settled) in [("a", 1), ("b", 2)] {
        let worktree = add_worktree(repo.path(), name);
        create_thread(&mut rpc, name, Some(&worktree)).await;
        settle(&mut rpc, name, &format!("settle-{name}")).await;
        assert_eq!(work(&harness).await, scripts(settled), "at once");
    }
    // Both, also when they don't hold the slot any more.
    until(|| log(repo.path()).len() == 2).await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(work(&harness).await, scripts(2));

    release(repo.path());
    until(|| log(repo.path()).len() == 4).await;
    for _ in 0..200 {
        if work(&harness).await.is_empty() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("{:?}", work(&harness).await);
}

/// It keeps the script's output open, and the slot as long as a script may.
#[tokio::test]
async fn a_settle_script_that_has_ended_is_no_work_while_what_it_started_goes_on() {
    let fake = FakeProvider::new();
    let harness = Harness::start_fake(&fake).await;
    let repo = init_repo();
    let worktree = add_worktree(repo.path(), "work");
    let mut rpc = harness.rpc().await;
    let command = "(echo started >> settled.marker; while [ -f \"$T3CODE_PROJECT_ROOT/hold\" ]; \
                   do sleep 0.02; done) &";
    let script = json!([{"id": "clean", "name": "Clean", "icon": "build",
        "runOnWorktreeCreate": false, "runOnSettle": true, "command": command}]);
    project(&mut rpc, repo.path(), script).await;
    create_thread(&mut rpc, "t", Some(&worktree)).await;
    std::fs::write(repo.path().join("hold"), "").unwrap();
    settle(&mut rpc, "t", "settle-1").await;
    until(|| runs_in(&worktree) == 1).await;

    let idle = async {
        while !work(&harness).await.is_empty() {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    };
    let idle = tokio::time::timeout(Duration::from_secs(10), idle).await;
    release(repo.path());
    idle.expect("only what the script started still runs");
}

#[tokio::test]
async fn t3_json_supplies_the_settle_script_when_the_project_has_none() {
    let fake = FakeProvider::new();
    let harness = Harness::start_fake(&fake).await;
    let repo = init_repo();
    std::fs::write(
        repo.path().join("t3.json"),
        format!(
            r#"{{ "scripts": [ {{ "name": "Clean", "command": "touch {MARKER}", "runOnSettle": true }} ] }}"#
        ),
    )
    .unwrap();
    let worktree = add_worktree(repo.path(), "work");
    let mut rpc = harness.rpc().await;
    project(&mut rpc, repo.path(), json!([])).await;
    create_thread(&mut rpc, "t", Some(&worktree)).await;
    settle(&mut rpc, "t", "s1").await;
    until(|| worktree.join(MARKER).exists()).await;
    harness.stop().await;
}

/// A subagent sharing its parent's worktree leaves the cleanup to the parent.
#[tokio::test]
async fn a_child_thread_sharing_its_parents_worktree_runs_no_script() {
    use support::fake_provider::{hold_at, reply};
    let fake = FakeProvider::new();
    let harness = Harness::start_fake(&fake).await;
    let repo = init_repo();
    let mut rpc = rpc_setup(&harness, repo.path()).await;
    fake.script(|ctx| hold_at(ctx, "parent", "parent done"));
    let launched = rpc
        .ok(
            "orchestration.launchThread",
            json!({"commandId": "l", "projectId": "project-1", "title": "Parent",
                   "generateTitle": false,
                   "modelSelection": {"instanceId": "claudeAgent", "model": "fake-model"},
                   "runtimeMode": "full-access", "interactionMode": "default",
                   "workspaceStrategy": {"type": "worktree", "baseRef": "main"},
                   "initialMessage": {"text": "parent task", "attachments": []}}),
        )
        .await;
    let parent = launched["threadId"].as_str().unwrap().to_owned();
    let mut running = false;
    for _ in 0..200 {
        let projection = rpc
            .ok(
                "orchestration.getThreadProjection",
                json!({"threadId": parent}),
            )
            .await;
        if projection["runs"][0]["status"] == "running" && !fake.opened().is_empty() {
            running = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(running, "the parent never started");
    let config = fake.opened()[0].mcp.clone().unwrap();
    let mut mcp = support::mcp::Mcp::connect(&config.endpoint, &config.authorization_header).await;

    fake.script(|ctx| reply(ctx, "child result"));
    let task = mcp
        .tool(
            "delegate_task",
            json!({"task": "shared work", "mode": "async"}),
        )
        .await
        .expect("delegate");
    let child = task["childThreadId"].as_str().unwrap().to_owned();
    let mut shell = Value::Null;
    for _ in 0..200 {
        let projection = rpc
            .ok(
                "orchestration.getThreadProjection",
                json!({"threadId": child}),
            )
            .await;
        if projection["runs"][0]["status"] == "completed" {
            shell = projection["thread"].clone();
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let worktree = PathBuf::from(
        shell["worktreePath"]
            .as_str()
            .expect("the child's worktree"),
    );
    let parent_projection = rpc
        .ok(
            "orchestration.getThreadProjection",
            json!({"threadId": parent}),
        )
        .await;
    assert_eq!(
        parent_projection["thread"]["worktreePath"], shell["worktreePath"],
        "the child shares the parent's worktree"
    );
    assert_eq!(shell["lineage"]["parentThreadId"], parent.as_str());

    settle(&mut rpc, &child, "settle-child").await;
    probe(&mut rpc, repo.path(), "probe").await;
    assert_eq!(runs_in(&worktree), 0);
    fake.release("parent");
    harness.stop().await;
}

/// T3's "retries the settle script on a re-emitted settlement after a failed start": a script
/// that could not start does not count as this settlement's run.
#[tokio::test]
async fn a_script_that_failed_to_start_runs_when_the_settlement_is_re_emitted() {
    use std::os::unix::fs::PermissionsExt;
    let fake = FakeProvider::new();
    let harness = Harness::start_fake(&fake).await;
    let repo = init_repo();
    let worktree = add_worktree(repo.path(), "work");
    let mut rpc = rpc_setup(&harness, repo.path()).await;
    create_thread(&mut rpc, "t", Some(&worktree)).await;
    let at = "2026-01-01T00:00:00.000Z";
    let settle_at = |command: &str| json!({"type": "thread.settle", "commandId": command, "threadId": "t", "settledAt": at});
    // The shell cannot enter the worktree, so the script cannot start.
    std::fs::set_permissions(&worktree, std::fs::Permissions::from_mode(0o000)).unwrap();
    rpc.ok("orchestration.dispatchCommand", settle_at("s1"))
        .await;
    probe(&mut rpc, repo.path(), "probe").await;
    std::fs::set_permissions(&worktree, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(runs_in(&worktree), 0);

    rpc.ok("orchestration.dispatchCommand", settle_at("s2"))
        .await;
    until(|| runs_in(&worktree) == 1).await;
    harness.stop().await;
}
