use std::collections::BTreeMap;

use kiln_git::project_file::ProjectScriptIcon;
use kiln_git::scripts::{
    ProjectScript, ScriptContext, project_script_runtime_env, run_project_script,
    setup_project_script, start_project_script, wait_project_script,
};

fn script(id: &str, command: &str, setup: bool) -> ProjectScript {
    ProjectScript {
        id: id.into(),
        name: id.into(),
        command: command.into(),
        icon: ProjectScriptIcon::Play,
        run_on_worktree_create: setup,
        run_on_settle: None,
        stop_on_settle: None,
        r#async: None,
        preview_url: None,
        auto_open_preview: None,
    }
}

#[test]
fn project_script_wire_shape() {
    let json = r#"{"id":"setup","name":"Setup","command":"pnpm i","icon":"configure","runOnWorktreeCreate":true,"async":false}"#;
    let parsed: ProjectScript = serde_json::from_str(json).unwrap();
    assert_eq!(parsed.icon, ProjectScriptIcon::Configure);
    assert_eq!(parsed.r#async, Some(false));
    assert_eq!(serde_json::to_string(&parsed).unwrap(), json);
}

#[test]
fn setup_script_is_the_first_run_on_worktree_create() {
    let scripts = [
        script("dev", "x", false),
        script("a", "x", true),
        script("b", "x", true),
    ];
    assert_eq!(setup_project_script(&scripts).unwrap().id, "a");
    assert!(setup_project_script(&scripts[..1]).is_none());
}

#[test]
fn runtime_env_matches_project_scripts_ts() {
    let ctx = ScriptContext {
        project_root: "/repo".as_ref(),
        worktree_path: Some("/wt".as_ref()),
        extra_env: BTreeMap::from([("T3CODE_PROJECT_ROOT".into(), "/override".into())]),
    };
    assert_eq!(
        project_script_runtime_env(&ctx),
        BTreeMap::from([
            ("T3CODE_PROJECT_ROOT".to_string(), "/override".to_string()),
            ("T3CODE_WORKTREE_PATH".to_string(), "/wt".to_string()),
        ])
    );
    let local = ScriptContext {
        worktree_path: None,
        extra_env: BTreeMap::new(),
        ..ctx
    };
    assert_eq!(
        project_script_runtime_env(&local),
        BTreeMap::from([("T3CODE_PROJECT_ROOT".to_string(), "/repo".to_string())])
    );
}

#[tokio::test]
async fn runs_setup_script_in_the_worktree_with_t3code_env() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let wt = tmp.path().join("wt");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&wt).unwrap();
    let s = script(
        "setup",
        r#"printf '%s|%s|%s' "$T3CODE_PROJECT_ROOT" "$T3CODE_WORKTREE_PATH" "$(pwd -P)" > out.txt; echo done; exit 3"#,
        true,
    );
    let ctx = ScriptContext {
        project_root: &root,
        worktree_path: Some(&wt),
        extra_env: BTreeMap::new(),
    };
    let run = run_project_script(&s, &ctx).await.unwrap();
    assert_eq!(run.exit_code, Some(3));
    assert_eq!(run.output.trim(), "done");
    let written = std::fs::read_to_string(wt.join("out.txt")).unwrap();
    assert_eq!(
        written,
        format!(
            "{}|{}|{}",
            root.display(),
            wt.display(),
            std::fs::canonicalize(&wt).unwrap().display()
        )
    );
}

/// Such as a server that a script leaves running.
#[tokio::test]
async fn a_script_is_over_before_the_output_of_what_it_started() {
    let folder = tempfile::tempdir().unwrap();
    let ctx = ScriptContext {
        project_root: folder.path(),
        worktree_path: None,
        extra_env: BTreeMap::new(),
    };
    let command = "(until [ -e over ]; do sleep 0.02; done; echo later) & echo first; exit 3";
    let child = start_project_script(&script("setup", command, true), &ctx).unwrap();

    let over = || std::fs::write(folder.path().join("over"), "").unwrap();
    let run = wait_project_script(child, over);
    let run = tokio::time::timeout(std::time::Duration::from_secs(20), run).await;

    let run = run.expect("it is told of the script's end").unwrap();
    assert_eq!(run.exit_code, Some(3));
    assert_eq!(run.output, "first\nlater\n");
}
