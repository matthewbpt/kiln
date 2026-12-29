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
    let mut last = Value::Null;
    for _ in 0..300 {
        last = rpc
            .ok(
                "orchestration.getThreadProjection",
                json!({"threadId": thread}),
            )
            .await;
        if ready(&last) {
            return last;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("the thread never reached the expected state: {last}");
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
        .filter(|(key, _)| {
            !["KILN_RC_TOKEN", "SHELL", "ZDOTDIR", "XDG_CONFIG_HOME"].contains(&key.as_str())
        })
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

fn git_at(path: &std::path::Path, args: &[&str]) -> String {
    let output = std::process::Command::new("git")
        .args(args)
        .current_dir(path)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .unwrap();
    assert!(output.status.success(), "git {args:?}: {output:?}");
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

#[tokio::test]
async fn named_worktree_starts_at_the_selected_base_and_replays() {
    let fake = FakeProvider::new();
    let harness = Harness::start_fake(&fake).await;
    let repo = init_repo();
    git_at(repo.path(), &["branch", "stack-base"]);
    let base = git_at(repo.path(), &["rev-parse", "stack-base"]);
    git_at(
        repo.path(),
        &["commit", "--allow-empty", "-m", "advance main"],
    );
    let mut rpc = harness.rpc().await;
    project(&mut rpc, repo.path(), json!([])).await;
    fake.script(|ctx| reply(ctx, "ok"));

    let mut input = launch("Fix the login bug");
    input["workspaceStrategy"]["baseRef"] = json!("stack-base");
    input["workspaceStrategy"]["branch"] = json!("fix/NT1-login");
    let launched = rpc.ok("orchestration.launchThread", input.clone()).await;
    assert_eq!(launched["projection"]["thread"]["branch"], "fix/NT1-login");
    let thread_id = launched["threadId"].as_str().unwrap();
    let finished = projection_when(&mut rpc, thread_id, done).await;
    assert_eq!(finished["thread"]["branch"], "fix/NT1-login");
    let path = std::path::Path::new(finished["thread"]["worktreePath"].as_str().unwrap());
    assert!(
        path.file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("fix-NT1-login-")
    );
    assert_eq!(git_at(path, &["branch", "--show-current"]), "fix/NT1-login");
    assert_eq!(git_at(path, &["rev-parse", "HEAD"]), base);
    assert_eq!(
        kiln_git::actions::branch_base(path, "fix/NT1-login")
            .await
            .unwrap()
            .as_deref(),
        Some("stack-base")
    );
    let replayed = rpc.ok("orchestration.launchThread", input).await;
    assert_eq!(replayed["resumed"], true);
    assert_eq!(replayed["threadId"], thread_id);
}

#[tokio::test]
async fn unusable_worktree_names_are_refused_before_creating_a_thread() {
    let fake = FakeProvider::new();
    let harness = Harness::start_fake(&fake).await;
    let repo = init_repo();
    git_at(repo.path(), &["branch", "fix/a"]);
    git_at(repo.path(), &["branch", "WÖRK"]);
    git_at(repo.path(), &["config", "core.ignorecase", "true"]);
    let refs = git_at(repo.path(), &["show-ref", "--heads"]);
    let worktrees = git_at(repo.path(), &["worktree", "list", "--porcelain"]);
    let mut rpc = harness.rpc().await;
    project(&mut rpc, repo.path(), json!([])).await;
    let cases = [
        (
            "FIX/A",
            true,
            "Branch \"FIX/A\" already exists in project \"Demo\".",
        ),
        (
            "wörk",
            true,
            "Branch \"wörk\" already exists in project \"Demo\".",
        ),
        (
            "fix",
            true,
            "Branch \"fix\" cannot be created in project \"Demo\": branch \"fix/a\" exists.",
        ),
        (
            "fix/a/child",
            true,
            "Branch \"fix/a/child\" cannot be created in project \"Demo\": branch \"fix/a\" exists.",
        ),
        (
            "fix..login",
            true,
            "Branch \"fix..login\" is not a valid Git branch name.",
        ),
        (
            "-fix",
            true,
            "Branch \"-fix\" is not a valid Git branch name.",
        ),
        (
            "fix/a",
            false,
            "Branch \"fix/a\" already exists in project \"Demo\".",
        ),
    ];
    for (index, (branch, with_message, message)) in cases.into_iter().enumerate() {
        let id = format!("refusal-{index}");
        let mut input = launch("Keep the draft");
        input["commandId"] = json!(id);
        input["threadId"] = json!(id);
        input["workspaceStrategy"]["branch"] = json!(branch);
        if !with_message {
            input.as_object_mut().unwrap().remove("initialMessage");
        }
        let exit = rpc
            .call("orchestration.launchThread", input)
            .await
            .unwrap_err();
        assert_eq!(
            exit["cause"][0]["error"],
            json!({
                "_tag": "OrchestrationV2ThreadLaunchError",
                "commandId": id, "projectId": "project-1", "message": message,
            })
        );
        assert!(
            rpc.call("orchestration.getThreadProjection", json!({"threadId": id}))
                .await
                .is_err()
        );
    }
    assert_eq!(git_at(repo.path(), &["show-ref", "--heads"]), refs);
    assert_eq!(
        git_at(repo.path(), &["worktree", "list", "--porcelain"]),
        worktrees
    );
    assert!(!harness.home.path().join("worktrees").exists());
}

#[tokio::test]
async fn launching_in_a_hand_made_worktree_uses_it_without_creating_or_removing_anything() {
    let fake = FakeProvider::new();
    let harness = Harness::start_fake(&fake).await;
    let repo = init_repo();
    let siblings = tempfile::tempdir().unwrap();
    let worktree = siblings.path().canonicalize().unwrap().join("manual");
    let path = worktree.to_str().unwrap();
    git_at(repo.path(), &["worktree", "add", "-qb", "manual", path]);
    let branches = git_at(repo.path(), &["branch", "--list"]);
    let worktrees = git_at(repo.path(), &["worktree", "list", "--porcelain"]);

    let mut rpc = harness.rpc().await;
    project(
        &mut rpc,
        repo.path(),
        json!([{
            "id": "setup", "name": "Setup", "icon": "configure", "runOnWorktreeCreate": true,
            "command": "touch setup-ran",
        }]),
    )
    .await;
    fake.script(|ctx| reply(ctx, "done"));
    let mut input = launch("use my checkout");
    input["workspaceStrategy"] =
        json!({"type": "existing_worktree", "worktreePath": path, "branch": "manual"});
    let launched = rpc.ok("orchestration.launchThread", input).await;
    let thread = launched["threadId"].as_str().unwrap();
    let finished = projection_when(&mut rpc, thread, done).await;
    assert_eq!(finished["thread"]["branch"], "manual");
    assert_eq!(finished["thread"]["worktreePath"], path);
    assert_eq!(fake.opened()[0].cwd, worktree);
    assert!(!worktree.join("setup-ran").exists());

    rpc.ok(
        "orchestration.dispatchCommand",
        json!({
            "type": "thread.delete", "commandId": "delete-manual", "threadId": thread,
        }),
    )
    .await;
    assert!(worktree.is_dir());
    assert_eq!(git_at(repo.path(), &["branch", "--list"]), branches);
    assert_eq!(
        git_at(repo.path(), &["worktree", "list", "--porcelain"]),
        worktrees
    );
}
