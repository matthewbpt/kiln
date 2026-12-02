//! `git.runStackedAction`: commit, push and open a pull request, against a local bare `origin`
//! and the scripted [`FakeSourceControl`]. Nothing here reaches a network or a real host. The
//! first test replays what a real T3 server answered (`ws/oracle/git-actions.json`).

mod support;

use std::path::Path;
use std::sync::Arc;

use kiln_server::pull_requests::{FakeSourceControl, OpenPullRequest, SourceError};
use serde_json::{Value, json};
use support::fake_provider::FakeProvider;
use support::{Harness, fixture};

fn git(cwd: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .args(args)
        .current_dir(cwd)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

struct Sandbox {
    _dir: tempfile::TempDir,
    remote: std::path::PathBuf,
    repo: std::path::PathBuf,
}

impl Sandbox {
    /// `main` pushed to a local bare `origin`, as the oracle capture had it.
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let remote = root.join("remote.git");
        let repo = root.join("work/repo");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&remote).unwrap();
        git(&remote, &["init", "-q", "--bare", "-b", "main"]);
        git(&repo, &["init", "-q", "-b", "main"]);
        git(&repo, &["config", "user.email", "t@e.c"]);
        git(&repo, &["config", "user.name", "T"]);
        std::fs::write(repo.join("a.txt"), "hi\n").unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-q", "-m", "init"]);
        git(
            &repo,
            &["remote", "add", "origin", remote.to_str().unwrap()],
        );
        git(&repo, &["push", "-q", "-u", "origin", "main"]);
        Sandbox {
            _dir: dir,
            remote,
            repo,
        }
    }

    fn cwd(&self) -> String {
        self.repo.display().to_string()
    }

    fn write(&self, name: &str, text: &str) {
        std::fs::write(self.repo.join(name), text).unwrap();
    }

    fn remote_branches(&self) -> Vec<String> {
        git(
            &self.remote,
            &["for-each-ref", "--format=%(refname:short)", "refs/heads"],
        )
        .lines()
        .map(str::to_owned)
        .collect()
    }
}

async fn harness(fake: &Arc<FakeSourceControl>) -> Harness {
    Harness::start_fake_with_source(&FakeProvider::new(), fake.clone()).await
}

/// The progress events of one action and how its stream ended.
async fn run(rpc: &mut support::Rpc, input: Value) -> (Vec<Value>, Value) {
    let stream = rpc.subscribe("git.runStackedAction", input).await;
    rpc.finish(stream).await
}

fn finished(events: &[Value]) -> Value {
    let last = events.last().expect("events");
    assert_eq!(last["kind"], "action_finished", "{events:#?}");
    last["result"].clone()
}

/// Shas differ between runs: the oracle's are `<SHA>` / `<SHORT>`.
fn scrub(value: &Value, cwd: &str) -> Value {
    match value {
        Value::String(s) => {
            let s = s.replace(cwd, "<CWD>");
            let s = s
                .split(' ')
                .map(|word| {
                    let bare = word.trim_matches(|c| c == '[' || c == ']');
                    if bare.len() == 40 && bare.chars().all(|c| c.is_ascii_hexdigit()) {
                        word.replace(bare, "<SHA>")
                    } else if bare.len() == 7 && bare.chars().all(|c| c.is_ascii_hexdigit()) {
                        word.replace(bare, "<SHORT>")
                    } else {
                        word.to_owned()
                    }
                })
                .collect::<Vec<_>>()
                .join(" ");
            Value::String(s)
        }
        Value::Array(items) => Value::Array(items.iter().map(|v| scrub(v, cwd)).collect()),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| (k.clone(), scrub(v, cwd)))
                .collect(),
        ),
        other => other.clone(),
    }
}

fn status_of(mut status: Value, cwd: &str) -> Value {
    status["refsDigest"] = json!("<DIGEST>");
    scrub(&status, cwd)
}

