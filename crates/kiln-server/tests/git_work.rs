//! A Git action that a client or an agent has asked for is work: a server stops by itself only
//! once it is over, and starts none after that.

mod support;

use std::path::Path;
use std::time::Duration;

use kiln_server::control::{self, Reply, Request, Work};
use serde_json::{Value, json};
use support::fake_provider::FakeProvider;
use support::mcp::Mcp;
use support::{Harness, Rpc, init_repo};

async fn server() -> Harness {
    let home = tempfile::tempdir().unwrap();
    let fake = FakeProvider::new();
    Harness::start_fake_in_with(home, &fake, |options| options.started_by_app = true).await
}

async fn stop_if_idle(harness: &Harness) -> Reply {
    let pid = std::process::id();
    let request = Request::StopIfIdle { pid };
    let reply = control::request(harness.home.path(), &request).await;
    reply.unwrap()
}

fn stopping() -> Reply {
    let pid = std::process::id();
    Reply::Stopping { pid }
}

fn git_action() -> Work {
    Work {
        git_actions: 1,
        ..Work::default()
    }
}

/// What a stop would cut off, and that the server goes on because of it.
async fn assert_works_on_git(harness: &Harness) {
    let asked = control::request(harness.home.path(), &Request::Work).await;
    assert_eq!(asked.unwrap(), Reply::Work(git_action()));
    let work = git_action();
    assert_eq!(stop_if_idle(harness).await, Reply::Busy { work });
}

/// A hook of a repository that holds Git up until it is let go on.
struct Hook {
    dir: tempfile::TempDir,
}

impl Hook {
    fn new(repo: &Path, name: &str) -> Hook {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let script = format!(
            "#!/bin/sh\ntouch '{0}/reached'\nuntil [ -e '{0}/go' ]; do sleep 0.02; done\n",
            dir.path().display()
        );
        let hook = repo.join(".git/hooks").join(name);
        std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
        std::fs::write(&hook, script).unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        Hook { dir }
    }

    async fn reached(&self) {
        let reached = async {
            while !self.dir.path().join("reached").exists() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(20), reached)
            .await
            .expect("the hook runs");
    }

    fn go(&self) {
        std::fs::write(self.dir.path().join("go"), "").unwrap();
    }
}

fn commit(repo: &Path) -> Value {
    std::fs::write(repo.join("new.txt"), "new\n").unwrap();
    json!({"actionId": "a", "cwd": repo, "action": "commit", "commitMessage": "Add new"})
}

#[tokio::test]
async fn a_commit_keeps_the_server_until_it_is_made() {
    let harness = server().await;
    let repo = init_repo();
    let hook = Hook::new(repo.path(), "pre-commit");
    let mut rpc = harness.rpc().await;
    let commit = commit(repo.path());
    let action = rpc.subscribe("git.runStackedAction", commit).await;
    hook.reached().await;

    assert_works_on_git(&harness).await;

    hook.go();
    let (_, exit) = rpc.finish(action).await;
    assert_eq!(exit["_tag"], "Success", "{exit}");
    assert_eq!(stop_if_idle(&harness).await, stopping());
}

#[tokio::test]
async fn an_action_that_fails_or_is_interrupted_is_over() {
    let harness = server().await;
    let mut rpc = harness.rpc().await;
    let nowhere = json!({"cwd": "/nowhere", "refName": "x"});
    rpc.call("vcs.switchRef", nowhere).await.unwrap_err();
    let repo = init_repo();
    let hook = Hook::new(repo.path(), "pre-commit");
    let commit = commit(repo.path());
    let action = rpc.subscribe("git.runStackedAction", commit).await;
    hook.reached().await;
    assert_works_on_git(&harness).await;

    rpc.interrupt(action).await;

    assert_eq!(rpc.exit(action).await["_tag"], "Failure");
    let over = async {
        while stop_if_idle(&harness).await != stopping() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(20), over)
        .await
        .expect("it is over");
    hook.go();
}

/// One request with one answer, rather than a stream.
#[tokio::test]
async fn a_worktree_that_is_being_made_keeps_the_server() {
    let harness = server().await;
    let repo = init_repo();
    let hook = Hook::new(repo.path(), "post-checkout");
    let mut rpc = harness.rpc().await;
    let input = json!({"cwd": repo.path(), "refName": "main", "newRefName": "topic"});
    let made = rpc.start("vcs.createWorktree", input).await;
    hook.reached().await;

    assert_works_on_git(&harness).await;

    hook.go();
    assert_eq!(rpc.exit(made).await["_tag"], "Success");
    assert_eq!(stop_if_idle(&harness).await, stopping());
}

/// An outside agent, whose turns Kiln doesn't see.
#[tokio::test]
async fn a_repository_that_an_agent_clones_keeps_the_server() {
    let harness = server().await;
    let silent = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/repo.git", silent.local_addr().unwrap());
    let folder = tempfile::tempdir().unwrap();
    let destination = folder.path().join("clone");
    let mut mcp = Mcp::outside(&harness).await;
    let clone = json!({"remoteUrl": url, "destinationPath": destination});

    let (cloned, ()) = tokio::join!(mcp.tool("t3_project_clone", clone.clone()), async {
        // Git waits for its answer.
        let connection = silent.accept().await.unwrap();
        assert_works_on_git(&harness).await;
        drop((connection, silent));
    });

    cloned.unwrap_err();
    assert_eq!(stop_if_idle(&harness).await, stopping());
    let refused = mcp.tool("t3_project_clone", clone).await.unwrap_err();
    assert!(refused.to_string().contains("restarting"), "{refused}");
}

async fn refused(rpc: &mut Rpc, method: &str, input: Value) {
    let refused = rpc.call(method, input).await.unwrap_err().to_string();
    assert!(
        refused.contains("server is restarting"),
        "{method}: {refused}"
    );
}

#[tokio::test]
async fn a_server_that_is_stopping_starts_no_git_action() {
    let harness = server().await;
    let repo = init_repo();
    let mut rpc = harness.rpc().await;
    assert_eq!(stop_if_idle(&harness).await, stopping());

    let cwd = repo.path();
    let commit = commit(cwd);
    refused(&mut rpc, "git.runStackedAction", commit).await;
    for method in ["vcs.init", "vcs.pull"] {
        refused(&mut rpc, method, json!({"cwd": cwd})).await;
    }
    for method in ["vcs.createRef", "vcs.switchRef", "vcs.createWorktree"] {
        refused(&mut rpc, method, json!({"cwd": cwd, "refName": "x"})).await;
    }
    let path = cwd.join("worktree");
    let worktree = json!({"cwd": cwd, "path": path});
    refused(&mut rpc, "vcs.removeWorktree", worktree).await;
    refused(&mut rpc, "projects.createNew", json!({"name": "New"})).await;
    // Looking is no work.
    rpc.ok("vcs.listRefs", json!({"cwd": cwd})).await;
}
