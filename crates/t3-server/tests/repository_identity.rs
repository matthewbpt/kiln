//! Project shells carry `repositoryIdentity`, so clients can tell the same repository apart
//! from a project that merely has the same name (the desktop sidebar groups by it across
//! machines). The identity comes from the folder's git remotes, as on a real T3 server.

mod support;

use serde_json::{Value, json};
use support::{Harness, init_repo};

async fn create_project(
    rpc: &mut support::rpc::Rpc,
    id: &str,
    title: &str,
    root: &std::path::Path,
) {
    rpc.ok(
        "projects.mutate",
        json!({"type": "project.create", "commandId": format!("c-{id}"), "projectId": id,
               "title": title, "workspaceRoot": root.display().to_string()}),
    )
    .await;
}

fn git(dir: &std::path::Path, args: &[&str]) {
    let out = std::process::Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
}

#[tokio::test]
async fn the_shell_snapshot_names_each_projects_repository_and_null_when_it_has_none() {
    let harness = Harness::start().await;
    let mut rpc = harness.rpc().await;
    let with_remote = init_repo();
    git(
        with_remote.path(),
        &["remote", "add", "origin", "git@github.com:Acme/App.git"],
    );
    let without_remote = init_repo();
    create_project(&mut rpc, "p-remote", "app", with_remote.path()).await;
    create_project(&mut rpc, "p-local", "scratchpad", without_remote.path()).await;

    let shell = rpc
        .subscribe("orchestration.subscribeShell", json!({}))
        .await;
    let snapshot = rpc.next(shell).await;
    let identity = |id: &str| -> Value {
        snapshot["snapshot"]["projects"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["id"] == id)
            .unwrap_or_else(|| panic!("no project {id}"))["repositoryIdentity"]
            .clone()
    };
    let found = identity("p-remote");
    assert_eq!(found["canonicalKey"], "github.com/acme/app");
    assert_eq!(found["locator"]["source"], "git-remote");
    assert_eq!(found["locator"]["remoteName"], "origin");
    assert_eq!(found["name"], "App");
    assert_eq!(identity("p-local"), Value::Null);

    let config = rpc.ok("server.getConfig", json!({})).await;
    assert_eq!(
        config["environment"]["capabilities"]["repositoryIdentity"],
        true
    );
}

#[tokio::test]
async fn a_project_added_while_subscribed_arrives_with_its_identity() {
    let harness = Harness::start().await;
    let mut rpc = harness.rpc().await;
    let shell = rpc
        .subscribe("orchestration.subscribeShell", json!({}))
        .await;
    assert_eq!(rpc.next(shell).await["kind"], "snapshot");

    let repo = init_repo();
    git(
        repo.path(),
        &["remote", "add", "origin", "https://github.com/acme/app.git"],
    );
    create_project(&mut rpc, "p-new", "app", repo.path()).await;
    let item = rpc
        .next_matching(shell, |i| i["kind"] == "project.updated")
        .await;
    assert_eq!(
        item["project"]["repositoryIdentity"]["canonicalKey"],
        "github.com/acme/app"
    );
}
