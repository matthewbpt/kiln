//! Worktrees managed by worktrunk (`wt`), so the repository's and the user's worktrunk hooks run.
//! These drive the real `wt` binary with an isolated user config; they are skipped when `wt` is
//! not installed.

mod support;

use std::ffi::OsString;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use kiln_git::worktree::{
    CreateWorktree, DEFAULT_WORKTREE_BRANCH_PREFIX, WorktreeManager, Worktrunk, WorktrunkRun,
    WorktrunkShell, add_worktree_for_branch, create_worktree, list_worktrees, remove_worktree,
};
use support::{git, init_repo, realpath};

/// A worktrunk manager whose user config puts worktrees in `<dir>/wts/<branch>` and adds the
/// given hook lines; `None` when `wt` is not installed.
fn worktrunk(dir: &Path, hooks: &str) -> Option<WorktreeManager> {
    let installed = std::process::Command::new("wt")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success());
    if !installed {
        eprintln!("skipping: `wt` (worktrunk) is not installed");
        return None;
    }
    let config = dir.join("worktrunk.toml");
    let wts = realpath(dir).join("wts");
    std::fs::write(
        &config,
        format!(
            "worktree-path = \"{}/{{{{ branch | sanitize }}}}\"\n{hooks}\n",
            wts.display()
        ),
    )
    .unwrap();
    Some(WorktreeManager::Worktrunk(Worktrunk {
        program: PathBuf::from("wt"),
        user_config: Some(config),
        ..Worktrunk::default()
    }))
}

fn input<'a>(
    repo: &'a Path,
    branch: Option<&'a str>,
    unused_dir: &'a Path,
    manager: &'a WorktreeManager,
) -> CreateWorktree<'a> {
    CreateWorktree {
        repo,
        base_ref: "main",
        branch,
        branch_prefix: DEFAULT_WORKTREE_BRANCH_PREFIX,
        worktrees_dir: unused_dir,
        start_from_origin: false,
        manager,
    }
}

#[tokio::test]
async fn creates_the_worktree_where_worktrunk_says_and_runs_its_hooks() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = init_repo(tmp.path());
    let Some(wt) = worktrunk(tmp.path(), r#"pre-start = "echo ran > hook.txt""#) else {
        return;
    };
    let kiln_dir = tmp.path().join("kiln-worktrees");

    let created = create_worktree(input(&repo, Some("feature/a"), &kiln_dir, &wt))
        .await
        .unwrap();

    assert_eq!(created.branch, "feature/a");
    assert_eq!(
        realpath(&created.path),
        realpath(tmp.path()).join("wts/feature-a")
    );
    assert_eq!(
        std::fs::read_to_string(created.path.join("hook.txt")).unwrap(),
        "ran\n"
    );
    assert!(!kiln_dir.exists());
    let listed = list_worktrees(&repo).await.unwrap();
    assert!(
        listed
            .iter()
            .any(|w| w.branch.as_deref() == Some("feature/a"))
    );
    // The base is recorded as for a git-made worktree, so its PR targets `main`.
    assert_eq!(
        kiln_git::actions::branch_base(&repo, "feature/a")
            .await
            .unwrap()
            .as_deref(),
        Some("main")
    );
}

#[tokio::test]
async fn a_failing_hook_fails_creation_and_leaves_nothing_behind() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = init_repo(tmp.path());
    let Some(wt) = worktrunk(tmp.path(), r#"pre-start = "echo nope >&2; exit 3""#) else {
        return;
    };

    let err = create_worktree(input(&repo, Some("broken"), tmp.path(), &wt))
        .await
        .unwrap_err()
        .to_string();

    assert!(err.contains("wt "), "{err}");
    assert!(err.contains("exit code 3"), "{err}");
    assert!(!tmp.path().join("wts/broken").exists());
    assert_eq!(list_worktrees(&repo).await.unwrap().len(), 1);
    assert!(git(&repo, &["branch", "--list", "broken"]).is_empty());
}

