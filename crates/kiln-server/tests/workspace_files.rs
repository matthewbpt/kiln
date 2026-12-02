//! `filesystem.*` and the `projects.*` file methods, checked against responses captured from a
//! real T3 server (`docs/reference/fixtures/ws/oracle/workspace.json`, `<REF>` is the sandbox).

mod support;

use serde_json::{Value, json};
use support::{Harness, fixture};

struct Sandbox {
    _dir: tempfile::TempDir,
    root: String,
}

fn sandbox() -> Sandbox {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let repo = root.join("work/repo");
    std::fs::create_dir_all(repo.join("src/deep")).unwrap();
    std::fs::write(repo.join("a.txt"), "hi\n").unwrap();
    std::fs::write(repo.join("src/lib.rs"), "x\n").unwrap();
    std::fs::write(repo.join("src/deep/mod.rs"), "y\n").unwrap();
    std::fs::write(repo.join(".gitignore"), "ign\n").unwrap();
    std::fs::write(repo.join("debug.log"), "log\n").unwrap();
    let git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(&repo)
            .output()
            .unwrap();
        assert!(out.status.success());
    };
    git(&["init", "-q", "-b", "main"]);
    git(&["config", "user.email", "t@e.c"]);
    git(&["config", "user.name", "T"]);
    git(&["add", "a.txt", "src/lib.rs"]);
    git(&["commit", "-q", "-m", "init"]);
    Sandbox {
        root: root.display().to_string(),
        _dir: dir,
    }
}

fn fill(value: &Value, root: &str) -> Value {
    serde_json::from_str(&value.to_string().replace("<REF>", root)).unwrap()
}

#[tokio::test]
async fn workspace_methods_answer_like_a_real_t3_server() {
    let harness = Harness::start().await;
    let sandbox = sandbox();
    let mut rpc = harness.rpc().await;
    let cases = fixture("ws/oracle/workspace.json");
    for (name, case) in cases.as_object().unwrap() {
        let payload = fill(&case["payload"], &sandbox.root);
        let method = case["method"].as_str().unwrap();
        let expected = fill(&case["exit"], &sandbox.root);
        let actual = match rpc.call(method, payload).await {
            Ok(value) => json!({"_tag": "Success", "value": value}),
            Err(exit) => exit,
        };
        if name == "search" {
            // Ranking beyond the best hit is the real server's fuzzy scorer; the best hit agrees.
            assert_eq!(
                actual["value"]["entries"][0], expected["value"]["entries"][0],
                "{name}"
            );
            continue;
        }
        if expected["_tag"] == "Failure" {
            let (got, want) = (&actual["cause"][0]["error"], &expected["cause"][0]["error"]);
            for key in ["_tag", "cwd", "relativePath", "failure", "message"] {
                assert_eq!(got[key], want[key], "{name}.{key}");
            }
            continue;
        }
        assert_eq!(actual, expected, "{name}");
    }
}

#[tokio::test]
async fn writes_only_land_inside_a_known_workspace() {
    let harness = Harness::start().await;
    let sandbox = sandbox();
    let repo = format!("{}/work/repo", sandbox.root);
    let mut rpc = harness.rpc().await;
    let write =
        |contents: &str| json!({"cwd": repo, "relativePath": "new/b.txt", "contents": contents});

    // Not registered yet: refused exactly as a real T3 server refuses it.
    let refused = rpc
        .call("projects.writeFile", write("one"))
        .await
        .unwrap_err();
    let error = &refused["cause"][0]["error"];
    assert_eq!(error["_tag"], "ProjectWriteFileError");
    assert_eq!(error["failure"], "workspace_path_outside_root");
    assert!(
        error["cause"]["message"]
            .as_str()
            .unwrap()
            .contains("is not a registered project")
    );
    assert!(!std::path::Path::new(&repo).join("new").exists());

    rpc.ok(
        "projects.mutate",
        json!({"type": "project.create", "commandId": "p", "projectId": "project-1",
               "title": "Demo", "workspaceRoot": repo}),
    )
    .await;
    assert_eq!(
        rpc.ok("projects.writeFile", write("two")).await,
        json!({"relativePath": "new/b.txt"})
    );
    assert_eq!(
        std::fs::read_to_string(format!("{repo}/new/b.txt")).unwrap(),
        "two"
    );
    // And `..` never escapes.
    let escaped = rpc
        .call(
            "projects.writeFile",
            json!({"cwd": repo, "relativePath": "../evil", "contents": "x"}),
        )
        .await
        .unwrap_err();
    assert_eq!(
        escaped["cause"][0]["error"]["failure"],
        "workspace_path_outside_root"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn a_symlink_in_the_workspace_cannot_carry_a_write_outside_it() {
    let harness = Harness::start().await;
    let sandbox = sandbox();
    let repo = format!("{}/work/repo", sandbox.root);
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("target.txt"), "keep").unwrap();
    std::os::unix::fs::symlink(outside.path().join("target.txt"), format!("{repo}/evil")).unwrap();
    std::os::unix::fs::symlink(outside.path(), format!("{repo}/link")).unwrap();
    let mut rpc = harness.rpc().await;
    rpc.ok(
        "projects.mutate",
        json!({"type": "project.create", "commandId": "p", "projectId": "project-1",
               "title": "Demo", "workspaceRoot": repo}),
    )
    .await;

    let leaf = rpc
        .call(
            "projects.writeFile",
            json!({"cwd": repo, "relativePath": "evil", "contents": "pwned"}),
        )
        .await
        .unwrap_err();
    assert_eq!(
        leaf["cause"][0]["error"]["failure"],
        "resolved_path_outside_root"
    );
    assert_eq!(
        std::fs::read_to_string(outside.path().join("target.txt")).unwrap(),
        "keep"
    );

    let dir = rpc
        .call(
            "projects.writeFile",
            json!({"cwd": repo, "relativePath": "link/new/f.txt", "contents": "x"}),
        )
        .await
        .unwrap_err();
    assert_eq!(
        dir["cause"][0]["error"]["failure"],
        "resolved_path_outside_root"
    );
    assert!(
        !outside.path().join("new").exists(),
        "no folder was made outside the workspace"
    );
}