#[tokio::test]
async fn the_actions_answer_like_a_real_t3_server() {
    let fake = Arc::new(FakeSourceControl::new());
    // The oracle's repository has no host this server could name.
    fake.set_create_answer(Err(SourceError::UnknownProvider));
    let harness = harness(&fake).await;
    let sandbox = Sandbox::new();
    let cwd = sandbox.cwd();
    let mut rpc = harness.rpc().await;
    let cases = fixture("ws/oracle/git-actions.json");
    let expect = |label: &str| {
        let case = &cases[label];
        (case["frames"].clone(), case["exit"].clone())
    };
    let check = |label: &str, events: &[Value], exit: &Value| {
        let (frames, expected_exit) = expect(label);
        assert_eq!(
            scrub(&json!(events), &cwd),
            frames,
            "{label}: frames\n{events:#?}"
        );
        assert_eq!(scrub(exit, &cwd), expected_exit, "{label}: exit");
    };

    let clean = status(&mut rpc, &cwd).await;
    assert_eq!(
        status_of(clean, &cwd),
        cases["status-clean"]["frames"][0]["Ok"],
        "status-clean"
    );

    let (events, exit) = run(
        &mut rpc,
        json!({"actionId": "a1", "cwd": cwd, "action": "commit", "commitMessage": "nothing"}),
    )
    .await;
    check("commit-clean", &events, &exit);

    sandbox.write("b.txt", "b\n");
    let (events, exit) = run(
        &mut rpc,
        json!({"actionId": "a2", "cwd": cwd, "action": "commit",
               "commitMessage": "Add b\n\nA body line.", "featureBranch": true}),
    )
    .await;
    check("commit-feature", &events, &exit);
    let after = status(&mut rpc, &cwd).await;
    assert_eq!(
        status_of(after, &cwd),
        cases["status-after-commit"]["frames"][0]["Ok"],
        "status-after-commit"
    );

    let (events, exit) = run(
        &mut rpc,
        json!({"actionId": "a3", "cwd": cwd, "action": "push"}),
    )
    .await;
    check("push-new", &events, &exit);
    assert!(
        sandbox
            .remote_branches()
            .contains(&"feature/add-b".to_owned())
    );
    let (events, exit) = run(
        &mut rpc,
        json!({"actionId": "a4", "cwd": cwd, "action": "push"}),
    )
    .await;
    check("push-again", &events, &exit);

    sandbox.write("c.txt", "c\n");
    sandbox.write("d.txt", "d\n");
    let (events, exit) = run(
        &mut rpc,
        json!({"actionId": "a5", "cwd": cwd, "action": "commit_push",
               "commitMessage": "Add c", "filePaths": ["c.txt"]}),
    )
    .await;
    check("commit-push-files", &events, &exit);
    let last = status(&mut rpc, &cwd).await;
    assert_eq!(
        status_of(last, &cwd),
        cases["status-final"]["frames"][0]["Ok"],
        "status-final"
    );

    let (events, exit) = run(
        &mut rpc,
        json!({"actionId": "a6", "cwd": cwd, "action": "create_pr"}),
    )
    .await;
    check("create-pr", &events, &exit);

    git(&sandbox.repo, &["checkout", "-q", "main"]);
    let (events, exit) = run(
        &mut rpc,
        json!({"actionId": "a7", "cwd": cwd, "action": "push"}),
    )
    .await;
    check("push-main-up-to-date", &events, &exit);

    git(&sandbox.repo, &["checkout", "-q", "--detach"]);
    let (events, exit) = run(
        &mut rpc,
        json!({"actionId": "a8", "cwd": cwd, "action": "push"}),
    )
    .await;
    check("push-detached", &events, &exit);
    let (events, exit) = run(
        &mut rpc,
        json!({"actionId": "a9", "cwd": cwd, "action": "push", "featureBranch": true}),
    )
    .await;
    check("feature-branch-push", &events, &exit);
    harness.stop().await;
}

async fn status(rpc: &mut support::Rpc, cwd: &str) -> Value {
    rpc.ok("vcs.refreshStatus", json!({"cwd": cwd})).await
}

/// A project with a thread in the sandbox, for actions that name one.
async fn thread_in(harness: &Harness, rpc: &mut support::Rpc, cwd: &str) -> String {
    rpc.ok(
        "projects.mutate",
        json!({"type": "project.create", "commandId": "p", "projectId": "project-1",
               "title": "Demo", "workspaceRoot": cwd}),
    )
    .await;
    let launched = rpc
        .ok(
            "orchestration.launchThread",
            json!({"commandId": "l", "projectId": "project-1", "title": "Work",
                   "modelSelection": {"instanceId": "claudeAgent", "model": "fake-model"},
                   "runtimeMode": "full-access", "interactionMode": "default",
                   "workspaceStrategy": {"type": "root"},
                   "initialMessage": {"text": "go", "attachments": []}}),
        )
        .await;
    let _ = harness;
    launched["threadId"].as_str().unwrap().to_owned()
}

