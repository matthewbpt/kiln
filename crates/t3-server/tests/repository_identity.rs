//! Project shells carry the `repositoryIdentity` of their folder, as a real T3 server reports
//! it (`ProjectEnrichmentService`), so clients can tell that two machines' checkouts are one
//! repository. Identity comes from the git remotes (`t3_git::identity`), not from the folder name.

mod support;

use serde_json::{Value, json};
use support::rpc::Rpc;
use support::{Harness, init_repo};

fn git(cwd: &std::path::Path, args: &[&str]) {
    let out = std::process::Command::new("git")
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .current_dir(cwd)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
}

async fn create_project(rpc: &mut Rpc, id: &str, root: &std::path::Path) {
    rpc.ok(
        "projects.mutate",
        json!({"type": "project.create", "commandId": format!("create-{id}"), "projectId": id,
               "title": id, "workspaceRoot": root.display().to_string()}),
    )
    .await;
}

fn find<'a>(projects: &'a Value, id: &str) -> &'a Value {
    projects
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == id)
        .unwrap_or_else(|| panic!("no project {id} in {projects}"))
}

#[tokio::test]
async fn the_shell_snapshot_reports_a_projects_repository_identity() {
    let harness = Harness::start().await;
    let repo = init_repo();
    git(
        repo.path(),
        &["remote", "add", "origin", "git@github.com:Acme/Widgets.git"],
    );
    let plain = tempfile::tempdir().unwrap();
    let mut rpc = harness.rpc().await;
    create_project(&mut rpc, "repo", repo.path()).await;
    create_project(&mut rpc, "plain", plain.path()).await;

    let shell = rpc
        .subscribe("orchestration.subscribeShell", json!({}))
        .await;
    let snapshot = rpc.next(shell).await;
    assert_eq!(snapshot["kind"], "snapshot");
    let projects = &snapshot["snapshot"]["projects"];

    let identity = &find(projects, "repo")["repositoryIdentity"];
    assert_eq!(identity["canonicalKey"], "github.com/acme/widgets");
    assert_eq!(identity["displayName"], "Acme/Widgets");
    assert_eq!(identity["locator"]["source"], "git-remote");
    assert_eq!(identity["locator"]["remoteName"], "origin");
    assert_eq!(
        std::fs::canonicalize(identity["rootPath"].as_str().unwrap()).unwrap(),
        std::fs::canonicalize(repo.path()).unwrap(),
        "the repository root, which may differ from the project folder"
    );
    assert_eq!(
        find(projects, "plain")["repositoryIdentity"],
        Value::Null,
        "a folder with no remote has none"
    );
}

#[tokio::test]
async fn project_updates_and_other_snapshots_carry_it_too() {
    let harness = Harness::start().await;
    let repo = init_repo();
    git(
        repo.path(),
        &[
            "remote",
            "add",
            "origin",
            "https://github.com/acme/widgets",
        ],
    );
    let mut rpc = harness.rpc().await;
    let shell = rpc
        .subscribe("orchestration.subscribeShell", json!({}))
        .await;
    assert_eq!(rpc.next(shell).await["kind"], "snapshot");

    create_project(&mut rpc, "repo", repo.path()).await;
    let update = rpc
        .next_matching(shell, |i| i["kind"] == "project.updated")
        .await;
    assert_eq!(
        update["project"]["repositoryIdentity"]["canonicalKey"],
        "github.com/acme/widgets"
    );

    let token = harness.exchange(&harness.pair(None)).await;
    let http = harness
        .http
        .get(harness.url("/api/orchestration/shell"))
        .bearer_auth(token)
        .header("x-t3-orchestration-protocol", "2")
        .send()
        .await
        .unwrap();
    assert!(http.status().is_success(), "{}", http.status());
    let body: Value = http.json().await.unwrap();
    assert_eq!(
        find(&body["projects"], "repo")["repositoryIdentity"]["canonicalKey"],
        "github.com/acme/widgets"
    );
}

#[tokio::test]
async fn the_environment_advertises_repository_identity() {
    let harness = Harness::start().await;
    let mut rpc = harness.rpc().await;
    let config = rpc.ok("server.getConfig", json!({})).await;
    assert_eq!(
        config["environment"]["capabilities"]["repositoryIdentity"],
        true
    );
}
