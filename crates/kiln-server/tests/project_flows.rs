//! The "No project" scratch project, new named projects and promoting a scratch thread: the
//! flows mobile's project picker and new-thread screens call. Folder contents and wire shapes
//! match a real T3 server.

mod support;

use std::time::Duration;

use serde_json::{Value, json};
use support::fake_provider::*;
use support::{Harness, init_repo};

async fn wait_for(
    rpc: &mut support::rpc::Rpc,
    thread: &str,
    ready: impl Fn(&Value) -> bool,
) -> Value {
    for _ in 0..200 {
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
    panic!("never reached the expected state");
}

#[tokio::test]
async fn ensure_scratch_is_idempotent_and_configured_like_a_real_server() {
    let harness = Harness::start().await;
    let mut rpc = harness.rpc().await;
    let first = rpc.ok("projects.ensureScratch", json!({})).await;
    let second = rpc.ok("projects.ensureScratch", json!({})).await;
    assert_eq!(first, second);

    let config = rpc.ok("server.getConfig", json!({})).await;
    let scratch = format!("{}/scratch", harness.home.path().display());
    assert_eq!(config["scratchWorkspaceRoot"], scratch);
    assert_eq!(
        config["newProjectsRoot"],
        format!("{}/projects", harness.home.path().display())
    );
    assert_eq!(
        config["environment"]["capabilities"]["threadProjectFromScratch"],
        true
    );

    let archived = rpc
        .ok("orchestration.getArchivedShellSnapshot", json!({}))
        .await;
    let project = &archived["projects"][0];
    assert_eq!(project["id"], first["projectId"]);
    assert_eq!(project["title"], "No project");
    assert_eq!(project["workspaceRoot"], scratch);
    assert_eq!(
        project["projectIcon"],
        json!({"kind": "lucide", "name": "message-square-dashed", "color": "gray"})
    );
    assert_eq!(archived["projects"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn create_new_scaffolds_a_repository_like_a_real_server() {
    let harness = Harness::start().await;
    let mut rpc = harness.rpc().await;
    let created = rpc
        .ok("projects.createNew", json!({"name": "My Cool Project"}))
        .await;
    let root = format!("{}/projects/my-cool-project", harness.home.path().display());
    assert_eq!(created["workspaceRoot"], root);

    // Byte for byte what a real T3 server wrote for the same name.
    let readme = std::fs::read_to_string(format!("{root}/README.md")).unwrap();
    assert_eq!(
        readme,
        "<img src=\"assets/icon.svg\" width=\"64\" height=\"64\" alt=\"\">\n\n# My Cool Project\n\nCreated in [T3 Code](https://t3.codes).\n"
    );
    let icon = std::fs::read_to_string(format!("{root}/assets/icon.svg")).unwrap();
    assert!(icon.contains("fill=\"#ea580c\"") && icon.contains(">MC</text>"));
    assert!(std::path::Path::new(&format!("{root}/.git")).is_dir());
    // The first commit exists unless this machine has no git identity, which is reported.
    match created.get("commitError") {
        None => {
            let log = std::process::Command::new("git")
                .args(["log", "--format=%s"])
                .current_dir(&root)
                .output()
                .unwrap();
            assert_eq!(
                String::from_utf8_lossy(&log.stdout).trim(),
                "Initial commit"
            );
        }
        Some(error) => assert!(error.is_string()),
    }

    let again = rpc
        .ok("projects.createNew", json!({"name": "My Cool Project"}))
        .await;
    assert_eq!(again["workspaceRoot"], format!("{root}-2"));
    assert_ne!(again["projectId"], created["projectId"]);
}

#[tokio::test]
async fn a_scratch_thread_gets_its_own_folder_and_can_become_a_project() {
    let fake = FakeProvider::new();
    let harness = Harness::start_fake(&fake).await;
    let mut rpc = harness.rpc().await;
    fake.script(|ctx| reply(ctx, "done"));
    let scratch = rpc.ok("projects.ensureScratch", json!({})).await["projectId"]
        .as_str()
        .unwrap()
        .to_owned();
    let launched = rpc
        .ok(
            "orchestration.launchThread",
            json!({
                "commandId": "cmd-launch", "projectId": scratch, "title": "Scratch", "generateTitle": false,
                "modelSelection": {"instanceId": "claudeAgent", "model": "fake-model"},
                "runtimeMode": "full-access", "interactionMode": "default",
                // A worktree makes no sense without a repository: it becomes the thread's folder.
                "workspaceStrategy": {"type": "worktree", "baseRef": "main"},
                "initialMessage": {"text": "Fix the login bug in the app now", "attachments": []},
            }),
        )
        .await;
    let thread = launched["threadId"].as_str().unwrap().to_owned();
    let folder = launched["projection"]["thread"]["worktreePath"]
        .as_str()
        .unwrap()
        .to_owned();
    let scratch_root = format!("{}/scratch/", harness.home.path().display());
    let leaf = folder.strip_prefix(&scratch_root).unwrap();
    assert!(leaf.contains("-fix-the-login-bug-in-"), "{leaf}");
    assert!(std::path::Path::new(&folder).is_dir());

    wait_for(&mut rpc, &thread, |p| p["runs"][0]["status"] == "completed").await;
    let promoted = rpc
        .ok("projects.createFromThread", json!({"threadId": thread}))
        .await;
    let projection = rpc
        .ok(
            "orchestration.getThreadProjection",
            json!({"threadId": thread}),
        )
        .await;
    assert_eq!(projection["thread"]["projectId"], promoted["projectId"]);
    assert_eq!(projection["thread"]["worktreePath"], Value::Null);
    let shell = rpc
        .ok("orchestration.getArchivedShellSnapshot", json!({}))
        .await;
    let project = shell["projects"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == promoted["projectId"])
        .unwrap();
    assert_eq!(project["workspaceRoot"], folder);

    // Running it again finishes (and changes) nothing.
    let again = rpc
        .ok("projects.createFromThread", json!({"threadId": thread}))
        .await;
    assert_eq!(again["projectId"], promoted["projectId"]);
}

#[tokio::test]
async fn only_a_scratch_thread_can_become_a_project() {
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
    let launched = rpc
        .ok(
            "orchestration.launchThread",
            json!({
                "commandId": "cmd-launch", "projectId": "project-1", "title": "Plain", "generateTitle": false,
                "modelSelection": {"instanceId": "claudeAgent", "model": "fake-model"},
                "runtimeMode": "full-access", "interactionMode": "default",
                "workspaceStrategy": {"type": "root"},
            }),
        )
        .await;
    let refused = rpc
        .call(
            "projects.createFromThread",
            json!({"threadId": launched["threadId"]}),
        )
        .await
        .unwrap_err();
    assert_eq!(
        refused["cause"][0]["error"]["message"],
        "Only a No project thread with its own folder can become a project."
    );
}

#[tokio::test]
async fn a_scratch_launch_that_fails_leaves_no_folder_behind() {
    let fake = FakeProvider::new();
    let harness = Harness::start_fake(&fake).await;
    let mut rpc = harness.rpc().await;
    let scratch = rpc.ok("projects.ensureScratch", json!({})).await["projectId"]
        .as_str()
        .unwrap()
        .to_owned();
    // The folder is claimed first; the provider instance is only checked when the thread is made.
    let error = rpc
        .call(
            "orchestration.launchThread",
            json!({
                "commandId": "cmd-launch", "projectId": scratch, "title": "Scratch", "generateTitle": false,
                "modelSelection": {"instanceId": "nobody", "model": "fake-model"},
                "runtimeMode": "full-access", "interactionMode": "default",
                "workspaceStrategy": {"type": "root"},
                "initialMessage": {"text": "Fix the login bug", "attachments": []},
            }),
        )
        .await
        .unwrap_err();
    assert!(error.to_string().contains("nobody"), "{error}");
    let leftovers: Vec<_> = std::fs::read_dir(harness.home.path().join("scratch"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
}

#[tokio::test]
async fn add_project_round_trips_through_the_protocol_types() {
    use kiln_protocol::ids::{CommandId, ProjectId};
    use kiln_protocol::project::{
        FILESYSTEM_BROWSE, FilesystemBrowseInput, FilesystemBrowseResult, PROJECTS_MUTATE,
        ProjectCreate,
    };

    let harness = Harness::start().await;
    let mut rpc = harness.rpc().await;
    let folder = tempfile::tempdir().unwrap();
    let root = folder.path().join("fresh-app").display().to_string();

    // Exactly what the desktop client sends: the folder does not exist yet and is created.
    let create = ProjectCreate {
        command_id: CommandId::new("cmd-add"),
        project_id: ProjectId::new("project-add"),
        title: "fresh-app".into(),
        workspace_root: root.clone(),
        create_workspace_root_if_missing: Some(true),
        default_model_selection: None,
    };
    let project = rpc
        .ok(PROJECTS_MUTATE, serde_json::to_value(&create).unwrap())
        .await;
    assert_eq!(project["id"], "project-add");
    assert_eq!(project["title"], "fresh-app");
    assert_eq!(project["workspaceRoot"], root);
    assert!(std::path::Path::new(&root).is_dir());

    let partial = format!("{}/fre", folder.path().display());
    let listing: FilesystemBrowseResult = serde_json::from_value(
        rpc.ok(
            FILESYSTEM_BROWSE,
            serde_json::to_value(FilesystemBrowseInput {
                partial_path: partial,
                cwd: None,
            })
            .unwrap(),
        )
        .await,
    )
    .unwrap();
    assert_eq!(listing.entries.len(), 1);
    assert_eq!(listing.entries[0].name, "fresh-app");
    assert_eq!(listing.entries[0].full_path, root);
}