async fn links_of(rpc: &mut support::Rpc, thread: &str) -> Vec<Value> {
    let projection = rpc
        .ok(
            "orchestration.getThreadProjection",
            json!({"threadId": thread}),
        )
        .await;
    projection["thread"]["pullRequests"]
        .as_array()
        .cloned()
        .unwrap_or_default()
}

#[tokio::test]
async fn commit_push_and_pr_opens_one_and_links_it_to_the_thread() {
    let fake = Arc::new(FakeSourceControl::new());
    fake.set_create_answer(Ok("https://github.com/acme/app/pull/41".into()));
    let harness = harness(&fake).await;
    let sandbox = Sandbox::new();
    let cwd = sandbox.cwd();
    let mut rpc = harness.rpc().await;
    let thread = thread_in(&harness, &mut rpc, &cwd).await;

    sandbox.write("feature.txt", "x\n");
    let (events, exit) = run(
        &mut rpc,
        json!({"actionId": "go", "cwd": cwd, "action": "commit_push_pr", "featureBranch": true,
               "commitMessage": "Add the feature", "threadId": thread}),
    )
    .await;
    assert_eq!(exit["_tag"], "Success", "{exit}");
    let result = finished(&events);
    assert_eq!(
        result["branch"],
        json!({"status": "created", "name": "feature/add-the-feature"})
    );
    assert_eq!(result["commit"]["status"], "created");
    assert_eq!(
        result["push"]["upstreamBranch"],
        "origin/feature/add-the-feature"
    );
    assert_eq!(result["pr"]["status"], "created");
    assert_eq!(result["pr"]["number"], 41);
    assert_eq!(result["pr"]["baseBranch"], "main");
    assert_eq!(result["pr"]["headBranch"], "feature/add-the-feature");
    assert_eq!(result["toast"]["cta"]["kind"], "open_pr");
    assert_eq!(
        result["toast"]["cta"]["url"],
        "https://github.com/acme/app/pull/41"
    );
    // The phases announced are the phases run, in order.
    assert_eq!(
        events[0]["phases"],
        json!(["branch", "commit", "push", "pr"])
    );

    // The host was asked for exactly one pull request, from the pushed branch.
    let created = fake.created();
    assert_eq!(created.len(), 1);
    assert_eq!(created[0].1.base_branch, "main");
    assert_eq!(created[0].1.head_branch, "feature/add-the-feature");
    assert!(
        created[0].1.title.contains("Add the feature"),
        "{:?}",
        created[0].1
    );
    assert!(created[0].1.body.contains("## Summary"));
    assert!(
        sandbox
            .remote_branches()
            .contains(&"feature/add-the-feature".to_owned())
    );

    // The thread now tracks it, as `created`.
    let links = links_of(&mut rpc, &thread).await;
    assert_eq!(links.len(), 1, "{links:?}");
    assert_eq!(links[0]["number"], 41);
    assert_eq!(links[0]["source"], "created");
    harness.stop().await;
}

#[tokio::test]
async fn a_branch_with_an_open_pull_request_opens_that_one() {
    let fake = Arc::new(FakeSourceControl::new());
    fake.set_open(
        "feature/add-b",
        OpenPullRequest {
            number: 9,
            url: "https://github.com/acme/app/pull/9".into(),
            title: "Already there".into(),
            base_branch: "main".into(),
            head_branch: "feature/add-b".into(),
        },
    );
    let harness = harness(&fake).await;
    let sandbox = Sandbox::new();
    let cwd = sandbox.cwd();
    let mut rpc = harness.rpc().await;
    sandbox.write("b.txt", "b\n");
    run(
        &mut rpc,
        json!({"actionId": "c", "cwd": cwd, "action": "commit", "commitMessage": "Add b",
               "featureBranch": true}),
    )
    .await;
    let (events, exit) = run(
        &mut rpc,
        json!({"actionId": "p", "cwd": cwd, "action": "create_pr"}),
    )
    .await;
    assert_eq!(exit["_tag"], "Success", "{exit}");
    let result = finished(&events);
    // The push happened first (the branch had no upstream), then the existing one was found.
    assert_eq!(result["push"]["status"], "pushed");
    assert_eq!(result["pr"]["status"], "opened_existing");
    assert_eq!(result["pr"]["number"], 9);
    assert_eq!(result["toast"]["title"], "Opened change request #9");
    assert!(fake.created().is_empty());
    harness.stop().await;
}

