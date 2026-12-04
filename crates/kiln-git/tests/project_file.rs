//! Examples from t3code `packages/shared/src/t3ProjectFile.test.ts` and
//! `apps/server/src/project/T3ProjectFileLoader.test.ts`.
use kiln_git::project_file::{
    ProjectScriptIcon, T3ProjectFile, T3ProjectFileScript, ThreadEnvMode, WorktreeSubmodules,
    load_t3_project_file, parse_t3_project_file,
};

#[test]
fn decodes_lenient_jsonc_with_comments_and_trailing_commas() {
    let decoded = parse_t3_project_file(
        r#"{
      // team scripts
      "iconPath": "assets/logo.svg",
      "scripts": [
        { "name": "Dev", "command": "pnpm dev", "stopOnSettle": true, },
      ],
    }"#,
    )
    .unwrap();
    assert_eq!(decoded.icon_path.as_deref(), Some("assets/logo.svg"));
    assert_eq!(
        decoded.scripts.unwrap()[0],
        T3ProjectFileScript {
            name: "Dev".into(),
            command: "pnpm dev".into(),
            stop_on_settle: Some(true),
            ..Default::default()
        }
    );
}

#[test]
fn reads_defaults_with_a_url_in_a_block_comment() {
    assert_eq!(
        parse_t3_project_file(
            r#"{
        /* See https://t3.codes/schema/t3.json */
        "defaultThreadEnvMode": "worktree"
      }"#
        ),
        Some(T3ProjectFile {
            default_thread_env_mode: Some(ThreadEnvMode::Worktree),
            ..Default::default()
        })
    );
}

#[test]
fn keeps_comment_markers_inside_strings_and_ignores_unknown_keys() {
    let file = parse_t3_project_file(
        r#"{
        "$schema": "https://t3.codes/schema/t3.json",
        "futureKey": 1,
        "worktreeSubmodules": "top-level",
        "scripts": [{ "name": "  Setup  ", "command": "echo 'a // b /* c */,]'", "icon": "configure",
                      "runOnWorktreeCreate": true, "async": false }]
      }"#,
    )
    .unwrap();
    assert_eq!(file.worktree_submodules, Some(WorktreeSubmodules::TopLevel));
    let script = &file.scripts.unwrap()[0];
    assert_eq!(script.name, "Setup");
    assert_eq!(script.command, "echo 'a // b /* c */,]'");
    assert_eq!(script.icon, Some(ProjectScriptIcon::Configure));
    assert_eq!(script.run_on_worktree_create, Some(true));
    assert_eq!(script.r#async, Some(false));
}

#[test]
fn rejects_invalid_files() {
    for bad in [
        "{ not json",
        "[]",
        r#"{"defaultThreadEnvMode": "cloud"}"#,
        r#"{"scripts": [{"name": "  ", "command": "x"}]}"#,
        r#"{"scripts": [{"name": "a", "command": "x", "icon": "rocket"}]}"#,
        r#"{"iconPath": 3}"#,
    ] {
        assert_eq!(parse_t3_project_file(bad), None, "{bad}");
    }
    let too_many = format!(
        r#"{{"scripts": [{}]}}"#,
        vec![r#"{"name":"a","command":"b"}"#; 51].join(",")
    );
    assert_eq!(parse_t3_project_file(&too_many), None);
}

#[tokio::test]
async fn loader_never_fails() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(load_t3_project_file(dir.path()).await, None);
    std::fs::write(dir.path().join("t3.json"), "{ not json").unwrap();
    assert_eq!(load_t3_project_file(dir.path()).await, None);
    std::fs::write(dir.path().join("t3.json"), r#"{"iconPath": "x.svg"}"#).unwrap();
    assert_eq!(
        load_t3_project_file(dir.path())
            .await
            .unwrap()
            .icon_path
            .as_deref(),
        Some("x.svg")
    );
}

/// DISK1R: this repository's own `t3.json` cleans a settled thread's build output with
/// `cargo clean` (its settle script); nothing runs it when a worktree is created.
#[tokio::test]
async fn this_repositorys_t3_json_cleans_build_output_on_settle() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let file = load_t3_project_file(&root).await.expect("t3.json loads");
    assert_eq!(
        file.schema.as_deref(),
        Some(kiln_git::project_file::T3_PROJECT_FILE_SCHEMA_URL)
    );
    let scripts = file.scripts.expect("scripts");
    // As `settle_project_script`: the first script with `runOnSettle`.
    let settle = scripts
        .iter()
        .find(|s| s.run_on_settle == Some(true))
        .expect("a settle script");
    assert_eq!(settle.name, "Clean build output");
    assert_eq!(settle.command, "cargo clean");
    assert!(
        scripts
            .iter()
            .all(|s| s.run_on_worktree_create != Some(true))
    );
}
