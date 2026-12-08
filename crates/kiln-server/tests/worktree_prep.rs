//! Launching into a new worktree: the run is `preparing` while the worktree is made, its branch
//! gets a name from the first message, the project's setup script runs, then the run starts.

mod support;

use std::time::Duration;

use serde_json::{Value, json};
use support::fake_provider::*;
use support::rpc::Rpc;
use support::{Harness, init_repo};

fn launch(message: &str) -> Value {
    json!({
        "commandId": "cmd-launch", "projectId": "project-1", "title": "Work", "generateTitle": false,
        "modelSelection": {"instanceId": "claudeAgent", "model": "fake-model"},
        "runtimeMode": "full-access", "interactionMode": "default",
        "workspaceStrategy": {"type": "worktree", "baseRef": "main"},
        "initialMessage": {"text": message, "attachments": []},
    })
}

async fn projection_when(rpc: &mut Rpc, thread: &str, ready: impl Fn(&Value) -> bool) -> Value {
    for _ in 0..300 {
        let p = rpc
            .ok(
                "orchestration.getThreadProjection",
                json!({"threadId": thread}),
            )
            .await;
        if ready(&p) {
            return p;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("the thread never reached the expected state");
}

async fn project(rpc: &mut Rpc, repo: &std::path::Path, scripts: Value) {
    rpc.ok(
        "projects.mutate",
        json!({"type": "project.create", "commandId": "p", "projectId": "project-1",
               "title": "Demo", "workspaceRoot": repo.display().to_string(), "scripts": scripts}),
    )
    .await;
}

fn done(p: &Value) -> bool {
    p["runs"][0]["status"] == "completed"
}

#[tokio::test]
async fn the_branch_is_renamed_from_the_first_message_before_the_agent_starts() {
    let fake = FakeProvider::new();
    let harness = Harness::start_fake(&fake).await;
    let repo = init_repo();
    let mut rpc = harness.rpc().await;
    project(&mut rpc, repo.path(), json!([])).await;
    fake.script(|ctx| reply(ctx, "ok"));
    let launched = rpc
        .ok("orchestration.launchThread", launch("Fix the login bug"))
        .await;
    let thread = launched["threadId"].as_str().unwrap().to_owned();
    assert_eq!(launched["projection"]["runs"][0]["status"], "preparing");
    let finished = projection_when(&mut rpc, &thread, done).await;
    assert_eq!(finished["thread"]["branch"], "kiln/fix-the-login-bug");
    let branches = std::process::Command::new("git")
        .args(["branch", "--format=%(refname:short)"])
        .current_dir(repo.path())
        .output()
        .unwrap();
    let branches = String::from_utf8_lossy(&branches.stdout);
    assert!(
        branches.lines().any(|b| b == "kiln/fix-the-login-bug"),
        "{branches}"
    );
    // The temporary `kiln/<hex>` branch is gone.
    assert_eq!(
        branches.lines().filter(|b| b.starts_with("kiln/")).count(),
        1,
        "{branches}"
    );
}

#[tokio::test]
async fn a_projects_setup_script_runs_in_the_worktree_with_the_t3_environment() {
    let fake = FakeProvider::new();
    let harness = Harness::start_fake(&fake).await;
    let repo = init_repo();
    let mut rpc = harness.rpc().await;
    project(
        &mut rpc,
        repo.path(),
        json!([{"id": "setup", "name": "Setup", "icon": "configure", "runOnWorktreeCreate": true,
                "command": "echo \"$T3CODE_PROJECT_ROOT|$T3CODE_WORKTREE_PATH\" > setup.out"}]),
    )
    .await;
    fake.script(|ctx| reply(ctx, "ok"));
    let launched = rpc.ok("orchestration.launchThread", launch("work")).await;
    let thread = launched["threadId"].as_str().unwrap().to_owned();
    let finished = projection_when(&mut rpc, &thread, done).await;
    let worktree = finished["thread"]["worktreePath"].as_str().unwrap();
    let out = std::fs::read_to_string(format!("{worktree}/setup.out")).unwrap();
    assert_eq!(out.trim(), format!("{}|{worktree}", repo.path().display()));
    // The agent only started once the script was done.
    assert_eq!(fake.opened()[0].cwd, std::path::PathBuf::from(worktree));
}

#[tokio::test]
async fn t3_json_supplies_the_setup_script_when_the_project_has_none() {
    let fake = FakeProvider::new();
    let harness = Harness::start_fake(&fake).await;
    let repo = init_repo();
    std::fs::write(
        repo.path().join("t3.json"),
        r#"{ "scripts": [ { "name": "Setup", "command": "touch from-t3-json", "runOnWorktreeCreate": true } ] }"#,
    )
    .unwrap();
    let mut rpc = harness.rpc().await;
    project(&mut rpc, repo.path(), json!([])).await;
    fake.script(|ctx| reply(ctx, "ok"));
    let launched = rpc.ok("orchestration.launchThread", launch("work")).await;
    let thread = launched["threadId"].as_str().unwrap().to_owned();
    let finished = projection_when(&mut rpc, &thread, done).await;
    let worktree = finished["thread"]["worktreePath"].as_str().unwrap();
    assert!(std::path::Path::new(&format!("{worktree}/from-t3-json")).exists());
}

#[tokio::test]
async fn a_failing_setup_script_fails_the_run_without_starting_the_agent() {
    let fake = FakeProvider::new();
    let harness = Harness::start_fake(&fake).await;
    let repo = init_repo();
    let mut rpc = harness.rpc().await;
    project(
        &mut rpc,
        repo.path(),
        json!([{"id": "setup", "name": "Setup", "icon": "configure", "runOnWorktreeCreate": true,
                "command": "echo nope >&2; exit 3"}]),
    )
    .await;
    let launched = rpc.ok("orchestration.launchThread", launch("work")).await;
    let thread = launched["threadId"].as_str().unwrap().to_owned();
    let failed = projection_when(&mut rpc, &thread, |p| p["runs"][0]["status"] == "failed").await;
    let error = failed["turnItems"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["type"] == "error")
        .unwrap();
    assert_eq!(error["failure"]["code"], "workspace_preparation_failed");
    let message = error["failure"]["message"].as_str().unwrap();
    assert!(
        message.contains("Setup script exited with 3") && message.contains("nope"),
        "{message}"
    );
    assert!(fake.opened().is_empty(), "the agent never started");
}

#[tokio::test]
async fn interrupting_a_preparing_run_ends_it_without_a_spurious_failure() {
    let fake = FakeProvider::new();
    let harness = Harness::start_fake(&fake).await;
    let repo = init_repo();
    let mut rpc = harness.rpc().await;
    project(
        &mut rpc,
        repo.path(),
        json!([{"id": "setup", "name": "Setup", "icon": "configure", "runOnWorktreeCreate": true,
                "command": "sleep 1"}]),
    )
    .await;
    let launched = rpc.ok("orchestration.launchThread", launch("work")).await;
    let thread = launched["threadId"].as_str().unwrap().to_owned();
    let run = launched["projection"]["runs"][0]["id"].clone();
    rpc.ok(
        "orchestration.dispatchCommand",
        json!({"type": "run.interrupt", "commandId": "stop", "threadId": thread, "runId": run}),
    )
    .await;
    tokio::time::sleep(Duration::from_millis(1600)).await;
    let after = rpc
        .ok(
            "orchestration.getThreadProjection",
            json!({"threadId": thread}),
        )
        .await;
    let status = after["runs"][0]["status"].as_str().unwrap();
    assert_eq!(status, "interrupted", "{after}");
    assert!(fake.opened().is_empty(), "the agent never started");
}

#[tokio::test]
async fn generated_branches_take_the_prefix_from_the_settings() {
    let fake = FakeProvider::new();
    let harness = Harness::start_fake(&fake).await;
    std::fs::write(
        harness.home.path().join("settings.json"),
        r#"{"worktreeBranchPrefix": "team/"}"#,
    )
    .unwrap();
    let repo = init_repo();
    let mut rpc = harness.rpc().await;
    project(&mut rpc, repo.path(), json!([])).await;
    fake.script(|ctx| reply(ctx, "ok"));
    let launched = rpc
        .ok("orchestration.launchThread", launch("Fix the login bug"))
        .await;
    let branch = launched["projection"]["thread"]["branch"].as_str().unwrap();
    assert!(branch.starts_with("team/"), "{branch}");
    let thread = launched["threadId"].as_str().unwrap().to_owned();
    // Still recognised as temporary, so it is renamed from the first message.
    let finished = projection_when(&mut rpc, &thread, done).await;
    assert_eq!(finished["thread"]["branch"], "team/fix-the-login-bug");
}

/// WT2: with `worktreeManager: "worktrunk"`, a thread's worktree is made by `wt` run in the
/// thread's `worktrunk` terminal, so worktrunk's hooks see what the user's shell sets up (here a
/// variable only `.zshrc` exports, as a registry token often is), not the server's bare
/// environment. Skipped without `wt` or zsh.
#[tokio::test]
async fn worktrunk_runs_in_the_threads_terminal_so_hooks_get_the_shells_environment() {
    let installed = std::process::Command::new("wt")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success());
    if !installed || !std::path::Path::new("/bin/zsh").exists() {
        eprintln!("skipping: needs `wt` and /bin/zsh");
        return;
    }
    let shell_home = tempfile::tempdir().unwrap();
    let rc = shell_home.path().join("zdotdir");
    std::fs::create_dir_all(&rc).unwrap();
    std::fs::write(rc.join(".zshrc"), "export KILN_RC_TOKEN=from-zshrc\n").unwrap();
    // worktrunk's user config: worktrees under the temp folder, and a user hook (user hooks need
    // no approval) that fails without the variable.
    let config = shell_home.path().join("xdg/worktrunk");
    std::fs::create_dir_all(&config).unwrap();
    let wts = std::fs::canonicalize(shell_home.path())
        .unwrap()
        .join("wts");
    std::fs::write(
        config.join("config.toml"),
        format!(
            "worktree-path = \"{}/{{{{ branch | sanitize }}}}\"\n\
             pre-start = \"test -n \\\"$KILN_RC_TOKEN\\\" && printf %s $KILN_RC_TOKEN > token.txt\"\n",
            wts.display()
        ),
    )
    .unwrap();
    let terminal_env: Vec<(String, String)> = std::env::vars()
        .filter(|(key, _)| key != "KILN_RC_TOKEN")
        .chain([
            ("SHELL".into(), "/bin/zsh".into()),
            ("ZDOTDIR".into(), rc.display().to_string()),
            (
                "XDG_CONFIG_HOME".into(),
                shell_home.path().join("xdg").display().to_string(),
            ),
        ])
        .collect();

    let fake = FakeProvider::new();
    let home = tempfile::tempdir().unwrap();
    std::fs::write(
        home.path().join("settings.json"),
        r#"{"worktreeManager": "worktrunk"}"#,
    )
    .unwrap();
    let harness = Harness::start_fake_in_with(home, &fake, |options| {
        options.terminal_env = Some(terminal_env);
    })
    .await;
    let repo = init_repo();
    let mut rpc = harness.rpc().await;
    project(&mut rpc, repo.path(), json!([])).await;
    fake.script(|ctx| reply(ctx, "ok"));
    let launched = rpc
        .ok("orchestration.launchThread", launch("Fix the login bug"))
        .await;
    let thread = launched["threadId"].as_str().unwrap().to_owned();
    let finished = projection_when(&mut rpc, &thread, done).await;

    let worktree = finished["thread"]["worktreePath"].as_str().unwrap();
    assert!(
        worktree.starts_with(&wts.display().to_string()),
        "{worktree}"
    );
    assert_eq!(
        std::fs::read_to_string(std::path::Path::new(worktree).join("token.txt")).unwrap(),
        "from-zshrc"
    );
}