#[tokio::test]
async fn a_pull_request_from_the_default_branch_is_refused_before_anything_is_committed() {
    let fake = Arc::new(FakeSourceControl::new());
    let harness = harness(&fake).await;
    let sandbox = Sandbox::new();
    let cwd = sandbox.cwd();
    let mut rpc = harness.rpc().await;
    sandbox.write("b.txt", "b\n");
    let (events, exit) = run(
        &mut rpc,
        json!({"actionId": "x", "cwd": cwd, "action": "commit_push_pr", "commitMessage": "Add b"}),
    )
    .await;
    assert_eq!(exit["cause"][0]["error"]["_tag"], "GitManagerError");
    let failed = events.last().unwrap();
    assert_eq!(failed["kind"], "action_failed");
    assert!(
        failed["message"]
            .as_str()
            .unwrap()
            .contains("main is the base branch"),
        "{failed}"
    );
    // Nothing was committed or pushed to main.
    assert_eq!(git(&sandbox.repo, &["rev-list", "--count", "HEAD"]), "1");
    assert!(fake.created().is_empty());
    harness.stop().await;
}

#[tokio::test]
async fn a_rejected_push_says_why_and_keeps_the_commit() {
    let fake = Arc::new(FakeSourceControl::new());
    let harness = harness(&fake).await;
    let sandbox = Sandbox::new();
    let cwd = sandbox.cwd();
    let mut rpc = harness.rpc().await;
    // Someone else pushed to main.
    let other = sandbox.repo.parent().unwrap().join("other");
    git(
        sandbox.repo.parent().unwrap(),
        &["clone", "-q", sandbox.remote.to_str().unwrap(), "other"],
    );
    git(&other, &["config", "user.email", "o@e.c"]);
    git(&other, &["config", "user.name", "O"]);
    std::fs::write(other.join("o.txt"), "o\n").unwrap();
    git(&other, &["add", "."]);
    git(&other, &["commit", "-q", "-m", "elsewhere"]);
    git(&other, &["push", "-q", "origin", "main"]);

    sandbox.write("b.txt", "b\n");
    let (events, exit) = run(
        &mut rpc,
        json!({"actionId": "x", "cwd": cwd, "action": "commit_push", "commitMessage": "Add b"}),
    )
    .await;
    let error = &exit["cause"][0]["error"];
    assert_eq!(error["_tag"], "GitCommandError", "{exit}");
    assert_eq!(error["reason"], "push_rejected_non_fast_forward");
    let failed = events.last().unwrap();
    assert_eq!(failed["kind"], "action_failed");
    assert_eq!(failed["phase"], "push");
    // The commit is kept for the next try.
    assert_eq!(git(&sandbox.repo, &["rev-list", "--count", "HEAD"]), "2");
    harness.stop().await;
}

#[tokio::test]
async fn the_status_names_the_open_pull_request_and_the_base() {
    let fake = Arc::new(FakeSourceControl::new());
    fake.set_open(
        "feature/add-b",
        OpenPullRequest {
            number: 5,
            url: "https://github.com/acme/app/pull/5".into(),
            title: "Add b".into(),
            base_branch: "main".into(),
            head_branch: "feature/add-b".into(),
        },
    );
    let harness = harness(&fake).await;
    let sandbox = Sandbox::new();
    let cwd = sandbox.cwd();
    let mut rpc = harness.rpc().await;
    sandbox.write("b.txt", "b\n");
    run(
        &mut rpc,
        json!({"actionId": "c", "cwd": cwd, "action": "commit_push", "commitMessage": "Add b",
               "featureBranch": true}),
    )
    .await;
    let status = rpc.ok("vcs.refreshStatus", json!({"cwd": cwd})).await;
    assert_eq!(status["pr"]["number"], 5);
    assert_eq!(status["pr"]["state"], "open");
    assert_eq!(status["pr"]["baseRef"], "main");
    assert_eq!(status["aheadOfDefaultCount"], 1);
    assert_eq!(status["branchChanges"]["baseRef"], "origin/main");
    let local = rpc
        .ok("vcs.refreshStatus", json!({"cwd": cwd, "localOnly": true}))
        .await;
    assert!(local["pr"].is_null(), "{local}");
    harness.stop().await;
}