#[tokio::test]
async fn removal_goes_through_worktrunk_and_keeps_the_branch() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = init_repo(tmp.path());
    let marker = realpath(tmp.path()).join("removed.txt");
    let hook = format!(r#"pre-remove = "echo bye > '{}'""#, marker.display());
    let Some(wt) = worktrunk(tmp.path(), &hook) else {
        return;
    };
    let created = create_worktree(input(&repo, Some("feature/b"), tmp.path(), &wt))
        .await
        .unwrap();
    std::fs::write(created.path.join("scratch.txt"), "dirty").unwrap();

    // Like `git worktree remove`, a dirty worktree needs `force`.
    assert!(
        remove_worktree(&repo, &created.path, false, &wt)
            .await
            .is_err()
    );
    remove_worktree(&repo, &created.path, true, &wt)
        .await
        .unwrap();

    assert!(!created.path.exists());
    assert_eq!(std::fs::read_to_string(&marker).unwrap(), "bye\n");
    assert_eq!(
        git(&repo, &["branch", "--list", "feature/b"]).trim(),
        "feature/b"
    );
    // Already gone: a no-op, as with git.
    remove_worktree(&repo, &created.path, false, &wt)
        .await
        .unwrap();
}

#[tokio::test]
async fn an_existing_branch_opens_in_a_worktrunk_worktree() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = init_repo(tmp.path());
    git(&repo, &["branch", "existing"]);
    let Some(wt) = worktrunk(tmp.path(), r#"pre-start = "touch hook.txt""#) else {
        return;
    };

    let opened = add_worktree_for_branch(&repo, "existing", tmp.path(), &wt)
        .await
        .unwrap();

    assert_eq!(opened.branch, "existing");
    assert_eq!(
        realpath(&opened.path),
        realpath(tmp.path()).join("wts/existing")
    );
    assert!(opened.path.join("hook.txt").exists());
}

/// A shell whose environment has a variable the server's has not, as a user's interactive shell
/// sets `NPM_TOKEN`; it records each command it runs.
struct ShellWithToken {
    ran: Mutex<Vec<Vec<OsString>>>,
}

impl WorktrunkShell for ShellWithToken {
    fn run<'a>(
        &'a self,
        cwd: &'a Path,
        argv: &'a [OsString],
    ) -> Pin<Box<dyn Future<Output = std::io::Result<WorktrunkRun>> + Send + 'a>> {
        self.ran.lock().unwrap().push(argv.to_vec());
        Box::pin(async move {
            let out = tokio::process::Command::new(&argv[0])
                .args(&argv[1..])
                .current_dir(cwd)
                .env("KILN_TEST_TOKEN", "from-the-shell")
                .stdin(std::process::Stdio::null())
                .output()
                .await?;
            Ok(WorktrunkRun {
                stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
                stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
                code: out.status.code(),
            })
        })
    }
}

#[tokio::test]
async fn worktrunk_runs_in_the_given_shell_so_hooks_get_its_environment() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = init_repo(tmp.path());
    let hooks = r#"pre-start = "test -n \"$KILN_TEST_TOKEN\" && echo $KILN_TEST_TOKEN > token.txt"
pre-remove = "test -n \"$KILN_TEST_TOKEN\"""#;
    let Some(WorktreeManager::Worktrunk(wt)) = worktrunk(tmp.path(), hooks) else {
        return;
    };
    let shell = Arc::new(ShellWithToken {
        ran: Mutex::new(Vec::new()),
    });
    let wt = WorktreeManager::Worktrunk(Worktrunk {
        shell: Some(shell.clone()),
        ..wt
    });

    let created = create_worktree(input(&repo, Some("in-shell"), tmp.path(), &wt))
        .await
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(created.path.join("token.txt")).unwrap(),
        "from-the-shell\n"
    );
    remove_worktree(&repo, &created.path, true, &wt)
        .await
        .unwrap();
    assert!(!created.path.exists());

    let ran = shell.ran.lock().unwrap();
    let verbs: Vec<String> = ran
        .iter()
        .map(|argv| {
            argv.iter()
                .map(|a| a.to_string_lossy().into_owned())
                .find(|a| a == "switch" || a == "remove")
                .unwrap_or_default()
        })
        .collect();
    assert_eq!(verbs, ["switch", "remove"]);
    assert_eq!(ran[0][0], OsString::from("wt"));
}
